use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, compiler_fence};

use serde::{Deserialize, Serialize};

use crate::fixed_url::FixedUrlIdentity;

const REMOTE_LOGIN_FILE: &str = "remote_login.enc";
const FIXED_URL_IDENTITY_FILE: &str = "fixed_url_identity.json";
#[cfg(not(windows))]
const REMOTE_KEY_FILE: &str = ".remote_key";

#[cfg(windows)]
const MAGIC_DPAPI: &[u8; 5] = b"DRL1\x01";
#[cfg(windows)]
const DPAPI_ENTROPY: &[u8] = b"dorat-remote-login-v1";

#[cfg(not(windows))]
const MAGIC_AES_GCM: &[u8; 5] = b"DRL1\x02";

const PAYLOAD_VERSION: u8 = 1;

#[derive(Debug, thiserror::Error)]
pub enum RemoteStoreError {
    #[error("remote store I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("remote store crypto error: {0}")]
    Crypto(String),
    #[error("remote store serialization error: {0}")]
    Serialize(String),
}

#[derive(Serialize, Deserialize)]
struct StoredRemoteLogin {
    v: u8,
    url: String,
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid mutable reference to an initialized `u8`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

fn ensure_state_dir(state_dir: &Path) -> Result<(), RemoteStoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(state_dir)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(state_dir)?;
        Ok(())
    }
}

fn write_file_atomic_private(
    dir: &Path,
    file_name: &str,
    data: &[u8],
) -> Result<(), RemoteStoreError> {
    let pid = std::process::id();
    let mut created: Option<(PathBuf, fs::File)> = None;

    for attempt in 0u32..32 {
        let mut rand_bytes = [0u8; 8];
        if getrandom::fill(&mut rand_bytes).is_err() {
            rand_bytes = (u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes();
        }
        let suffix = u64::from_le_bytes(rand_bytes);
        let tmp_path = dir.join(format!(".{file_name}.tmp.{pid}.{suffix:016x}"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        match opts.open(&tmp_path) {
            Ok(file) => {
                created = Some((tmp_path, file));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(RemoteStoreError::Io(e)),
        }
    }

    let (tmp_path, mut tmp_file) = created.ok_or_else(|| {
        RemoteStoreError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to create unique temporary remote login file",
        ))
    })?;

    let write_res = (|| -> io::Result<()> {
        tmp_file.write_all(data)?;
        tmp_file.sync_all()?;
        Ok(())
    })();
    drop(tmp_file);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RemoteStoreError::Io(e));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(RemoteStoreError::Io(e));
        }
    }

    let final_path = dir.join(file_name);
    if let Err(e) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RemoteStoreError::Io(e));
    }

    Ok(())
}

/// Encrypts and atomically saves the last successfully connected remote URL
/// (`https://<host>/#token=<secret>`) under `state_dir/remote_login.enc`.
pub fn save_remembered_remote_url(state_dir: &Path, url: &str) -> Result<(), RemoteStoreError> {
    ensure_state_dir(state_dir)?;
    let record = StoredRemoteLogin {
        v: PAYLOAD_VERSION,
        url: url.to_string(),
    };
    let mut plaintext = serde_json::to_vec(&record)
        .map_err(|e| RemoteStoreError::Serialize(e.to_string()))?;
    let encrypted = encrypt_platform(state_dir, &mut plaintext);
    zeroize_bytes(&mut plaintext);
    let envelope = encrypted?;
    write_file_atomic_private(state_dir, REMOTE_LOGIN_FILE, &envelope)
}

/// Loads and decrypts the remembered remote URL from `state_dir/remote_login.enc`.
///
/// Missing files, corrupt headers/ciphertexts, or missing keyfiles return `Ok(None)`
/// cleanly (with a sanitized `tracing::warn!` that never logs secrets).
pub fn load_remembered_remote_url(state_dir: &Path) -> Result<Option<String>, RemoteStoreError> {
    let enc_path = state_dir.join(REMOTE_LOGIN_FILE);
    let raw = match fs::read(&enc_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RemoteStoreError::Io(e)),
    };
    decrypt_platform(state_dir, &raw)
}

/// Removes `state_dir/remote_login.enc` if present (leaving `.remote_key` intact).
pub fn clear_remembered_remote_url(state_dir: &Path) -> Result<(), RemoteStoreError> {
    let enc_path = state_dir.join(REMOTE_LOGIN_FILE);
    match fs::remove_file(&enc_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(RemoteStoreError::Io(e)),
    }
}

