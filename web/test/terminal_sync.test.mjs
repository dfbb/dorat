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
    UI_ICON_COUNT,
    UI_ICONS,
    resolveWorkspaceIcon,
    normalizeWorkspaceIconId,
    isValidWorkspaceIcon,
    pickRandomWorkspaceIconId,
    resolveUiIcon,
    isValidUiIcon,
    ensureIconSpriteLoaded,
    ensureUiIconSpriteLoaded,
    createWorkspaceIconSvg,
    createUiIconSvg,
} from "../js/icons.js";
import {
    DEFAULT_SEARCH_URL_TEMPLATE,
    MAX_SEARCH_QUERY_BYTES,
    isValidSearchUrlTemplate,
    normalizeSearchQuery,
    encodeRfc3986,
    buildSearchUrl,
    resolveWelcomeSearchTemplate,
    openExternalSearchUrl,
    createInitialViewState,
    reconcileStateSnapshot,
    evaluateWorkspaceDelete,
    performCloseActiveTab,
    normalizeTabCustomTitle,
    formatTabTitle,
    computeContextMenuPosition,
    createTabStripController,
} from "../js/app.js";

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
    const mobileTransforms = [];
    const mobilePane = createTerminalPane({
        stageEl: mobileDom.stageEl,
        mountEl: mobileDom.mountEl,
        wsClient,
        allowScale: true,
        onTransformChange: (tf) => mobileTransforms.push(tf),
        TerminalImpl: AsyncStubTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });
    mobilePane.attachTab("tab-mob", { isReconnect: false });
    assert.match(mobileDom.mountEl.style.transform, /scale\(/);
    assert.equal(mobileDom.stageEl._classes.has("is-mobile-scaled"), true);
    assert.equal(mobileDom.stageEl._classes.has("is-desktop-scrollable"), false);

    // Zooming in on mobile (A+) must actually enlarge visual cell size and enable stage scrolling
    const baseTf = mobileTransforms.at(-1);
    const baseVisualW = baseTf.cellW * baseTf.scale;
    mobilePane.setFontSize(22);
    const zoomedTf = mobileTransforms.at(-1);
    assert.ok(
        zoomedTf.cellW * zoomedTf.scale > baseVisualW * 1.4,
        `mobile A+ must visibly enlarge rendered cells (${baseVisualW} -> ${zoomedTf.cellW * zoomedTf.scale})`,
    );
    assert.equal(mobileDom.stageEl._classes.has("is-mobile-scaled"), false);
    assert.equal(mobileDom.stageEl._classes.has("is-desktop-scrollable"), true);

    // Resetting back to 14px restores aspect-fit with non-scrolling stage
    mobilePane.setFontSize(14);
    const resetTf = mobileTransforms.at(-1);
    assert.ok(Math.abs(resetTf.scaledW - 390) < 1, "reset to 14px should fit viewport width again");
    assert.equal(mobileDom.stageEl._classes.has("is-mobile-scaled"), true);
    assert.equal(mobileDom.stageEl._classes.has("is-desktop-scrollable"), false);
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

test("all 16 Macintosh UI icons match web/ui-icons-sprite.svg and ensureUiIconSpriteLoaded injects non-display-none sprite", async () => {
    assert.equal(UI_ICON_COUNT, 16);
    assert.equal(UI_ICONS.length, 16);

    const expectedUiIds = [
        "settings",
        "plus",
        "close",
        "rename",
        "palette",
        "icon-grid",
        "trash",
        "copy",
        "search",
        "external-link",
        "theme",
        "font",
        "history",
        "keyboard",
        "globe",
        "spark",
    ];

    const dir = path.dirname(fileURLToPath(import.meta.url));
    const sprite = fs.readFileSync(path.join(dir, "..", "ui-icons-sprite.svg"), "utf8");

    for (let i = 0; i < expectedUiIds.length; i++) {
        const entry = UI_ICONS[i];
        assert.equal(entry.index, i);
        assert.equal(entry.id, expectedUiIds[i]);
        assert.equal(resolveUiIcon(entry.id), entry);
        assert.equal(isValidUiIcon(entry.id), true);
        assert.match(sprite, new RegExp(`<symbol id="ui-icon-${entry.id}"`), `missing ui-icon-${entry.id}`);
    }

    for (const bad of ["", "  ", "unknown-ui-icon", null, undefined, 42]) {
        assert.equal(resolveUiIcon(bad), null);
        assert.equal(isValidUiIcon(bad), false);
    }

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
    let requestedUrl = null;
    const mockFetch = async (url) => {
        fetchCount += 1;
        requestedUrl = url;
        return {
            ok: true,
            status: 200,
            text: async () => '<svg xmlns="http://www.w3.org/2000/svg"><symbol id="ui-icon-settings"></symbol></svg>',
        };
    };

    const ok1 = await ensureUiIconSpriteLoaded({ doc: mockDoc, fetchImpl: mockFetch });
    const ok2 = await ensureUiIconSpriteLoaded({ doc: mockDoc, fetchImpl: mockFetch });
    assert.equal(ok1, true);
    assert.equal(ok2, true);
    assert.equal(fetchCount, 1, "ui icon sprite must only be fetched once");
    assert.equal(requestedUrl, "./ui-icons-sprite.svg");
    assert.equal(bodyChildren.length, 1);
    assert.notEqual(bodyChildren[0].style.display, "none");

    const trashSvg = createUiIconSvg("trash", 15, mockDoc);
    assert.equal(trashSvg.attrs.get("class"), "ui-icon");
    assert.equal(trashSvg.attrs.get("width"), "15");
    assert.equal(trashSvg.attrs.get("height"), "15");
    assert.equal(trashSvg.children[0].attrs.get("href"), "#ui-icon-trash");

    const fallbackSvg = createUiIconSvg("not-a-real-icon", 16, mockDoc);
    assert.equal(fallbackSvg.children[0].attrs.get("href"), "#ui-icon-settings");
});

test("reconcileStateSnapshot honors StateSnapshot.active_workspace_id on first connect and preserves local focus afterwards", () => {
    const state = createInitialViewState();

    // First snapshot: server reports persisted active_workspace_id = "ws-2" (not index 0).
    const first = reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: null, tab_ids: ["tab-1"], last_active_tab_id: "tab-1" },
            { id: "ws-2", name: "Work", tab_ids: ["tab-2"], last_active_tab_id: "tab-2" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "zsh" },
            { id: "tab-2", workspace_id: "ws-2", title: "bash" },
        ],
        tab_sizes: {
            "tab-1": { cols: 80, rows: 25 },
            "tab-2": { cols: 110, rows: 34 },
        },
        active_workspace_id: "ws-2",
    });

    assert.equal(first.viewedWorkspaceId, "ws-2", "initial connect must honor StateSnapshot.active_workspace_id");
    assert.equal(first.viewedTabId, "tab-2");
    assert.equal(first.isEmptyWorkspace, false);

    // Local Web user independently switches to ws-1.
    state.viewedWorkspaceId = "ws-1";
    state.viewedTabId = "tab-1";

    // Subsequent snapshot arrives with desktop's active_workspace_id = "ws-2" -> local focus MUST stay on "ws-1"!
    const second = reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: null, tab_ids: ["tab-1"], last_active_tab_id: "tab-1" },
            { id: "ws-2", name: "Work", tab_ids: ["tab-2"], last_active_tab_id: "tab-2" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "zsh" },
            { id: "tab-2", workspace_id: "ws-2", title: "bash" },
        ],
        tab_sizes: {},
        active_workspace_id: "ws-2",
    });

    assert.equal(second.viewedWorkspaceId, "ws-1", "subsequent snapshots must preserve independent local workspace focus");
    assert.equal(second.viewedTabId, "tab-1");
});

