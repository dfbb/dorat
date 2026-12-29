import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { deflateRawSync } from "node:zlib";

import { Terminal } from "../vendor/xterm.mjs";
import {
    installAutoReplySuppressors,
    isOscColorQuery,
    createTerminalPane,
} from "../js/terminal.js";
import { applyStickyModifiers, nextModifierMode } from "../js/keypad.js";
import {
    PROTOCOL_VERSION,
    MAX_FRAME_LEN,
    MAX_WIRE_BATCH_FRAMES,
    TAG_CONTROL_JSON,
    TAG_PTY_INPUT,
    TAG_PTY_OUTPUT,
    TAG_PTY_RESIZE_EVENT,
    TAG_SNAPSHOT_CHUNK,
    TAG_FORMATTER_SYNC,
    TAG_COMPRESSED_DEFLATE,
    TAG_FRAME_BATCH,
    SNAPSHOT_PHASE,
    encodeWireFrame,
    decodeWireFrame,
    decodeWirePacket,
    decodeWirePacketSync,
    encodeControlFrame,
    encodePtyInputFrame,
    createWsClient,
} from "../js/ws.js";
import {
    createWindowView,
} from "../js/window_view.js";
import {
    SUPPORTED_LANGUAGES,
    TRANSLATIONS,
    resolveLanguage,
    setLanguage,
    getLanguage,
    t,
    applyDomTranslations,
} from "../js/i18n.js";

function writeSync(term, data) {
    return new Promise((resolve) => term.write(data, resolve));
}

function createMockParserTerminal() {
    const csiHandlers = [];
    const oscHandlers = new Map();
    const dcsHandlers = [];
    const written = [];

    function idKey(id) {
        return `${id.prefix ?? ""}|${id.intermediates ?? ""}|${id.final ?? ""}`;
    }

    const parser = {
        registerCsiHandler(id, cb) {
            const entry = { id, key: idKey(id), cb };
            csiHandlers.push(entry);
            return {
                dispose() {
                    const idx = csiHandlers.indexOf(entry);
                    if (idx !== -1) csiHandlers.splice(idx, 1);
                },
            };
        },
        registerOscHandler(oscId, cb) {
            if (!oscHandlers.has(oscId)) {
                oscHandlers.set(oscId, []);
            }
            const list = oscHandlers.get(oscId);
            list.push(cb);
            return {
                dispose() {
                    const idx = list.indexOf(cb);
                    if (idx !== -1) list.splice(idx, 1);
                },
            };
        },
        registerDcsHandler(id, cb) {
            const entry = { id, key: idKey(id), cb };
            dcsHandlers.push(entry);
            return {
                dispose() {
                    const idx = dcsHandlers.indexOf(entry);
                    if (idx !== -1) dcsHandlers.splice(idx, 1);
                },
            };
        },
    };

    return {
        parser,
        written,
        write(data) {
            written.push(data);
        },
        dispatchCsi(id, params = []) {
            const key = idKey(id);
            const matched = csiHandlers.filter((h) => h.key === key);
            // xterm.js invokes handlers in LIFO order; returning true stops propagation
            for (let i = matched.length - 1; i >= 0; i--) {
                if (matched[i].cb(params) === true) {
                    return true;
                }
            }
            return false;
        },
        dispatchOsc(oscId, payload) {
            const list = oscHandlers.get(oscId) ?? [];
            for (let i = list.length - 1; i >= 0; i--) {
                if (list[i](payload) === true) {
                    return true;
                }
            }
            return false;
        },
        dispatchDcs(id, data = "", params = []) {
            const key = idKey(id);
            const matched = dcsHandlers.filter((h) => h.key === key);
            for (let i = matched.length - 1; i >= 0; i--) {
                if (matched[i].cb(data, params) === true) {
                    return true;
                }
            }
            return false;
        },
    };
}

test("real xterm.js emits auto-replies before installAutoReplySuppressors, and emits zero after", async () => {
    const probes = [
        "\x1b[c",         // DA1
        "\x1b[0c",        // DA1 with param
        "\x1b[>c",        // DA2
        "\x1b[>0c",       // DA2 with param
        "\x1b[=c",        // DA3
        "\x1b[5n",        // DSR status
        "\x1b[6n",        // CPR
        "\x1b[?6n",       // DECXCPR
        "\x1b[?996n",     // Color scheme query
        "\x1b[4$p",       // ANSI DECRQM
        "\x1b[?2004$p",   // DEC DECRQM
        "\x1b[>q",        // XTVERSION
        "\x1b[14t",       // XTWINOPS pixel size
        "\x1b[16t",       // XTWINOPS cell size
        "\x1b[18t",       // XTWINOPS text area chars
        "\x1b[19t",       // XTWINOPS screen chars
        "\x1b[?1004h",    // Focus reporting enable
        "\x1b[?2048h",    // In-band resize reporting enable
        "\x1b[?9001h",    // win32-input-mode enable
        "\x1bP$q\"q\x1b\\", // DECRQSS
        "\x1b]4;1;?\x07", // OSC 4 query
        "\x1b]10;?\x07",  // OSC 10 query
        "\x1b]11;?\x07",  // OSC 11 query
        "\x1b]12;?\x07",  // OSC 12 query
    ].join("");

    // Baseline: without suppressors, xterm.js DOES emit replies
    const unsuppressed = new Terminal({
        cols: 80,
        rows: 25,
        windowOptions: { getWinSizeChars: true, getWinSizePixels: true, getCellSizePixels: true },
    });
    const baselineReplies = [];
    unsuppressed.onData((d) => baselineReplies.push(d));
    await writeSync(unsuppressed, probes);
    assert.ok(baselineReplies.length >= 6, `expected baseline xterm.js replies, got ${baselineReplies.length}`);
    unsuppressed.dispose();

    // With suppressors installed: ZERO auto-replies emitted
    const suppressed = new Terminal({
        cols: 80,
        rows: 25,
        windowOptions: { getWinSizeChars: true, getWinSizePixels: true, getCellSizePixels: true },
    });
    const suppressedReplies = [];
    suppressed.onData((d) => suppressedReplies.push(d));
    const handle = installAutoReplySuppressors(suppressed);

    await writeSync(suppressed, probes);
    assert.deepEqual(suppressedReplies, []);
    assert.equal(suppressed._core.coreService.decPrivateModes.sendFocus, false);

    // Normal DECSET modes (e.g. ?2004h bracketed paste) still work!
    await writeSync(suppressed, "\x1b[?2004h");
    assert.equal(suppressed._core.coreService.decPrivateModes.bracketedPasteMode, true);

    // Combined DECSET ?1004;2004h blocks 1004 while preserving 2004
    await writeSync(suppressed, "\x1b[?2004l");
    assert.equal(suppressed._core.coreService.decPrivateModes.bracketedPasteMode, false);
    await writeSync(suppressed, "\x1b[?1004;2004h");
    await writeSync(suppressed, "");
    assert.equal(suppressed._core.coreService.decPrivateModes.sendFocus, false);
    assert.equal(suppressed._core.coreService.decPrivateModes.bracketedPasteMode, true);
    assert.deepEqual(suppressedReplies, []);

    // CRITICAL: User keystrokes including Ctrl+F3 (\x1b[1;5R) pass through 100% untouched!
    suppressed.input("\x1b[1;5R");
    suppressed.input("echo hi\r");
    assert.deepEqual(suppressedReplies, ["\x1b[1;5R", "echo hi\r"]);

    handle.dispose();
    suppressed.dispose();
});

