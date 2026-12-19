use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, compiler_fence};
use std::sync::{Arc, Mutex};

use ::ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};

/// AES-256-GCM symmetric key length in bytes (256-bit).
pub const HISTORY_KEY_LEN: usize = 32;
/// AES-256-GCM nonce length in bytes (96-bit).
pub const HISTORY_NONCE_LEN: usize = NONCE_LEN;
/// AES-256-GCM authentication tag length in bytes (128-bit).
pub const HISTORY_TAG_LEN: usize = 16;
/// Fixed per-payload encryption overhead (`nonce(12B) + tag(16B) = 28B`).
pub const HISTORY_AEAD_OVERHEAD: usize = HISTORY_NONCE_LEN + HISTORY_TAG_LEN;

const SCROLLBACK_KEY_FILE: &str = ".scrollback_key";
#[cfg(windows)]
const SCROLLBACK_DPAPI_KEY_FILE: &str = ".scrollback_key.dpapi";
#[cfg(windows)]
const MAGIC_DPAPI: &[u8; 5] = b"DSK1\x01";
#[cfg(windows)]
const DPAPI_ENTROPY: &[u8] = b"dorat-scrollback-key-v1";

#[derive(Debug, thiserror::Error)]
pub enum HistoryCryptoError {
    #[error("scrollback encryption key is missing")]
    MissingKey,
    #[error("scrollback encryption key store temporarily unavailable: {0}")]
    KeyUnavailable(String),
    #[error("scrollback AEAD authentication failed")]
    AuthenticationFailed,
    #[error("scrollback CSPRNG failure: {0}")]
    RngFailed(String),
    #[error("scrollback crypto I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("scrollback key store error: {0}")]
    KeyStore(String),
}

/// Extracts an embedded `HistoryCryptoError` from an `io::Error` returned by history I/O APIs.
pub fn classify_crypto_error(err: &io::Error) -> Option<&HistoryCryptoError> {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<HistoryCryptoError>())
}

pub(crate) fn crypto_err_to_io(err: HistoryCryptoError) -> io::Error {
    let kind = match &err {
        HistoryCryptoError::MissingKey | HistoryCryptoError::KeyUnavailable(_) => {
            io::ErrorKind::PermissionDenied
        }
        HistoryCryptoError::AuthenticationFailed => io::ErrorKind::InvalidData,
        HistoryCryptoError::Io(io_err) => io_err.kind(),
        HistoryCryptoError::RngFailed(_) | HistoryCryptoError::KeyStore(_) => io::ErrorKind::Other,
    };
    io::Error::new(kind, err)
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid mutable reference to an initialized `u8`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// RAII wrapper that volatile-zeroizes a 32-byte key buffer on drop.
struct ZeroizingKey([u8; HISTORY_KEY_LEN]);

impl ZeroizingKey {
    fn new(raw: [u8; HISTORY_KEY_LEN]) -> Self {
        Self(raw)
    }

    fn as_mut_array(&mut self) -> &mut [u8; HISTORY_KEY_LEN] {
        &mut self.0
    }
}

impl Drop for ZeroizingKey {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Thread-safe cached AES-256-GCM cipher (`Send + Sync`, redacted `Debug`).
///
/// Raw key bytes are volatile-zeroized immediately after initializing `LessSafeKey`.
pub struct HistoryCipher {
    key: LessSafeKey,
}

impl fmt::Debug for HistoryCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HistoryCipher(<redacted>)")
    }
}

