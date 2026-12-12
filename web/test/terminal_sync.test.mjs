import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { Terminal } from "../vendor/xterm.mjs";
import {
    MAX_PENDING_WRITE_BYTES,
    createTerminalPane,
} from "../js/terminal.js";
import {
    encodeWireFrame,
    createWsClient,
} from "../js/ws.js";
import {
    DEFAULT_WORKSPACE_ICON_ID,
    WORKSPACE_ICON_COUNT,
    WORKSPACE_ICONS,
    resolveWorkspaceIcon,
    normalizeWorkspaceIconId,
    isValidWorkspaceIcon,
    ensureIconSpriteLoaded,
    createWorkspaceIconSvg,
} from "../js/icons.js";

const enc = (str) => new TextEncoder().encode(str);
const dec = (bytes) => new TextDecoder().decode(bytes);

function makeStageAndMount(width = 800, height = 600) {
    const classes = new Set();
    const stageEl = {
        clientWidth: width,
        clientHeight: height,
        getBoundingClientRect: () => ({ width, height }),
        classList: {
            toggle(name, force) {
                if (force) classes.add(name);
                else classes.delete(name);
            },
            has(name) {
                return classes.has(name);
            },
        },
        _classes: classes,
    };
    const mountEl = {
        style: {},
        clearedCount: 0,
        replaceChildren() {
            this.clearedCount += 1;
        },
    };
    return { stageEl, mountEl };
}