test("parser handlers cover every CSI/OSC query and allow normal color sets & non-query XTWINOPS", () => {
    const mock = createMockParserTerminal();
    const handle = installAutoReplySuppressors(mock);

    // Swallowed CSI queries
    assert.equal(mock.dispatchCsi({ final: "c" }, [0]), true);
    assert.equal(mock.dispatchCsi({ prefix: ">", final: "c" }, [0]), true);
    assert.equal(mock.dispatchCsi({ prefix: "=", final: "c" }, [0]), true);
    assert.equal(mock.dispatchCsi({ final: "n" }, [5]), true);
    assert.equal(mock.dispatchCsi({ final: "n" }, [6]), true);
    assert.equal(mock.dispatchCsi({ prefix: "?", final: "n" }, [6]), true);
    assert.equal(mock.dispatchCsi({ prefix: "?", final: "n" }, [996]), true);
    assert.equal(mock.dispatchCsi({ intermediates: "$", final: "p" }, [4]), true);
    assert.equal(mock.dispatchCsi({ prefix: "?", intermediates: "$", final: "p" }, [2004]), true);
    assert.equal(mock.dispatchCsi({ prefix: ">", final: "q" }, [0]), true);

    // XTWINOPS: queries 14/16/18/19 swallowed; title stack 22/23 preserved
    for (const q of [14, 16, 18, 19]) {
        assert.equal(mock.dispatchCsi({ final: "t" }, [q]), true, `XTWINOPS ${q}t should be swallowed`);
    }
    assert.equal(mock.dispatchCsi({ final: "t" }, [22, 0]), false, "XTWINOPS 22t push title should pass through");
    assert.equal(mock.dispatchCsi({ final: "t" }, [23, 0]), false, "XTWINOPS 23t pop title should pass through");

    // DECSET ?1004h / ?2048h / ?9001h swallowed; ?1049h / ?2004h / ?25h preserved
    for (const m of [1004, 2048, 9001]) {
        assert.equal(mock.dispatchCsi({ prefix: "?", final: "h" }, [m]), true, `DECSET ?${m}h should be swallowed`);
    }
    for (const m of [25, 1000, 1006, 1049, 2004]) {
        assert.equal(mock.dispatchCsi({ prefix: "?", final: "h" }, [m]), false, `DECSET ?${m}h should pass through`);
    }

    // DECRQSS swallowed
    assert.equal(mock.dispatchDcs({ intermediates: "$", final: "q" }, '"q', []), true);

    // OSC 4/10/11/12 queries swallowed; normal color sets preserved
    for (const oscId of [4, 10, 11, 12]) {
        assert.equal(mock.dispatchOsc(oscId, "?"), true, `OSC ${oscId} "?" must be swallowed`);
        assert.equal(mock.dispatchOsc(oscId, "1;?"), true, `OSC ${oscId} "1;?" must be swallowed`);
        assert.equal(mock.dispatchOsc(oscId, "0;#000000;1;?"), true, `OSC ${oscId} mixed query must be swallowed`);
        assert.equal(mock.dispatchOsc(oscId, "rgb:ff/00/00;?"), true, `OSC ${oscId} trailing ";?" must be swallowed`);

        assert.equal(mock.dispatchOsc(oscId, "rgb:1e/1e/2e"), false, `OSC ${oscId} color set must pass through`);
        assert.equal(mock.dispatchOsc(oscId, "#1e1e2e"), false, `OSC ${oscId} hex set must pass through`);
        assert.equal(mock.dispatchOsc(oscId, "1;rgb:ff/55/55"), false, `OSC ${oscId} indexed set must pass through`);
        assert.equal(mock.dispatchOsc(oscId, "0;#112233;1;#445566"), false, `OSC ${oscId} multi set must pass through`);
    }

    assert.equal(isOscColorQuery("?"), true);
    assert.equal(isOscColorQuery("12;?"), true);
    assert.equal(isOscColorQuery("#abcdef"), false);

    // After dispose, handlers are removed
    handle.dispose();
    assert.equal(mock.dispatchCsi({ final: "c" }, [0]), false);
    assert.equal(mock.dispatchOsc(10, "?"), false);
});

