import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
    extractHashToken,
    bootstrapRemoteAuth,
} from "../js/window_view.js";

test("extractHashToken extracts #token= and scrubs hash synchronously via replaceState", () => {
    const replaceCalls = [];
    const locationReplaceCalls = [];
    const locationLike = {
        pathname: "/",
        search: "?foo=1",
        hash: "#token=abc123XYZ_-",
        replace(url) {
            locationReplaceCalls.push(url);
        },
    };
    const historyLike = {
        replaceState(...args) {
            replaceCalls.push(args);
        },
    };

    const token = extractHashToken(locationLike, historyLike);
    assert.equal(token, "abc123XYZ_-");
    assert.deepEqual(replaceCalls, [[null, "", "/?foo=1"]]);
    assert.deepEqual(locationReplaceCalls, []);
});

test("extractHashToken percent-decodes token among multiple hash params and scrubs hash", () => {
    const replaceCalls = [];
    const locationLike = {
        pathname: "/term",
        search: "?tab=2",
        hash: "#a=1&token=mySecret%2B%26123&b=2",
        replace() {
            throw new Error("should not call location.replace when replaceState succeeds");
        },
    };
    const historyLike = {
        replaceState(...args) {
            replaceCalls.push(args);
        },
    };

    const token = extractHashToken(locationLike, historyLike);
    assert.equal(token, "mySecret+&123");
    assert.deepEqual(replaceCalls, [[null, "", "/term?tab=2"]]);
});

test("extractHashToken defaults missing pathname to / and empty search to empty string", () => {
    const replaceCalls = [];
    const token = extractHashToken(
        { pathname: "", search: "", hash: "#token=defaultPathToken" },
        { replaceState: (...args) => replaceCalls.push(args) },
    );
    assert.equal(token, "defaultPathToken");
    assert.deepEqual(replaceCalls, [[null, "", "/"]]);
});

test("extractHashToken returns null without touching history for empty or non-token hash", () => {
    const cases = [
        null,
        undefined,
        { pathname: "/", search: "?foo=1", hash: "" },
        { pathname: "/", search: "?foo=1", hash: "#" },
        { pathname: "/", search: "?foo=1", hash: "#other=1" },
        { pathname: "/", search: "?foo=1", hash: "#token=" },
        { pathname: "/", search: "?foo=1", hash: "#a=1&token=&b=2" },
        { pathname: "/", search: "?foo=1", hash: "token=noHashPrefix" },
    ];

    for (const loc of cases) {
        let replaceStateCalls = 0;
        let locationReplaceCalls = 0;
        const locationLike = loc
            ? {
                  ...loc,
                  replace() {
                      locationReplaceCalls += 1;
                  },
              }
            : loc;
        const historyLike = {
            replaceState() {
                replaceStateCalls += 1;
            },
        };

        const token = extractHashToken(locationLike, historyLike);
        assert.equal(token, null);
        assert.equal(replaceStateCalls, 0);
        assert.equal(locationReplaceCalls, 0);
    }
});

test("extractHashToken aborts auto-login and calls location.replace when replaceState throws", () => {
    const locationReplaceCalls = [];
    const locationLike = {
        pathname: "/",
        search: "?foo=1",
        hash: "#token=sensitiveToken123",
        replace(url) {
            locationReplaceCalls.push(url);
        },
    };
    const historyLike = {
        replaceState() {
            throw new Error("SecurityError: replaceState blocked");
        },
    };

    const token = extractHashToken(locationLike, historyLike);
    assert.equal(token, null);
    assert.deepEqual(locationReplaceCalls, ["/?foo=1"]);
});

test("extractHashToken aborts auto-login when history.replaceState is unavailable or location.replace also throws", () => {
    const locationReplaceCalls = [];
    const tokenMissingHistory = extractHashToken(
        {
            pathname: "/app",
            search: "",
            hash: "#token=sensitiveToken456",
            replace(url) {
                locationReplaceCalls.push(url);
            },
        },
        null,
    );
    assert.equal(tokenMissingHistory, null);
    assert.deepEqual(locationReplaceCalls, ["/app"]);

    const tokenBothThrow = extractHashToken(
        {
            pathname: "/",
            search: "",
            hash: "#token=sensitiveToken789",
            replace() {
                throw new Error("navigation blocked");
            },
        },
        {
            replaceState() {
                throw new Error("replaceState blocked");
            },
        },
    );
    assert.equal(tokenBothThrow, null);
});

test("bootstrapRemoteAuth skips login when already authenticated", async () => {
    const loginCalls = [];
    const statusPayload = { authenticated: true, status: { authenticated: true } };

    const res = await bootstrapRemoteAuth({
        hashToken: "unusedSecretToken123",
        fetchStatus: async () => statusPayload,
        login: async (tok) => {
            loginCalls.push(tok);
        },
    });

    assert.deepEqual(res, {
        authenticated: true,
        status: statusPayload,
        errorMessage: null,
    });
    assert.deepEqual(loginCalls, []);
});