/// Loads the persisted `FixedUrlIdentity` from `state_dir/fixed_url_identity.json` if present.
///
/// Re-verifies the Ed25519 public key against the stored seed on load and enforces private
/// `0600` permissions on Unix. Returns `Ok(None)` when the file does not exist yet.
/// Returns `Err` if an existing identity file is corrupt or fails key verification so a
/// permanent user bookmark is never silently overwritten.
pub fn load_fixed_url_identity(
    state_dir: &Path,
) -> Result<Option<FixedUrlIdentity>, RemoteStoreError> {
    let path = state_dir.join(FIXED_URL_IDENTITY_FILE);
    let mut raw = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RemoteStoreError::Io(e)),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    let parsed: Result<FixedUrlIdentity, _> = serde_json::from_slice(&raw);
    zeroize_bytes(&mut raw);
    let identity = parsed.map_err(|e| RemoteStoreError::Serialize(e.to_string()))?;
    identity
        .validate()
        .map_err(|e| RemoteStoreError::Crypto(format!("invalid fixed URL identity: {e}")))?;
    Ok(Some(identity))
}

/// Loads `state_dir/fixed_url_identity.json` if it already exists, or atomically creates and
/// persists a new identity with private `0600` permissions without ever overwriting an existing
/// file (even under concurrent first-start races).
pub fn load_or_create_fixed_url_identity(
    state_dir: &Path,
) -> Result<FixedUrlIdentity, RemoteStoreError> {
    if let Some(existing) = load_fixed_url_identity(state_dir)? {
        return Ok(existing);
    }

    ensure_state_dir(state_dir)?;
    let identity = FixedUrlIdentity::generate()
        .map_err(|e| RemoteStoreError::Crypto(format!("failed to generate identity: {e}")))?;
    let mut json = serde_json::to_vec_pretty(&identity)
        .map_err(|e| RemoteStoreError::Serialize(e.to_string()))?;
    json.push(b'\n');

    let write_res = write_file_create_new_atomic_private(
        state_dir,
        FIXED_URL_IDENTITY_FILE,
        &json,
    );
    zeroize_bytes(&mut json);

    match write_res {
        Ok(true) => Ok(identity),
        Ok(false) => load_fixed_url_identity(state_dir)?.ok_or_else(|| {
            RemoteStoreError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "fixed URL identity disappeared after concurrent creation",
            ))
        }),
        Err(e) => Err(e),
    }
}

/// Writes `data` to a private `0600` temporary file in `dir`, syncs it, and installs it at
/// `dir/file_name` via `hard_link` so an existing file is NEVER overwritten.
/// Returns `Ok(true)` if newly installed, `Ok(false)` if `file_name` already existed.
fn write_file_create_new_atomic_private(
    dir: &Path,
    file_name: &str,
    data: &[u8],
) -> Result<bool, RemoteStoreError> {
    let pid = std::process::id();
    let mut created: Option<(PathBuf, fs::File)> = None;

    for attempt in 0u32..32 {
        let mut rand_bytes = [0u8; 8];
        if getrandom::fill(&mut rand_bytes).is_err() {
            rand_bytes = (u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes();
        }
        let suffix = u64::from_le_bytes(rand_bytes);
        let tmp_path = dir.join(format!(".{file_name}.tmp.{pid}.{suffix:016x}"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        match opts.open(&tmp_path) {
            Ok(file) => {
                created = Some((tmp_path, file));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(RemoteStoreError::Io(e)),
        }
    }

    let (tmp_path, mut tmp_file) = created.ok_or_else(|| {
        RemoteStoreError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to create unique temporary fixed URL identity file",
        ))
    })?;

    let write_res = (|| -> io::Result<()> {
        tmp_file.write_all(data)?;
        tmp_file.sync_all()?;
        Ok(())
    })();
    drop(tmp_file);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RemoteStoreError::Io(e));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(RemoteStoreError::Io(e));
        }
    }

    let final_path = dir.join(file_name);
    let link_res = fs::hard_link(&tmp_path, &final_path);
    let _ = fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(RemoteStoreError::Io(e)),
    }
}

fn parse_decrypted_payload(plain: &[u8]) -> Option<String> {
    let Ok(text) = std::str::from_utf8(plain) else {
        tracing::warn!("ignoring remembered remote login: decrypted payload is not valid UTF-8");
        return None;
    };
    let Ok(record) = serde_json::from_str::<StoredRemoteLogin>(text) else {
        tracing::warn!("ignoring remembered remote login: decrypted payload JSON is invalid");
        return None;
    };
    if record.v != PAYLOAD_VERSION || record.url.trim().is_empty() {
        tracing::warn!("ignoring remembered remote login: unsupported payload version or empty URL");
        return None;
    }
    Some(record.url)
}