test("binary WireFrame encode/decode matches crates/dorat-core/src/protocol.rs byte-for-byte", () => {
    // 0x01 ControlJson
    const hello = {
        type: "hello",
        protocol_version: PROTOCOL_VERSION,
        client_kind: "web",
        vt_build_id: "web-xterm",
        supports_snapshot: false,
    };
    const ctrlBytes = encodeControlFrame(hello);
    assert.equal(ctrlBytes[0], TAG_CONTROL_JSON);
    const decodedCtrl = decodeWireFrame(ctrlBytes);
    assert.equal(decodedCtrl.kind, "control");
    assert.deepEqual(decodedCtrl.message, hello);

    // 0x02 PtyInput (including Ctrl+F3 bytes and multi-byte UTF-8 tab_id)
    const tabId = "tab-α-1";
    const tabIdUtf8 = new TextEncoder().encode(tabId);
    const inputPayload = new TextEncoder().encode("\x1b[1;5R");
    const ptyInBytes = encodePtyInputFrame(tabId, inputPayload);
    assert.equal(ptyInBytes[0], TAG_PTY_INPUT);
    assert.equal(ptyInBytes[1], tabIdUtf8.length & 0xff);
    assert.equal(ptyInBytes[2], (tabIdUtf8.length >> 8) & 0xff);
    const decodedIn = decodeWireFrame(ptyInBytes);
    assert.equal(decodedIn.kind, "pty_input");
    assert.equal(decodedIn.tab_id, tabId);
    assert.deepEqual(Array.from(decodedIn.data), Array.from(inputPayload));

    // 0x03 PtyOutput (with u64 LE seq)
    const outPayload = new Uint8Array([0x1b, 0x5b, 0x33, 0x31, 0x6d, 0x68, 0x69]);
    const ptyOutBytes = encodeWireFrame({
        kind: "pty_output",
        tab_id: "t1",
        seq: 0x0000000102030405, // > 32-bit, <= MAX_SAFE_INTEGER
        data: outPayload,
    });
    assert.equal(ptyOutBytes[0], TAG_PTY_OUTPUT);
    // [0x03][len=2 LE: 0x02, 0x00]["t1": 0x74, 0x31][seq LE: 05 04 03 02 01 00 00 00][data...]
    assert.deepEqual(Array.from(ptyOutBytes.slice(0, 13)), [
        0x03, 0x02, 0x00, 0x74, 0x31,
        0x05, 0x04, 0x03, 0x02, 0x01, 0x00, 0x00, 0x00,
    ]);
    const decodedOut = decodeWireFrame(ptyOutBytes);
    assert.equal(decodedOut.kind, "pty_output");
    assert.equal(decodedOut.tab_id, "t1");
    assert.equal(decodedOut.seq, 0x0000000102030405);
    assert.deepEqual(Array.from(decodedOut.data), Array.from(outPayload));

    // 0x04 PtyResizeEvent (exact fixed fields, LE)
    const resizeBytes = encodeWireFrame({
        kind: "pty_resize",
        tab_id: "t1",
        seq: 42,
        cols: 120,
        rows: 40,
        cell_w_px: 16,
        cell_h_px: 32,
    });
    assert.equal(resizeBytes[0], TAG_PTY_RESIZE_EVENT);
    assert.equal(resizeBytes.length, 1 + 2 + 2 + 8 + 2 + 2 + 4 + 4);
    const decodedResize = decodeWireFrame(resizeBytes);
    assert.equal(decodedResize.kind, "pty_resize");
    assert.equal(decodedResize.tab_id, "t1");
    assert.equal(decodedResize.seq, 42);
    assert.equal(decodedResize.cols, 120);
    assert.equal(decodedResize.rows, 40);
    assert.equal(decodedResize.cell_w_px, 16);
    assert.equal(decodedResize.cell_h_px, 32);

    // Trailing bytes on PtyResizeEvent must be rejected (matches protocol.rs)
    const withTrailing = new Uint8Array(resizeBytes.length + 1);
    withTrailing.set(resizeBytes);
    withTrailing[resizeBytes.length] = 0xff;
    assert.throws(() => decodeWireFrame(withTrailing), /trailing/i);

    // 0x05 SnapshotChunk (full 64-bit BigInt sync_id & all 3 phases)
    for (const phase of [SNAPSHOT_PHASE.READY, SNAPSHOT_PHASE.HISTORY_RECORD, SNAPSHOT_PHASE.FINISH]) {
        const snapBytes = encodeWireFrame({
            kind: "snapshot_chunk",
            tab_id: "tab-9",
            sync_id: 0x0102030405060708n,
            snapshot_seq: 999,
            phase,
            data: new Uint8Array([1, 2, 3, 4]),
        });
        assert.equal(snapBytes[0], TAG_SNAPSHOT_CHUNK);
        const decodedSnap = decodeWireFrame(snapBytes);
        assert.equal(decodedSnap.kind, "snapshot_chunk");
        assert.equal(decodedSnap.tab_id, "tab-9");
        assert.equal(decodedSnap.sync_id, 0x0102030405060708n);
        assert.equal(decodedSnap.snapshot_seq, 999);
        assert.equal(decodedSnap.phase, phase);
        assert.deepEqual(Array.from(decodedSnap.data), [1, 2, 3, 4]);
    }

    // 0x06 FormatterSync
    const fmtData = new TextEncoder().encode("\x1b[2J\x1b[Hprompt$ ");
    const fmtBytes = encodeWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-1",
        sync_id: 7,
        seq: 1234,
        cols: 80,
        rows: 71,
        data: fmtData,
    });
    assert.equal(fmtBytes[0], TAG_FORMATTER_SYNC);
    const decodedFmt = decodeWireFrame(fmtBytes);
    assert.equal(decodedFmt.kind, "formatter_sync");
    assert.equal(decodedFmt.tab_id, "tab-1");
    assert.equal(decodedFmt.sync_id, 7);
    assert.equal(decodedFmt.seq, 1234);
    assert.equal(decodedFmt.cols, 80);
    assert.equal(decodedFmt.rows, 71);
    assert.deepEqual(Array.from(decodedFmt.data), Array.from(fmtData));
});

test("decodeWireFrame rejects empty, unknown tag, truncated, invalid phase, and invalid UTF-8 frames", () => {
    assert.throws(() => decodeWireFrame(new Uint8Array(0)), /empty/i);
    assert.throws(() => decodeWireFrame(new Uint8Array([0x7f])), /unknown/i);
    assert.throws(() => decodeWireFrame(new Uint8Array([TAG_PTY_INPUT, 0x05, 0x00, 0x61])), /truncated/i);
    assert.throws(() => decodeWireFrame(new Uint8Array([TAG_CONTROL_JSON, 0xff, 0xfe])), /utf-8|json/i);
    assert.throws(() => decodeWireFrame(new Uint8Array([
        TAG_SNAPSHOT_CHUNK, 0x01, 0x00, 0x61,
        0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
        9, // invalid phase
    ])), /phase/i);
    assert.equal(MAX_FRAME_LEN, 16 * 1024 * 1024);
});

test("createWsClient sends Web Hello, tracks isReconnect across auto-reconnects, and uses prefer_snapshot: false", async () => {
    const sockets = [];
    class FakeWebSocket {
        static OPEN = 1;
        static CLOSED = 3;
        constructor(url) {
            this.url = url;
            this.binaryType = "blob";
            this.readyState = 0;
            this.sent = [];
            this._listeners = new Map();
            sockets.push(this);
        }
        addEventListener(type, fn) {
            if (!this._listeners.has(type)) this._listeners.set(type, []);
            this._listeners.get(type).push(fn);
        }
        send(data) {
            this.sent.push(new Uint8Array(data));
        }
        close(code = 1000) {
            this.readyState = 3;
            this._emit("close", { code, reason: "" });
        }
        _emit(type, ev = {}) {
            for (const fn of this._listeners.get(type) ?? []) fn(ev);
        }
        open() {
            this.readyState = 1;
            this._emit("open", {});
        }
        receiveFrame(frame) {
            const bytes = encodeWireFrame(frame);
            this._emit("message", { data: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) });
        }
    }

    const welcomes = [];
    const client = createWsClient({
        url: "ws://127.0.0.1:31577/ws",
        WebSocketImpl: FakeWebSocket,
        baseReconnectMs: 10,
        maxReconnectMs: 20,
        pingIntervalMs: 60000,
        onWelcome(welcome, { isReconnect }) {
            welcomes.push({ welcome, isReconnect });
        },
    });

    client.connect();
    assert.equal(sockets.length, 1);
    const ws1 = sockets[0];
    assert.equal(ws1.binaryType, "arraybuffer");
    ws1.open();

    // First sent frame must be Hello { protocol_version: 1, vt_build_id: "web-xterm", client_kind: "web" }
    assert.equal(ws1.sent.length, 1);
    const helloFrame = decodeWireFrame(ws1.sent[0]);
    assert.equal(helloFrame.kind, "control");
    assert.equal(helloFrame.message.type, "hello");
    assert.equal(helloFrame.message.protocol_version, 1);
    assert.equal(helloFrame.message.vt_build_id, "web-xterm");
    assert.equal(helloFrame.message.client_kind, "web");
    assert.equal(helloFrame.message.supports_snapshot, false);

    // Server replies Welcome
    ws1.receiveFrame({
        kind: "control",
        message: { type: "welcome", protocol_version: 1, vt_build_id: "vt-1.1.0", client_id: 1 },
    });
    assert.equal(welcomes.length, 1);
    assert.equal(welcomes[0].isReconnect, false);

    // AttachTab must send prefer_snapshot: false
    client.attachTab("tab-1", { lastSeq: 12 });
    const attachFrame = decodeWireFrame(ws1.sent[1]);
    assert.equal(attachFrame.kind, "control");
    assert.deepEqual(attachFrame.message, {
        type: "attach_tab",
        tab_id: "tab-1",
        last_seq: 12,
        prefer_snapshot: false,
    });

    // Simulate network drop -> auto-reconnect -> second Welcome has isReconnect: true
    ws1.close(1006);
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(sockets.length, 2);
    const ws2 = sockets[1];
    ws2.open();
    ws2.receiveFrame({
        kind: "control",
        message: { type: "welcome", protocol_version: 1, vt_build_id: "vt-1.1.0", client_id: 2 },
    });
    assert.equal(welcomes.length, 2);
    assert.equal(welcomes[1].isReconnect, true);

    client.disconnect();
});