function makeWsStub() {
    const calls = { attach: [], detach: [], resize: [], focus: [], input: [] };
    const wsClient = {
        isConnected: () => true,
        attachTab(tabId, opts) {
            calls.attach.push({ tabId, ...opts });
        },
        detachTab(tabId) {
            calls.detach.push(tabId);
        },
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
    return { wsClient, calls };
}

function createAsyncTerminalFactory() {
    const instances = [];
    const globalEvents = [];

    class AsyncStubTerminal {
        constructor(opts) {
            this.id = instances.length + 1;
            this.cols = opts.cols;
            this.rows = opts.rows;
            this.options = { ...opts };
            this._core = {
                _renderService: { dimensions: { css: { cell: { width: 8, height: 16 } } } },
            };
            this.parser = {
                registerCsiHandler: () => ({ dispose() {} }),
                registerOscHandler: () => ({ dispose() {} }),
                registerDcsHandler: () => ({ dispose() {} }),
            };
            this.events = [];
            this.pendingCallbacks = [];
            this.disposed = false;
            this.scrollToBottomCalls = 0;
            this.throwOnNextWrite = false;
            instances.push(this);
        }
        loadAddon() {}
        open() {}
        onData(cb) {
            this._onData = cb;
        }
        onBinary() {}
        write(data, cb) {
            if (this.throwOnNextWrite) {
                this.throwOnNextWrite = false;
                throw new Error("simulated xterm 50MB buffer overflow");
            }
            const text = typeof data === "string" ? data : dec(data);
            const entry = { termId: this.id, op: "write", text, bytes: data.byteLength ?? text.length };
            this.events.push(entry);
            globalEvents.push(entry);
            this.pendingCallbacks.push(() => {
                cb?.();
            });
        }
        flushNextWrite() {
            const next = this.pendingCallbacks.shift();
            if (next) {
                next();
            }
        }
        flushAllWrites() {
            while (this.pendingCallbacks.length > 0) {
                this.pendingCallbacks.shift()();
            }
        }
        resize(cols, rows) {
            this.cols = cols;
            this.rows = rows;
            const entry = { termId: this.id, op: "resize", cols, rows };
            this.events.push(entry);
            globalEvents.push(entry);
        }
        reset() {
            const entry = { termId: this.id, op: "reset" };
            this.events.push(entry);
            globalEvents.push(entry);
        }
        scrollToBottom() {
            this.scrollToBottomCalls += 1;
        }
        paste(text) {
            this._onData?.(text);
        }
        focus() {}
        dispose() {
            this.disposed = true;
            const entry = { termId: this.id, op: "dispose" };
            this.events.push(entry);
            globalEvents.push(entry);
        }
    }

    return { AsyncStubTerminal, instances, globalEvents };
}

test("all 64 Macintosh preset workspace icons are registered, unique, match icons-sprite.svg, and fallback to terminal", () => {
    assert.equal(DEFAULT_WORKSPACE_ICON_ID, "terminal");
    assert.equal(WORKSPACE_ICON_COUNT, 64);
    assert.equal(WORKSPACE_ICONS.length, 64);

    const expectedIds = [
        "terminal", "code", "git-branch", "bug", "wrench", "cpu", "package", "rocket",
        "server", "cloud", "database", "globe", "shield", "key", "docker", "radar",
        "robot", "sparkles", "brain", "chart-bar", "flask", "microscope", "magnet", "satellite",
        "folder", "document", "book", "notebook", "clipboard", "archive", "floppy", "search",
        "palette", "brush", "camera", "video", "music", "layers", "ruler", "wand",
        "chat", "mail", "bell", "users", "megaphone", "calendar", "clock", "inbox",
        "briefcase", "building", "cart", "coin", "mobile", "laptop", "gamepad", "map",
        "home", "star", "heart", "bolt", "flame", "leaf", "coffee", "compass",
    ];

    const seen = new Set();
    for (let i = 0; i < 64; i++) {
        const entry = WORKSPACE_ICONS[i];
        assert.equal(entry.index, i);
        assert.equal(entry.id, expectedIds[i]);
        assert.ok(typeof entry.label === "string" && entry.label.length > 0);
        assert.ok(typeof entry.category === "string" && entry.category.length > 0);
        assert.equal(seen.has(entry.id), false, `duplicate icon id ${entry.id}`);
        seen.add(entry.id);
        assert.equal(resolveWorkspaceIcon(entry.id), entry);
        assert.equal(normalizeWorkspaceIconId(entry.id), entry.id);
        assert.equal(isValidWorkspaceIcon(entry.id), true);
    }

    // Unknown / empty / non-string fall back to "terminal"
    for (const bad of ["", "   ", "does-not-exist", null, undefined, 123]) {
        assert.equal(resolveWorkspaceIcon(bad).id, "terminal");
        assert.equal(normalizeWorkspaceIconId(bad), "terminal");
        assert.equal(isValidWorkspaceIcon(bad), false);
    }

    // Verify exact 1:1 match with generated web/icons-sprite.svg symbols
    const dir = path.dirname(fileURLToPath(import.meta.url));
    const sprite = fs.readFileSync(path.join(dir, "..", "icons-sprite.svg"), "utf8");
    for (const id of expectedIds) {
        assert.match(sprite, new RegExp(`<symbol id="ws-icon-${id}"`), `missing symbol ws-icon-${id}`);
    }
});

test("createWorkspaceIconSvg and ensureIconSpriteLoaded inject non-display-none hidden SVG sprite and build <use> refs", async () => {
    const nodes = new Map();
    const makeEl = (tag, ns = null) => ({
        tag,
        ns,
        attrs: new Map(),
        style: {},
        children: [],
        innerHTML: "",
        id: "",
        setAttribute(k, v) {
            this.attrs.set(k, v);
            if (k === "id") this.id = v;
        },
        setAttributeNS(_ns, k, v) {
            this.attrs.set(k, v);
        },
        appendChild(child) {
            this.children.push(child);
            return child;
        },
    });

    const bodyChildren = [];
    const mockDoc = {
        body: {
            firstChild: null,
            insertBefore(node) {
                bodyChildren.unshift(node);
                if (node.id) nodes.set(node.id, node);
            },
        },
        getElementById(id) {
            return nodes.get(id) ?? null;
        },
        createElement(tag) {
            return makeEl(tag);
        },
        createElementNS(ns, tag) {
            return makeEl(tag, ns);
        },
    };

    let fetchCount = 0;
    const mockFetch = async () => {
        fetchCount += 1;
        return {
            ok: true,
            status: 200,
            text: async () => '<svg xmlns="http://www.w3.org/2000/svg"><symbol id="ws-icon-rocket"></symbol></svg>',
        };
    };

    const ok1 = await ensureIconSpriteLoaded({ doc: mockDoc, fetchImpl: mockFetch });
    const ok2 = await ensureIconSpriteLoaded({ doc: mockDoc, fetchImpl: mockFetch });
    assert.equal(ok1, true);
    assert.equal(ok2, true);
    assert.equal(fetchCount, 1, "sprite must only be fetched once");
    assert.equal(bodyChildren.length, 1);
    assert.notEqual(bodyChildren[0].style.display, "none", "sprite container must NEVER use display:none (breaks Safari gradients)");
    assert.equal(bodyChildren[0].style.width, "0");
    assert.equal(bodyChildren[0].style.height, "0");

    const rocketSvg = createWorkspaceIconSvg("rocket", 20, mockDoc);
    assert.equal(rocketSvg.attrs.get("class"), "ws-icon");
    assert.equal(rocketSvg.attrs.get("width"), "20");
    assert.equal(rocketSvg.attrs.get("height"), "20");
    assert.equal(rocketSvg.children[0].attrs.get("href"), "#ws-icon-rocket");

    const fallbackSvg = createWorkspaceIconSvg("nonexistent-icon", 24, mockDoc);
    assert.equal(fallbackSvg.attrs.get("width"), "24");
    assert.equal(fallbackSvg.children[0].attrs.get("href"), "#ws-icon-terminal");
});

test("strict FIFO async queue serializes terminal.write(batch, cb) and terminal.resize() and coalesces pending writes", () => {
    const { stageEl, mountEl } = makeStageAndMount(1200, 800);
    const { wsClient } = makeWsStub();
    const { AsyncStubTerminal, instances } = createAsyncTerminalFactory();

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient,
        allowScale: false,
        TerminalImpl: AsyncStubTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });

    pane.attachTab("tab-1", { isReconnect: false });
    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-1",
        sync_id: 1,
        seq: 10,
        cols: 80,
        rows: 25,
        data: enc("INIT"),
    });

    const term = instances.at(-1);
    assert.equal(term.events.length, 1);
    assert.equal(term.events[0].op, "write");
    assert.equal(term.events[0].text, "INIT");

    // While INIT write callback is still in flight, arrive:
    // seq 11 ("A"), seq 12 ("B") -> should coalesce into "AB" BEFORE resize!
    // seq 13 (PtyResizeEvent 120x40) -> MUST NOT run until "AB" finishes!
    // seq 14 ("C"), seq 15 ("D") -> should coalesce into "CD" AFTER resize!
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-1", seq: 11, data: enc("A") });
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-1", seq: 12, data: enc("B") });
    pane.handleWireFrame({
        kind: "pty_resize",
        tab_id: "tab-1",
        seq: 13,
        cols: 120,
        rows: 40,
        cell_w_px: 8,
        cell_h_px: 16,
    });
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-1", seq: 14, data: enc("C") });
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-1", seq: 15, data: enc("D") });

    // Resize MUST NOT have overtaken INIT!
    assert.equal(term.cols, 80);
    assert.equal(term.rows, 25);
    assert.deepEqual(term.events.map((e) => e.op), ["write"]);

    // Finish INIT -> coalesced "AB" starts; resize STILL must not have run!
    term.flushNextWrite();
    assert.equal(term.cols, 80);
    assert.equal(term.rows, 25);
    assert.deepEqual(
        term.events.map((e) => (e.op === "write" ? `write:${e.text}` : `resize:${e.cols}x${e.rows}`)),
        ["write:INIT", "write:AB"],
    );

    // Finish "AB" -> resize(120, 40) executes strictly BEFORE coalesced "CD" starts!
    term.flushNextWrite();
    assert.equal(term.cols, 120);
    assert.equal(term.rows, 40);
    assert.deepEqual(
        term.events.map((e) => (e.op === "write" ? `write:${e.text}` : `resize:${e.cols}x${e.rows}`)),
        ["write:INIT", "write:AB", "resize:120x40", "write:CD"],
    );

    // Finish "CD" -> pending bytes return to 0
    term.flushNextWrite();
    assert.equal(pane.getPendingWriteBytes(), 0);

    pane.dispose();
});

