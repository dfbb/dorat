use std::collections::BTreeMap;

use serde::Deserialize;

use dorat_core::attachment::detect_image_format;
use dorat_core::config::is_valid_search_url_template;
use dorat_core::i18n::{format_template, resolve_language_tag, resolve_system_language};
use dorat_core::workspace::sanitize_tab_display_title;

const FIXTURE_JSON: &str = include_str!("fixtures/client_contracts.json");

#[derive(Deserialize)]
struct ClientContracts {
    version: u32,
    language_tag: Vec<LanguageTagCase>,
    language_list: Vec<LanguageListCase>,
    template_interpolation: Vec<TemplateInterpolationCase>,
    image_format: Vec<ImageFormatCase>,
    tab_title_sanitize: Vec<TabTitleSanitizeCase>,
    search_url_template: Vec<SearchUrlTemplateCase>,
}

#[derive(Deserialize)]
struct LanguageTagCase {
    name: String,
    input: String,
    expected: Option<String>,
}

#[derive(Deserialize)]
struct LanguageListCase {
    name: String,
    inputs: Vec<String>,
    expected: String,
}

#[derive(Deserialize)]
struct TemplateInterpolationCase {
    name: String,
    template: String,
    args: BTreeMap<String, String>,
    expected: String,
}

#[derive(Deserialize)]
struct ExpectedImageFormat {
    ext: String,
    mime: String,
}

#[derive(Deserialize)]
struct ImageFormatCase {
    name: String,
    bytes: Vec<u8>,
    expected: Option<ExpectedImageFormat>,
}

#[derive(Deserialize)]
struct TabTitleSanitizeCase {
    name: String,
    raw: String,
    strip_leading_emoji: bool,
    expected: String,
}

#[derive(Deserialize)]
struct SearchUrlTemplateCase {
    name: String,
    template: String,
    expected: bool,
}

fn load_fixture() -> ClientContracts {
    let fixture: ClientContracts =
        serde_json::from_str(FIXTURE_JSON).expect("parse client_contracts.json");
    assert_eq!(fixture.version, 1, "unexpected client_contracts.json version");
    fixture
}

#[test]
fn language_tag_contract() {
    let fixture = load_fixture();
    for case in &fixture.language_tag {
        let actual = resolve_language_tag(&case.input).map(|lang| lang.code().to_string());
        assert_eq!(
            actual, case.expected,
            "language_tag mismatch for case '{}' (input={:?})",
            case.name, case.input
        );
    }
}

#[test]
fn language_list_contract() {
    // Note: host-only resolve_system_language also splits ':' for Unix LANGUAGE=fr:de;
    // contract language_list arrays intentionally omit ':'.
    let fixture = load_fixture();
    for case in &fixture.language_list {
        let refs: Vec<&str> = case.inputs.iter().map(String::as_str).collect();
        let actual = resolve_system_language(&refs).code();
        assert_eq!(
            actual, case.expected,
            "language_list mismatch for case '{}' (inputs={:?})",
            case.name, case.inputs
        );
    }
}

#[test]
fn template_interpolation_contract() {
    let fixture = load_fixture();
    for case in &fixture.template_interpolation {
        let arg_refs: Vec<(&str, &str)> = case
            .args
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let actual = format_template(&case.template, &arg_refs);
        assert_eq!(
            actual, case.expected,
            "template_interpolation mismatch for case '{}' (template={:?})",
            case.name, case.template
        );
    }
}

#[test]
fn image_format_contract() {
    let fixture = load_fixture();
    for case in &fixture.image_format {
        let actual = detect_image_format(&case.bytes)
            .map(|fmt| (fmt.extension().to_string(), fmt.mime_type().to_string()));
        let expected = case.expected.as_ref().map(|e| (e.ext.clone(), e.mime.clone()));
        assert_eq!(
            actual, expected,
            "image_format mismatch for case '{}'",
            case.name
        );
    }
}

#[test]
fn tab_title_sanitize_contract() {
    let fixture = load_fixture();
    for case in &fixture.tab_title_sanitize {
        let actual = sanitize_tab_display_title(&case.raw, case.strip_leading_emoji);
        assert_eq!(
            actual, case.expected,
            "tab_title_sanitize mismatch for case '{}' (raw={:?}, strip={})",
            case.name, case.raw, case.strip_leading_emoji
        );
    }
}

#[test]
fn search_url_template_contract() {
    let fixture = load_fixture();
    let mut failures = Vec::new();
    for case in &fixture.search_url_template {
        let actual = is_valid_search_url_template(&case.template);
        if actual != case.expected {
            failures.push(format!(
                "{}: expected {}, got {} (template={:?})",
                case.name, case.expected, actual, case.template
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "search_url_template mismatches:\n{}",
        failures.join("\n")
    );
}
