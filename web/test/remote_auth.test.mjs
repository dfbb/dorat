import test from "node:test";
import assert from "node:assert/strict";

import { setLanguage } from "../js/i18n.js";
import { createRemoteAuthController } from "../js/remote_auth.js";

function createFakeEl(initial = {}) {
    const listeners = new Map();
    let focused = false;
    let selected = false;
    return {
        hidden: false,
        disabled: false,
        value: "",
        textContent: "",
        ...initial,
        addEventListener(type, fn) {
            if (!listeners.has(type)) {
                listeners.set(type, []);
            }
            listeners.get(type).push(fn);
        },
        removeEventListener(type, fn) {
            const list = listeners.get(type);
            if (!list) {
                return;
            }
            const idx = list.indexOf(fn);
            if (idx !== -1) {
                list.splice(idx, 1);
            }
        },
        listenerCount(type) {
            return (listeners.get(type) ?? []).length;
        },
        async dispatch(type, event = {}) {
            const list = [...(listeners.get(type) ?? [])];
            const ev = {
                defaultPrevented: false,
                preventDefault() {
                    this.defaultPrevented = true;
                },
                ...event,
            };
            for (const fn of list) {
                await fn(ev);
            }
            return ev;
        },
        focus() {
            focused = true;
        },
        select() {
            selected = true;
        },
        get wasFocused() {
            return focused;
        },
        get wasSelected() {
            return selected;
        },
    };
}

function createAuthDom() {
    return {
        appView: createFakeEl({ hidden: false }),
        loginView: createFakeEl({ hidden: true }),
        loginForm: createFakeEl(),
        loginPassword: createFakeEl(),
        loginSubmit: createFakeEl(),
        loginError: createFakeEl({ hidden: true }),
        logoutBtn: createFakeEl(),
    };
}

function makeResponse({ status = 200, jsonBody = null, headers = {}, jsonThrows = false } = {}) {
    return {
        status,
        ok: status >= 200 && status < 300,
        headers: {
            get(name) {
                const key = Object.keys(headers).find((k) => k.toLowerCase() === name.toLowerCase());
                return key ? headers[key] : null;
            },
        },
        async json() {
            if (jsonThrows) {
                throw new SyntaxError("Unexpected end of JSON input");
            }
            return jsonBody;
        },
    };
}

async function withMockFetch(impl, fn) {
    const orig = globalThis.fetch;
    globalThis.fetch = impl;
    try {
        await fn();
    } finally {
        globalThis.fetch = orig;
    }
}

test("fetchStatus handles authenticated response, 401 with theme, error details, and bootstrap overrides", async () => {
    setLanguage("en");
    const dom = createAuthDom();
    const state = {
        bootstrapApiBase: "https://fixed.example.com",
        bootstrapSessionToken: "fixed-tok",
    };
    const dispatched = [];
    const calls = [];
    const boot = { apiBase: "https://boot.example.com", sessionToken: "boot-tok" };

    const auth = createRemoteAuthController({
        dom,
        state,
        getBootstrap: () => boot,
        dispatchEffects: (action) => dispatched.push(action),
        onLoginSucceeded: () => {},
        onLoggedOut: () => {},
    });

    const theme = { name: "mocha", is_dark: true };
    await withMockFetch(async (url, init) => {
        calls.push({ url, init });
        if (calls.length === 1) {
            return makeResponse({ status: 200, jsonBody: { authenticated: true, theme } });
        }
        if (calls.length === 2) {
            return makeResponse({ status: 401, jsonBody: { theme } });
        }
        return makeResponse({
            status: 503,
            jsonBody: { message: "Backend busy", retry_after_secs: 7 },
            headers: { "Retry-After": "9" },
        });
    }, async () => {
        const okRes = await auth.fetchStatus();
        assert.equal(okRes.authenticated, true);
        assert.equal(calls[0].url, "https://fixed.example.com/_remote/status");
        assert.equal(calls[0].init.headers.Authorization, "Bearer fixed-tok");
        assert.deepEqual(dispatched[0], { type: "apply_theme", theme });

        const unauthRes = await auth.fetchStatus();
        assert.equal(unauthRes.authenticated, false);
        assert.deepEqual(dispatched[1], { type: "apply_theme", theme });

        await assert.rejects(
            () => auth.fetchStatus(),
            (err) => err.message === "Backend busy" && err.status === 503 && err.retryAfter === 7,
        );
    });

    auth.dispose();
});