test("0-tab empty workspace stays selected with empty state and CloseTab is a strict no-op", () => {
    const state = createInitialViewState();

    // Start in a 1-tab workspace
    reconcileStateSnapshot(state, {
        workspaces: [{ id: "ws-1", name: null, tab_ids: ["tab-1"], last_active_tab_id: "tab-1" }],
        tabs: [{ id: "tab-1", workspace_id: "ws-1", title: "sh" }],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });
    assert.equal(state.viewedWorkspaceId, "ws-1");
    assert.equal(state.viewedTabId, "tab-1");

    // Close its sole tab -> workspace persists in 0-tab empty state
    const afterClose = reconcileStateSnapshot(state, {
        workspaces: [{ id: "ws-1", name: null, tab_ids: [], last_active_tab_id: null }],
        tabs: [],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });

    assert.equal(afterClose.viewedWorkspaceId, "ws-1", "0-tab workspace must stay selected");
    assert.equal(afterClose.viewedTabId, null, "0-tab workspace has no active tab");
    assert.equal(afterClose.isEmptyWorkspace, true, "0-tab workspace reports clean empty state");

    // CloseTab on 0-tab empty workspace must be a no-op (never sends control frames).
    const sent = [];
    const didClose = performCloseActiveTab(state, (msg) => sent.push(msg));
    assert.equal(didClose, false);
    assert.deepEqual(sent, []);

    // When a tab exists, performCloseActiveTab sends close_tab.
    reconcileStateSnapshot(state, {
        workspaces: [{ id: "ws-1", name: null, tab_ids: ["tab-9"], last_active_tab_id: "tab-9" }],
        tabs: [{ id: "tab-9", workspace_id: "ws-1", title: "bash" }],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });
    assert.equal(performCloseActiveTab(state, (msg) => sent.push(msg)), true);
    assert.deepEqual(sent, [{ type: "close_tab", tab_id: "tab-9" }]);
});