test("tab switch and formatter_sync dispose and recreate Terminal so Tab A _writeBuffer never bleeds into Tab B", () => {
    const { stageEl, mountEl } = makeStageAndMount(1200, 800);
    const { wsClient } = makeWsStub();
    const { AsyncStubTerminal, instances } = createAsyncTerminalFactory();

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient,
        allowScale: false,
        TerminalImpl: AsyncStubTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });

    // Attach Tab A and queue heavy async output
    pane.attachTab("tab-a", { isReconnect: false });
    const termA = instances.at(-1);
    const genBeforeSwitch = pane.getQueueGeneration();

    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-a", seq: 1, data: enc("TAB_A_INFLIGHT") });
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-a", seq: 2, data: enc("TAB_A_QUEUED") });
    assert.equal(termA.pendingCallbacks.length, 1);

    // Switch to Tab B while Tab A still has an in-flight write and queued chunks
    pane.attachTab("tab-b", { isReconnect: false });
    const termB = instances.at(-1);
    assert.notEqual(termB, termA, "tab switch must recreate a brand-new Terminal instance");
    assert.equal(termA.disposed, true, "Tab A Terminal instance must be disposed");
    assert.ok(pane.getQueueGeneration() > genBeforeSwitch, "queue generation must increment on tab switch");
    assert.equal(pane.getPendingWriteBytes(), 0);

    // Firing stale callback from disposed Tab A terminal MUST be ignored completely
    termA.flushAllWrites();
    assert.deepEqual(termB.events, [], "Tab A queued data must NEVER bleed into Tab B");

    // Now queue async output on Tab B, then receive formatter_sync -> recreates Terminal again!
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-b", seq: 1, data: enc("STALE_B_1") });
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-b", seq: 2, data: enc("STALE_B_2") });

    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-b",
        sync_id: 2,
        seq: 50,
        cols: 100,
        rows: 30,
        data: enc("FRESH_SYNC"),
    });

    const termB2 = instances.at(-1);
    assert.notEqual(termB2, termB, "formatter_sync must recreate Terminal instance");
    assert.equal(termB.disposed, true);
    assert.equal(termB2.cols, 100);
    assert.equal(termB2.rows, 30);

    // Firing stale callback from pre-sync termB must not leak STALE_B_2 into termB2
    termB.flushAllWrites();
    assert.deepEqual(
        termB2.events.map((e) => e.text),
        ["FRESH_SYNC"],
    );

    pane.dispose();
});