test("login captures session token and syncs password to bootstrap; login form handles success, 401, 429, and unreachable", async () => {
    setLanguage("en");
    const dom = createAuthDom();
    const state = { bootstrapApiBase: null, bootstrapSessionToken: null };
    const dispatched = [];
    const savedPasswords = [];
    let loginSucceededCount = 0;

    const boot = {
        apiBase: "https://tunnel.example.com",
        setPassword(pw) {
            savedPasswords.push(pw);
        },
        clearCredentials() {},
    };

    const auth = createRemoteAuthController({
        dom,
        state,
        getBootstrap: () => boot,
        dispatchEffects: (action) => dispatched.push(action),
        onLoginSucceeded: () => {
            loginSucceededCount += 1;
            dom.loginPassword.value = "";
        },
        onLoggedOut: () => {},
    });

    let mode = "ok";
    await withMockFetch(async () => {
        if (mode === "ok") {
            return makeResponse({ status: 200, jsonBody: { ok: true, session_token: "tok-123" } });
        }
        if (mode === "401") {
            return makeResponse({ status: 401, jsonBody: { error: "bad" } });
        }
        if (mode === "429") {
            return makeResponse({ status: 429, jsonBody: { retry_after_secs: 15 } });
        }
        throw new TypeError("Failed to fetch");
    }, async () => {
        // Empty password short-circuits.
        dom.loginPassword.value = "";
        await dom.loginForm.dispatch("submit");
        assert.equal(loginSucceededCount, 0);

        // Success captures token, sets password on boot, invokes onLoginSucceeded.
        dom.loginPassword.value = "secret";
        await dom.loginForm.dispatch("submit");
        assert.equal(loginSucceededCount, 1);
        assert.equal(dom.loginPassword.value, "");
        assert.equal(dom.loginSubmit.disabled, false);
        assert.deepEqual(savedPasswords, ["secret"]);
        assert.deepEqual(dispatched, [{ type: "bootstrap_token_captured", token: "tok-123" }]);

        // 401 maps to localized invalid password message.
        mode = "401";
        dom.loginPassword.value = "wrong";
        await dom.loginForm.dispatch("submit");
        assert.equal(dom.loginError.textContent, "Invalid password.");
        assert.equal(dom.loginError.hidden, false);
        assert.equal(dom.loginPassword.wasSelected, true);
        assert.equal(dom.loginSubmit.disabled, false);

        // 429 maps Retry-After seconds.
        mode = "429";
        dom.loginPassword.value = "wrong-again";
        await dom.loginForm.dispatch("submit");
        assert.equal(dom.loginError.textContent, "Too many attempts. Try again in 15s.");
        assert.equal(dom.loginError.hidden, false);

        // Unreachable network error surfaces raw message.
        mode = "unreachable";
        dom.loginPassword.value = "pw";
        await dom.loginForm.dispatch("submit");
        assert.equal(dom.loginError.textContent, "Failed to fetch");
        assert.equal(dom.loginError.hidden, false);
    });

    auth.dispose();
});

test("logout and logout button clear bootstrap credentials and tear down even when request fails", async () => {
    setLanguage("en");
    const dom = createAuthDom();
    const state = { bootstrapApiBase: null, bootstrapSessionToken: null };
    let cleared = 0;
    let loggedOut = 0;
    const tokenFallbacks = [];

    const boot = {
        apiBase: "https://tunnel.example.com",
        clearCredentials() {
            cleared += 1;
        },
    };
    let activeBoot = boot;

    const auth = createRemoteAuthController({
        dom,
        state,
        getBootstrap: () => activeBoot,
        dispatchEffects: () => {},
        onLoginSucceeded: () => {},
        onLoggedOut: () => {
            loggedOut += 1;
        },
    });

    let mode = "401";
    await withMockFetch(async () => {
        if (mode === "401") {
            return makeResponse({ status: 401, jsonBody: {} });
        }
        if (mode === "500") {
            return makeResponse({ status: 500, jsonThrows: true });
        }
        throw new Error("offline");
    }, async () => {
        // 401 on logout still succeeds cleanly and clears credentials.
        await auth.logout();
        assert.equal(cleared, 1);

        // 500 throws with fallback message after clearing credentials.
        mode = "500";
        await assert.rejects(
            () => auth.logout(),
            (err) => err.message === "Logout failed (500)" && err.status === 500,
        );
        assert.equal(cleared, 2);

        // Button click still invokes onLoggedOut when fetch rejects.
        mode = "offline";
        await dom.logoutBtn.dispatch("click");
        assert.equal(loggedOut, 1);
    });

    // Fallback path when boot only provides setSessionToken.
    activeBoot = {
        setSessionToken(val) {
            tokenFallbacks.push(val);
        },
    };
    auth.clearBootstrapCredentials();
    assert.deepEqual(tokenFallbacks, [null]);

    // No-op when bootstrap is absent.
    activeBoot = null;
    auth.clearBootstrapCredentials();

    auth.dispose();
});

test("showLogin updates view visibility, error text, and focus; dispose removes listeners", async () => {
    const dom = createAuthDom();
    const state = { bootstrapApiBase: null, bootstrapSessionToken: null };
    let loggedOut = 0;

    const auth = createRemoteAuthController({
        dom,
        state,
        getBootstrap: () => null,
        dispatchEffects: () => {},
        onLoginSucceeded: () => {},
        onLoggedOut: () => {
            loggedOut += 1;
        },
    });

    auth.showLogin("Session expired");
    assert.equal(dom.appView.hidden, true);
    assert.equal(dom.loginView.hidden, false);
    assert.equal(dom.loginError.textContent, "Session expired");
    assert.equal(dom.loginError.hidden, false);
    assert.equal(dom.loginPassword.wasFocused, true);

    auth.showLogin("");
    assert.equal(dom.loginError.textContent, "");
    assert.equal(dom.loginError.hidden, true);

    assert.equal(dom.loginForm.listenerCount("submit"), 1);
    assert.equal(dom.logoutBtn.listenerCount("click"), 1);
    auth.dispose();
    assert.equal(dom.loginForm.listenerCount("submit"), 0);
    assert.equal(dom.logoutBtn.listenerCount("click"), 0);

    await dom.logoutBtn.dispatch("click");
    assert.equal(loggedOut, 0);
});