test("workspace delete guard blocks non-empty workspace with notice and requires confirm for empty workspace", () => {
    const nonEmptyWs = { id: "ws-busy", name: "Agent", tab_ids: ["t1", "t2"] };
    const blocked = evaluateWorkspaceDelete(nonEmptyWs, 0);
    assert.equal(blocked.allowed, false);
    assert.equal(blocked.kind, "notice");
    assert.equal(blocked.activeTabs, 2);
    assert.match(blocked.message, /2 active tabs/i);
    assert.match(blocked.message, /Close all tabs/i);

    const emptyWs = { id: "ws-empty", name: "Scratch", tab_ids: [] };
    const allowed = evaluateWorkspaceDelete(emptyWs, 1);
    assert.equal(allowed.allowed, true);
    assert.equal(allowed.kind, "confirm");
    assert.equal(allowed.activeTabs, 0);
    assert.equal(allowed.workspaceId, "ws-empty");
    assert.match(allowed.message, /Scratch/);

    // Simulate self-drawn confirm modal flow: Cancel keeps workspace (no send), Confirm sends delete_workspace.
    const sent = [];
    const sendControl = (msg) => sent.push(msg);

    // Cancel path -> nothing sent
    let pendingDeleteWsId = allowed.workspaceId;
    pendingDeleteWsId = null; // user clicked Cancel
    assert.equal(pendingDeleteWsId, null);
    assert.deepEqual(sent, []);

    // Confirm path -> sends delete_workspace
    pendingDeleteWsId = allowed.workspaceId;
    if (pendingDeleteWsId) {
        sendControl({ type: "delete_workspace", workspace_id: pendingDeleteWsId });
    }
    assert.deepEqual(sent, [{ type: "delete_workspace", workspace_id: "ws-empty" }]);
});