test("installAutoReplySuppressors persists across term.reset() and ESC c (RIS)", async () => {
    const term = new Terminal({ cols: 80, rows: 25 });
    const replies = [];
    term.onData((d) => replies.push(d));
    const handle = installAutoReplySuppressors(term);

    term.reset();
    await writeSync(term, "\x1bc\x1b[c\x1b[>c\x1b[6n\x1b[?1004h\x1b[?2004$p\x1bP$q\"q\x1b\\");
    assert.deepEqual(replies, []);

    term.input("\x1b[1;5R");
    assert.deepEqual(replies, ["\x1b[1;5R"]);

    handle.dispose();
    term.dispose();
});

test("createTerminalPane resizes on initial attach, skips resize on auto-reconnect, and resizes on manual Fit", () => {
    const calls = { attach: [], resize: [], focus: [], input: [] };
    const wsStub = {
        isConnected: () => true,
        attachTab(tabId, opts) {
            calls.attach.push({ tabId, ...opts });
        },
        detachTab() {},
        resizeTab(tabId, opts) {
            calls.resize.push({ tabId, ...opts });
        },
        setFocus(tabId, focused) {
            calls.focus.push({ tabId, focused });
        },
        sendPtyInput(tabId, data) {
            calls.input.push({ tabId, data });
        },
    };

    const stageEl = {
        clientWidth: 390,
        clientHeight: 700,
        getBoundingClientRect: () => ({ width: 390, height: 700 }),
    };
    const mountEl = { style: {} };

    class StubTerminal {
        constructor(opts) {
            this.cols = opts.cols;
            this.rows = opts.rows;
            this.options = { ...opts };
            this._core = { _renderService: { dimensions: { css: { cell: { width: 8, height: 16 } } } } };
            this.parser = {
                registerCsiHandler: () => ({ dispose() {} }),
                registerOscHandler: () => ({ dispose() {} }),
                registerDcsHandler: () => ({ dispose() {} }),
            };
            this.written = [];
            this._onData = null;
        }
        loadAddon() {}
        open() {}
        onData(cb) {
            this._onData = cb;
        }
        onBinary() {}
        resize(c, r) {
            this.cols = c;
            this.rows = r;
        }
        reset() {}
        write(data) {
            this.written.push(data);
        }
        focus() {}
        dispose() {}
    }

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient: wsStub,
        allowScale: true,
        TerminalImpl: StubTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });

    // 1. Initial manual attach -> AttachTab(preferSnapshot:false) + ResizeTab(reason:"web_initial_attach") 80x71
    pane.attachTab("tab-1", { isReconnect: false });
    assert.equal(calls.attach.length, 1);
    assert.deepEqual(calls.attach[0], { tabId: "tab-1", lastSeq: null, preferSnapshot: false });
    assert.equal(calls.resize.length, 1);
    assert.equal(calls.resize[0].tabId, "tab-1");
    assert.equal(calls.resize[0].cols, 80);
    assert.equal(calls.resize[0].rows, 71);
    assert.equal(calls.resize[0].reason, "web_initial_attach");

    // 2. Receive FormatterSync & contiguous PtyOutput (server has desktop size 160x45)
    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-1",
        sync_id: 1,
        seq: 100,
        cols: 160,
        rows: 45,
        data: new TextEncoder().encode("ready"),
    });
    pane.handleWireFrame({
        kind: "pty_output",
        tab_id: "tab-1",
        seq: 101,
        data: new TextEncoder().encode(" live"),
    });
    assert.deepEqual(pane.getAuthoritativeSize(), { cols: 160, rows: 45 });
    assert.match(mountEl.style.transform, /scale\(/);

    // 3. Auto-reconnect -> sends AttachTab with lastSeq=101 and MUST NOT send ResizeTab!
    pane.attachTab("tab-1", { isReconnect: true, authoritativeSize: { cols: 160, rows: 45 } });
    assert.equal(calls.attach.length, 2);
    assert.deepEqual(calls.attach[1], { tabId: "tab-1", lastSeq: 101, preferSnapshot: false });
    assert.equal(calls.resize.length, 1, "auto-reconnect must NOT send ResizeTab");

    // 4. Explicit manual Fit button -> sends ResizeTab(reason:"manual_fit")
    pane.fitNow();
    assert.equal(calls.resize.length, 2);
    assert.equal(calls.resize[1].reason, "manual_fit");
    assert.equal(calls.resize[1].cols, 80);
    assert.equal(calls.resize[1].rows, 71);

    pane.dispose();
});

test("keypad sticky modifiers transform Ctrl/Alt inputs and toggle once/lock/off", () => {
    assert.equal(nextModifierMode("off", false), "once");
    assert.equal(nextModifierMode("once", false), "off");
    assert.equal(nextModifierMode("once", true), "lock");
    assert.equal(nextModifierMode("lock", false), "off");

    const ctrlC = applyStickyModifiers("c", { ctrl: "once", alt: "off" });
    assert.equal(ctrlC.output, "\x03");
    assert.deepEqual(ctrlC.nextState, { ctrl: "off", alt: "off" });

    const lockedCtrl = applyStickyModifiers("d", { ctrl: "lock", alt: "off" });
    assert.equal(lockedCtrl.output, "\x04");
    assert.deepEqual(lockedCtrl.nextState, { ctrl: "lock", alt: "off" });

    // Multi-char escape sequences like Ctrl+F3 pass through unaltered
    const passthrough = applyStickyModifiers("\x1b[1;5R", { ctrl: "off", alt: "off" });
    assert.equal(passthrough.output, "\x1b[1;5R");
});