test("real xterm.js Terminal instance is recreated on tab switch with zero content bleed", async () => {
    const { stageEl, mountEl } = makeStageAndMount(1200, 800);
    const { wsClient } = makeWsStub();

    const created = [];
    class HeadlessXterm extends Terminal {
        constructor(opts) {
            super(opts);
            created.push(this);
        }
        open() {}
    }

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient,
        allowScale: false,
        TerminalImpl: HeadlessXterm,
        FitAddonImpl: class { activate() {} dispose() {} },
    });

    pane.attachTab("tab-a", { isReconnect: false });
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-a", seq: 1, data: enc("FROM_TAB_A_ONLY\r\n") });

    // Switch immediately to Tab B before xterm's async write timer drains Tab A
    pane.attachTab("tab-b", { isReconnect: false });
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-b", seq: 1, data: enc("TAB_B_CLEAN\r\n") });

    assert.equal(created.length, 2);
    const termB = created[1];
    await new Promise((resolve) => termB.write("", resolve));

    const lines = [];
    for (let i = 0; i < termB.buffer.active.length; i++) {
        const line = termB.buffer.active.getLine(i)?.translateToString(true) ?? "";
        if (line) lines.push(line);
    }
    const text = lines.join("\n");
    assert.ok(text.includes("TAB_B_CLEAN"), `expected TAB_B_CLEAN in Tab B, got: ${text}`);
    assert.ok(!text.includes("FROM_TAB_A_ONLY"), `Tab A output leaked into Tab B: ${text}`);

    pane.dispose();
});

test("bounded client write queue (8 MiB default) drops queue, clears lastSeqByTab, and requests resync on overflow", () => {
    assert.equal(MAX_PENDING_WRITE_BYTES, 8 * 1024 * 1024);

    const { stageEl, mountEl } = makeStageAndMount(1200, 800);
    const { wsClient, calls } = makeWsStub();
    const { AsyncStubTerminal, instances } = createAsyncTerminalFactory();

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient,
        allowScale: false,
        maxPendingWriteBytes: 1024,
        TerminalImpl: AsyncStubTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });

    pane.attachTab("tab-1", { isReconnect: false });
    assert.equal(calls.attach.length, 1);

    // First 600B write is accepted and stays in flight
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-1", seq: 1, data: new Uint8Array(600) });
    assert.equal(pane.getLastSeq("tab-1"), 1);
    assert.equal(pane.getPendingWriteBytes(), 600);
    const termBeforeOverflow = instances.at(-1);

    // Second 600B write pushes pending bytes to 1200 > 1024 -> overflow recovery!
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-1", seq: 2, data: new Uint8Array(600) });
    assert.equal(pane.getLastSeq("tab-1"), undefined, "lastSeqByTab must be cleared on overflow");
    assert.equal(pane.getPendingWriteBytes(), 0, "pending bytes must be reset after dropping queue");
    assert.equal(termBeforeOverflow.disposed, true, "overflow must recreate terminal to discard in-flight buffer");
    assert.equal(calls.attach.length, 2);
    assert.deepEqual(calls.attach[1], { tabId: "tab-1", lastSeq: null, preferSnapshot: false });

    pane.dispose();
});