test("RFC 3986 search URL builder, query normalization, scheme allowlist, and noopener open", () => {
    assert.equal(DEFAULT_SEARCH_URL_TEMPLATE, "https://www.google.com/search?q={query}");
    assert.equal(MAX_SEARCH_QUERY_BYTES, 2048);

    // Valid templates
    assert.equal(isValidSearchUrlTemplate("https://www.google.com/search?q={query}"), true);
    assert.equal(isValidSearchUrlTemplate("http://localhost:8080/search?q={query}"), true);

    // Strict http:// / https:// allowlist rejects dangerous schemes and malformed templates
    for (const badTemplate of [
        "javascript:alert({query})",
        "JAVASCRIPT:alert({query})",
        "file:///etc/passwd?q={query}",
        "data:text/html,{query}",
        "ftp://example.com/{query}",
        "https://example.com/search", // missing {query}
        "https://example.com/search?q={query}\nnewline",
        "https://example.com/search?q={query} space",
        "",
        null,
    ]) {
        assert.equal(isValidSearchUrlTemplate(badTemplate), false, `expected reject: ${badTemplate}`);
        assert.equal(buildSearchUrl(badTemplate, "hello"), null);
    }

    // RFC 3986 percent-encoding encodes spaces, reserved punctuation, ! ' ( ) *, and UTF-8
    assert.equal(encodeRfc3986("hello world! '()*~-_."), "hello%20world%21%20%27%28%29%2A~-_.");
    assert.equal(
        buildSearchUrl("https://duckduckgo.com/?q={query}", "  rust\n\tasync (tokio)! 中文  "),
        "https://duckduckgo.com/?q=rust%20async%20%28tokio%29%21%20%E4%B8%AD%E6%96%87",
    );

    // Empty / whitespace-only selection produces null
    assert.equal(buildSearchUrl(DEFAULT_SEARCH_URL_TEMPLATE, "   \n\t  "), null);

    // UTF-8 safe 2048-byte truncation never splits multi-byte code points
    const longCjk = "汉".repeat(1000); // 3000 UTF-8 bytes
    const normalized = normalizeSearchQuery(longCjk);
    const byteLen = new TextEncoder().encode(normalized).byteLength;
    assert.ok(byteLen <= MAX_SEARCH_QUERY_BYTES, `expected <= 2048 bytes, got ${byteLen}`);
    assert.equal(byteLen % 3, 0, "multi-byte UTF-8 characters must never be split");

    // Welcome template resolution
    assert.equal(
        resolveWelcomeSearchTemplate({ search_url_template: "https://github.com/search?q={query}" }),
        "https://github.com/search?q={query}",
    );
    assert.equal(resolveWelcomeSearchTemplate({}), DEFAULT_SEARCH_URL_TEMPLATE);

    // External open enforces `_blank` + `noopener,noreferrer` and never opens unsafe templates
    const opened = [];
    const okRes = openExternalSearchUrl(
        "https://www.google.com/search?q={query}",
        "dorat v2",
        (url, target, features) => opened.push({ url, target, features }),
    );
    assert.equal(okRes.ok, true);
    assert.deepEqual(opened, [
        {
            url: "https://www.google.com/search?q=dorat%20v2",
            target: "_blank",
            features: "noopener,noreferrer",
        },
    ]);

    const badRes = openExternalSearchUrl("javascript:alert({query})", "xss", () => {
        throw new Error("must NEVER call open() for disallowed scheme");
    });
    assert.equal(badRes.ok, false);
    assert.equal(badRes.url, null);

    // Inline tab rename title normalization & context menu viewport clamping
    assert.equal(normalizeTabCustomTitle("  Build Logs  "), "Build Logs");
    assert.equal(normalizeTabCustomTitle("   "), null);
    assert.deepEqual(computeContextMenuPosition(990, 790, 180, 80, 1000, 800), {
        left: 812,
        top: 712,
    });
});