test("compound DECSET ?1049;1004h applies alt-screen synchronously without reordering subsequent output", async () => {
    const term = new Terminal({ cols: 80, rows: 25 });
    const replies = [];
    term.onData((d) => replies.push(d));
    const handle = installAutoReplySuppressors(term);

    await writeSync(term, "MAIN\r\n\x1b[?1049;1004hX\x1b[?1049l");

    const normalLines = [];
    for (let i = 0; i < term.buffer.normal.length; i++) {
        const line = term.buffer.normal.getLine(i)?.translateToString(true) ?? "";
        if (line.length > 0) {
            normalLines.push(line);
        }
    }
    const normalText = normalLines.join("\n");
    assert.ok(normalText.includes("MAIN"), `expected MAIN on normal screen, got: ${normalText}`);
    assert.ok(
        !normalText.includes("X"),
        `expected X to be written into alt screen (no CSI reordering), got normal screen: ${normalText}`,
    );
    assert.equal(term.buffer.active.type, "normal");
    assert.equal(term._core.coreService.decPrivateModes.sendFocus, false);
    assert.deepEqual(replies, []);

    handle.dispose();
    term.dispose();
});

test("createTerminalPane.paste respects ?2004h bracketed paste, strips ESC[201~ injection, and bypasses sticky Ctrl/Alt", async () => {
    const sentInputs = [];
    const wsStub = {
        isConnected: () => true,
        attachTab() {},
        detachTab() {},
        resizeTab() {},
        setFocus() {},
        sendPtyInput(tabId, data) {
            sentInputs.push({ tabId, data });
        },
    };
    const stageEl = {
        clientWidth: 800,
        clientHeight: 600,
        getBoundingClientRect: () => ({ width: 800, height: 600 }),
    };
    const mountEl = { style: {} };

    let createdTerminal = null;
    class HeadlessXterm extends Terminal {
        constructor(opts) {
            super(opts);
            createdTerminal = this;
        }
        open() {
            // Headless Node test: skip DOM mounting while keeping real xterm.js parser & modes.
        }
    }

    let modState = { ctrl: "once", alt: "off" };
    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient: wsStub,
        TerminalImpl: HeadlessXterm,
        FitAddonImpl: class {
            activate() {}
            dispose() {}
        },
        onInputTransform(str) {
            const res = applyStickyModifiers(str, modState);
            modState = res.nextState;
            return res.output;
        },
    });

    pane.attachTab("tab-paste", { isReconnect: false });
    assert.ok(createdTerminal, "expected real xterm Terminal instance");

    // Enable bracketed paste (?2004h) via data-plane PtyOutput and wait for parser flush.
    pane.handleWireFrame({
        kind: "pty_output",
        tab_id: "tab-paste",
        seq: 1,
        data: new TextEncoder().encode("\x1b[?2004h"),
    });
    await writeSync(createdTerminal, "");
    assert.equal(createdTerminal._core.coreService.decPrivateModes.bracketedPasteMode, true);

    // 1. Multi-line paste while sticky Ctrl is active -> bracketed, LF->CR, sticky Ctrl untouched!
    pane.paste("line1\nline2");
    assert.equal(sentInputs.length, 1);
    assert.equal(sentInputs[0].tabId, "tab-paste");
    assert.equal(sentInputs[0].data, "\x1b[200~line1\rline2\x1b[201~");
    assert.deepEqual(modState, { ctrl: "once", alt: "off" });

    // 2. Injection attempt containing ESC[201~ (including nested reconstruction) is stripped.
    pane.paste("before\x1b[201~after\x1b[\x1b[201~201~end");
    assert.equal(sentInputs.length, 2);
    assert.equal(sentInputs[1].data, "\x1b[200~beforeafterend\x1b[201~");

    // 3. With ?2004l disabled and sticky Ctrl locked, paste("c") sends literal "c" (NOT Ctrl+C),
    // while normal sendInput("c") still applies sticky Ctrl -> \x03.
    pane.handleWireFrame({
        kind: "pty_output",
        tab_id: "tab-paste",
        seq: 2,
        data: new TextEncoder().encode("\x1b[?2004l"),
    });
    await writeSync(createdTerminal, "");
    modState = { ctrl: "lock", alt: "off" };
    pane.paste("c");
    assert.equal(sentInputs.length, 3);
    assert.equal(sentInputs[2].data, "c");
    assert.deepEqual(modState, { ctrl: "lock", alt: "off" });

    pane.sendInput("c");
    assert.equal(sentInputs.length, 4);
    assert.equal(sentInputs[3].data, "\x03");

    pane.dispose();
});

test("createTerminalPane.handleTabResized does not advance lastSeqByTab or drop PtyOutput on reconnect", () => {
    const calls = { attach: [], written: [] };
    const wsStub = {
        isConnected: () => true,
        attachTab(tabId, opts) {
            calls.attach.push({ tabId, ...opts });
        },
        detachTab() {},
        resizeTab() {},
        setFocus() {},
        sendPtyInput() {},
    };
    const stageEl = {
        clientWidth: 800,
        clientHeight: 600,
        getBoundingClientRect: () => ({ width: 800, height: 600 }),
    };
    const mountEl = { style: {} };

    class StubTerminal {
        constructor(opts) {
            this.cols = opts.cols;
            this.rows = opts.rows;
            this.options = { ...opts };
            this._core = { _renderService: { dimensions: { css: { cell: { width: 8, height: 16 } } } } };
            this.parser = {
                registerCsiHandler: () => ({ dispose() {} }),
                registerOscHandler: () => ({ dispose() {} }),
                registerDcsHandler: () => ({ dispose() {} }),
            };
        }
        loadAddon() {}
        open() {}
        onData() {}
        onBinary() {}
        resize(c, r) {
            this.cols = c;
            this.rows = r;
        }
        reset() {}
        write(data) {
            calls.written.push(new TextDecoder().decode(data));
        }
        focus() {}
        dispose() {}
    }

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient: wsStub,
        TerminalImpl: StubTerminal,
        FitAddonImpl: class {
            activate() {}
            dispose() {}
        },
    });

    pane.attachTab("tab-1", { isReconnect: false });
    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-1",
        sync_id: 1,
        seq: 100,
        cols: 80,
        rows: 25,
        data: new TextEncoder().encode("init"),
    });

    // Control-plane TabResized arrives at seq=103 before reconnect AttachTab:
    // MUST NOT advance lastSeqByTab and MUST NOT resize attached terminal out-of-band!
    pane.handleTabResized({ tab_id: "tab-1", cols: 120, rows: 40, seq: 103 });
    assert.deepEqual(pane.getAuthoritativeSize(), { cols: 80, rows: 25 });

    // Reconnect AttachTab MUST still carry lastSeq=100 (NOT 103!)
    pane.attachTab("tab-1", { isReconnect: true, authoritativeSize: { cols: 120, rows: 40 } });
    assert.equal(calls.attach[1].lastSeq, 100);
    assert.deepEqual(pane.getAuthoritativeSize(), { cols: 80, rows: 25 });

    // Subsequent PtyOutput 101..102 must NOT be dropped, and ordered PtyResizeEvent 103 resizes afterwards!
    pane.handleWireFrame({
        kind: "pty_output",
        tab_id: "tab-1",
        seq: 101,
        data: new TextEncoder().encode("AAA"),
    });
    pane.handleWireFrame({
        kind: "pty_output",
        tab_id: "tab-1",
        seq: 102,
        data: new TextEncoder().encode("BBB"),
    });
    pane.handleWireFrame({
        kind: "pty_resize",
        tab_id: "tab-1",
        seq: 103,
        cols: 120,
        rows: 40,
        cell_w_px: 8,
        cell_h_px: 16,
    });
    assert.deepEqual(calls.written, ["init", "AAA", "BBB"]);
    assert.deepEqual(pane.getAuthoritativeSize(), { cols: 120, rows: 40 });

    pane.dispose();
});

