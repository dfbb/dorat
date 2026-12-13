import test from "node:test";
import assert from "node:assert/strict";

import {
    SUPPORTED_LANGUAGES,
    TRANSLATIONS,
    resolveLanguage,
    setLanguage,
    getLanguage,
    t,
} from "../js/i18n.js";

function extractPlaceholders(str) {
    const matches = str.match(/\{[a-zA-Z0-9_]+\}/g) || [];
    return matches.slice().sort();
}

test("all 9 supported locales exist with complete non-empty keys and no orphans", () => {
    assert.deepEqual(SUPPORTED_LANGUAGES, [
        "zh-CN",
        "zh-TW",
        "ja",
        "ko",
        "en",
        "fr",
        "de",
        "es",
        "ru",
    ]);

    const enKeys = Object.keys(TRANSLATIONS.en).sort();
    assert.ok(enKeys.length > 0, "en dictionary must not be empty");

    for (const lang of SUPPORTED_LANGUAGES) {
        const dict = TRANSLATIONS[lang];
        assert.ok(dict && typeof dict === "object", `missing TRANSLATIONS[${lang}]`);

        const langKeys = Object.keys(dict).sort();
        assert.deepEqual(
            langKeys,
            enKeys,
            `key set mismatch for locale ${lang}`,
        );

        for (const key of enKeys) {
            assert.equal(
                typeof dict[key],
                "string",
                `${lang}.${key} must be a string`,
            );
            assert.ok(
                dict[key].trim().length > 0,
                `${lang}.${key} must be non-empty`,
            );
        }
    }
});

test("all 9 locales preserve exact {placeholder} multisets", () => {
    const enKeys = Object.keys(TRANSLATIONS.en);
    for (const key of enKeys) {
        const expected = extractPlaceholders(TRANSLATIONS.en[key]);
        for (const lang of SUPPORTED_LANGUAGES) {
            const actual = extractPlaceholders(TRANSLATIONS[lang][key]);
            assert.deepEqual(
                actual,
                expected,
                `placeholder mismatch in ${lang}.${key}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
            );
        }
    }
});

test("non-English locales genuinely translate >= 80% of keys", () => {
    const enKeys = Object.keys(TRANSLATIONS.en);
    for (const lang of SUPPORTED_LANGUAGES) {
        if (lang === "en") continue;
        const translated = enKeys.filter(
            (key) => TRANSLATIONS[lang][key] !== TRANSLATIONS.en[key],
        ).length;
        const ratio = translated / enKeys.length;
        assert.ok(
            ratio >= 0.8,
            `${lang} only translated ${translated}/${enKeys.length} (${(ratio * 100).toFixed(1)}%), expected >= 80%`,
        );
    }
});

test("resolveLanguage maps all 9 languages, BCP-47 script subtags, and unknown fallback", () => {
    assert.equal(resolveLanguage("zh-Hans"), "zh-CN");
    assert.equal(resolveLanguage("zh-Hans-US"), "zh-CN");
    assert.equal(resolveLanguage("zh-Hant-HK"), "zh-TW");
    assert.equal(resolveLanguage("zh-TW"), "zh-TW");
    assert.equal(resolveLanguage("zh"), "zh-CN");
    assert.equal(resolveLanguage("ja-JP"), "ja");
    assert.equal(resolveLanguage("ko-KR"), "ko");
    assert.equal(resolveLanguage("fr-CA"), "fr");
    assert.equal(resolveLanguage("de-AT"), "de");
    assert.equal(resolveLanguage("es-419"), "es");
    assert.equal(resolveLanguage("ru-RU"), "ru");
    assert.equal(resolveLanguage("en-US"), "en");
    assert.equal(resolveLanguage("pt-BR"), "en");
    assert.equal(resolveLanguage(["pt-BR", "ja-JP"]), "ja");
    assert.equal(resolveLanguage(["unknown", "xx"]), "en");
    assert.equal(resolveLanguage(null), "en");
});

test("setLanguage and t() interpolate parameters cleanly", () => {
    const prev = getLanguage();
    try {
        assert.equal(setLanguage("zh-CN"), "zh-CN");
        assert.equal(getLanguage(), "zh-CN");
        const formatted = t("login.too_many_attempts", { sec: 12 });
        assert.ok(formatted.includes("12"), `expected 12 in ${formatted}`);
        assert.ok(!formatted.includes("{sec}"), `unreplaced {sec} in ${formatted}`);
    } finally {
        setLanguage(prev);
    }
});
