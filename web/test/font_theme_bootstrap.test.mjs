import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { execFileSync, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

import {
    applyServerTheme,
} from "../js/app.js";
import {
    deriveThemeCssVars,
    resolveBootstrapRequest,
} from "../js/window_view.js";
import {
    buildXtermThemeFromPayload,
    createTerminalPane,
} from "../js/terminal.js";
import {
    createWsClient,
    encodeControlFrame,
} from "../js/ws.js";
import {
    resolveSpriteRequest,
} from "../js/icons.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const WEB_DIR = path.resolve(__dirname, "..");

const CATPPUCCIN_MOCHA = {
    name: "Catppuccin Mocha",
    is_dark: true,
    background: "#1e1e2e",
    foreground: "#cdd6f4",
    cursor: "#f5e0dc",
    cursor_text: "#1e1e2e",
    selection_bg: "#585b70",
    selection_fg: "#cdd6f4",
    palette: [
        "#45475a", "#f38ba8", "#a6e3a1", "#f9e2af",
        "#89b4fa", "#f5c2e7", "#94e2d5", "#bac2de",
        "#585b70", "#f38ba8", "#a6e3a1", "#f9e2af",
        "#89b4fa", "#f5c2e7", "#94e2d5", "#a6adc8",
    ],
};

const SOLARIZED_LIGHT = {
    name: "Solarized Light",
    is_dark: false,
    background: "#fdf6e3",
    foreground: "#657b83",
    cursor: "#586e75",
    cursor_text: "#fdf6e3",
    selection_bg: "#eee8d5",
    selection_fg: "#586e75",
    palette: [
        "#073642", "#dc322f", "#859900", "#b58900",
        "#268bd2", "#d33682", "#2aa198", "#eee8d5",
        "#002b36", "#cb4b16", "#586e75", "#657b83",
        "#839496", "#6c71c4", "#93a1a1", "#fdf6e3",
    ],
};

function createFakeDoc() {
    const props = new Map();
    const metaTheme = { id: "theme-color-meta", content: "#0d1117" };
    const metaScheme = { content: "dark" };
    return {
        props,
        metaTheme,
        metaScheme,
        documentElement: {
            dataset: { theme: "dark" },
            style: {
                setProperty(k, v) {
                    props.set(k, v);
                },
                getPropertyValue(k) {
                    return props.get(k) || "";
                },
            },
        },
        getElementById(id) {
            return id === "theme-color-meta" ? metaTheme : null;
        },
        querySelector(sel) {
            return sel === 'meta[name="color-scheme"]' ? metaScheme : null;
        },
    };
}

function createFakeElement() {
    return {
        clientWidth: 800,
        clientHeight: 600,
        style: {},
        classList: {
            toggle() {},
            add() {},
            remove() {},
        },
        getBoundingClientRect() {
            return { width: 800, height: 600 };
        },
        addEventListener() {},
        removeEventListener() {},
        replaceChildren() {},
        contains() {
            return false;
        },
    };
}

class FakeTerminal {
    constructor(opts) {
        this.options = { ...opts };
        this.cols = opts.cols || 80;
        this.rows = opts.rows || 25;
        this.refreshes = 0;
        this.parser = {
            registerCsiHandler: () => ({ dispose() {} }),
            registerOscHandler: () => ({ dispose() {} }),
            registerDcsHandler: () => ({ dispose() {} }),
        };
        this._core = {
            _charSizeService: { measure() {} },
            _renderService: {
                dimensions: { css: { cell: { width: 8, height: 16 } } },
                clear() {},
            },
        };
    }
    loadAddon() {}
    open() {}
    onData() {
        return { dispose() {} };
    }
    onBinary() {
        return { dispose() {} };
    }
    onSelectionChange() {
        return { dispose() {} };
    }
    refresh() {
        this.refreshes += 1;
    }
    write(_d, cb) {
        cb?.();
    }
    resize(c, r) {
        this.cols = c;
        this.rows = r;
    }
    reset() {}
    focus() {}
    dispose() {}
    hasSelection() {
        return false;
    }
    getSelection() {
        return "";
    }
    clearSelection() {}
}

class FakeFitAddon {}

class MockWebSocket {
    static OPEN = 1;
    static instances = [];
    constructor(url, protocols) {
        this.url = url;
        this.protocols = protocols;
        this.binaryType = "arraybuffer";
        this.readyState = 0;
        this.sent = [];
        this.listeners = new Map();
        MockWebSocket.instances.push(this);
    }
    addEventListener(type, fn) {
        if (!this.listeners.has(type)) {
            this.listeners.set(type, []);
        }
        this.listeners.get(type).push(fn);
    }
    emit(type, ev = {}) {
        for (const fn of this.listeners.get(type) || []) {
            fn(ev);
        }
    }
    open() {
        this.readyState = 1;
        this.emit("open");
    }
    close(code = 1006, reason = "") {
        this.readyState = 3;
        this.emit("close", { code, reason });
    }
    send(data) {
        this.sent.push(data);
    }
}

async function flushMicrotasks(n = 8) {
    for (let i = 0; i < n; i += 1) {
        await Promise.resolve();
    }
}

// ---------------------------------------------------------------------------
// 1. Embedded JetBrains Mono Powerline font tests
// ---------------------------------------------------------------------------

test("web/index.html embeds JetBrains Mono Regular & Bold WOFF2 with Powerline glyphs", () => {
    const html = fs.readFileSync(path.join(WEB_DIR, "index.html"), "utf8");
    const styleMatch = html.match(/<style\s+id="dorat-embedded-fonts">([\s\S]*?)<\/style>/);
    assert.ok(styleMatch, 'web/index.html must include <style id="dorat-embedded-fonts">');

    const faces = [...styleMatch[1].matchAll(/@font-face\s*\{([\s\S]*?)\}/g)].map((m) => m[1]);
    assert.equal(faces.length, 2, "must embed Regular (400) and Bold (700) @font-face rules");

    const weights = new Set();
    const woff2Payloads = [];
    for (const face of faces) {
        assert.match(face, /font-family:\s*"JetBrains Mono"/);
        assert.match(face, /font-display:\s*block/);
        const weightMatch = face.match(/font-weight:\s*(\d+)/);
        assert.ok(weightMatch, "@font-face must declare font-weight");
        weights.add(weightMatch[1]);
        const srcMatch = face.match(/url\("data:font\/woff2;base64,([A-Za-z0-9+/=]+)"\)\s*format\("woff2"\)/);
        assert.ok(srcMatch, "@font-face must embed base64 WOFF2 data URI");
        const raw = Buffer.from(srcMatch[1], "base64");
        assert.equal(raw.subarray(0, 4).toString("ascii"), "wOF2", "decoded font binary must have wOF2 signature");
        assert.ok(raw.byteLength > 20000, `embedded WOFF2 unexpectedly tiny: ${raw.byteLength}`);
        woff2Payloads.push({ weight: weightMatch[1], raw });
    }
    assert.deepEqual([...weights].sort(), ["400", "700"]);

    // Verify Powerline codepoints via Python fontTools when uv is available
    const hasUv = spawnSync("uv", ["--version"], { stdio: "ignore" }).status === 0;
    if (!hasUv) {
        return;
    }
    const pyScript = `
import io, sys, json
from fontTools.ttLib import TTFont
data = sys.stdin.buffer.read()
f = TTFont(io.BytesIO(data))
cmap = f.getBestCmap()
hmtx = f["hmtx"]
req = [0xE0A0, 0xE0A1, 0xE0A2, 0xE0A3, 0xE0B0, 0xE0B1, 0xE0B2, 0xE0B3, 0xE0B4, 0xE0B6, 0xE0B8, 0xE0BA, 0xE0BC, 0xE0BE, 0xE0C0, 0xE0C6, 0xE0C8, 0xE0CC, 0xE0CD, 0xE0CE, 0xE0D0, 0xE0D1, 0xE0D2, 0xE0D4]
missing = [hex(cp) for cp in req if cp not in cmap]
bad_adv = [(hex(cp), hmtx[cmap[cp]][0]) for cp in req if cp in cmap and hmtx[cmap[cp]][0] != 600]
box_missing = [hex(cp) for cp in range(0x2500, 0x25A0) if cp not in cmap]
print(json.dumps({"missing": missing, "bad_adv": bad_adv, "box_missing": box_missing}))
`;
    for (const { weight, raw } of woff2Payloads) {
        const out = execFileSync(
            "uv",
            ["run", "--no-project", "--with", "fonttools", "--with", "brotli", "python3", "-c", pyScript],
            { input: raw },
        ).toString("utf8");
        const parsed = JSON.parse(out);
        assert.deepEqual(parsed.missing, [], `weight ${weight} missing Powerline glyphs`);
        assert.deepEqual(parsed.bad_adv, [], `weight ${weight} Powerline advance width must be 600`);
        assert.deepEqual(parsed.box_missing, [], `weight ${weight} missing box-drawing glyphs`);
    }
});

test("terminal.js and style.css list JetBrains Mono first in monospace font stacks", () => {
    const css = fs.readFileSync(path.join(WEB_DIR, "style.css"), "utf8");
    const termJs = fs.readFileSync(path.join(WEB_DIR, "js/terminal.js"), "utf8");
    assert.match(termJs, /const FONT_FAMILY = '"JetBrains Mono",/);
    assert.match(termJs, /document\.fonts\?\.ready/);
    assert.match(css, /\.keypad-btn[\s\S]*?font-family:\s*"JetBrains Mono",/);
    assert.match(css, /\.settings-code-value[\s\S]*?font-family:\s*"JetBrains Mono",/);
});

// ---------------------------------------------------------------------------
// 2. Dark default & Dorat client theme sync tests
// ---------------------------------------------------------------------------

test("web/index.html defaults to data-theme=dark and web/style.css removes prefers-color-scheme override", () => {
    const html = fs.readFileSync(path.join(WEB_DIR, "index.html"), "utf8");
    const css = fs.readFileSync(path.join(WEB_DIR, "style.css"), "utf8");
    const appJs = [
        fs.readFileSync(path.join(WEB_DIR, "js/app.js"), "utf8"),
        fs.readFileSync(path.join(WEB_DIR, "js/remote_auth.js"), "utf8"),
        fs.readFileSync(path.join(WEB_DIR, "js/overlays.js"), "utf8"),
    ].join("\n");

    assert.match(html, /<html[^>]*data-theme="dark"/);
    assert.doesNotMatch(css, /@media\s*\(\s*prefers-color-scheme:\s*light\s*\)/);
    assert.match(css, /:root\[data-theme="light"\]/);
    assert.doesNotMatch(appJs, /prefers-color-scheme:\s*dark/);
});

test("applyServerTheme updates root dataset, CSS vars, meta tags, and terminal.js 16-color theme", () => {
    const doc = createFakeDoc();
    const pane = createTerminalPane({
        stageEl: createFakeElement(),
        mountEl: createFakeElement(),
        wsClient: { isConnected: () => false, sendPtyInput() {}, setFocus() {}, attachTab() {}, detachTab() {} },
        TerminalImpl: FakeTerminal,
        FitAddonImpl: FakeFitAddon,
    });
    pane.attachTab("tab-1", { isReconnect: true });
    assert.equal(pane.getFontFamily().startsWith('"JetBrains Mono"'), true);

    // Apply dark Catppuccin Mocha theme
    const darkRes = applyServerTheme(CATPPUCCIN_MOCHA, { doc, terminalPane: pane });
    assert.equal(darkRes.isDark, true);
    assert.equal(doc.documentElement.dataset.theme, "dark");
    assert.equal(doc.props.get("--bg"), "#1e1e2e");
    assert.equal(doc.props.get("--text"), "#cdd6f4");
    for (const prop of [
        "--bg", "--surface", "--surface-2", "--surface-hover",
        "--border", "--text", "--text-muted", "--login-glow", "--restore-bg",
    ]) {
        assert.ok(doc.props.get(prop), `expected CSS var ${prop} to be set`);
    }
    assert.equal(doc.metaTheme.content, "#1e1e2e");
    assert.equal(doc.metaScheme.content, "dark");

    const termDark = pane.getTerminal().options.theme;
    assert.equal(termDark.background, "#1e1e2e");
    assert.equal(termDark.foreground, "#cdd6f4");
    assert.equal(termDark.cursor, "#f5e0dc");
    assert.equal(termDark.cursorAccent, "#1e1e2e");
    assert.equal(termDark.selectionBackground, "#585b70");
    assert.equal(termDark.selectionForeground, "#cdd6f4");
    assert.equal(termDark.black, "#45475a");
    assert.equal(termDark.red, "#f38ba8");
    assert.equal(termDark.brightWhite, "#a6adc8");

    // Live switch to Solarized Light (e.g. via ThemeChanged control message)
    const lightRes = applyServerTheme(SOLARIZED_LIGHT, { doc, terminalPane: pane });
    assert.equal(lightRes.isDark, false);
    assert.equal(doc.documentElement.dataset.theme, "light");
    assert.equal(doc.props.get("--bg"), "#fdf6e3");
    assert.equal(doc.metaTheme.content, "#fdf6e3");
    assert.equal(doc.metaScheme.content, "light");

    const termLight = pane.getTerminal().options.theme;
    assert.equal(termLight.background, "#fdf6e3");
    assert.equal(termLight.foreground, "#657b83");
    assert.equal(termLight.blue, "#268bd2");
    assert.equal(termLight.brightBlack, "#002b36");

    // Switching tabs recreates Terminal while preserving authoritative server theme
    pane.attachTab("tab-2", { isReconnect: true });
    assert.equal(pane.getTerminal().options.theme.background, "#fdf6e3");

    // OS dark-mode toggle must NOT clobber active server theme
    pane.setDarkMode(true);
    assert.equal(pane.getTerminal().options.theme.background, "#fdf6e3");

    // Helper sanity checks
    assert.equal(deriveThemeCssVars(null), null);
    assert.equal(buildXtermThemeFromPayload({ background: "#111111" }).background, "#111111");
    pane.dispose();
});

// ---------------------------------------------------------------------------
// 3. Fixed URL bootstrap (`window.__DORAT_BOOTSTRAP__`) tests
// ---------------------------------------------------------------------------

test("resolveBootstrapRequest preserves same-origin cookies when bootstrap is absent and switches to Bearer + omit cross-origin", () => {
    const sameOrigin = resolveBootstrapRequest("/_remote/status", { method: "GET" }, null);
    assert.equal(sameOrigin.url, "/_remote/status");
    assert.equal(sameOrigin.init.credentials, "same-origin");
    assert.equal(sameOrigin.init.headers, undefined);

    let currentTok = "tok-initial";
    const boot = {
        apiBase: "https://tunnel-a.trycloudflare.com/",
        getSessionToken: () => currentTok,
    };

    const statusReq = resolveBootstrapRequest("/_remote/status", { method: "GET" }, boot);
    assert.equal(statusReq.url, "https://tunnel-a.trycloudflare.com/_remote/status");
    assert.equal(statusReq.init.credentials, "omit");
    assert.equal(statusReq.init.headers.Authorization, "Bearer tok-initial");
    assert.equal(statusReq.init.headers["X-Dorat-Bootstrap"], undefined);

    currentTok = null;
    const loginReq = resolveBootstrapRequest(
        "/_remote/login",
        { method: "POST", headers: { "Content-Type": "application/json" } },
        boot,
    );
    assert.equal(loginReq.url, "https://tunnel-a.trycloudflare.com/_remote/login");
    assert.equal(loginReq.init.credentials, "omit");
    assert.equal(loginReq.init.headers["X-Dorat-Bootstrap"], "1");
    assert.equal(loginReq.init.headers.Authorization, undefined);

    const uploadReq = resolveBootstrapRequest(
        "/_remote/upload",
        { method: "POST" },
        boot,
        { apiBaseOverride: "https://tunnel-b.tunnl.gg/", tokenOverride: "tok-rotated" },
    );
    assert.equal(uploadReq.url, "https://tunnel-b.tunnl.gg/_remote/upload");
    assert.equal(uploadReq.init.credentials, "omit");
    assert.equal(uploadReq.init.headers.Authorization, "Bearer tok-rotated");
});

test("createWsClient uses RFC 6455 subprotocol bearer auth and re-resolves dynamic endpoints on tunnel switch", async () => {
    MockWebSocket.instances = [];
    const endpoints = [
        {
            apiBase: "https://old-cf.trycloudflare.com",
            wsUrl: "wss://old-cf.trycloudflare.com/ws",
            sessionToken: "sess-1",
        },
        {
            apiBase: "https://new-host.tunnl.gg",
            wsUrl: "wss://new-host.tunnl.gg/ws",
            sessionToken: "sess-2",
        },
    ];
    let resolveCalls = 0;
    const endpointUpdates = [];
    const receivedControls = [];

    const client = createWsClient({
        WebSocketImpl: MockWebSocket,
        baseReconnectMs: 10,
        maxReconnectMs: 20,
        pingIntervalMs: 0,
        bootstrap: {
            apiBase: endpoints[0].apiBase,
            resolveEndpoint: async () => {
                const idx = Math.min(resolveCalls, endpoints.length - 1);
                resolveCalls += 1;
                return endpoints[idx];
            },
        },
        onEndpointChange(ep) {
            endpointUpdates.push(ep);
        },
        onControl(msg) {
            receivedControls.push(msg);
        },
    });

    client.connect();
    await flushMicrotasks();

    assert.equal(MockWebSocket.instances.length, 1);
    const sock1 = MockWebSocket.instances[0];
    assert.equal(sock1.url, "wss://old-cf.trycloudflare.com/ws");
    assert.deepEqual(sock1.protocols, ["dorat.v1", "dorat.token.sess-1"]);
    sock1.open();
    sock1.emit("message", {
        data: encodeControlFrame({
            type: "welcome",
            protocol_version: 1,
            vt_build_id: "test",
            server_version: "0.1.0",
            server_pid: 100,
            server_instance_id: "inst-1",
            theme: CATPPUCCIN_MOCHA,
        }),
    });
    sock1.emit("message", {
        data: encodeControlFrame({
            type: "theme_changed",
            theme: SOLARIZED_LIGHT,
        }),
    });
    await flushMicrotasks();

    assert.equal(receivedControls[0].type, "welcome");
    assert.equal(receivedControls[0].theme.name, "Catppuccin Mocha");
    assert.equal(receivedControls[1].type, "theme_changed");
    assert.equal(receivedControls[1].theme.name, "Solarized Light");

    // Simulate Cloudflare tunnel drop -> auto-reconnect resolves new tunnl.gg WSS + token
    sock1.close(1006, "tunnel dropped");
    await new Promise((r) => setTimeout(r, 45));
    await flushMicrotasks();

    assert.equal(resolveCalls, 2);
    assert.equal(MockWebSocket.instances.length, 2);
    const sock2 = MockWebSocket.instances[1];
    assert.equal(sock2.url, "wss://new-host.tunnl.gg/ws");
    assert.deepEqual(sock2.protocols, ["dorat.v1", "dorat.token.sess-2"]);
    assert.equal(endpointUpdates.length, 2);
    assert.equal(endpointUpdates[1].apiBase, "https://new-host.tunnl.gg");

    client.disconnect();
});

test("resolveSpriteRequest and app.js sync bootstrap credentials and cross-origin sprite URLs", () => {
    // Same-origin mode remains unchanged
    assert.deepEqual(resolveSpriteRequest("./ui-icons-sprite.svg", null), {
        url: "./ui-icons-sprite.svg",
        credentials: "same-origin",
    });

    // Cross-origin bootstrap mode resolves relative ./ sprites against apiBase with omit
    assert.deepEqual(
        resolveSpriteRequest("./ui-icons-sprite.svg", { apiBase: "https://tunnel.example.com/" }),
        {
            url: "https://tunnel.example.com/ui-icons-sprite.svg",
            credentials: "omit",
        },
    );
    assert.deepEqual(
        resolveSpriteRequest("./icons-sprite.svg", { apiBase: "https://tunnel.example.com" }),
        {
            url: "https://tunnel.example.com/icons-sprite.svg",
            credentials: "omit",
        },
    );
    assert.deepEqual(
        resolveSpriteRequest("https://other.example/x.svg", { apiBase: "https://tunnel.example.com" }),
        {
            url: "https://other.example/x.svg",
            credentials: "same-origin",
        },
    );

    const appJs = [
        fs.readFileSync(path.join(WEB_DIR, "js/app.js"), "utf8"),
        fs.readFileSync(path.join(WEB_DIR, "js/remote_auth.js"), "utf8"),
        fs.readFileSync(path.join(WEB_DIR, "js/overlays.js"), "utf8"),
    ].join("\n");
    assert.match(appJs, /boot\.setPassword\?\.\(password\)|typeof boot\.setPassword === "function"/);
    assert.match(appJs, /boot\.clearCredentials\(\)/);
    assert.match(appJs, /onAuthLost\(info\)\s*\{\s*clearBootstrapCredentials\(\);/);
    assert.match(appJs, /async function postLogout\(\)[\s\S]*?clearBootstrapCredentials\(\);/);
});

test("web font zoom preserves non-default persisted dorat_web_font_size across A+/A-", async () => {
    const { createWindowView } = await import("../js/window_view.js");
    const windowView = createWindowView({ fontSize: 20 });
    assert.equal(windowView.getState().fontSize, 20);
    const inc = windowView.dispatch({ type: "adjust_font_size", delta: 1 });
    assert.equal(inc.state.fontSize, 21);
    assert.deepEqual(inc.effects, [{ type: "set_terminal_font_size", fontSize: 21 }]);
    const dec = windowView.dispatch({ type: "adjust_font_size", delta: -1 });
    assert.equal(dec.state.fontSize, 20);

    const appJs = [
        fs.readFileSync(path.join(WEB_DIR, "js/app.js"), "utf8"),
        fs.readFileSync(path.join(WEB_DIR, "js/remote_auth.js"), "utf8"),
        fs.readFileSync(path.join(WEB_DIR, "js/overlays.js"), "utf8"),
    ].join("\n");
    assert.match(appJs, /dorat_web_font_size/);
    assert.match(appJs, /createWindowView\(\{\s*fontSize:/);
    assert.doesNotMatch(appJs, /createWindowView\(\{\s*fontSize:\s*DEFAULT_WEB_FONT_SIZE\s*\}\)/);
    assert.match(
        appJs,
        /terminalPane\s*=\s*createTerminalPane\([\s\S]*?windowView\.dispatch\(\{\s*type:\s*"set_font_size",\s*size:\s*terminalPane\.getFontSize\(\)\s*\}\)/,
    );
});
