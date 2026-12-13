use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dorat_core::i18n::{
    Language, LanguagePreference, StrKey, detect_system_language, resolve_language_tag,
    resolve_system_language, t, tf,
};
use dorat_core::remote_store::{
    clear_remembered_remote_url, load_remembered_remote_url, save_remembered_remote_url,
};
use dorat_core::security::{NormalizedRemoteUrl, normalize_remote_host};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "dorat-w1-store-{}-{}-{}",
            label,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn test_remote_store_roundtrip_overwrite_clear_and_no_plaintext_on_disk() {
    let tmp = TempDir::new("roundtrip");
    let state_dir = tmp.path().join("nested-state");

    // Missing file returns Ok(None).
    assert_eq!(load_remembered_remote_url(&state_dir).unwrap(), None);

    let url1 = "https://bright-otter.trycloudflare.com/#token=SuperSecretTokenAlpha123456";
    save_remembered_remote_url(&state_dir, url1).expect("save url1");
    assert_eq!(
        load_remembered_remote_url(&state_dir).unwrap().as_deref(),
        Some(url1)
    );

    // On-disk ciphertext MUST NOT contain plaintext URL or secret token.
    let enc_path = state_dir.join("remote_login.enc");
    let enc_bytes = fs::read(&enc_path).expect("read remote_login.enc");
    assert!(enc_bytes.starts_with(b"DRL1"));
    let enc_lossy = String::from_utf8_lossy(&enc_bytes);
    assert!(
        !enc_lossy.contains("bright-otter") && !enc_lossy.contains("SuperSecretTokenAlpha"),
        "ciphertext must not leak plaintext URL or token"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let enc_mode = fs::metadata(&enc_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(enc_mode, 0o600, "remote_login.enc must have 0600 permissions");
        let key_path = state_dir.join(".remote_key");
        let key_mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(key_mode, 0o600, ".remote_key must have 0600 permissions");
        let key_len = fs::read(&key_path).unwrap().len();
        assert_eq!(key_len, 32, ".remote_key must be 32 bytes");
    }

    // Overwrite replaces previous URL cleanly.
    let url2 = "https://swift-falcon.trycloudflare.com/#token=SecondSecretToken987654321";
    save_remembered_remote_url(&state_dir, url2).expect("overwrite url2");
    assert_eq!(
        load_remembered_remote_url(&state_dir).unwrap().as_deref(),
        Some(url2)
    );

    // Clear removes ciphertext cleanly and is idempotent.
    clear_remembered_remote_url(&state_dir).expect("clear");
    assert!(!enc_path.exists());
    assert_eq!(load_remembered_remote_url(&state_dir).unwrap(), None);
    clear_remembered_remote_url(&state_dir).expect("second clear is noop");
}

#[test]
fn test_remote_store_tamper_corrupt_magic_and_missing_key_return_ok_none() {
    let tmp = TempDir::new("tamper");
    let state_dir = tmp.path();
    let enc_path = state_dir.join("remote_login.enc");

    let url = "https://calm-lynx.trycloudflare.com/#token=AnotherSecret1234567890";
    save_remembered_remote_url(state_dir, url).expect("save");

    // 1. Corrupt ciphertext byte (tag/body tamper) -> Ok(None) without panicking.
    let mut tampered = fs::read(&enc_path).expect("read");
    let last = tampered.len() - 1;
    tampered[last] ^= 0xFF;
    fs::write(&enc_path, &tampered).expect("write tampered");
    assert_eq!(load_remembered_remote_url(state_dir).unwrap(), None);

    // 2. Corrupt magic header -> Ok(None).
    fs::write(&enc_path, b"BAD1\x02not-valid-at-all-0123456789abcdef").expect("write bad magic");
    assert_eq!(load_remembered_remote_url(state_dir).unwrap(), None);

    // 3. Truncated file -> Ok(None).
    fs::write(&enc_path, b"DRL").expect("write short");
    assert_eq!(load_remembered_remote_url(state_dir).unwrap(), None);

    // 4. Non-Windows: missing .remote_key returns Ok(None), and subsequent save recreates key.
    #[cfg(not(windows))]
    {
        save_remembered_remote_url(state_dir, url).expect("re-save");
        fs::remove_file(state_dir.join(".remote_key")).expect("remove .remote_key");
        assert_eq!(load_remembered_remote_url(state_dir).unwrap(), None);

        save_remembered_remote_url(state_dir, url).expect("re-save recreates key");
        assert_eq!(
            load_remembered_remote_url(state_dir).unwrap().as_deref(),
            Some(url)
        );
    }
}

#[test]
fn test_normalized_remote_url_serde_and_display_host() {
    let url = normalize_remote_host("https://demo.trycloudflare.com/ws", false).unwrap();
    assert_eq!(url.display_host(), "https://demo.trycloudflare.com");

    let json = serde_json::to_string(&url).expect("serialize NormalizedRemoteUrl");
    let back: NormalizedRemoteUrl =
        serde_json::from_str(&json).expect("deserialize NormalizedRemoteUrl");
    assert_eq!(back, url);
}

#[test]
fn test_i18n_bcp47_resolution_and_english_table_coverage() {
    // All 9 languages + script & regional subtags
    assert_eq!(resolve_language_tag("zh"), Some(Language::ZhCn));
    assert_eq!(resolve_language_tag("zh-CN"), Some(Language::ZhCn));
    assert_eq!(resolve_language_tag("zh_CN.UTF-8"), Some(Language::ZhCn));
    assert_eq!(resolve_language_tag("zh-Hans"), Some(Language::ZhCn));
    assert_eq!(resolve_language_tag("zh-Hans-US"), Some(Language::ZhCn));
    assert_eq!(resolve_language_tag("zh-SG"), Some(Language::ZhCn));

    assert_eq!(resolve_language_tag("zh-TW"), Some(Language::ZhTw));
    assert_eq!(resolve_language_tag("zh_TW.UTF-8"), Some(Language::ZhTw));
    assert_eq!(resolve_language_tag("zh-Hant"), Some(Language::ZhTw));
    assert_eq!(resolve_language_tag("zh-Hant-HK"), Some(Language::ZhTw));
    assert_eq!(resolve_language_tag("zh-HK"), Some(Language::ZhTw));
    assert_eq!(resolve_language_tag("zh-MO"), Some(Language::ZhTw));

    assert_eq!(resolve_language_tag("ja"), Some(Language::Ja));
    assert_eq!(resolve_language_tag("ja-JP"), Some(Language::Ja));
    assert_eq!(resolve_language_tag("ko"), Some(Language::Ko));
    assert_eq!(resolve_language_tag("ko-KR"), Some(Language::Ko));
    assert_eq!(resolve_language_tag("en"), Some(Language::En));
    assert_eq!(resolve_language_tag("en-US"), Some(Language::En));
    assert_eq!(resolve_language_tag("fr"), Some(Language::Fr));
    assert_eq!(resolve_language_tag("fr-CA"), Some(Language::Fr));
    assert_eq!(resolve_language_tag("de"), Some(Language::De));
    assert_eq!(resolve_language_tag("de-AT@euro"), Some(Language::De));
    assert_eq!(resolve_language_tag("es"), Some(Language::Es));
    assert_eq!(resolve_language_tag("es-419"), Some(Language::Es));
    assert_eq!(resolve_language_tag("ru"), Some(Language::Ru));
    assert_eq!(resolve_language_tag("ru_RU.UTF-8"), Some(Language::Ru));

    // Unsupported / POSIX tags return None; resolve_system_language falls back to En
    assert_eq!(resolve_language_tag("pt-BR"), None);
    assert_eq!(resolve_language_tag("C.UTF-8"), None);
    assert_eq!(resolve_language_tag("POSIX"), None);
    assert_eq!(resolve_language_tag(""), None);

    assert_eq!(resolve_system_language(&["pt-BR"]), Language::En);
    assert_eq!(resolve_system_language(&["pt-BR", "ja-JP"]), Language::Ja);
    assert_eq!(
        resolve_system_language(&["C", "zh-Hant-HK", "en-US"]),
        Language::ZhTw
    );
    assert_eq!(resolve_system_language(&[]), Language::En);

    // detect_system_language always returns a valid Language variant
    let detected = detect_system_language();
    assert!(Language::ALL.contains(&detected));

    // Language metadata & LanguagePreference parsing
    assert_eq!(Language::ALL.len(), 9);
    for lang in Language::ALL {
        assert!(!lang.code().is_empty());
        assert!(!lang.native_name().is_empty());
        assert_eq!(Language::from_code(lang.code()), Some(lang));
        let pref = LanguagePreference::Fixed(lang);
        assert_eq!(LanguagePreference::from_config_str(pref.as_config_str()), Some(pref));
        assert_eq!(pref.resolve(), lang);
    }
    assert_eq!(LanguagePreference::Auto.as_config_str(), "auto");
    assert_eq!(
        LanguagePreference::from_config_str("AUTO"),
        Some(LanguagePreference::Auto)
    );
    assert_eq!(LanguagePreference::from_config_str("pt-BR"), None);

    // Every StrKey in StrKey::ALL must be unique and non-empty in English (and all stub languages)
    assert!(!StrKey::ALL.is_empty());
    let unique_keys: std::collections::HashSet<StrKey> = StrKey::ALL.iter().copied().collect();
    assert_eq!(unique_keys.len(), StrKey::ALL.len(), "StrKey::ALL must not contain duplicates");
    for &key in StrKey::ALL {
        for lang in Language::ALL {
            let text = t(lang, key);
            assert!(
                !text.trim().is_empty(),
                "empty translation for ({lang:?}, {key:?})"
            );
        }
    }

    // tf() placeholder substitution and single-pass safety
    let msg = tf(
        Language::En,
        StrKey::RemoteErrProtocolMismatch,
        &[("client", "1"), ("server", "2")],
    );
    assert_eq!(msg, "Protocol version mismatch (client v1, server v2).");
    // Chained substitution safety: value containing another placeholder is NOT expanded
    let chained = tf(
        Language::En,
        StrKey::ChromeExitBannerSignal,
        &[("signal", "{code}"), ("code", "9")],
    );
    assert_eq!(chained, "Process terminated by signal {code} (exit code 9)");
    // Literal {query} remains untouched
    assert!(t(Language::En, StrKey::SettingsContentSearchUrlLabel).contains("{query}"));
}