#[cfg(not(windows))]
fn load_or_create_key(state_dir: &Path) -> Result<[u8; 32], RemoteStoreError> {
    let key_path = state_dir.join(REMOTE_KEY_FILE);
    match fs::read(&key_path) {
        Ok(mut existing) => {
            if existing.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&existing);
                zeroize_bytes(&mut existing);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
                }
                return Ok(key);
            }
            zeroize_bytes(&mut existing);
            // Existing keyfile is corrupt/wrong length; replace atomically.
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).map_err(|e| RemoteStoreError::Crypto(e.to_string()))?;
            write_file_atomic_private(state_dir, REMOTE_KEY_FILE, &key)?;
            Ok(key)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).map_err(|e| RemoteStoreError::Crypto(e.to_string()))?;

            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&key_path) {
                Ok(mut f) => {
                    let write_res = (|| -> io::Result<()> {
                        f.write_all(&key)?;
                        f.sync_all()?;
                        Ok(())
                    })();
                    drop(f);
                    if let Err(err) = write_res {
                        let _ = fs::remove_file(&key_path);
                        zeroize_bytes(&mut key);
                        return Err(RemoteStoreError::Io(err));
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
                    }
                    Ok(key)
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    zeroize_bytes(&mut key);
                    let mut raced = fs::read(&key_path)?;
                    if raced.len() != 32 {
                        zeroize_bytes(&mut raced);
                        return Err(RemoteStoreError::Crypto(
                            "existing .remote_key has invalid length".to_string(),
                        ));
                    }
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&raced);
                    zeroize_bytes(&mut raced);
                    Ok(out)
                }
                Err(err) => {
                    zeroize_bytes(&mut key);
                    Err(RemoteStoreError::Io(err))
                }
            }
        }
        Err(e) => Err(RemoteStoreError::Io(e)),
    }
}

#[cfg(not(windows))]
fn encrypt_platform(state_dir: &Path, plaintext: &mut [u8]) -> Result<Vec<u8>, RemoteStoreError> {
    use ::ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};

    let mut key_bytes = load_or_create_key(state_dir)?;
    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
        .map_err(|_| RemoteStoreError::Crypto("invalid AES-256-GCM key".to_string()));
    zeroize_bytes(&mut key_bytes);
    let key = LessSafeKey::new(unbound?);

    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce_bytes).map_err(|e| RemoteStoreError::Crypto(e.to_string()))?;
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);

    let mut in_out = plaintext.to_vec();
    let seal_res = key.seal_in_place_append_tag(nonce, Aad::from(MAGIC_AES_GCM), &mut in_out);
    if seal_res.is_err() {
        zeroize_bytes(&mut in_out);
        return Err(RemoteStoreError::Crypto(
            "AES-256-GCM encryption failed".to_string(),
        ));
    }

    let mut out = Vec::with_capacity(MAGIC_AES_GCM.len() + NONCE_LEN + in_out.len());
    out.extend_from_slice(MAGIC_AES_GCM);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&in_out);
    Ok(out)
}

#[cfg(not(windows))]
fn decrypt_platform(state_dir: &Path, raw: &[u8]) -> Result<Option<String>, RemoteStoreError> {
    use ::ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};

    let min_len = MAGIC_AES_GCM.len() + NONCE_LEN + AES_256_GCM.tag_len();
    if raw.len() < min_len || &raw[..MAGIC_AES_GCM.len()] != MAGIC_AES_GCM {
        tracing::warn!("ignoring remembered remote login: invalid header or truncated file");
        return Ok(None);
    }

    let key_path = state_dir.join(REMOTE_KEY_FILE);
    let mut key_raw = match fs::read(&key_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            tracing::warn!("ignoring remembered remote login: .remote_key is missing");
            return Ok(None);
        }
        Err(e) => return Err(RemoteStoreError::Io(e)),
    };
    if key_raw.len() != 32 {
        zeroize_bytes(&mut key_raw);
        tracing::warn!("ignoring remembered remote login: .remote_key has invalid length");
        return Ok(None);
    }

    let unbound = UnboundKey::new(&AES_256_GCM, &key_raw);
    zeroize_bytes(&mut key_raw);
    let Ok(unbound) = unbound else {
        tracing::warn!("ignoring remembered remote login: failed to initialize AES-256-GCM key");
        return Ok(None);
    };
    let key = LessSafeKey::new(unbound);

    let nonce_start = MAGIC_AES_GCM.len();
    let ct_start = nonce_start + NONCE_LEN;
    let Ok(nonce) = Nonce::try_assume_unique_for_key(&raw[nonce_start..ct_start]) else {
        tracing::warn!("ignoring remembered remote login: invalid nonce");
        return Ok(None);
    };

    let mut in_out = raw[ct_start..].to_vec();
    let parsed = match key.open_in_place(nonce, Aad::from(MAGIC_AES_GCM), &mut in_out) {
        Ok(plain) => parse_decrypted_payload(plain),
        Err(_) => {
            tracing::warn!("ignoring remembered remote login: AEAD authentication failed");
            None
        }
    };
    zeroize_bytes(&mut in_out);
    Ok(parsed)
}