test("web/index.html is 100% offline with zero external CDN URLs, favicon, and icon-only workspace picker", () => {
    const dir = path.dirname(fileURLToPath(import.meta.url));
    const html = fs.readFileSync(path.join(dir, "..", "index.html"), "utf8");
    assert.doesNotMatch(html, /https?:\/\//i, "index.html must not reference external CDN URLs");
    assert.match(html, /href="\.\/vendor\/xterm\.css"/);
    assert.match(html, /href="\.\/style\.css"/);
    assert.match(html, /src="\.\/js\/app\.js"/);
    assert.match(html, /rel="icon"[^>]*href="\.\/favicon\.svg"/);
    assert.match(html, /src="\.\/favicon\.svg"[^>]*class="brand-icon"/);
    assert.match(html, /id="ws-picker-btn"/);
    assert.match(html, /id="ws-popover"/);
    assert.doesNotMatch(html, /id="ws-select"/);
    assert.doesNotMatch(html, /id="ws-color-dot"/);
    assert.doesNotMatch(html, /<script\s+src="\.\/js\/i18n\.js"/, "index.html must not add a non-module <script> tag for i18n.js");
});

function buildBatchPacketLe(encodedFrames) {
    let total = 1 + 2;
    for (const f of encodedFrames) {
        total += 4 + f.byteLength;
    }
    const out = new Uint8Array(total);
    const view = new DataView(out.buffer);
    let off = 0;
    out[off++] = TAG_FRAME_BATCH;
    view.setUint16(off, encodedFrames.length, true);
    off += 2;
    for (const f of encodedFrames) {
        view.setUint32(off, f.byteLength, true);
        off += 4;
        out.set(f, off);
        off += f.byteLength;
    }
    return out;
}

function buildCompressedPacketLe(rawPayload, declaredLen = rawPayload.byteLength) {
    const compressed = new Uint8Array(deflateRawSync(rawPayload));
    const out = new Uint8Array(1 + 4 + compressed.byteLength);
    const view = new DataView(out.buffer);
    out[0] = TAG_COMPRESSED_DEFLATE;
    view.setUint32(1, declaredLen, true);
    out.set(compressed, 5);
    return out;
}

test("0x81 batch wire packet decodes multiple frames in LE format and rejects malformed batches", async () => {
    assert.equal(TAG_COMPRESSED_DEFLATE, 0x80);
    assert.equal(TAG_FRAME_BATCH, 0x81);
    assert.equal(MAX_WIRE_BATCH_FRAMES, 128);

    const f1 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "t1",
        seq: 10,
        data: new TextEncoder().encode("hello "),
    });
    const f2 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "t1",
        seq: 11,
        data: new TextEncoder().encode("world"),
    });
    const f3 = encodeControlFrame({ type: "tab_attention", tab_id: "t1", attention: true });

    const batch = buildBatchPacketLe([f1, f2, f3]);
    const syncFrames = decodeWirePacketSync(batch);
    assert.equal(syncFrames.length, 3);
    assert.equal(syncFrames[0].kind, "pty_output");
    assert.equal(syncFrames[0].seq, 10);
    assert.equal(new TextDecoder().decode(syncFrames[0].data), "hello ");
    assert.equal(syncFrames[1].seq, 11);
    assert.equal(new TextDecoder().decode(syncFrames[1].data), "world");
    assert.equal(syncFrames[2].kind, "control");
    assert.equal(syncFrames[2].message.type, "tab_attention");

    const asyncFrames = await decodeWirePacket(batch);
    assert.equal(asyncFrames.length, 3);
    assert.equal(asyncFrames[1].seq, 11);

    // Reject count == 0
    assert.throws(() => decodeWirePacketSync(new Uint8Array([TAG_FRAME_BATCH, 0x00, 0x00])), /count|empty|batch/i);

    // Reject count > 128
    const tooMany = new Uint8Array([TAG_FRAME_BATCH, 129, 0x00]);
    assert.throws(() => decodeWirePacketSync(tooMany), /128|count|batch/i);

    // Reject truncated batch
    assert.throws(() => decodeWirePacketSync(batch.subarray(0, batch.byteLength - 2)), /truncated/i);

    // Reject trailing bytes
    const withTrailing = new Uint8Array(batch.byteLength + 1);
    withTrailing.set(batch);
    withTrailing[batch.byteLength] = 0x42;
    assert.throws(() => decodeWirePacketSync(withTrailing), /trailing/i);

    // Reject nested 0x81 inside 0x81
    const nestedBatch = buildBatchPacketLe([batch]);
    assert.throws(() => decodeWirePacketSync(nestedBatch), /nested/i);

    // Reject nested 0x80 inside 0x81
    const innerCompressed = buildCompressedPacketLe(f1);
    const batchWithCompressed = buildBatchPacketLe([innerCompressed]);
    assert.throws(() => decodeWirePacketSync(batchWithCompressed), /nested/i);
});