test("bootstrapRemoteAuth returns unauthenticated without calling login when hashToken is absent", async () => {
    const loginCalls = [];
    const statusPayload = { authenticated: false, status: null };

    const res = await bootstrapRemoteAuth({
        hashToken: null,
        fetchStatus: async () => statusPayload,
        login: async (tok) => {
            loginCalls.push(tok);
        },
    });

    assert.deepEqual(res, {
        authenticated: false,
        status: statusPayload,
        errorMessage: null,
    });
    assert.deepEqual(loginCalls, []);
});

test("bootstrapRemoteAuth silently logs in once with valid hashToken when unauthenticated", async () => {
    const loginCalls = [];
    const statusPayload = { authenticated: false, status: { authenticated: false } };

    const res = await bootstrapRemoteAuth({
        hashToken: "validSecretToken_32chars_XYZ",
        fetchStatus: async () => statusPayload,
        login: async (tok) => {
            loginCalls.push(tok);
            return { ok: true };
        },
    });

    assert.deepEqual(res, {
        authenticated: true,
        status: statusPayload,
        errorMessage: null,
    });
    assert.deepEqual(loginCalls, ["validSecretToken_32chars_XYZ"]);
});

test("bootstrapRemoteAuth handles 401, 429, and network failures cleanly without leaking hashToken", async () => {
    const secret = "superSecretToken_999+&";
    const statusPayload = { authenticated: false, status: null };

    // 401 invalid token
    const res401 = await bootstrapRemoteAuth({
        hashToken: secret,
        fetchStatus: async () => statusPayload,
        login: async () => {
            const err = new Error("Invalid password");
            err.status = 401;
            throw err;
        },
    });
    assert.equal(res401.authenticated, false);
    assert.equal(res401.status, statusPayload);
    assert.equal(res401.errorMessage, "Invalid password");
    assert.ok(!res401.errorMessage.includes(secret));

    // 429 rate limited with retryAfter
    const res429 = await bootstrapRemoteAuth({
        hashToken: secret,
        fetchStatus: async () => statusPayload,
        login: async () => {
            const err = new Error("too many attempts");
            err.status = 429;
            err.retryAfter = 45;
            throw err;
        },
    });
    assert.equal(res429.authenticated, false);
    assert.equal(res429.status, statusPayload);
    assert.match(res429.errorMessage, /45s/);
    assert.ok(!res429.errorMessage.includes(secret));

    // Network error with empty message falls back cleanly
    const resEmpty = await bootstrapRemoteAuth({
        hashToken: secret,
        fetchStatus: async () => statusPayload,
        login: async () => {
            throw new Error("");
        },
    });
    assert.deepEqual(resEmpty, {
        authenticated: false,
        status: statusPayload,
        errorMessage: "Authentication failed",
    });

    // Defensive secret scrubbing: even if thrown error embeds token, never echo it back
    const resLeakyErr = await bootstrapRemoteAuth({
        hashToken: secret,
        fetchStatus: async () => statusPayload,
        login: async () => {
            throw new Error(`Rejected token ${secret}`);
        },
    });
    assert.equal(resLeakyErr.authenticated, false);
    assert.equal(resLeakyErr.errorMessage, "Authentication failed");
    assert.ok(!resLeakyErr.errorMessage.includes(secret));
});

test("web/js/app.js scrubs #token= at the start of initApp and wires bootstrapRemoteAuth in boot", () => {
    const __dirname = path.dirname(fileURLToPath(import.meta.url));
    const appJs = [
        fs.readFileSync(path.resolve(__dirname, "../js/app.js"), "utf8"),
        fs.readFileSync(path.resolve(__dirname, "../js/remote_auth.js"), "utf8"),
        fs.readFileSync(path.resolve(__dirname, "../js/overlays.js"), "utf8"),
    ].join("\n");

    const initIdx = appJs.indexOf("function initApp()");
    assert.ok(initIdx !== -1, "initApp must exist in web/js/app.js");

    const extractIdx = appJs.indexOf("extractHashToken(window.location, window.history)", initIdx);
    const domIdx = appJs.indexOf("const dom = {", initIdx);
    const bootIdx = appJs.indexOf("async function boot()", initIdx);
    assert.ok(extractIdx !== -1, "initApp must call extractHashToken(window.location, window.history)");
    assert.ok(extractIdx < domIdx, "extractHashToken must run at the very start of initApp before DOM/network setup");
    assert.ok(extractIdx < bootIdx, "extractHashToken must run before boot()");

    const bootstrapCallIdx = appJs.indexOf("bootstrapRemoteAuth({", bootIdx);
    assert.ok(bootstrapCallIdx !== -1, "boot() must delegate auth bootstrap to bootstrapRemoteAuth");
});