test("seq gap on PtyOutput and PtyResizeEvent drops local tab state and immediately requests AttachTab(last_seq: null)", () => {
    const { stageEl, mountEl } = makeStageAndMount(1200, 800);
    const { wsClient, calls } = makeWsStub();
    const { AsyncStubTerminal } = createAsyncTerminalFactory();

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient,
        allowScale: false,
        TerminalImpl: AsyncStubTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });

    pane.attachTab("tab-1", { isReconnect: false });
    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-1",
        sync_id: 1,
        seq: 10,
        cols: 80,
        rows: 25,
        data: enc("base"),
    });
    assert.equal(pane.getLastSeq("tab-1"), 10);

    // Gap: seq 12 arrives when lastSeq is 10 -> triggers immediate resync!
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-1", seq: 12, data: enc("gap") });
    assert.equal(pane.getLastSeq("tab-1"), undefined);
    assert.equal(calls.attach.length, 2);
    assert.deepEqual(calls.attach[1], { tabId: "tab-1", lastSeq: null, preferSnapshot: false });

    // Stale in-flight seq 13 before formatter_sync must be ignored (no duplicate resync spam)
    pane.handleWireFrame({ kind: "pty_output", tab_id: "tab-1", seq: 13, data: enc("stale") });
    assert.equal(calls.attach.length, 2);

    // Server responds with FormatterSync(seq: 20) -> resync completes cleanly
    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-1",
        sync_id: 2,
        seq: 20,
        cols: 80,
        rows: 25,
        data: enc("recovered"),
    });
    assert.equal(pane.getLastSeq("tab-1"), 20);

    // Gap on PtyResizeEvent (seq 22 when lastSeq is 20) also triggers immediate resync!
    pane.handleWireFrame({
        kind: "pty_resize",
        tab_id: "tab-1",
        seq: 22,
        cols: 120,
        rows: 40,
        cell_w_px: 8,
        cell_h_px: 16,
    });
    assert.equal(pane.getLastSeq("tab-1"), undefined);
    assert.equal(calls.attach.length, 3);
    assert.deepEqual(calls.attach[2], { tabId: "tab-1", lastSeq: null, preferSnapshot: false });

    pane.dispose();
});

test("Welcome.server_instance_id or server_pid change wipes ALL lastSeqByTab, resets active terminal, and forces last_seq: null", () => {
    const { stageEl, mountEl } = makeStageAndMount(1200, 800);
    const { wsClient, calls } = makeWsStub();
    const { AsyncStubTerminal, instances } = createAsyncTerminalFactory();

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient,
        allowScale: false,
        TerminalImpl: AsyncStubTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });

    // Initial connection
    assert.deepEqual(
        pane.handleServerWelcome({ server_instance_id: "srv-uuid-1", server_pid: 4242 }),
        { serverChanged: false },
    );
    pane.attachTab("tab-1", { isReconnect: false });
    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-1",
        sync_id: 1,
        seq: 55,
        cols: 80,
        rows: 25,
        data: enc("hello"),
    });
    assert.equal(pane.getLastSeq("tab-1"), 55);

    // Reconnect to SAME server instance -> preserves lastSeqByTab
    assert.deepEqual(
        pane.handleServerWelcome({ server_instance_id: "srv-uuid-1", server_pid: 4242 }),
        { serverChanged: false },
    );
    assert.equal(pane.getLastSeq("tab-1"), 55);
    pane.attachTab("tab-1", { isReconnect: true });
    assert.equal(calls.attach.at(-1).lastSeq, 55);

    // Reconnect after server restart: NEW server_instance_id (even with same PID!)
    const termBeforeRestart = instances.at(-1);
    assert.deepEqual(
        pane.handleServerWelcome({ server_instance_id: "srv-uuid-2", server_pid: 4242 }),
        { serverChanged: true },
    );
    assert.equal(pane.getLastSeq("tab-1"), undefined, "all lastSeqByTab must be wiped on server_instance_id change");
    assert.equal(termBeforeRestart.disposed, true, "active terminal must be reset/recreated on server restart");

    // Subsequent reconnect attach MUST request lastSeq: null
    pane.attachTab("tab-1", { isReconnect: true });
    assert.deepEqual(calls.attach.at(-1), { tabId: "tab-1", lastSeq: null, preferSnapshot: false });

    // Legacy server restart (no server_instance_id, server_pid changes) also wipes lastSeqByTab
    pane.resetSessionState();
    assert.deepEqual(pane.handleServerWelcome({ server_pid: 1001 }), { serverChanged: false });
    pane.attachTab("tab-2", { isReconnect: false });
    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-2",
        sync_id: 1,
        seq: 7,
        cols: 80,
        rows: 25,
        data: enc("legacy"),
    });
    assert.equal(pane.getLastSeq("tab-2"), 7);
    assert.deepEqual(pane.handleServerWelcome({ server_pid: 2002 }), { serverChanged: true });
    assert.equal(pane.getLastSeq("tab-2"), undefined);

    pane.dispose();
});