test("terminal pane exposes selection and mouse-tracking inspection helpers for context menu", () => {
    const { stageEl, mountEl } = makeStageAndMount(1000, 700);
    const { wsClient } = makeWsStub();
    const { AsyncStubTerminal, instances } = createAsyncTerminalFactory();

    class SelectionAwareTerminal extends AsyncStubTerminal {
        constructor(opts) {
            super(opts);
            this._sel = "";
            this.modes = { mouseTrackingMode: "none" };
        }
        hasSelection() {
            return this._sel.length > 0;
        }
        getSelection() {
            return this._sel;
        }
        clearSelection() {
            this._sel = "";
        }
    }

    const pane = createTerminalPane({
        stageEl,
        mountEl,
        wsClient,
        allowScale: false,
        TerminalImpl: SelectionAwareTerminal,
        FitAddonImpl: class { activate() {} dispose() {} },
    });

    pane.attachTab("tab-ctx", { isReconnect: false });
    const term = instances.at(-1);
    assert.equal(pane.hasSelection(), false);
    assert.equal(pane.getSelectedText(), "");
    assert.equal(pane.isMouseTrackingEnabled(), false);

    term._sel = "selected error line";
    assert.equal(pane.hasSelection(), true);
    assert.equal(pane.getSelectedText(), "selected error line");

    term.modes.mouseTrackingMode = "any";
    assert.equal(pane.isMouseTrackingEnabled(), true);

    pane.clearSelection();
    assert.equal(pane.hasSelection(), false);
    pane.dispose();
});