impl HistoryCipher {
    /// Initializes an AES-256-GCM cipher from a 32-byte raw key and unconditionally
    /// volatile-zeroizes `raw` on both success and failure.
    pub fn from_raw_key(raw: &mut [u8; HISTORY_KEY_LEN]) -> Result<Self, HistoryCryptoError> {
        let unbound_res = UnboundKey::new(&AES_256_GCM, raw);
        zeroize_bytes(raw);
        let unbound = unbound_res
            .map_err(|_| HistoryCryptoError::KeyStore("invalid AES-256-GCM key".to_string()))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
        })
    }

    /// Encrypts `plaintext` with `aad` using a fresh CSPRNG 96-bit nonce, returning
    /// `nonce (12B) || ciphertext || tag (16B)`.
    ///
    /// Strictly fails with `HistoryCryptoError::RngFailed` if OS CSPRNG fails (never falls back
    /// to a deterministic value).
    pub fn encrypt_with_aad(
        &self,
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, HistoryCryptoError> {
        let mut nonce_bytes = [0u8; HISTORY_NONCE_LEN];
        getrandom::fill(&mut nonce_bytes)
            .map_err(|e| HistoryCryptoError::RngFailed(e.to_string()))?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let mut in_out = Vec::with_capacity(plaintext.len() + HISTORY_TAG_LEN);
        in_out.extend_from_slice(plaintext);

        if self
            .key
            .seal_in_place_append_tag(nonce, Aad::from(aad), &mut in_out)
            .is_err()
        {
            zeroize_bytes(&mut in_out);
            return Err(HistoryCryptoError::AuthenticationFailed);
        }

        let mut out = Vec::with_capacity(HISTORY_NONCE_LEN + in_out.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&in_out);
        Ok(out)
    }

    /// Decrypts and authenticates `combined` (`nonce (12B) || ciphertext || tag (16B)`)
    /// against `aad`, returning the verified plaintext bytes.
    pub fn decrypt_with_aad(
        &self,
        aad: &[u8],
        combined: &[u8],
    ) -> Result<Vec<u8>, HistoryCryptoError> {
        if combined.len() < HISTORY_AEAD_OVERHEAD {
            return Err(HistoryCryptoError::AuthenticationFailed);
        }
        let nonce = Nonce::try_assume_unique_for_key(&combined[..HISTORY_NONCE_LEN])
            .map_err(|_| HistoryCryptoError::AuthenticationFailed)?;
        let mut in_out = combined[HISTORY_NONCE_LEN..].to_vec();

        match self.key.open_in_place(nonce, Aad::from(aad), &mut in_out) {
            Ok(plain) => {
                let plain_len = plain.len();
                in_out.truncate(plain_len);
                Ok(in_out)
            }
            Err(_) => {
                zeroize_bytes(&mut in_out);
                Err(HistoryCryptoError::AuthenticationFailed)
            }
        }
    }
}

/// Key-storage backend selector for `HistoryKeyStore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyStoreMode {
    /// Production default: macOS Security.framework Keychain (+ existing `0600` fallback),
    /// Windows DPAPI (`.scrollback_key.dpapi`), Linux `0600` `.scrollback_key`.
    Platform,
    /// Deterministic test-safe mode: `0600` `.scrollback_key` under `state_dir`
    /// (never touches macOS Keychain or Windows DPAPI).
    #[default]
    FileOnly,
    /// Deterministic failure-injection mode: always reports `KeyUnavailable` on both load and
    /// create (simulates locked macOS Keychain / unavailable DPAPI in integration tests).
    Unavailable,
}

/// Manages persistence and retrieval of the 32-byte master scrollback encryption key.
#[derive(Debug, Clone)]
pub struct HistoryKeyStore {
    state_dir: PathBuf,
    mode: KeyStoreMode,
}

impl HistoryKeyStore {
    pub fn new(state_dir: PathBuf, mode: KeyStoreMode) -> Self {
        Self { state_dir, mode }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn mode(&self) -> KeyStoreMode {
        self.mode
    }

    /// Loads an existing 32-byte master key without ever creating one.
    pub fn load_existing_key(&self) -> Result<Option<[u8; HISTORY_KEY_LEN]>, HistoryCryptoError> {
        match self.mode {
            KeyStoreMode::FileOnly => load_existing_key_file(&self.state_dir),
            KeyStoreMode::Platform => load_existing_key_platform(&self.state_dir),
            KeyStoreMode::Unavailable => Err(HistoryCryptoError::KeyUnavailable(
                "configured key store unavailable".to_string(),
            )),
        }
    }

    /// Loads the existing 32-byte master key, or generates and persists a fresh CSPRNG key
    /// if none exists (or replaces a corrupt keyfile atomically).
    pub fn load_or_create_key(&self) -> Result<[u8; HISTORY_KEY_LEN], HistoryCryptoError> {
        match self.mode {
            KeyStoreMode::FileOnly => load_or_create_key_file(&self.state_dir),
            KeyStoreMode::Platform => load_or_create_key_platform(&self.state_dir),
            KeyStoreMode::Unavailable => Err(HistoryCryptoError::KeyUnavailable(
                "configured key store unavailable".to_string(),
            )),
        }
    }
}

struct CipherProviderState {
    key_store: HistoryKeyStore,
    cached: Option<Arc<HistoryCipher>>,
}

/// Process-wide lazy & thread-safe `Arc<HistoryCipher>` cache.
pub struct HistoryCipherProvider {
    state: Mutex<CipherProviderState>,
}

impl fmt::Debug for HistoryCipherProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("HistoryCipherProvider")
            .field("state_dir", &guard.key_store.state_dir)
            .field("mode", &guard.key_store.mode)
            .finish_non_exhaustive()
    }
}