test("ResyncRequired with empty or null tab_id invalidates ALL tabs and re-attaches active tab with last_seq: null", () => {
    const { stageEl, mountEl } = makeStageAndMount(1200, 800);
    const { wsClient, calls } = makeWsStub();
    const { AsyncStubTerminal, instances } = createAsyncTerminalFactory();

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient,
        allowScale: false,
        TerminalImpl: AsyncStubTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });

    pane.attachTab("tab-active", { isReconnect: false });
    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-active",
        sync_id: 1,
        seq: 30,
        cols: 80,
        rows: 25,
        data: enc("active"),
    });
    assert.equal(pane.getLastSeq("tab-active"), 30);

    // Empty string tab_id invalidates everything and re-attaches active tab with lastSeq: null
    const prevTerm = instances.at(-1);
    pane.handleResyncRequired({ tab_id: "", reason: "control_overflow" });
    assert.equal(pane.getLastSeq("tab-active"), undefined);
    assert.equal(prevTerm.disposed, true);
    assert.deepEqual(calls.attach.at(-1), { tabId: "tab-active", lastSeq: null, preferSnapshot: false });

    // Recover and test null tab_id too
    pane.handleWireFrame({
        kind: "formatter_sync",
        tab_id: "tab-active",
        sync_id: 2,
        seq: 40,
        cols: 80,
        rows: 25,
        data: enc("active2"),
    });
    assert.equal(pane.getLastSeq("tab-active"), 40);
    pane.handleResyncRequired({ tab_id: null, reason: "global_reset" });
    assert.equal(pane.getLastSeq("tab-active"), undefined);
    assert.deepEqual(calls.attach.at(-1), { tabId: "tab-active", lastSeq: null, preferSnapshot: false });

    pane.dispose();
});