test("0x80 raw deflate wire packet decodes single frame and inner 0x81 batch and rejects zip-bombs / nested 0x80", async () => {
    const bigText = "dorat high-latency terminal output line\r\n".repeat(400);
    const f1 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "tab-z",
        seq: 1,
        data: new TextEncoder().encode(bigText),
    });
    const f2 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "tab-z",
        seq: 2,
        data: new TextEncoder().encode("tail"),
    });

    // Single compressed frame
    const compSingle = buildCompressedPacketLe(f1);
    assert.ok(compSingle.byteLength < f1.byteLength, "deflate-raw should shrink repetitive output");
    const decodedSingle = await decodeWirePacket(compSingle);
    assert.equal(decodedSingle.length, 1);
    assert.equal(decodedSingle[0].kind, "pty_output");
    assert.equal(decodedSingle[0].seq, 1);
    assert.equal(new TextDecoder().decode(decodedSingle[0].data), bigText);

    // Compressed 0x81 batch
    const batchBytes = buildBatchPacketLe([f1, f2]);
    const compBatch = buildCompressedPacketLe(batchBytes);
    const decodedBatch = await decodeWirePacket(compBatch);
    assert.equal(decodedBatch.length, 2);
    assert.equal(decodedBatch[0].seq, 1);
    assert.equal(decodedBatch[1].seq, 2);
    assert.equal(new TextDecoder().decode(decodedBatch[1].data), "tail");

    // Reject uncompressed_len == 0
    await assert.rejects(
        () => decodeWirePacket(new Uint8Array([TAG_COMPRESSED_DEFLATE, 0, 0, 0, 0, 0x03, 0x00])),
        /uncompressed|zero|length/i,
    );

    // Reject uncompressed_len > MAX_FRAME_LEN
    const overMax = new Uint8Array([TAG_COMPRESSED_DEFLATE, 0, 0, 0, 0, 0x03, 0x00]);
    new DataView(overMax.buffer).setUint32(1, MAX_FRAME_LEN + 1, true);
    await assert.rejects(() => decodeWirePacket(overMax), /MAX_FRAME_LEN|exceeds/i);

    // Zip-bomb guard: actual decompressed bytes (2 MiB) exceed declared length (64 bytes)
    const bombPayload = new Uint8Array(2 * 1024 * 1024).fill(0x41);
    const zipBomb = buildCompressedPacketLe(bombPayload, 64);
    await assert.rejects(() => decodeWirePacket(zipBomb), /exceed|length|mismatch/i);

    // Length mismatch when actual decompressed bytes < declared length
    const underLen = buildCompressedPacketLe(f2, f2.byteLength + 100);
    await assert.rejects(() => decodeWirePacket(underLen), /mismatch|length/i);

    // Reject nested 0x80 inside 0x80
    const nestedComp = buildCompressedPacketLe(compSingle);
    await assert.rejects(() => decodeWirePacket(nestedComp), /nested/i);
});

test("createWsClient advertises supports_compression and preserves exact arrival order across mixed 0x80 and raw frames", async () => {
    const sockets = [];
    class FakeWebSocket {
        static OPEN = 1;
        static CLOSED = 3;
        constructor(url) {
            this.url = url;
            this.binaryType = "blob";
            this.readyState = 0;
            this.sent = [];
            this._listeners = new Map();
            sockets.push(this);
        }
        addEventListener(type, fn) {
            if (!this._listeners.has(type)) this._listeners.set(type, []);
            this._listeners.get(type).push(fn);
        }
        send(data) {
            this.sent.push(new Uint8Array(data));
        }
        close(code = 1000, reason = "") {
            this.readyState = 3;
            this._emit("close", { code, reason });
        }
        _emit(type, ev = {}) {
            for (const fn of this._listeners.get(type) ?? []) fn(ev);
        }
        open() {
            this.readyState = 1;
            this._emit("open", {});
        }
        receiveRaw(bytes) {
            const ab = bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
            this._emit("message", { data: ab });
        }
    }

    const receivedSeqs = [];
    const errors = [];
    const client = createWsClient({
        url: "ws://127.0.0.1:31577/ws",
        WebSocketImpl: FakeWebSocket,
        pingIntervalMs: 60000,
        onFrame(frame) {
            receivedSeqs.push(frame.seq);
        },
        onError(err) {
            errors.push(err);
        },
    });

    client.connect();
    const ws = sockets[0];
    ws.open();

    // Verify supports_compression advertised in Hello
    const hello = decodeWireFrame(ws.sent[0]).message;
    assert.equal(hello.supports_compression, typeof globalThis.DecompressionStream === "function");

    // Packet 1: 0x80 compressed 0x81 batch [seq 1, seq 2] (large payload so inflate is async)
    const f1 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "tab-ord",
        seq: 1,
        data: new TextEncoder().encode("A".repeat(32768)),
    });
    const f2 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "tab-ord",
        seq: 2,
        data: new TextEncoder().encode("B".repeat(32768)),
    });
    const pkt1 = buildCompressedPacketLe(buildBatchPacketLe([f1, f2]));

    // Packet 2: tiny raw uncompressed PtyOutput [seq 3] arriving immediately in same tick!
    const pkt2 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "tab-ord",
        seq: 3,
        data: new TextEncoder().encode("c"),
    });

    // Packet 3: compressed single PtyOutput [seq 4]
    const pkt3 = buildCompressedPacketLe(
        encodeWireFrame({
            kind: "pty_output",
            tab_id: "tab-ord",
            seq: 4,
            data: new TextEncoder().encode("D".repeat(4096)),
        }),
    );

    // Packet 4: tiny raw uncompressed PtyOutput [seq 5]
    const pkt4 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "tab-ord",
        seq: 5,
        data: new TextEncoder().encode("e"),
    });

    ws.receiveRaw(pkt1);
    ws.receiveRaw(pkt2);
    ws.receiveRaw(pkt3);
    ws.receiveRaw(pkt4);

    // Wait for async decode chain to flush
    await new Promise((r) => setTimeout(r, 60));

    assert.deepEqual(errors, []);
    assert.deepEqual(
        receivedSeqs,
        [1, 2, 3, 4, 5],
        "small raw frames must NEVER overtake a preceding in-flight 0x80 compressed frame",
    );

    // Zip-bomb 0x80 triggers onError without wedging decodeChain for subsequent frames
    const bomb = buildCompressedPacketLe(new Uint8Array(512 * 1024).fill(0x5a), 32);
    const pkt6 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "tab-ord",
        seq: 6,
        data: new TextEncoder().encode("after-bomb"),
    });
    ws.receiveRaw(bomb);
    ws.receiveRaw(pkt6);
    await new Promise((r) => setTimeout(r, 50));
    assert.equal(errors.length, 1, "zip-bomb packet must report error via onError");
    assert.deepEqual(receivedSeqs, [1, 2, 3, 4, 5, 6], "decodeChain must recover after malformed 0x80 packet");

    // Stale in-flight 0x80 packet is discarded immediately on disconnect()
    const stalePkt = buildCompressedPacketLe(
        encodeWireFrame({
            kind: "pty_output",
            tab_id: "tab-ord",
            seq: 7,
            data: new TextEncoder().encode("S".repeat(32768)),
        }),
    );
    ws.receiveRaw(stalePkt);
    client.disconnect();
    await new Promise((r) => setTimeout(r, 40));
    assert.deepEqual(receivedSeqs, [1, 2, 3, 4, 5, 6], "stale 0x80 frame must be discarded after disconnect()");
});

