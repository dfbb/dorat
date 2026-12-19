use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use dorat_core::history_crypto::{
    HISTORY_AEAD_OVERHEAD, HISTORY_KEY_LEN, HISTORY_NONCE_LEN, HistoryCipher,
    HistoryCipherProvider, HistoryCryptoError, HistoryKeyStore, KeyStoreMode,
    classify_crypto_error,
};
use dorat_core::history_format::{
    CheckpointHeader, DCKP_HEADER_LEN, DWAL_HEADER_LEN, HISTORY_FLAG_ENCRYPTED_AES_256_GCM,
    WalFrame, WalFrameKind, decode_checkpoint, decode_checkpoint_with_cipher,
    decode_pty_output_wal_payload, decode_resize_wal_payload, encode_checkpoint,
    encode_checkpoint_with_cipher, encode_pty_output_wal_frame,
    encode_pty_output_wal_frame_with_cipher, encode_resize_wal_frame_with_cipher,
    is_checkpoint_bytes_encrypted, read_checkpoint_file_with_cipher,
    read_wal_frames_and_repair_with_cipher, reencrypt_tab_history_files,
    scan_wal_frames_and_repair_structural, validate_checkpoint_file,
    write_checkpoint_atomic_with_cipher,
};
use flate2::Crc;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("dorat-hist-crypto-test-{label}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn recompute_crc32(prefix: &[u8], payload: &[u8]) -> [u8; 4] {
    let mut crc = Crc::new();
    crc.update(prefix);
    crc.update(payload);
    crc.sum().to_le_bytes()
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn test_history_cipher_roundtrip_unique_nonces_aad_and_tamper_detection() {
    let mut raw = [0x42u8; HISTORY_KEY_LEN];
    let cipher = HistoryCipher::from_raw_key(&mut raw).expect("construct cipher");
    assert_eq!(raw, [0u8; HISTORY_KEY_LEN], "raw key must be volatile-zeroized");

    let dbg = format!("{cipher:?}");
    assert_eq!(dbg, "HistoryCipher(<redacted>)");
    assert!(!dbg.contains("42"));

    let aad = b"dorat-aad-header-v1";
    let plaintext = b"TOP_SECRET_API_KEY=sk-live-998877665544332211";

    let c1 = cipher.encrypt_with_aad(aad, plaintext).expect("encrypt 1");
    let c2 = cipher.encrypt_with_aad(aad, plaintext).expect("encrypt 2");
    assert_eq!(c1.len(), plaintext.len() + HISTORY_AEAD_OVERHEAD);
    assert_eq!(c2.len(), plaintext.len() + HISTORY_AEAD_OVERHEAD);
    assert_ne!(
        &c1[..HISTORY_NONCE_LEN],
        &c2[..HISTORY_NONCE_LEN],
        "each encryption must use a fresh CSPRNG nonce"
    );
    assert!(!contains_subslice(&c1, b"TOP_SECRET_API_KEY"));
    assert!(!contains_subslice(&c2, b"sk-live-998877665544332211"));

    assert_eq!(cipher.decrypt_with_aad(aad, &c1).unwrap(), plaintext);
    assert_eq!(cipher.decrypt_with_aad(aad, &c2).unwrap(), plaintext);

    // Tamper AAD (1 byte)
    let mut bad_aad = aad.to_vec();
    bad_aad[0] ^= 0x01;
    assert!(matches!(
        cipher.decrypt_with_aad(&bad_aad, &c1),
        Err(HistoryCryptoError::AuthenticationFailed)
    ));

    // Tamper ciphertext (1 bit)
    let mut bad_ct = c1.clone();
    bad_ct[HISTORY_NONCE_LEN + 3] ^= 0x80;
    assert!(matches!(
        cipher.decrypt_with_aad(aad, &bad_ct),
        Err(HistoryCryptoError::AuthenticationFailed)
    ));

    // Tamper tag (last byte)
    let mut bad_tag = c1.clone();
    *bad_tag.last_mut().unwrap() ^= 0x01;
    assert!(matches!(
        cipher.decrypt_with_aad(aad, &bad_tag),
        Err(HistoryCryptoError::AuthenticationFailed)
    ));

    // Truncated (< 28 bytes)
    assert!(matches!(
        cipher.decrypt_with_aad(aad, &c1[..HISTORY_AEAD_OVERHEAD - 1]),
        Err(HistoryCryptoError::AuthenticationFailed)
    ));
}

#[test]
fn test_history_key_store_file_only_lifecycle_and_provider_lazy_cache() {
    let tmp = TempDirGuard::new("keystore-lifecycle");
    let state_dir = tmp.path().join("state");
    let store = HistoryKeyStore::new(state_dir.clone(), KeyStoreMode::FileOnly);
    let provider = HistoryCipherProvider::new(store);

    // Initially missing: get_existing returns Ok(None) and NEVER creates .scrollback_key
    assert!(provider.get_existing().unwrap().is_none());
    let key_path = state_dir.join(".scrollback_key");
    assert!(!key_path.exists());

    // get_or_create creates 32B 0600 keyfile and caches Arc
    let cipher1 = provider.get_or_create().expect("create cipher");
    assert!(key_path.exists());
    assert_eq!(fs::read(&key_path).unwrap().len(), HISTORY_KEY_LEN);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let cipher2 = provider.get_or_create().expect("cached cipher");
    assert!(Arc::ptr_eq(&cipher1, &cipher2));

    let ct = cipher1.encrypt_with_aad(b"aad", b"hello world").unwrap();

    // Simulate restart via clear_cache(): get_existing reloads same key and decrypts
    provider.clear_cache();
    let reloaded = provider
        .get_existing()
        .expect("reload existing")
        .expect("key exists");
    assert_eq!(reloaded.decrypt_with_aad(b"aad", &ct).unwrap(), b"hello world");

    // Delete keyfile and clear cache -> get_existing returns Ok(None) without recreating
    fs::remove_file(&key_path).unwrap();
    provider.clear_cache();
    assert!(provider.get_existing().unwrap().is_none());
    assert!(!key_path.exists());
}

#[test]
fn test_history_key_store_corrupt_keyfile_rejected_on_load_and_replaced_on_create() {
    let tmp = TempDirGuard::new("keystore-corrupt");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();
    let key_path = state_dir.join(".scrollback_key");
    fs::write(&key_path, [0x11u8; 16]).unwrap(); // invalid length

    let store = HistoryKeyStore::new(state_dir, KeyStoreMode::FileOnly);
    assert!(matches!(
        store.load_existing_key(),
        Err(HistoryCryptoError::KeyStore(_))
    ));

    let created = store
        .load_or_create_key()
        .expect("replace corrupt keyfile atomically");
    assert_eq!(created.len(), HISTORY_KEY_LEN);
    assert_eq!(store.load_existing_key().unwrap(), Some(created));
}

#[test]
fn test_encrypted_dckp_roundtrip_aad_binding_wrong_key_and_missing_key() {
    let tmp = TempDirGuard::new("dckp");
    let ckpt_path = tmp.path().join("screen.ckpt.zlib");

    let mut raw1 = [0xA1u8; HISTORY_KEY_LEN];
    let cipher1 = HistoryCipher::from_raw_key(&mut raw1).unwrap();
    let mut raw2 = [0xB2u8; HISTORY_KEY_LEN];
    let cipher2 = HistoryCipher::from_raw_key(&mut raw2).unwrap();

    let header = CheckpointHeader {
        cols: 120,
        rows: 40,
        max_lines: 10_000,
        last_seq: 4242,
    };
    let secret_replay = b"SECRET_TOKEN_XYZ_987654\r\nexport AWS_SECRET=hunter2\r\n";

    // Plaintext API remains 100% intact for Track 4 ClosedLocalTabs
    let plain_bytes = encode_checkpoint(&header, secret_replay).unwrap();
    assert_eq!(plain_bytes[5], 0x00);
    assert!(!is_checkpoint_bytes_encrypted(&plain_bytes));
    let (plain_hdr, plain_out) = decode_checkpoint(&plain_bytes).unwrap();
    assert_eq!(plain_hdr, header);
    assert_eq!(plain_out, secret_replay);

    // Encrypted DCKP
    let enc_bytes = encode_checkpoint_with_cipher(&header, secret_replay, Some(&cipher1)).unwrap();
    assert_eq!(enc_bytes[5], HISTORY_FLAG_ENCRYPTED_AES_256_GCM);
    assert!(is_checkpoint_bytes_encrypted(&enc_bytes));
    assert!(!contains_subslice(&enc_bytes, b"SECRET_TOKEN_XYZ_987654"));
    assert!(!contains_subslice(&enc_bytes, b"hunter2"));

    // validate_checkpoint_file works O(1) without any key
    write_checkpoint_atomic_with_cipher(&ckpt_path, &header, secret_replay, Some(&cipher1))
        .unwrap();
    assert_eq!(validate_checkpoint_file(&ckpt_path).unwrap(), header);

    // Roundtrip with correct key
    let (dec_hdr, dec_replay) =
        read_checkpoint_file_with_cipher(&ckpt_path, Some(&cipher1)).unwrap();
    assert_eq!(dec_hdr, header);
    assert_eq!(dec_replay, secret_replay);

    // Missing key -> MissingKey
    let err_missing = decode_checkpoint_with_cipher(&enc_bytes, None).unwrap_err();
    assert!(matches!(
        classify_crypto_error(&err_missing),
        Some(HistoryCryptoError::MissingKey)
    ));

    // Wrong key -> AuthenticationFailed
    let err_wrong = decode_checkpoint_with_cipher(&enc_bytes, Some(&cipher2)).unwrap_err();
    assert!(matches!(
        classify_crypto_error(&err_wrong),
        Some(HistoryCryptoError::AuthenticationFailed)
    ));

    // Tamper header field (`last_seq` at bytes[14]) AND recompute CRC32 -> AEAD AAD MUST reject!
    let mut tampered_hdr = enc_bytes.clone();
    tampered_hdr[14] ^= 0x01;
    let new_crc = recompute_crc32(&tampered_hdr[0..26], &tampered_hdr[DCKP_HEADER_LEN..]);
    tampered_hdr[26..30].copy_from_slice(&new_crc);
    let err_aad = decode_checkpoint_with_cipher(&tampered_hdr, Some(&cipher1)).unwrap_err();
    assert!(matches!(
        classify_crypto_error(&err_aad),
        Some(HistoryCryptoError::AuthenticationFailed)
    ));

    // Unknown flag 0x02 rejected by both decode and validate
    let mut bad_flag = enc_bytes.clone();
    bad_flag[5] = 0x02;
    let bad_flag_crc = recompute_crc32(&bad_flag[0..26], &bad_flag[DCKP_HEADER_LEN..]);
    bad_flag[26..30].copy_from_slice(&bad_flag_crc);
    assert!(decode_checkpoint_with_cipher(&bad_flag, Some(&cipher1)).is_err());
    let bad_flag_path = tmp.path().join("bad_flag.ckpt");
    fs::write(&bad_flag_path, &bad_flag).unwrap();
    assert!(validate_checkpoint_file(&bad_flag_path).is_err());
}

#[test]
fn test_encrypted_dwal_mixed_frames_structural_repair_and_tamper_preservation() {
    let tmp = TempDirGuard::new("dwal");
    let wal_path = tmp.path().join("screen.wal");

    let mut raw = [0x55u8; HISTORY_KEY_LEN];
    let cipher = HistoryCipher::from_raw_key(&mut raw).unwrap();

    let f1 = encode_pty_output_wal_frame(1, b"plain-frame-1").unwrap();
    assert_eq!(f1[6], 0x00);
    assert_eq!(f1[7], 0x00);

    let f2 = encode_pty_output_wal_frame_with_cipher(2, b"SECRET_WAL_OUTPUT_2", Some(&cipher))
        .unwrap();
    assert_eq!(f2[6], HISTORY_FLAG_ENCRYPTED_AES_256_GCM);
    assert_eq!(f2[7], 0x00);
    assert!(!contains_subslice(&f2, b"SECRET_WAL_OUTPUT_2"));

    let f3 = encode_resize_wal_frame_with_cipher(3, 132, 43, Some(&cipher)).unwrap();
    assert_eq!(f3[6], HISTORY_FLAG_ENCRYPTED_AES_256_GCM);
    assert_eq!(f3[7], 0x00);

    let mut mixed = Vec::new();
    mixed.extend_from_slice(&f1);
    mixed.extend_from_slice(&f2);
    mixed.extend_from_slice(&f3);
    fs::write(&wal_path, &mixed).unwrap();

    // Structural scan needs zero keys
    let scan = scan_wal_frames_and_repair_structural(&wal_path).unwrap();
    assert_eq!(scan.max_seq, 3);
    assert_eq!(scan.frame_count, 3);
    assert!(scan.has_encrypted_frames);
    assert!(!scan.repaired);

    // Full decode with cipher restores all 3 mixed frames
    let (frames, repaired) =
        read_wal_frames_and_repair_with_cipher(&wal_path, Some(&cipher)).unwrap();
    assert!(!repaired);
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].seq, 1);
    assert_eq!(frames[0].kind, WalFrameKind::PtyOutputZlib);
    assert_eq!(
        decode_pty_output_wal_payload(&frames[0].payload).unwrap(),
        b"plain-frame-1"
    );
    assert_eq!(frames[1].seq, 2);
    assert_eq!(
        decode_pty_output_wal_payload(&frames[1].payload).unwrap(),
        b"SECRET_WAL_OUTPUT_2"
    );
    assert_eq!(frames[2].seq, 3);
    assert_eq!(frames[2].kind, WalFrameKind::Resize);
    assert_eq!(decode_resize_wal_payload(&frames[2].payload).unwrap(), (132, 43));

    // Missing key on encrypted WAL MUST return MissingKey and MUST NOT truncate the file!
    let orig_len = fs::metadata(&wal_path).unwrap().len();
    let err_missing = read_wal_frames_and_repair_with_cipher(&wal_path, None).unwrap_err();
    assert!(matches!(
        classify_crypto_error(&err_missing),
        Some(HistoryCryptoError::MissingKey)
    ));
    assert_eq!(
        fs::metadata(&wal_path).unwrap().len(),
        orig_len,
        "MissingKey must NOT truncate screen.wal"
    );

    // Tamper encrypted frame ciphertext + recompute valid CRC32 -> MUST return AuthenticationFailed
    // and MUST NOT truncate the file!
    let tampered_path = tmp.path().join("tampered.wal");
    let mut tampered = f2.clone();
    *tampered.last_mut().unwrap() ^= 0xFF;
    let new_crc = recompute_crc32(&tampered[0..20], &tampered[DWAL_HEADER_LEN..]);
    tampered[20..24].copy_from_slice(&new_crc);
    fs::write(&tampered_path, &tampered).unwrap();
    let tampered_len = fs::metadata(&tampered_path).unwrap().len();

    let err_auth =
        read_wal_frames_and_repair_with_cipher(&tampered_path, Some(&cipher)).unwrap_err();
    assert!(matches!(
        classify_crypto_error(&err_auth),
        Some(HistoryCryptoError::AuthenticationFailed)
    ));
    assert_eq!(
        fs::metadata(&tampered_path).unwrap().len(),
        tampered_len,
        "AuthenticationFailed must NOT truncate screen.wal"
    );

    // Tamper header field (`seq` at hdr[8]) + recompute valid CRC32 -> AAD MUST reject!
    let aad_path = tmp.path().join("tampered_aad.wal");
    let mut bad_aad = f2.clone();
    bad_aad[8] ^= 0x01;
    let bad_aad_crc = recompute_crc32(&bad_aad[0..20], &bad_aad[DWAL_HEADER_LEN..]);
    bad_aad[20..24].copy_from_slice(&bad_aad_crc);
    fs::write(&aad_path, &bad_aad).unwrap();
    let err_wal_aad = read_wal_frames_and_repair_with_cipher(&aad_path, Some(&cipher)).unwrap_err();
    assert!(matches!(
        classify_crypto_error(&err_wal_aad),
        Some(HistoryCryptoError::AuthenticationFailed)
    ));

    // Non-zero hdr[7] (reserved) treated as structural corruption and repaired
    let reserved_path = tmp.path().join("bad_reserved.wal");
    let mut bad_res = f1.clone();
    let mut f2_bad = f2.clone();
    f2_bad[7] = 0x01;
    let f2_bad_crc = recompute_crc32(&f2_bad[0..20], &f2_bad[DWAL_HEADER_LEN..]);
    f2_bad[20..24].copy_from_slice(&f2_bad_crc);
    bad_res.extend_from_slice(&f2_bad);
    fs::write(&reserved_path, &bad_res).unwrap();
    let scan_res = scan_wal_frames_and_repair_structural(&reserved_path).unwrap();
    assert!(scan_res.repaired);
    assert_eq!(scan_res.frame_count, 1);
    assert_eq!(fs::metadata(&reserved_path).unwrap().len(), f1.len() as u64);

    // Appending a truncated trailing frame repairs in-place on both structural scan and cipher read
    let mut with_tail = mixed.clone();
    with_tail.extend_from_slice(&f2[..DWAL_HEADER_LEN + 5]);
    fs::write(&wal_path, &with_tail).unwrap();
    let scan_tail = scan_wal_frames_and_repair_structural(&wal_path).unwrap();
    assert!(scan_tail.repaired);
    assert_eq!(scan_tail.frame_count, 3);
    assert_eq!(fs::metadata(&wal_path).unwrap().len(), mixed.len() as u64);

    // Re-append truncated tail and test repair via read_wal_frames_and_repair_with_cipher
    fs::write(&wal_path, &with_tail).unwrap();
    let (repaired_frames, was_repaired) =
        read_wal_frames_and_repair_with_cipher(&wal_path, Some(&cipher)).unwrap();
    assert!(was_repaired);
    assert_eq!(repaired_frames.len(), 3);
    assert_eq!(fs::metadata(&wal_path).unwrap().len(), mixed.len() as u64);
}

