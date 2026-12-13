use dorat_core::i18n::{
    Language, LanguagePreference, StrKey, resolve_language_tag, resolve_system_language, t, tf,
};

fn extract_placeholders(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        if let Some(end) = after.find('}') {
            out.push(after[..end].to_string());
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    out.sort();
    out
}

#[test]
fn all_languages_cover_every_str_key_non_empty() {
    assert_eq!(Language::ALL.len(), 9);
    assert!(!StrKey::ALL.is_empty());

    for &lang in &Language::ALL {
        for &key in StrKey::ALL {
            let text = t(lang, key);
            assert!(
                !text.trim().is_empty(),
                "empty translation for lang={:?} key={:?}",
                lang,
                key
            );
        }
    }
}

#[test]
fn all_languages_preserve_exact_placeholder_multisets() {
    for &key in StrKey::ALL {
        let en_text = t(Language::En, key);
        let en_placeholders = extract_placeholders(en_text);
        for &lang in &Language::ALL {
            let localized = t(lang, key);
            let localized_placeholders = extract_placeholders(localized);
            assert_eq!(
                localized_placeholders, en_placeholders,
                "placeholder mismatch for lang={:?} key={:?}: en={:?}, localized={:?}",
                lang, key, en_text, localized
            );
        }
    }
}

#[test]
fn non_english_languages_genuinely_translate_majority_of_keys() {
    let total = StrKey::ALL.len();
    for &lang in &Language::ALL {
        if lang == Language::En {
            continue;
        }
        let translated = StrKey::ALL
            .iter()
            .filter(|&&key| t(lang, key) != t(Language::En, key))
            .count();
        let ratio = (translated as f64) / (total as f64);
        assert!(
            ratio >= 0.85,
            "lang={:?} only translated {}/{} ({:.1}%) keys; expected >= 85%",
            lang,
            translated,
            total,
            ratio * 100.0
        );
    }
}

#[test]
fn resolve_language_tag_and_system_language_variants() {
    assert_eq!(resolve_language_tag("zh-Hans-US"), Some(Language::ZhCn));
    assert_eq!(resolve_language_tag("zh-Hant-HK"), Some(Language::ZhTw));
    assert_eq!(resolve_language_tag("zh_TW.UTF-8"), Some(Language::ZhTw));
    assert_eq!(resolve_language_tag("zh"), Some(Language::ZhCn));
    assert_eq!(resolve_language_tag("ja-JP"), Some(Language::Ja));
    assert_eq!(resolve_language_tag("ko-KR"), Some(Language::Ko));
    assert_eq!(resolve_language_tag("en-GB"), Some(Language::En));
    assert_eq!(resolve_language_tag("fr-CA"), Some(Language::Fr));
    assert_eq!(resolve_language_tag("de-AT@euro"), Some(Language::De));
    assert_eq!(resolve_language_tag("es-419"), Some(Language::Es));
    assert_eq!(resolve_language_tag("ru-RU"), Some(Language::Ru));
    assert_eq!(resolve_language_tag("pt-BR"), None);
    assert_eq!(resolve_language_tag("C"), None);
    assert_eq!(resolve_language_tag("POSIX"), None);
    assert_eq!(resolve_language_tag(""), None);

    assert_eq!(
        resolve_system_language(&["pt-BR", "fr-CA:ja-JP"]),
        Language::Fr
    );
    assert_eq!(resolve_system_language(&["pt-BR", "it-IT"]), Language::En);
}

#[test]
fn language_codes_and_template_formatting() {
    for &lang in &Language::ALL {
        assert_eq!(Language::from_code(lang.code()), Some(lang));
        assert!(!lang.native_name().is_empty());
    }
    assert_eq!(
        LanguagePreference::from_config_str("auto"),
        Some(LanguagePreference::Auto)
    );
    assert_eq!(
        LanguagePreference::from_config_str("zh_cn"),
        Some(LanguagePreference::Fixed(Language::ZhCn))
    );

    let formatted = tf(
        Language::En,
        StrKey::CommonErrorWithDetail,
        &[("detail", "{literal}")],
    );
    assert_eq!(formatted, "Error: {literal}");
}