impl HistoryCipherProvider {
    pub fn new(key_store: HistoryKeyStore) -> Self {
        Self {
            state: Mutex::new(CipherProviderState {
                key_store,
                cached: None,
            }),
        }
    }

    /// Returns the cached `Arc<HistoryCipher>`, or loads/creates the master key and caches it.
    pub fn get_or_create(&self) -> Result<Arc<HistoryCipher>, HistoryCryptoError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cipher) = guard.cached.as_ref() {
            return Ok(Arc::clone(cipher));
        }
        let mut raw = ZeroizingKey::new(guard.key_store.load_or_create_key()?);
        let cipher = Arc::new(HistoryCipher::from_raw_key(raw.as_mut_array())?);
        guard.cached = Some(Arc::clone(&cipher));
        Ok(cipher)
    }

    /// Returns the cached `Arc<HistoryCipher>`, or loads an existing key without creating one.
    pub fn get_existing(&self) -> Result<Option<Arc<HistoryCipher>>, HistoryCryptoError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cipher) = guard.cached.as_ref() {
            return Ok(Some(Arc::clone(cipher)));
        }
        let Some(raw_bytes) = guard.key_store.load_existing_key()? else {
            return Ok(None);
        };
        let mut raw = ZeroizingKey::new(raw_bytes);
        let cipher = Arc::new(HistoryCipher::from_raw_key(raw.as_mut_array())?);
        guard.cached = Some(Arc::clone(&cipher));
        Ok(Some(cipher))
    }

    /// Clears the in-memory cached cipher (useful in tests to simulate a restart).
    pub fn clear_cache(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.cached = None;
    }

    /// Switches the underlying `KeyStoreMode` and invalidates any cached cipher
    /// (used in integration tests to simulate in-process key store outage and recovery).
    pub fn set_key_store_mode(&self, mode: KeyStoreMode) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.key_store.mode != mode {
            guard.key_store.mode = mode;
            guard.cached = None;
        }
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), HistoryCryptoError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
        Ok(())
    }
}

fn write_file_atomic_private(
    dir: &Path,
    file_name: &str,
    data: &[u8],
) -> Result<(), HistoryCryptoError> {
    ensure_private_dir(dir)?;
    let pid = std::process::id();
    let mut created: Option<(PathBuf, fs::File)> = None;

    for _ in 0u32..32 {
        let mut rand_bytes = [0u8; 8];
        getrandom::fill(&mut rand_bytes)
            .map_err(|e| HistoryCryptoError::RngFailed(e.to_string()))?;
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
            Err(e) => return Err(HistoryCryptoError::Io(e)),
        }
    }

    let (tmp_path, mut tmp_file) = created.ok_or_else(|| {
        HistoryCryptoError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to create unique temporary scrollback key file",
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
        return Err(HistoryCryptoError::Io(e));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(HistoryCryptoError::Io(e));
        }
    }

    let final_path = dir.join(file_name);
    if let Err(e) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(HistoryCryptoError::Io(e));
    }

    Ok(())
}

fn generate_random_key() -> Result<[u8; HISTORY_KEY_LEN], HistoryCryptoError> {
    let mut key = [0u8; HISTORY_KEY_LEN];
    getrandom::fill(&mut key).map_err(|e| HistoryCryptoError::RngFailed(e.to_string()))?;
    Ok(key)
}

fn load_existing_key_file(state_dir: &Path) -> Result<Option<[u8; HISTORY_KEY_LEN]>, HistoryCryptoError> {
    let key_path = state_dir.join(SCROLLBACK_KEY_FILE);
    let mut existing = match fs::read(&key_path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(HistoryCryptoError::Io(e)),
    };

    if existing.len() != HISTORY_KEY_LEN {
        zeroize_bytes(&mut existing);
        return Err(HistoryCryptoError::KeyStore(
            "existing .scrollback_key has invalid length".to_string(),
        ));
    }

    let mut key = [0u8; HISTORY_KEY_LEN];
    key.copy_from_slice(&existing);
    zeroize_bytes(&mut existing);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
    }

    Ok(Some(key))
}