test("desktop pane never scales below 80x25 while mobile pane scales cleanly, and sendInput/paste/setFontSize polish works", () => {
    // 1. Desktop narrow viewport (480x300 < 80x25 at 8x16)
    const desktopDom = makeStageAndMount(480, 300);
    const { wsClient } = makeWsStub();
    const { AsyncStubTerminal, instances } = createAsyncTerminalFactory();

    const transforms = [];
    const rafCallbacks = [];
    const origRaf = globalThis.requestAnimationFrame;
    const origCancelRaf = globalThis.cancelAnimationFrame;
    globalThis.requestAnimationFrame = (cb) => {
        rafCallbacks.push(cb);
        return rafCallbacks.length;
    };
    globalThis.cancelAnimationFrame = () => {};

    try {
        const desktopPane = createTerminalPane({
            stageEl: desktopDom.stageEl,
            mountEl: desktopDom.mountEl,
            wsClient,
            allowScale: false,
            onTransformChange: (tf) => transforms.push(tf),
            TerminalImpl: AsyncStubTerminal,
            FitAddonImpl: class { activate() {} dispose() {} },
        });

        desktopPane.attachTab("tab-desk", { isReconnect: false });
        assert.equal(desktopDom.mountEl.style.transform, "translate(0px, 0px)");
        assert.equal(desktopDom.stageEl._classes.has("is-desktop-scrollable"), true);
        assert.equal(desktopDom.stageEl._classes.has("is-mobile-scaled"), false);
        assert.equal(transforms.at(-1).scale, 1);

        // sendInput & paste call terminal.scrollToBottom()
        const term = instances.at(-1);
        desktopPane.sendInput("ls\r");
        assert.equal(term.scrollToBottomCalls, 1);
        desktopPane.paste("hello");
        assert.ok(term.scrollToBottomCalls >= 2);

        // setFontSize applies transform immediately AND schedules a requestAnimationFrame refresh
        const countBeforeFont = transforms.length;
        desktopPane.setFontSize(18);
        assert.equal(transforms.length, countBeforeFont + 1, "setFontSize must apply transform immediately");
        assert.equal(rafCallbacks.length, 1, "setFontSize must also schedule rAF transform refresh");
        rafCallbacks.shift()();
        assert.equal(transforms.length, countBeforeFont + 2, "rAF callback must re-apply viewport transform");

        desktopPane.dispose();
    } finally {
        globalThis.requestAnimationFrame = origRaf;
        globalThis.cancelAnimationFrame = origCancelRaf;
    }

    // 2. Mobile narrow viewport (390x700)
    const mobileDom = makeStageAndMount(390, 700);
    const mobilePane = createTerminalPane({
        stageEl: mobileDom.stageEl,
        mountEl: mobileDom.mountEl,
        wsClient,
        allowScale: true,
        TerminalImpl: AsyncStubTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });
    mobilePane.attachTab("tab-mob", { isReconnect: false });
    assert.match(mobileDom.mountEl.style.transform, /scale\(/);
    assert.equal(mobileDom.stageEl._classes.has("is-mobile-scaled"), true);
    mobilePane.dispose();
});

test("createWsClient serializes async Blob.arrayBuffer() decoding strictly in arrival order", async () => {
    let activeSocket = null;
    class FakeWebSocket {
        static OPEN = 1;
        static CLOSED = 3;
        constructor() {
            this.readyState = 1;
            this._listeners = new Map();
            activeSocket = this;
        }
        addEventListener(type, fn) {
            if (!this._listeners.has(type)) this._listeners.set(type, []);
            this._listeners.get(type).push(fn);
        }
        send() {}
        close() {
            this.readyState = 3;
        }
        emit(type, ev) {
            for (const fn of this._listeners.get(type) ?? []) fn(ev);
        }
    }

    const receivedSeqs = [];
    const client = createWsClient({
        url: "ws://127.0.0.1:31577/ws",
        WebSocketImpl: FakeWebSocket,
        pingIntervalMs: 60000,
        onFrame(frame) {
            receivedSeqs.push(frame.seq);
        },
    });

    client.connect();
    activeSocket.emit("open", {});

    const makeDelayedBlob = (seq, delayMs) => {
        const bytes = encodeWireFrame({
            kind: "pty_output",
            tab_id: "tab-1",
            seq,
            data: enc(`chunk-${seq}`),
        });
        const buf = bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
        return {
            arrayBuffer() {
                return new Promise((resolve) => setTimeout(() => resolve(buf), delayMs));
            },
        };
    };

    const raw4 = encodeWireFrame({
        kind: "pty_output",
        tab_id: "tab-1",
        seq: 4,
        data: enc("chunk-4"),
    });

    // Blob 1 resolves SLOWEST (40ms), Blob 2 FASTEST (5ms), Blob 3 medium (15ms),
    // and raw ArrayBuffer 4 arrives immediately while Blobs are pending!
    activeSocket.emit("message", { data: makeDelayedBlob(1, 40) });
    activeSocket.emit("message", { data: makeDelayedBlob(2, 5) });
    activeSocket.emit("message", { data: makeDelayedBlob(3, 15) });
    activeSocket.emit("message", { data: raw4.buffer.slice(raw4.byteOffset, raw4.byteOffset + raw4.byteLength) });

    await new Promise((resolve) => setTimeout(resolve, 90));
    assert.deepEqual(receivedSeqs, [1, 2, 3, 4], "Blob and subsequent ArrayBuffer frames must NEVER reorder");

    client.disconnect();
});