test("web/js has zero window.prompt, window.confirm, or window.alert usage", () => {
    const dir = path.dirname(fileURLToPath(import.meta.url));
    const jsDir = path.join(dir, "..", "js");
    const files = fs.readdirSync(jsDir).filter((f) => f.endsWith(".js") || f.endsWith(".mjs"));
    assert.ok(files.length > 0);

    const forbidden = /\b(?:window\.|globalThis\.)?(?:prompt|confirm|alert)\s*\(/;
    for (const file of files) {
        const src = fs.readFileSync(path.join(jsDir, file), "utf8");
        assert.doesNotMatch(src, forbidden, `forbidden native browser dialog call found in web/js/${file}`);
    }
});

test("inline tab rename preserves renamingTabId, renamingDraftValue, focus, and selection across renderTabStrip() DOM detach blur", () => {
    const createMockDom = () => {
        let detachBlurCount = 0;

        const doc = {
            activeElement: null,
            createElement(tag) {
                return makeEl(tag, null);
            },
            createElementNS(ns, tag) {
                return makeEl(tag, ns);
            },
        };

        const containsNode = (root, target) => {
            if (!root || !target) return false;
            if (root === target) return true;
            for (const child of root.children) {
                if (containsNode(child, target)) return true;
            }
            return false;
        };

        const matchesSelector = (el, selector) => {
            if (selector.startsWith(".")) {
                const cls = selector.slice(1);
                return el.classList.contains(cls);
            }
            return el.tag === selector;
        };

        const queryInSubtree = (root, selector) => {
            for (const child of root.children) {
                if (matchesSelector(child, selector)) return child;
                const nested = queryInSubtree(child, selector);
                if (nested) return nested;
            }
            return null;
        };

        const makeEl = (tag, ns = null) => {
            const listeners = new Map();
            const classes = new Set();
            const el = {
                tag,
                ns,
                type: "",
                attrs: new Map(),
                children: [],
                style: {},
                textContent: "",
                title: "",
                disabled: false,
                value: "",
                placeholder: "",
                maxLength: 0,
                selectionStart: 0,
                selectionEnd: 0,
                selectionDirection: "none",
                focusCount: 0,
                selectCount: 0,
                get className() {
                    return Array.from(classes).join(" ");
                },
                set className(val) {
                    classes.clear();
                    for (const part of String(val || "").split(/\s+/)) {
                        if (part) classes.add(part);
                    }
                },
                classList: {
                    add(name) {
                        classes.add(name);
                    },
                    remove(name) {
                        classes.delete(name);
                    },
                    contains(name) {
                        return classes.has(name);
                    },
                    toggle(name, force) {
                        const shouldAdd = force === undefined ? !classes.has(name) : Boolean(force);
                        if (shouldAdd) classes.add(name);
                        else classes.delete(name);
                        return shouldAdd;
                    },
                },
                setAttribute(k, v) {
                    this.attrs.set(k, v);
                    if (k === "class") this.className = v;
                },
                setAttributeNS(_ns, k, v) {
                    this.attrs.set(k, v);
                },
                appendChild(child) {
                    this.children.push(child);
                    return child;
                },
                append(...nodes) {
                    for (const n of nodes) this.children.push(n);
                },
                querySelector(selector) {
                    return queryInSubtree(this, selector);
                },
                addEventListener(type, fn) {
                    if (!listeners.has(type)) listeners.set(type, []);
                    listeners.get(type).push(fn);
                },
                dispatchEvent(ev) {
                    const event = {
                        defaultPrevented: false,
                        propagationStopped: false,
                        preventDefault() {
                            this.defaultPrevented = true;
                        },
                        stopPropagation() {
                            this.propagationStopped = true;
                        },
                        ...ev,
                    };
                    for (const fn of listeners.get(event.type) ?? []) {
                        fn(event);
                    }
                    return event;
                },
                focus() {
                    const prev = doc.activeElement;
                    if (prev && prev !== this) {
                        doc.activeElement = this;
                        prev.dispatchEvent({ type: "blur" });
                    } else {
                        doc.activeElement = this;
                    }
                    this.focusCount += 1;
                },
                blur() {
                    if (doc.activeElement === this) {
                        doc.activeElement = null;
                        this.dispatchEvent({ type: "blur" });
                    }
                },
                select() {
                    this.selectionStart = 0;
                    this.selectionEnd = this.value.length;
                    this.selectCount += 1;
                },
                setSelectionRange(start, end, direction = "none") {
                    this.selectionStart = start;
                    this.selectionEnd = end;
                    this.selectionDirection = direction;
                },
                replaceChildren(...nextNodes) {
                    // Simulate browser behavior: detaching the focused descendant fires
                    // a synchronous `blur` event while replacing children.
                    const focusedBeforeDetach = doc.activeElement;
                    const detachingFocused = Boolean(
                        focusedBeforeDetach && containsNode(this, focusedBeforeDetach),
                    );
                    this.children = [];
                    if (detachingFocused) {
                        doc.activeElement = null;
                        detachBlurCount += 1;
                        focusedBeforeDetach.dispatchEvent({ type: "blur" });
                    }
                    this.children = [...nextNodes];
                },
            };
            return el;
        };

        return {
            doc,
            tabListEl: makeEl("div"),
            newTabBtnEl: makeEl("button"),
            fitBtnEl: makeEl("button"),
            getDetachBlurCount: () => detachBlurCount,
        };
    };

    const { doc, tabListEl, newTabBtnEl, fitBtnEl, getDetachBlurCount } = createMockDom();
    const state = createInitialViewState();
    reconcileStateSnapshot(state, {
        workspaces: [{ id: "ws-1", name: "Main", tab_ids: ["tab-1", "tab-2"], last_active_tab_id: "tab-1" }],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "zsh", cwd: "/Users/dev" },
            { id: "tab-2", workspace_id: "ws-1", title: "vim", cwd: "/Users/dev" },
        ],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });

    const renamedCalls = [];
    const controller = createTabStripController({
        state,
        tabListEl,
        newTabBtnEl,
        fitBtnEl,
        isConnected: () => true,
        onRenameTab: (tabId, customTitle) => renamedCalls.push({ tabId, customTitle }),
        doc,
    });

    controller.renderTabStrip();

    // 1. Double-click Tab 1 to begin inline rename.
    const firstTabBtn = tabListEl.querySelector(".tab-select-btn");
    assert.ok(firstTabBtn);
    firstTabBtn.dispatchEvent({ type: "dblclick" });

    assert.equal(state.renamingTabId, "tab-1");
    assert.equal(state.renamingDraftValue, "zsh");
    const input1 = tabListEl.querySelector(".tab-rename-input");
    assert.ok(input1);
    assert.equal(input1.value, "zsh");
    assert.equal(doc.activeElement, input1);
    assert.equal(input1.selectCount, 1);
    assert.equal(input1.selectionStart, 0);
    assert.equal(input1.selectionEnd, 3);

    // 2. User edits draft text and positions selection range inside the input.
    input1.value = "My Build Server";
    input1.dispatchEvent({ type: "input" });
    input1.setSelectionRange(3, 8, "forward");
    assert.equal(state.renamingDraftValue, "My Build Server");

    // 3. Incoming server broadcast (state_snapshot with updated tab title/cwd + attention)
    // triggers renderTabStrip(), detaching input1 and firing synchronous blur.
    reconcileStateSnapshot(state, {
        workspaces: [{ id: "ws-1", name: "Main", tab_ids: ["tab-1", "tab-2"], last_active_tab_id: "tab-1" }],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "npm run dev", cwd: "/srv/app" },
            { id: "tab-2", workspace_id: "ws-1", title: "vim", cwd: "/srv/app", attention: true },
        ],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });
    controller.renderTabStrip();

    assert.equal(getDetachBlurCount(), 1, "DOM replaceChildren must have fired synchronous detach blur");
    assert.equal(state.renamingTabId, "tab-1", "detach blur during re-render must NOT cancel rename");
    assert.equal(state.renamingDraftValue, "My Build Server", "draft text must survive incoming server update");

    const input2 = tabListEl.querySelector(".tab-rename-input");
    assert.ok(input2);
    assert.notEqual(input2, input1, "re-render rebuilt the input element");
    assert.equal(input2.value, "My Build Server", "rebuilt input must restore user draft, not server title");
    assert.equal(doc.activeElement, input2, "rebuilt input must reclaim focus");
    assert.equal(input2.selectCount, 0, "re-render must preserve caret/selection rather than calling select()");
    assert.equal(input2.selectionStart, 3);
    assert.equal(input2.selectionEnd, 8);
    assert.equal(input2.selectionDirection, "forward");

    // 4. Empty string draft is preserved across subsequent attention re-renders (not treated as falsy).
    input2.value = "";
    input2.dispatchEvent({ type: "input" });
    input2.setSelectionRange(0, 0);
    assert.equal(state.renamingDraftValue, "");

    state.tabsById.get("tab-2").attention = false;
    controller.renderTabStrip();

    assert.equal(getDetachBlurCount(), 2);
    assert.equal(state.renamingTabId, "tab-1");
    assert.equal(state.renamingDraftValue, "");
    const input3 = tabListEl.querySelector(".tab-rename-input");
    assert.ok(input3);
    assert.equal(input3.value, "");
    assert.equal(doc.activeElement, input3);
    assert.equal(input3.selectionStart, 0);
    assert.equal(input3.selectionEnd, 0);

    // 5. Stale/delayed blur from a detached old input must NEVER cancel the live rename input.
    input1.dispatchEvent({ type: "blur" });
    assert.equal(state.renamingTabId, "tab-1");
    assert.equal(doc.activeElement, input3);

    // 6. Pressing Enter commits the rename and clears renamingTabId + renamingDraftValue.
    input3.value = "Deploy Shell";
    input3.dispatchEvent({ type: "input" });
    input3.dispatchEvent({ type: "keydown", key: "Enter" });

    assert.equal(state.renamingTabId, null);
    assert.equal(state.renamingDraftValue, null);
    assert.deepEqual(renamedCalls, [{ tabId: "tab-1", customTitle: "Deploy Shell" }]);
    assert.equal(tabListEl.querySelector(".tab-rename-input"), null);
    assert.equal(tabListEl.querySelector(".tab-select-btn")?.textContent, "Deploy Shell");

    // 7. Legitimate user blur outside re-render DOES cancel inline rename cleanly.
    controller.beginInlineTabRename("tab-1");
    const input4 = tabListEl.querySelector(".tab-rename-input");
    assert.ok(input4);
    input4.value = "Unsaved Draft";
    input4.dispatchEvent({ type: "input" });
    input4.blur();

    assert.equal(state.renamingTabId, null);
    assert.equal(state.renamingDraftValue, null);
    assert.equal(renamedCalls.length, 1, "blur cancel must not send rename_tab");
    assert.equal(tabListEl.querySelector(".tab-rename-input"), null);

    // 8. Snapshot removing the tab being renamed clears both renamingTabId and renamingDraftValue.
    controller.beginInlineTabRename("tab-2");
    const input5 = tabListEl.querySelector(".tab-rename-input");
    input5.value = "Transient";
    input5.dispatchEvent({ type: "input" });
    reconcileStateSnapshot(state, {
        workspaces: [{ id: "ws-1", name: "Main", tab_ids: ["tab-1"], last_active_tab_id: "tab-1" }],
        tabs: [{ id: "tab-1", workspace_id: "ws-1", title: "npm run dev", custom_title: "Deploy Shell" }],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });
    controller.renderTabStrip();

    assert.equal(state.renamingTabId, null);
    assert.equal(state.renamingDraftValue, null);
    assert.equal(tabListEl.querySelector(".tab-rename-input"), null);
});