#[test]
fn test_reencrypt_tab_history_files_converts_plaintext_and_skips_already_encrypted() {
    let tmp = TempDirGuard::new("reencrypt");
    let tab_dir = tmp.path().join("tab-1");
    fs::create_dir_all(&tab_dir).unwrap();

    let mut raw = [0x99u8; HISTORY_KEY_LEN];
    let cipher = HistoryCipher::from_raw_key(&mut raw).unwrap();

    let header = CheckpointHeader {
        cols: 80,
        rows: 24,
        max_lines: 5_000,
        last_seq: 10,
    };
    let ckpt_path = tab_dir.join("screen.ckpt.zlib");
    let wal_path = tab_dir.join("screen.wal");
    let shell_hist_path = tab_dir.join("shell_history");

    let ckpt_payload = b"PLAIN_CKPT_CONTENT_ABC";
    write_checkpoint_atomic_with_cipher(&ckpt_path, &header, ckpt_payload, None).unwrap();

    let mut wal_bytes = Vec::new();
    wal_bytes.extend_from_slice(&encode_pty_output_wal_frame(11, b"PLAIN_WAL_LINE_1").unwrap());
    wal_bytes.extend_from_slice(
        &encode_resize_wal_frame_with_cipher(12, 100, 30, None).unwrap(),
    );
    fs::write(&wal_path, &wal_bytes).unwrap();

    let shell_hist_original = b": 1700000000:0;echo hello\n: 1700000001:0;ls -la\n";
    fs::write(&shell_hist_path, shell_hist_original).unwrap();

    // First call re-encrypts checkpoint + WAL, leaves shell_history untouched
    assert!(reencrypt_tab_history_files(&tab_dir, &cipher).unwrap());

    let new_ckpt_bytes = fs::read(&ckpt_path).unwrap();
    assert!(is_checkpoint_bytes_encrypted(&new_ckpt_bytes));
    assert!(!contains_subslice(&new_ckpt_bytes, b"PLAIN_CKPT_CONTENT_ABC"));
    let (dec_hdr, dec_ckpt) = read_checkpoint_file_with_cipher(&ckpt_path, Some(&cipher)).unwrap();
    assert_eq!(dec_hdr, header);
    assert_eq!(dec_ckpt, ckpt_payload);

    let new_wal_bytes = fs::read(&wal_path).unwrap();
    assert!(!contains_subslice(&new_wal_bytes, b"PLAIN_WAL_LINE_1"));
    let wal_scan = scan_wal_frames_and_repair_structural(&wal_path).unwrap();
    assert!(wal_scan.has_encrypted_frames);
    assert_eq!(wal_scan.frame_count, 2);
    let (wal_frames, repaired) =
        read_wal_frames_and_repair_with_cipher(&wal_path, Some(&cipher)).unwrap();
    assert!(!repaired);
    assert_eq!(wal_frames.len(), 2);
    assert_eq!(
        decode_pty_output_wal_payload(&wal_frames[0].payload).unwrap(),
        b"PLAIN_WAL_LINE_1"
    );
    assert_eq!(
        decode_resize_wal_payload(&wal_frames[1].payload).unwrap(),
        (100, 30)
    );

    // shell_history MUST remain byte-for-byte identical
    assert_eq!(fs::read(&shell_hist_path).unwrap(), shell_hist_original);

    // Second call is idempotent -> returns Ok(false)
    assert!(!reencrypt_tab_history_files(&tab_dir, &cipher).unwrap());
}

#[test]
fn test_wal_frame_encode_with_cipher_empty_payload_roundtrip() {
    let tmp = TempDirGuard::new("empty-wal");
    let wal_path = tmp.path().join("screen.wal");
    let mut raw = [0x33u8; HISTORY_KEY_LEN];
    let cipher = HistoryCipher::from_raw_key(&mut raw).unwrap();

    let encoded = dorat_core::history_format::encode_wal_frame_with_cipher(
        &WalFrame {
            seq: 7,
            kind: WalFrameKind::PtyOutputZlib,
            payload: Vec::new(),
        },
        Some(&cipher),
    )
    .unwrap();
    fs::write(&wal_path, &encoded).unwrap();
    let (frames, repaired) =
        read_wal_frames_and_repair_with_cipher(&wal_path, Some(&cipher)).unwrap();
    assert!(!repaired);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].seq, 7);
    assert!(frames[0].payload.is_empty());
}
