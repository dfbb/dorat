import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";

import {
    matchLanguageTag,
    resolveLanguage,
    formatTemplate,
} from "../js/i18n.js";
import {
    detectImageFormat,
    sanitizeTabDisplayTitle,
    isValidSearchUrlTemplate,
} from "../js/window_view.js";

const fixture = JSON.parse(
    fs.readFileSync(
        new URL("../../crates/dorat-core/tests/fixtures/client_contracts.json", import.meta.url),
        "utf8",
    ),
);

assert.equal(fixture.version, 1, "unexpected client_contracts.json version");

test("language_tag contract", () => {
    const failures = [];
    for (const c of fixture.language_tag) {
        const actual = matchLanguageTag(c.input);
        if (actual !== c.expected) {
            failures.push(`${c.name}: expected ${JSON.stringify(c.expected)}, got ${JSON.stringify(actual)}`);
        }
    }
    assert.deepEqual(failures, []);
});

test("language_list contract", () => {
    // Note: host-only resolve_system_language also splits ':' for Unix LANGUAGE=fr:de;
    // contract language_list arrays intentionally omit ':'.
    const failures = [];
    for (const c of fixture.language_list) {
        const actual = resolveLanguage(c.inputs);
        if (actual !== c.expected) {
            failures.push(`${c.name}: expected ${JSON.stringify(c.expected)}, got ${JSON.stringify(actual)}`);
        }
    }
    assert.deepEqual(failures, []);
});

test("template_interpolation contract", () => {
    const failures = [];
    for (const c of fixture.template_interpolation) {
        const actual = formatTemplate(c.template, c.args);
        if (actual !== c.expected) {
            failures.push(`${c.name}: expected ${JSON.stringify(c.expected)}, got ${JSON.stringify(actual)}`);
        }
    }
    assert.deepEqual(failures, []);
});

test("image_format contract", () => {
    const failures = [];
    for (const c of fixture.image_format) {
        const actual = detectImageFormat(new Uint8Array(c.bytes));
        try {
            assert.deepEqual(actual, c.expected);
        } catch {
            failures.push(`${c.name}: expected ${JSON.stringify(c.expected)}, got ${JSON.stringify(actual)}`);
        }
    }
    assert.deepEqual(failures, []);
});

test("tab_title_sanitize contract", () => {
    const failures = [];
    for (const c of fixture.tab_title_sanitize) {
        const actual = sanitizeTabDisplayTitle(c.raw, c.strip_leading_emoji);
        if (actual !== c.expected) {
            failures.push(`${c.name}: expected ${JSON.stringify(c.expected)}, got ${JSON.stringify(actual)}`);
        }
    }
    assert.deepEqual(failures, []);
});

test("search_url_template contract", () => {
    const failures = [];
    for (const c of fixture.search_url_template) {
        const actual = isValidSearchUrlTemplate(c.template);
        if (actual !== c.expected) {
            failures.push(`${c.name}: expected ${c.expected}, got ${actual}`);
        }
    }
    assert.deepEqual(failures, []);
});