test("pickRandomWorkspaceIconId avoids used icons and workspace popover omits color/icon-grid action buttons", () => {
    const drawn = new Set();
    for (let i = 0; i < 24; i++) {
        const id = pickRandomWorkspaceIconId([]);
        assert.equal(isValidWorkspaceIcon(id), true);
        drawn.add(id);
    }
    assert.ok(drawn.size >= 2, "random icon picker must not return a constant icon");

    // Excluding 63 of 64 icons deterministically picks the remaining unused one.
    const used63 = WORKSPACE_ICONS.slice(1).map((entry) => entry.id);
    for (let i = 0; i < 6; i++) {
        assert.equal(pickRandomWorkspaceIconId(used63), WORKSPACE_ICONS[0].id);
    }

    // Excluding "terminal" avoids returning "terminal".
    for (let i = 0; i < 12; i++) {
        const picked = pickRandomWorkspaceIconId(["terminal"]);
        assert.equal(isValidWorkspaceIcon(picked), true);
        assert.notEqual(picked, "terminal");
    }

    // Exhausted 64-icon list still falls back to a valid icon.
    const all64 = WORKSPACE_ICONS.map((entry) => entry.id);
    assert.equal(isValidWorkspaceIcon(pickRandomWorkspaceIconId(all64)), true);

    // Verify web/js/app.js workspace popover rows omit color-picker and redundant icon-grid buttons,
    // and open the foreground #ws-icon-modal instead of expanding inline inside the popover.
    const dir = path.dirname(fileURLToPath(import.meta.url));
    const appSrc = fs.readFileSync(path.join(dir, "..", "js", "app.js"), "utf8");
    const htmlSrc = fs.readFileSync(path.join(dir, "..", "index.html"), "utf8");
    assert.doesNotMatch(appSrc, /createUiIconSvg\("palette"/);
    assert.doesNotMatch(appSrc, /createUiIconSvg\("icon-grid"/);
    assert.doesNotMatch(appSrc, /ws-color-picker-panel/);
    assert.match(appSrc, /actions\.append\(renameBtn,\s*deleteBtn\)/);
    assert.match(appSrc, /openWorkspaceIconModal\(ws,\s*i\)/);
    assert.match(htmlSrc, /id="ws-icon-modal"/);

    // formatTabTitle falls back to cwd basename or Tab N when agent exit clears tab.title.
    assert.equal(formatTabTitle({ title: "", custom_title: null, cwd: "/Users/dfbb/Sites/apps/dorat/" }, 0), "dorat");
    assert.equal(formatTabTitle({ title: "   ", custom_title: null, cwd: null }, 2), "Tab 3");
    assert.equal(formatTabTitle({ title: "", custom_title: "Pinned", cwd: "/tmp/x" }, 0), "Pinned");
});