#[cfg(windows)]
fn encrypt_platform(_state_dir: &Path, plaintext: &mut [u8]) -> Result<Vec<u8>, RemoteStoreError> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };
    use windows::core::PCWSTR;

    let cb_data = u32::try_from(plaintext.len())
        .map_err(|_| RemoteStoreError::Crypto("plaintext too large for DPAPI".to_string()))?;
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cb_data,
        pbData: plaintext.as_mut_ptr(),
    };
    let mut entropy_bytes = DPAPI_ENTROPY.to_vec();
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    // SAFETY: All input blobs reference valid slices for the duration of the Win32 call;
    // `out_blob.pbData` is freed via `LocalFree` immediately after copying.
    unsafe {
        CryptProtectData(
            std::ptr::from_ref(&in_blob),
            PCWSTR::null(),
            Some(std::ptr::from_ref(&entropy_blob)),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            std::ptr::from_mut(&mut out_blob),
        )
    }
    .map_err(|e| RemoteStoreError::Crypto(format!("DPAPI CryptProtectData failed: {e}")))?;

    let mut out = Vec::with_capacity(MAGIC_DPAPI.len() + out_blob.cbData as usize);
    out.extend_from_slice(MAGIC_DPAPI);
    if !out_blob.pbData.is_null() {
        // SAFETY: `CryptProtectData` populated `pbData` with `cbData` initialized bytes.
        let ct = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
        out.extend_from_slice(ct);
        // SAFETY: `pbData` was allocated by `CryptProtectData` via `LocalAlloc`.
        let _ = unsafe { LocalFree(Some(HLOCAL(out_blob.pbData.cast()))) };
    }
    Ok(out)
}

#[cfg(windows)]
fn decrypt_platform(_state_dir: &Path, raw: &[u8]) -> Result<Option<String>, RemoteStoreError> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };

    if raw.len() <= MAGIC_DPAPI.len() || &raw[..MAGIC_DPAPI.len()] != MAGIC_DPAPI {
        tracing::warn!("ignoring remembered remote login: invalid DPAPI header or truncated file");
        return Ok(None);
    }

    let mut ct = raw[MAGIC_DPAPI.len()..].to_vec();
    let Ok(cb_data) = u32::try_from(ct.len()) else {
        tracing::warn!("ignoring remembered remote login: DPAPI blob too large");
        return Ok(None);
    };
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cb_data,
        pbData: ct.as_mut_ptr(),
    };
    let mut entropy_bytes = DPAPI_ENTROPY.to_vec();
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    // SAFETY: All input blobs reference valid slices; decrypted buffer is zero-wiped before `LocalFree`.
    let res = unsafe {
        CryptUnprotectData(
            std::ptr::from_ref(&in_blob),
            None,
            Some(std::ptr::from_ref(&entropy_blob)),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            std::ptr::from_mut(&mut out_blob),
        )
    };
    if res.is_err() {
        tracing::warn!("ignoring remembered remote login: DPAPI decryption failed");
        return Ok(None);
    }

    let parsed = if !out_blob.pbData.is_null() {
        // SAFETY: `CryptUnprotectData` allocated `cbData` writable bytes at `pbData`.
        let plain =
            unsafe { std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize) };
        let parsed = parse_decrypted_payload(plain);
        zeroize_bytes(plain);
        // SAFETY: `pbData` was allocated by `CryptUnprotectData` via `LocalAlloc`.
        let _ = unsafe { LocalFree(Some(HLOCAL(out_blob.pbData.cast()))) };
        parsed
    } else {
        None
    };

    Ok(parsed)
}