test("server_shutting_down (snake_case) and WS Close 1008 wipe state, stop reconnect, and surface localized notices", async () => {
    // 1. Default Node module state stays "en" regardless of host locale
    assert.equal(getLanguage(), "en");
    assert.deepEqual(SUPPORTED_LANGUAGES, ["zh-CN", "zh-TW", "ja", "ko", "en", "fr", "de", "es", "ru"]);
    assert.equal(resolveLanguage(["zh-Hant-HK"]), "zh-TW");
    assert.equal(resolveLanguage(["zh-Hans-CN"]), "zh-CN");
    assert.equal(resolveLanguage(["zh"]), "zh-CN");
    assert.equal(resolveLanguage(["pt-BR", "ja-JP"]), "ja");
    assert.equal(resolveLanguage(["pt-BR"]), "en");

    // 2. Compressed server_shutting_down immediately followed by WS Close 1001 still delivers control and stops reconnect
    const sockets = [];
    class FakeWebSocket {
        static OPEN = 1;
        static CLOSED = 3;
        constructor(url) {
            this.url = url;
            this.binaryType = "blob";
            this.readyState = 0;
            this._listeners = new Map();
            sockets.push(this);
        }
        addEventListener(type, fn) {
            if (!this._listeners.has(type)) this._listeners.set(type, []);
            this._listeners.get(type).push(fn);
        }
        send() {}
        close(code = 1000, reason = "") {
            this.readyState = 3;
            this._emit("close", { code, reason });
        }
        _emit(type, ev = {}) {
            for (const fn of this._listeners.get(type) ?? []) fn(ev);
        }
        open() {
            this.readyState = 1;
            this._emit("open", {});
        }
        receiveRaw(bytes) {
            const ab = bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
            this._emit("message", { data: ab });
        }
    }

    const windowView = createWindowView();
    const state = windowView.getState();
    windowView.dispatch({ type: "start_session" });
    windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [{ id: "ws-1", name: "Work", tab_ids: ["t1"] }],
        tabs: [{ id: "t1", workspace_id: "ws-1", title: "zsh" }],
        active_workspace_id: "ws-1",
    });

    let terminalResetCount = 0;
    const shutdownMessages = [];
    const authLostEvents = [];

    const client = createWsClient({
        url: "ws://127.0.0.1:31577/ws",
        WebSocketImpl: FakeWebSocket,
        baseReconnectMs: 10,
        maxReconnectMs: 20,
        pingIntervalMs: 60000,
        onControl(msg) {
            if (msg?.type === "server_shutting_down") {
                const { effects } = windowView.handleServerMessage(msg);
                for (const fx of effects) {
                    if (fx.type === "disconnect_ws") client.disconnect();
                    if (fx.type === "reset_terminal") terminalResetCount += 1;
                    if (fx.type === "show_login") shutdownMessages.push(fx.message);
                }
            }
        },
        onAuthLost(info) {
            authLostEvents.push(info);
        },
    });

    client.connect();
    const ws1 = sockets[0];
    ws1.open();

    // Send 0x80-compressed server_shutting_down ("remote_disabled") immediately followed by close(1001)
    const shutFrame = encodeControlFrame({ type: "server_shutting_down", reason: "remote_disabled" });
    ws1.receiveRaw(buildCompressedPacketLe(shutFrame));
    ws1.close(1001, "remote_disabled");

    await new Promise((r) => setTimeout(r, 50));

    assert.equal(sockets.length, 1, "must NOT auto-reconnect after server_shutting_down");
    assert.equal(client.getStatus(), "disconnected");
    assert.equal(state.workspaces.length, 0);
    assert.equal(state.tabsById.size, 0);
    assert.equal(state.viewedTabId, null);
    assert.equal(state.attachedTabId, null);
    assert.equal(terminalResetCount, 1);
    assert.deepEqual(shutdownMessages, [t("remote.disabled")]);
    assert.deepEqual(authLostEvents, []);

    // 3. WS Close 1008 passes { code: 1008 } to onAuthLost
    client.connect();
    const ws2 = sockets[1];
    ws2.open();
    ws2.close(1008, "password changed");
    await new Promise((r) => setTimeout(r, 40));

    assert.equal(sockets.length, 2, "must NOT auto-reconnect after WS Close 1008");
    assert.equal(authLostEvents.length, 1);
    assert.equal(authLostEvents[0].code, 1008);

    // 4. applyDomTranslations updates documentElement.lang and data-i18n* attributes
    const elText = { attrs: new Map([["data-i18n", "login.connect"]]), textContent: "", getAttribute(k) { return this.attrs.get(k); } };
    const elPh = { attrs: new Map([["data-i18n-placeholder", "login.password_placeholder"]]), setAttribute(k, v) { this.attrs.set(k, v); }, getAttribute(k) { return this.attrs.get(k); } };
    const mockRoot = {
        documentElement: { lang: "" },
        querySelectorAll(sel) {
            if (sel === "[data-i18n]") return [elText];
            if (sel === "[data-i18n-placeholder]") return [elPh];
            return [];
        },
    };
    setLanguage("en");
    applyDomTranslations(mockRoot);
    assert.equal(mockRoot.documentElement.lang, "en");
    assert.equal(elText.textContent, TRANSLATIONS.en["login.connect"]);
    assert.equal(elPh.attrs.get("placeholder"), TRANSLATIONS.en["login.password_placeholder"]);
});

test("DECSTR preserves bracketedPasteMode for both true and false", async () => {
    const term = new Terminal({ cols: 80, rows: 25 });
    const handle = installAutoReplySuppressors(term);

    // Case 1: bracketedPasteMode == true stays true across DECSTR (\x1b[!p).
    await writeSync(term, "\x1b[?2004h");
    assert.equal(term._core.coreService.decPrivateModes.bracketedPasteMode, true);
    await writeSync(term, "\x1b[!p");
    assert.equal(term._core.coreService.decPrivateModes.bracketedPasteMode, true);

    // Case 2: bracketedPasteMode == false stays false across DECSTR (\x1b[!p).
    await writeSync(term, "\x1b[?2004l");
    assert.equal(term._core.coreService.decPrivateModes.bracketedPasteMode, false);
    await writeSync(term, "\x1b[!p");
    assert.equal(term._core.coreService.decPrivateModes.bracketedPasteMode, false);

    // Case 3: synchronizedOutput (DEC 2026) stays true and false across DECSTR (\x1b[!p).
    await writeSync(term, "\x1b[?2026h");
    assert.equal(term._core.coreService.decPrivateModes.synchronizedOutput, true);
    await writeSync(term, "\x1b[!p");
    assert.equal(term._core.coreService.decPrivateModes.synchronizedOutput, true);
    await writeSync(term, "\x1b[?2026l");
    assert.equal(term._core.coreService.decPrivateModes.synchronizedOutput, false);
    await writeSync(term, "\x1b[!p");
    assert.equal(term._core.coreService.decPrivateModes.synchronizedOutput, false);

    handle.dispose();
    term.dispose();
});