fn load_or_create_key_file(state_dir: &Path) -> Result<[u8; HISTORY_KEY_LEN], HistoryCryptoError> {
    ensure_private_dir(state_dir)?;
    let key_path = state_dir.join(SCROLLBACK_KEY_FILE);

    match fs::read(&key_path) {
        Ok(mut existing) => {
            if existing.len() == HISTORY_KEY_LEN {
                let mut key = [0u8; HISTORY_KEY_LEN];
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
            // Corrupt/wrong-length keyfile: atomically replace with a fresh 32B CSPRNG key.
            let mut key = ZeroizingKey::new(generate_random_key()?);
            write_file_atomic_private(state_dir, SCROLLBACK_KEY_FILE, &key.0)?;
            let out = key.0;
            zeroize_bytes(key.as_mut_array());
            Ok(out)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut key = ZeroizingKey::new(generate_random_key()?);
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
                        f.write_all(&key.0)?;
                        f.sync_all()?;
                        Ok(())
                    })();
                    drop(f);
                    if let Err(err) = write_res {
                        let _ = fs::remove_file(&key_path);
                        return Err(HistoryCryptoError::Io(err));
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
                    }
                    let out = key.0;
                    zeroize_bytes(key.as_mut_array());
                    Ok(out)
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    // Concurrent creator won the race; read back their key.
                    let mut raced = fs::read(&key_path)?;
                    if raced.len() != HISTORY_KEY_LEN {
                        zeroize_bytes(&mut raced);
                        return Err(HistoryCryptoError::KeyStore(
                            "existing .scrollback_key has invalid length".to_string(),
                        ));
                    }
                    let mut out = [0u8; HISTORY_KEY_LEN];
                    out.copy_from_slice(&raced);
                    zeroize_bytes(&mut raced);
                    Ok(out)
                }
                Err(err) => Err(HistoryCryptoError::Io(err)),
            }
        }
        Err(e) => Err(HistoryCryptoError::Io(e)),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn load_existing_key_platform(
    state_dir: &Path,
) -> Result<Option<[u8; HISTORY_KEY_LEN]>, HistoryCryptoError> {
    load_existing_key_file(state_dir)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn load_or_create_key_platform(state_dir: &Path) -> Result<[u8; HISTORY_KEY_LEN], HistoryCryptoError> {
    load_or_create_key_file(state_dir)
}

#[cfg(target_os = "macos")]
mod macos_keychain {
    use std::ffi::c_void;
    use std::fs;
    use std::path::Path;

    use sha2::{Digest, Sha256};

    use super::{
        HISTORY_KEY_LEN, HistoryCryptoError, ZeroizingKey, generate_random_key,
        load_existing_key_file, zeroize_bytes,
    };

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFDataRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFIndex = isize;
    type CFTypeID = usize;
    type OSStatus = i32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const ERR_SEC_SUCCESS: OSStatus = 0;
    const ERR_SEC_DUPLICATE_ITEM: OSStatus = -25299;
    const ERR_SEC_ITEM_NOT_FOUND: OSStatus = -25300;
    const KEYCHAIN_SERVICE: &str = "dorat.scrollback";

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFBooleanRef;
        static kCFBooleanFalse: CFBooleanRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;

        fn CFRelease(cf: CFTypeRef);
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFDataGetTypeID() -> CFTypeID;
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, length: CFIndex) -> CFDataRef;
        fn CFDataGetLength(the_data: CFDataRef) -> CFIndex;
        fn CFDataGetBytePtr(the_data: CFDataRef) -> *const u8;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            num_values: CFIndex,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecClass: CFStringRef;
        static kSecClassGenericPassword: CFStringRef;
        static kSecAttrService: CFStringRef;
        static kSecAttrAccount: CFStringRef;
        static kSecAttrAccessible: CFStringRef;
        static kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly: CFStringRef;
        static kSecAttrSynchronizable: CFStringRef;
        static kSecValueData: CFStringRef;
        static kSecReturnData: CFStringRef;
        static kSecMatchLimit: CFStringRef;
        static kSecMatchLimitOne: CFStringRef;

        fn SecItemCopyMatching(query: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
        fn SecItemAdd(attributes: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
    }

    struct CfGuard(CFTypeRef);

    impl CfGuard {
        fn new(ptr: CFTypeRef) -> Option<Self> {
            if ptr.is_null() { None } else { Some(Self(ptr)) }
        }

        fn as_ptr(&self) -> CFTypeRef {
            self.0
        }
    }

    impl Drop for CfGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an owned CoreFoundation object created or retained by CF/Sec APIs.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_string(s: &str) -> Result<CfGuard, HistoryCryptoError> {
        let len = CFIndex::try_from(s.len())
            .map_err(|_| HistoryCryptoError::KeyStore("CFString length overflow".to_string()))?;
        // SAFETY: `s.as_ptr()` is valid for `len` UTF-8 bytes; returned ref is owned and guarded.
        let ptr = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                s.as_ptr(),
                len,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        CfGuard::new(ptr).ok_or_else(|| {
            HistoryCryptoError::KeyStore("CFStringCreateWithBytes returned null".to_string())
        })
    }

    fn cf_data(bytes: &[u8]) -> Result<CfGuard, HistoryCryptoError> {
        let len = CFIndex::try_from(bytes.len())
            .map_err(|_| HistoryCryptoError::KeyStore("CFData length overflow".to_string()))?;
        // SAFETY: `bytes.as_ptr()` is valid for `len` bytes; returned ref is owned and guarded.
        let ptr = unsafe { CFDataCreate(std::ptr::null(), bytes.as_ptr(), len) };
        CfGuard::new(ptr).ok_or_else(|| {
            HistoryCryptoError::KeyStore("CFDataCreate returned null".to_string())
        })
    }

    fn cf_dict(
        keys: &[CFTypeRef],
        values: &[CFTypeRef],
    ) -> Result<CfGuard, HistoryCryptoError> {
        debug_assert_eq!(keys.len(), values.len());
        let len = CFIndex::try_from(keys.len())
            .map_err(|_| HistoryCryptoError::KeyStore("CFDictionary length overflow".to_string()))?;
        // SAFETY: `keys` and `values` have identical length `len` and valid CFTypeRef entries.
        let ptr = unsafe {
            CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                len,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        };
        CfGuard::new(ptr).ok_or_else(|| {
            HistoryCryptoError::KeyStore("CFDictionaryCreate returned null".to_string())
        })
    }

    fn account_name_for_state_dir(state_dir: &Path) -> String {
        let canonical = fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
        let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
        format!(
            "scrollback-key-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            digest[0],
            digest[1],
            digest[2],
            digest[3],
            digest[4],
            digest[5],
            digest[6],
            digest[7]
        )
    }

    enum KeychainQueryResult {
        Found([u8; HISTORY_KEY_LEN]),
        NotFound,
        Unavailable(OSStatus),
    }

    fn query_keychain(state_dir: &Path) -> Result<KeychainQueryResult, HistoryCryptoError> {
        let service = cf_string(KEYCHAIN_SERVICE)?;
        let account = cf_string(&account_name_for_state_dir(state_dir))?;

        // SAFETY: All static `kSec*`/`kCF*` pointers are immutable system globals.
        let (keys, values) = unsafe {
            (
                [
                    kSecClass,
                    kSecAttrService,
                    kSecAttrAccount,
                    kSecAttrSynchronizable,
                    kSecReturnData,
                    kSecMatchLimit,
                ],
                [
                    kSecClassGenericPassword,
                    service.as_ptr(),
                    account.as_ptr(),
                    kCFBooleanFalse,
                    kCFBooleanTrue,
                    kSecMatchLimitOne,
                ],
            )
        };
        let query = cf_dict(&keys, &values)?;
        let mut result_ref: CFTypeRef = std::ptr::null();
        // SAFETY: `query` is a valid CFDictionaryRef; `result_ref` receives an owned CFTypeRef on success.
        let status = unsafe { SecItemCopyMatching(query.as_ptr(), &mut result_ref) };
        let result_guard = CfGuard::new(result_ref);

        match status {
            ERR_SEC_SUCCESS => {
                let Some(guard) = result_guard else {
                    return Ok(KeychainQueryResult::NotFound);
                };
                // SAFETY: `guard.as_ptr()` is a non-null CFTypeRef returned by SecItemCopyMatching.
                let is_data = unsafe { CFGetTypeID(guard.as_ptr()) == CFDataGetTypeID() };
                if !is_data {
                    return Err(HistoryCryptoError::KeyStore(
                        "Keychain item is not CFData".to_string(),
                    ));
                }
                // SAFETY: Verified CFDataRef above.
                let len = unsafe { CFDataGetLength(guard.as_ptr()) };
                if len != HISTORY_KEY_LEN as CFIndex {
                    return Err(HistoryCryptoError::KeyStore(
                        "Keychain scrollback key has invalid length".to_string(),
                    ));
                }
                // SAFETY: Verified CFDataRef of length `HISTORY_KEY_LEN`.
                let ptr = unsafe { CFDataGetBytePtr(guard.as_ptr()) };
                if ptr.is_null() {
                    return Err(HistoryCryptoError::KeyStore(
                        "Keychain CFDataGetBytePtr returned null".to_string(),
                    ));
                }
                let mut key = [0u8; HISTORY_KEY_LEN];
                // SAFETY: `ptr` points to `HISTORY_KEY_LEN` readable bytes owned by `guard`.
                unsafe {
                    std::ptr::copy_nonoverlapping(ptr, key.as_mut_ptr(), HISTORY_KEY_LEN);
                }
                Ok(KeychainQueryResult::Found(key))
            }
            ERR_SEC_ITEM_NOT_FOUND => Ok(KeychainQueryResult::NotFound),
            other => Ok(KeychainQueryResult::Unavailable(other)),
        }
    }

    fn add_to_keychain(state_dir: &Path, key: &[u8; HISTORY_KEY_LEN]) -> Result<OSStatus, HistoryCryptoError> {
        let service = cf_string(KEYCHAIN_SERVICE)?;
        let account = cf_string(&account_name_for_state_dir(state_dir))?;
        let data = cf_data(key)?;

        // SAFETY: All static `kSec*`/`kCF*` pointers are immutable system globals.
        let (keys, values) = unsafe {
            (
                [
                    kSecClass,
                    kSecAttrService,
                    kSecAttrAccount,
                    kSecAttrAccessible,
                    kSecAttrSynchronizable,
                    kSecValueData,
                ],
                [
                    kSecClassGenericPassword,
                    service.as_ptr(),
                    account.as_ptr(),
                    kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
                    kCFBooleanFalse,
                    data.as_ptr(),
                ],
            )
        };
        let attrs = cf_dict(&keys, &values)?;
        // SAFETY: `attrs` is a valid CFDictionaryRef; result pointer is null because we do not need it.
        let status = unsafe { SecItemAdd(attrs.as_ptr(), std::ptr::null_mut()) };
        Ok(status)
    }

    pub fn load_existing_key_platform(
        state_dir: &Path,
    ) -> Result<Option<[u8; HISTORY_KEY_LEN]>, HistoryCryptoError> {
        match query_keychain(state_dir)? {
            KeychainQueryResult::Found(key) => Ok(Some(key)),
            KeychainQueryResult::NotFound => load_existing_key_file(state_dir),
            KeychainQueryResult::Unavailable(status) => {
                // Check whether a headless 0600 fallback keyfile already exists before reporting unavailable.
                if let Ok(Some(key)) = load_existing_key_file(state_dir) {
                    return Ok(Some(key));
                }
                Err(HistoryCryptoError::KeyUnavailable(format!(
                    "OSStatus {status}"
                )))
            }
        }
    }

    pub fn load_or_create_key_platform(
        state_dir: &Path,
    ) -> Result<[u8; HISTORY_KEY_LEN], HistoryCryptoError> {
        match query_keychain(state_dir)? {
            KeychainQueryResult::Found(key) => return Ok(key),
            KeychainQueryResult::NotFound => {
                if let Ok(Some(key)) = load_existing_key_file(state_dir) {
                    return Ok(key);
                }
            }
            KeychainQueryResult::Unavailable(status) => {
                // Only reuse an ALREADY existing headless 0600 keyfile. NEVER mint a new
                // random keyfile when Keychain is temporarily locked/unavailable, otherwise a
                // conflicting key identity gets cached and causes Keychain-encrypted history
                // to fail AEAD authentication on hydration.
                if let Ok(Some(key)) = load_existing_key_file(state_dir) {
                    return Ok(key);
                }
                tracing::warn!(
                    status,
                    "macOS Keychain unavailable and no existing fallback keyfile; reporting KeyUnavailable"
                );
                return Err(HistoryCryptoError::KeyUnavailable(format!(
                    "macOS Keychain unavailable (OSStatus {status})"
                )));
            }
        }

        let mut candidate = ZeroizingKey::new(generate_random_key()?);
        let status = add_to_keychain(state_dir, &candidate.0)?;
        match status {
            ERR_SEC_SUCCESS => {
                let out = candidate.0;
                zeroize_bytes(candidate.as_mut_array());
                Ok(out)
            }
            ERR_SEC_DUPLICATE_ITEM => {
                zeroize_bytes(candidate.as_mut_array());
                if let KeychainQueryResult::Found(existing) = query_keychain(state_dir)? {
                    return Ok(existing);
                }
                Err(HistoryCryptoError::KeyUnavailable(
                    "macOS Keychain duplicate item could not be retrieved".to_string(),
                ))
            }
            other => {
                zeroize_bytes(candidate.as_mut_array());
                if let Ok(Some(key)) = load_existing_key_file(state_dir) {
                    return Ok(key);
                }
                tracing::warn!(
                    status = other,
                    "macOS Keychain store failed; reporting KeyUnavailable instead of minting conflicting keyfile"
                );
                Err(HistoryCryptoError::KeyUnavailable(format!(
                    "macOS Keychain store failed (OSStatus {other})"
                )))
            }
        }
    }
}

#[cfg(target_os = "macos")]
use macos_keychain::{load_existing_key_platform, load_or_create_key_platform};

#[cfg(windows)]
mod windows_dpapi {
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::path::Path;

    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use windows::core::PCWSTR;

    use super::{
        DPAPI_ENTROPY, HISTORY_KEY_LEN, HistoryCryptoError, MAGIC_DPAPI,
        SCROLLBACK_DPAPI_KEY_FILE, ZeroizingKey, ensure_private_dir, generate_random_key,
        write_file_atomic_private, zeroize_bytes,
    };

    fn dpapi_protect(raw_key: &mut [u8; HISTORY_KEY_LEN]) -> Result<Vec<u8>, HistoryCryptoError> {
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: HISTORY_KEY_LEN as u32,
            pbData: raw_key.as_mut_ptr(),
        };
        let mut entropy_bytes = DPAPI_ENTROPY.to_vec();
        let entropy_blob = CRYPT_INTEGER_BLOB {
            cbData: entropy_bytes.len() as u32,
            pbData: entropy_bytes.as_mut_ptr(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();

        // SAFETY: Input blobs reference valid memory for the duration of the Win32 call;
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
        .map_err(|e| HistoryCryptoError::KeyStore(format!("DPAPI CryptProtectData failed: {e}")))?;

        let mut out = Vec::with_capacity(MAGIC_DPAPI.len() + out_blob.cbData as usize);
        out.extend_from_slice(MAGIC_DPAPI);
        if !out_blob.pbData.is_null() {
            // SAFETY: `CryptProtectData` populated `pbData` with `cbData` bytes.
            let ct =
                unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
            out.extend_from_slice(ct);
            // SAFETY: `pbData` was allocated by `CryptProtectData` via `LocalAlloc`.
            let _ = unsafe { LocalFree(Some(HLOCAL(out_blob.pbData.cast()))) };
        }
        Ok(out)
    }

    fn dpapi_unprotect(raw: &[u8]) -> Result<[u8; HISTORY_KEY_LEN], HistoryCryptoError> {
        if raw.len() <= MAGIC_DPAPI.len() || &raw[..MAGIC_DPAPI.len()] != MAGIC_DPAPI {
            return Err(HistoryCryptoError::KeyStore(
                "invalid DPAPI scrollback key header".to_string(),
            ));
        }
        let mut ct = raw[MAGIC_DPAPI.len()..].to_vec();
        let cb_data = u32::try_from(ct.len())
            .map_err(|_| HistoryCryptoError::KeyStore("DPAPI blob too large".to_string()))?;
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

        // SAFETY: Input blobs reference valid slices; decrypted buffer is zeroized before `LocalFree`.
        unsafe {
            CryptUnprotectData(
                std::ptr::from_ref(&in_blob),
                None,
                Some(std::ptr::from_ref(&entropy_blob)),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                std::ptr::from_mut(&mut out_blob),
            )
        }
        .map_err(|e| {
            HistoryCryptoError::KeyStore(format!("DPAPI CryptUnprotectData failed: {e}"))
        })?;

        if out_blob.pbData.is_null() {
            return Err(HistoryCryptoError::KeyStore(
                "DPAPI CryptUnprotectData returned null buffer".to_string(),
            ));
        }

        // SAFETY: `CryptUnprotectData` allocated `cbData` writable bytes at `pbData`.
        let plain =
            unsafe { std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize) };
        let res = if plain.len() == HISTORY_KEY_LEN {
            let mut key = [0u8; HISTORY_KEY_LEN];
            key.copy_from_slice(plain);
            Ok(key)
        } else {
            Err(HistoryCryptoError::KeyStore(
                "DPAPI decrypted scrollback key has invalid length".to_string(),
            ))
        };
        zeroize_bytes(plain);
        // SAFETY: `pbData` was allocated by `CryptUnprotectData` via `LocalAlloc`.
        let _ = unsafe { LocalFree(Some(HLOCAL(out_blob.pbData.cast()))) };
        res
    }

    /// Shared DPAPI unprotect error mapping for both `load_existing` and `load_or_create`:
    /// any failure on a file with a valid `MAGIC_DPAPI` envelope is mapped to `KeyUnavailable`
    /// so transient DPAPI failures never get misclassified as missing or corrupt keys.
    fn map_dpapi_unprotect_result(
        raw: &[u8],
        res: Result<[u8; HISTORY_KEY_LEN], HistoryCryptoError>,
    ) -> Result<[u8; HISTORY_KEY_LEN], HistoryCryptoError> {
        match res {
            Ok(key) => Ok(key),
            Err(e)
                if raw.len() > MAGIC_DPAPI.len()
                    && &raw[..MAGIC_DPAPI.len()] == MAGIC_DPAPI =>
            {
                Err(HistoryCryptoError::KeyUnavailable(format!(
                    "DPAPI key temporarily unreadable: {e}"
                )))
            }
            Err(e) => Err(e),
        }
    }

    pub fn load_existing_key_platform(
        state_dir: &Path,
    ) -> Result<Option<[u8; HISTORY_KEY_LEN]>, HistoryCryptoError> {
        let key_path = state_dir.join(SCROLLBACK_DPAPI_KEY_FILE);
        let raw = match fs::read(&key_path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(HistoryCryptoError::Io(e)),
        };
        map_dpapi_unprotect_result(&raw, dpapi_unprotect(&raw)).map(Some)
    }

    pub fn load_or_create_key_platform(
        state_dir: &Path,
    ) -> Result<[u8; HISTORY_KEY_LEN], HistoryCryptoError> {
        ensure_private_dir(state_dir)?;
        let key_path = state_dir.join(SCROLLBACK_DPAPI_KEY_FILE);

        match fs::read(&key_path) {
            Ok(existing) => {
                match map_dpapi_unprotect_result(&existing, dpapi_unprotect(&existing)) {
                    Ok(key) => return Ok(key),
                    Err(e @ HistoryCryptoError::KeyUnavailable(_)) => return Err(e),
                    Err(_) => {}
                }
                // Corrupt/truncated non-DPAPI file: atomically replace with a newly protected key.
                let mut key = ZeroizingKey::new(generate_random_key()?);
                let protected = dpapi_protect(key.as_mut_array())?;
                write_file_atomic_private(state_dir, SCROLLBACK_DPAPI_KEY_FILE, &protected)?;
                let out = key.0;
                zeroize_bytes(key.as_mut_array());
                Ok(out)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut key = ZeroizingKey::new(generate_random_key()?);
                let protected = dpapi_protect(key.as_mut_array())?;
                match OpenOptions::new().write(true).create_new(true).open(&key_path) {
                    Ok(mut f) => {
                        let write_res = (|| -> io::Result<()> {
                            f.write_all(&protected)?;
                            f.sync_all()?;
                            Ok(())
                        })();
                        drop(f);
                        if let Err(err) = write_res {
                            let _ = fs::remove_file(&key_path);
                            return Err(HistoryCryptoError::Io(err));
                        }
                        let out = key.0;
                        zeroize_bytes(key.as_mut_array());
                        Ok(out)
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        let raced = fs::read(&key_path)?;
                        map_dpapi_unprotect_result(&raced, dpapi_unprotect(&raced))
                    }
                    Err(err) => Err(HistoryCryptoError::Io(err)),
                }
            }
            Err(e) => Err(HistoryCryptoError::Io(e)),
        }
    }
}

#[cfg(windows)]
use windows_dpapi::{load_existing_key_platform, load_or_create_key_platform};
