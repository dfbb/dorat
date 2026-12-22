import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
    STATUS_STATES,
    STATUS_FRAMES_PER_STATE,
    normalizeTabAgentStatus,
    statusSymbolId,
    statusStepMs,
    ensureStatusIconSpriteLoaded,
    createStatusIconSvg,
} from "../js/icons.js";
import {
    createInitialViewState,
    reconcileStateSnapshot,
    applyTabStatusMessage,
    resolveTabStatusIcon,
    createDesktopNotificationManager,
    performReopenClosedTab,
    shouldConfirmCloseTab,
    describeCloseTabGuard,
    computeActiveStatusAnimIntervalMs,
    createTabStripController,
    sanitizeTabDisplayTitle,
    formatTabTitle,
    formatWorkspaceLabel,
    copyTextToClipboard,
    performCreateTab,
    performCreateTabFromSource,
    performMoveTabToWorkspace,
    computeSubmenuPosition,
} from "../js/app.js";
import { createTerminalPane } from "../js/terminal.js";

function createFakeTimerHarness(startMs = 1000) {
    let nowMs = startMs;
    let nextId = 1;
    const activeTimers = new Map();
    const history = [];

    const setTimeoutImpl = (fn, delayMs) => {
        const id = nextId++;
        const delay = Number(delayMs) || 0;
        const entry = {
            id,
            fn,
            delay,
            fireAt: nowMs + delay,
            cleared: false,
        };
        activeTimers.set(id, entry);
        history.push({ op: "set", id, delay, at: nowMs });
        return id;
    };

    const clearTimeoutImpl = (id) => {
        const entry = activeTimers.get(id);
        if (entry) {
            entry.cleared = true;
            activeTimers.delete(id);
            history.push({ op: "clear", id, at: nowMs });
        }
    };

    const advanceBy = (deltaMs) => {
        const targetMs = nowMs + deltaMs;
        let fired = 0;
        while (true) {
            let earliest = null;
            for (const entry of activeTimers.values()) {
                if (entry.fireAt <= targetMs) {
                    if (!earliest || entry.fireAt < earliest.fireAt || (entry.fireAt === earliest.fireAt && entry.id < earliest.id)) {
                        earliest = entry;
                    }
                }
            }
            if (!earliest) {
                break;
            }
            activeTimers.delete(earliest.id);
            nowMs = earliest.fireAt;
            fired += 1;
            earliest.fn();
        }
        nowMs = targetMs;
        return fired;
    };

    const listActive = () => Array.from(activeTimers.values());

    return {
        now: () => nowMs,
        setTimeoutImpl,
        clearTimeoutImpl,
        advanceBy,
        listActive,
        get activeCount() {
            return activeTimers.size;
        },
        history,
    };
}

function createMockTabStripDom() {
    let detachBlurCount = 0;
    let replaceChildrenCount = 0;
    const docListeners = new Map();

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
            return el.classList.contains(selector.slice(1));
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

    const queryAllInSubtree = (root, selector, out = []) => {
        for (const child of root.children) {
            if (matchesSelector(child, selector)) out.push(child);
            queryAllInSubtree(child, selector, out);
        }
        return out;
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
            get firstElementChild() {
                return this.children[0] ?? null;
            },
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
                this.attrs.set(k, String(v));
                if (k === "class") this.className = v;
            },
            getAttribute(k) {
                return this.attrs.has(k) ? this.attrs.get(k) : null;
            },
            setAttributeNS(_ns, k, v) {
                this.attrs.set(k, String(v));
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
            querySelectorAll(selector) {
                return queryAllInSubtree(this, selector, []);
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
                replaceChildrenCount += 1;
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

    const doc = {
        activeElement: null,
        hidden: false,
        createElement(tag) {
            return makeEl(tag, null);
        },
        createElementNS(ns, tag) {
            return makeEl(tag, ns);
        },
        addEventListener(type, fn) {
            if (!docListeners.has(type)) docListeners.set(type, new Set());
            docListeners.get(type).add(fn);
        },
        removeEventListener(type, fn) {
            docListeners.get(type)?.delete(fn);
        },
        dispatchEvent(ev) {
            for (const fn of Array.from(docListeners.get(ev.type) ?? [])) {
                fn(ev);
            }
        },
        listenerCount(type) {
            return docListeners.get(type)?.size ?? 0;
        },
    };

    return {
        doc,
        tabListEl: makeEl("div"),
        newTabBtnEl: makeEl("button"),
        fitBtnEl: makeEl("button"),
        getDetachBlurCount: () => detachBlurCount,
        getReplaceChildrenCount: () => replaceChildrenCount,
    };
}

test("status icon helpers, sprite loader, and all 64 symbols in web/status-icons-sprite.svg match", async () => {
    assert.deepEqual(STATUS_STATES, ["working", "done", "error", "blocked", "idle"]);
    assert.equal(STATUS_FRAMES_PER_STATE, 8);

    assert.equal(normalizeTabAgentStatus("working"), "working");
    assert.equal(normalizeTabAgentStatus(" DONE "), "done");
    assert.equal(normalizeTabAgentStatus("error"), "error");
    assert.equal(normalizeTabAgentStatus("blocked"), "blocked");
    assert.equal(normalizeTabAgentStatus("idle"), "idle");
    assert.equal(normalizeTabAgentStatus("none"), "none");
    assert.equal(normalizeTabAgentStatus("unknown"), "none");
    assert.equal(normalizeTabAgentStatus(null), "none");
    assert.equal(normalizeTabAgentStatus(undefined), "none");

    assert.equal(statusStepMs("working"), 125);
    assert.equal(statusStepMs("done"), 125);
    assert.equal(statusStepMs("error"), 125);
    assert.equal(statusStepMs("blocked"), 125);
    assert.equal(statusStepMs("idle"), 250);
    assert.equal(statusStepMs("none"), null);
    assert.equal(statusStepMs("invalid"), null);

    assert.equal(statusSymbolId("working", 0), "status-icon-working-0");
    assert.equal(statusSymbolId("working", 11), "status-icon-working-3");
    assert.equal(statusSymbolId("idle", 7), "status-icon-idle-7");
    assert.equal(statusSymbolId("idle", 8), "status-icon-idle-0");
    assert.equal(statusSymbolId("none", 0), null);

    const dir = path.dirname(fileURLToPath(import.meta.url));
    const spriteSrc = fs.readFileSync(path.join(dir, "..", "status-icons-sprite.svg"), "utf8");
    const symbolMatches = Array.from(
        spriteSrc.matchAll(/<symbol\s+id="([^"]+)"\s+viewBox="0 0 32 32">/g),
        (m) => m[1],
    );
    const terminalRuntimeStates = ["term_prompt", "term_running", "term_high"];
    const expectedTotalSymbols =
        (STATUS_STATES.length + terminalRuntimeStates.length) * STATUS_FRAMES_PER_STATE;
    assert.equal(
        symbolMatches.length,
        expectedTotalSymbols,
        `web/status-icons-sprite.svg must contain all ${expectedTotalSymbols} status symbols`,
    );
    const symbolSet = new Set(symbolMatches);
    assert.equal(symbolSet.size, expectedTotalSymbols);
    for (const st of STATUS_STATES) {
        for (let frame = 0; frame < STATUS_FRAMES_PER_STATE; frame++) {
            const expectedId = statusSymbolId(st, frame);
            assert.ok(symbolSet.has(expectedId), `missing symbol ${expectedId} in web/status-icons-sprite.svg`);
        }
    }
    for (const termState of terminalRuntimeStates) {
        for (let frame = 0; frame < STATUS_FRAMES_PER_STATE; frame++) {
            const expectedId = `status-icon-${termState}-${frame}`;
            assert.ok(symbolSet.has(expectedId), `missing symbol ${expectedId} in web/status-icons-sprite.svg`);
        }
    }

    // Sprite loader injects #dorat-status-icon-sprite-container (not display:none) and fetches once.
    const nodesById = new Map();
    const bodyChildren = [];
    const makeNode = (tag, ns = null) => ({
        tag,
        ns,
        id: "",
        attrs: new Map(),
        style: {},
        children: [],
        innerHTML: "",
        setAttribute(k, v) {
            this.attrs.set(k, String(v));
            if (k === "id") this.id = String(v);
        },
        setAttributeNS(_ns, k, v) {
            this.attrs.set(k, String(v));
        },
        appendChild(child) {
            this.children.push(child);
            return child;
        },
    });
    const mockDoc = {
        body: {
            firstChild: null,
            insertBefore(node) {
                bodyChildren.unshift(node);
                if (node.id) nodesById.set(node.id, node);
            },
        },
        getElementById(id) {
            return nodesById.get(id) ?? null;
        },
        createElement(tag) {
            return makeNode(tag);
        },
        createElementNS(ns, tag) {
            return makeNode(tag, ns);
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
            text: async () => '<svg xmlns="http://www.w3.org/2000/svg"><symbol id="status-icon-working-0"></symbol></svg>',
        };
    };

    assert.equal(await ensureStatusIconSpriteLoaded({ doc: mockDoc, fetchImpl: mockFetch }), true);
    assert.equal(await ensureStatusIconSpriteLoaded(mockDoc), true);
    assert.equal(fetchCount, 1);
    assert.equal(requestedUrl, "./status-icons-sprite.svg");
    assert.equal(bodyChildren.length, 1);
    assert.equal(bodyChildren[0].id, "dorat-status-icon-sprite-container");
    assert.notEqual(bodyChildren[0].style.display, "none");

    const svg = createStatusIconSvg(mockDoc, "working", 3);
    assert.ok(svg);
    assert.equal(svg.attrs.get("class"), "tab-status-icon");
    assert.equal(svg.attrs.get("viewBox"), "0 0 32 32");
    assert.equal(svg.attrs.get("aria-hidden"), "true");
    assert.equal(svg.attrs.get("data-status-state"), "working");
    assert.equal(svg.children.length, 1);
    assert.equal(svg.children[0].attrs.get("href"), "#status-icon-working-3");
    assert.equal(svg.children[0].attrs.get("xlink:href"), "#status-icon-working-3");
    assert.equal(createStatusIconSvg(mockDoc, "none", 0), null);
});

test("renders animated status icon from state_snapshot and tab_status updates and suppresses attention dot while status active", () => {
    const timers = createFakeTimerHarness(5000);
    const { doc, tabListEl, newTabBtnEl, fitBtnEl } = createMockTabStripDom();
    const state = createInitialViewState();

    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: "Main", tab_ids: ["tab-1", "tab-2", "tab-3"], last_active_tab_id: "tab-1" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "codex", agent_status: "working", attention: true },
            { id: "tab-2", workspace_id: "ws-1", title: "zsh", attention: true },
            { id: "tab-3", workspace_id: "ws-1", title: "claude", agent_status: "blocked", attention: true },
        ],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });

    assert.equal(state.tabsById.get("tab-1").agent_status, "working");
    assert.equal(state.tabsById.get("tab-2").agent_status, "none");
    assert.equal(state.tabsById.get("tab-3").agent_status, "blocked");

    const controller = createTabStripController({
        state,
        tabListEl,
        newTabBtnEl,
        fitBtnEl,
        doc,
        now: timers.now,
        setTimeoutImpl: timers.setTimeoutImpl,
        clearTimeoutImpl: timers.clearTimeoutImpl,
    });
    controller.renderTabStrip();

    const pills = tabListEl.children;
    assert.equal(pills.length, 3);

    // Tab 1: active + working -> renders status icon, no attention dot
    const icon1 = pills[0].querySelector(".tab-status-icon");
    assert.ok(icon1);
    assert.equal(icon1.getAttribute("data-status-state"), "working");
    assert.equal(icon1.querySelector("use")?.getAttribute("href"), "#status-icon-working-0");
    assert.equal(icon1.querySelector("use")?.getAttribute("xlink:href"), "#status-icon-working-0");
    assert.equal(pills[0].querySelector(".tab-attention-dot"), null);

    // Tab 2: inactive + status none + attention true -> renders attention dot, no status icon
    assert.equal(pills[1].querySelector(".tab-status-icon"), null);
    assert.ok(pills[1].querySelector(".tab-attention-dot"));

    // Tab 3: inactive + blocked + attention true -> renders status icon and suppresses attention dot
    const icon3 = pills[2].querySelector(".tab-status-icon");
    assert.ok(icon3);
    assert.equal(icon3.getAttribute("data-status-state"), "blocked");
    assert.equal(icon3.querySelector("use")?.getAttribute("href"), "#status-icon-blocked-0");
    assert.equal(pills[2].querySelector(".tab-attention-dot"), null);

    // Incoming tab_status sets tab-2 to "done" -> replaces attention dot with status icon
    const res1 = controller.applyTabStatus({ type: "tab_status", tab_id: "tab-2", status: "done" });
    assert.equal(res1.changed, true);
    assert.equal(state.tabsById.get("tab-2").agent_status, "done");
    const icon2 = tabListEl.children[1].querySelector(".tab-status-icon");
    assert.ok(icon2);
    assert.equal(icon2.getAttribute("data-status-state"), "done");
    assert.equal(tabListEl.children[1].querySelector(".tab-attention-dot"), null);

    // Incoming tab_status clears tab-3 back to "none" -> restores attention dot since attention=true
    const res2 = controller.applyTabStatus({ type: "tab_status", tab_id: "tab-3", status: "none" });
    assert.equal(res2.changed, true);
    assert.equal(tabListEl.children[2].querySelector(".tab-status-icon"), null);
    assert.ok(tabListEl.children[2].querySelector(".tab-attention-dot"));

    // Unknown status normalizes safely to "none"
    const res3 = applyTabStatusMessage(state, { type: "tab_status", tab_id: "tab-1", status: "bogus" });
    assert.equal(res3.changed, true);
    assert.equal(res3.status, "none");
    assert.equal(state.tabsById.get("tab-1").agent_status, "none");

    controller.dispose();
});

test("advances SVG <use href> frame in-place on timer tick without rebuilding tab DOM or disturbing active inline tab rename", () => {
    const timers = createFakeTimerHarness(10000);
    const {
        doc,
        tabListEl,
        newTabBtnEl,
        fitBtnEl,
        getDetachBlurCount,
        getReplaceChildrenCount,
    } = createMockTabStripDom();
    const state = createInitialViewState();

    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: "Main", tab_ids: ["tab-1", "tab-2"], last_active_tab_id: "tab-1" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "codex", agent_status: "working" },
            { id: "tab-2", workspace_id: "ws-1", title: "claude", agent_status: "idle" },
        ],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });

    const controller = createTabStripController({
        state,
        tabListEl,
        newTabBtnEl,
        fitBtnEl,
        doc,
        now: timers.now,
        setTimeoutImpl: timers.setTimeoutImpl,
        clearTimeoutImpl: timers.clearTimeoutImpl,
    });
    controller.renderTabStrip();

    // Begin inline rename on Tab 2 while Tab 1 (working) and Tab 2 (idle) animate.
    controller.beginInlineTabRename("tab-2");
    const renameInput = tabListEl.querySelector(".tab-rename-input");
    assert.ok(renameInput);
    renameInput.value = "Agent Review";
    renameInput.dispatchEvent({ type: "input" });
    renameInput.setSelectionRange(2, 8, "forward");
    assert.equal(doc.activeElement, renameInput);

    const replaceCountBefore = getReplaceChildrenCount();
    const blurCountBefore = getDetachBlurCount();
    const pill0Before = tabListEl.children[0];
    const pill1Before = tabListEl.children[1];
    const workingIcon = pill0Before.querySelector(".tab-status-icon");
    const workingUse = workingIcon?.querySelector("use");
    const idleIcon = pill1Before.querySelector(".tab-status-icon");
    const idleUse = idleIcon?.querySelector("use");
    assert.ok(workingUse);
    assert.ok(idleUse);
    assert.equal(workingUse.getAttribute("href"), "#status-icon-working-0");
    assert.equal(idleUse.getAttribute("href"), "#status-icon-idle-0");

    // Advance across 9 steps of 125ms (full 8-frame wraparound for working + 4 frames for idle).
    const expectedWorkingFrames = [1, 2, 3, 4, 5, 6, 7, 0, 1];
    const expectedIdleFrames = [0, 1, 1, 2, 2, 3, 3, 4, 4];

    for (let step = 0; step < expectedWorkingFrames.length; step++) {
        const fired = timers.advanceBy(125);
        assert.equal(fired, 1, `step ${step + 1} must fire exactly 1 timer tick`);

        // DOM was NEVER rebuilt and rename input was NEVER detached or disturbed!
        assert.equal(getReplaceChildrenCount(), replaceCountBefore, "timer tick must NEVER call renderTabStrip()");
        assert.equal(getDetachBlurCount(), blurCountBefore, "timer tick must NEVER blur rename input");
        assert.equal(tabListEl.children[0], pill0Before);
        assert.equal(tabListEl.children[1], pill1Before);
        assert.equal(tabListEl.querySelector(".tab-rename-input"), renameInput);
        assert.equal(doc.activeElement, renameInput);
        assert.equal(renameInput.value, "Agent Review");
        assert.equal(renameInput.selectionStart, 2);
        assert.equal(renameInput.selectionEnd, 8);
        assert.equal(renameInput.selectionDirection, "forward");
        assert.equal(state.renamingTabId, "tab-2");
        assert.equal(state.renamingDraftValue, "Agent Review");

        // Same <svg> and <use> DOM nodes updated in-place!
        assert.equal(pill0Before.querySelector(".tab-status-icon"), workingIcon);
        assert.equal(workingIcon.querySelector("use"), workingUse);
        assert.equal(
            workingUse.getAttribute("href"),
            `#status-icon-working-${expectedWorkingFrames[step]}`,
        );
        assert.equal(
            workingUse.getAttribute("xlink:href"),
            `#status-icon-working-${expectedWorkingFrames[step]}`,
        );
        assert.equal(
            idleUse.getAttribute("href"),
            `#status-icon-idle-${expectedIdleFrames[step]}`,
        );
        assert.equal(
            idleUse.getAttribute("xlink:href"),
            `#status-icon-idle-${expectedIdleFrames[step]}`,
        );
    }

    controller.dispose();
});

test("disarms animation timer when all visible tabs have status none or document.hidden is true", () => {
    const timers = createFakeTimerHarness(2000);
    const {
        doc,
        tabListEl,
        newTabBtnEl,
        fitBtnEl,
        getReplaceChildrenCount,
    } = createMockTabStripDom();
    const state = createInitialViewState();

    // Active ws-1 has only status "none"; inactive ws-2 has "working".
    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: "Idle WS", tab_ids: ["tab-1"], last_active_tab_id: "tab-1" },
            { id: "ws-2", name: "Bg WS", tab_ids: ["tab-2"], last_active_tab_id: "tab-2" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "zsh", agent_status: "none" },
            { id: "tab-2", workspace_id: "ws-2", title: "codex", agent_status: "working" },
        ],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });

    assert.equal(computeActiveStatusAnimIntervalMs(state), null);

    const controller = createTabStripController({
        state,
        tabListEl,
        newTabBtnEl,
        fitBtnEl,
        doc,
        now: timers.now,
        setTimeoutImpl: timers.setTimeoutImpl,
        clearTimeoutImpl: timers.clearTimeoutImpl,
    });
    assert.equal(doc.listenerCount("visibilitychange"), 1);

    controller.renderTabStrip();
    assert.equal(controller.isStatusAnimTimerArmed(), false);
    assert.equal(timers.activeCount, 0, "inactive workspace working tab must NOT arm timer");

    // Updating inactive workspace tab must NOT rebuild active tab strip or arm timer.
    const replaceBeforeBgUpdate = getReplaceChildrenCount();
    controller.applyTabStatus({ type: "tab_status", tab_id: "tab-2", status: "error" });
    assert.equal(state.tabsById.get("tab-2").agent_status, "error");
    assert.equal(getReplaceChildrenCount(), replaceBeforeBgUpdate);
    assert.equal(timers.activeCount, 0);

    // Arm visible tab in ws-1 -> 125ms timer starts.
    controller.applyTabStatus({ type: "tab_status", tab_id: "tab-1", status: "working" });
    assert.equal(controller.isStatusAnimTimerArmed(), true);
    assert.equal(timers.activeCount, 1);
    assert.equal(timers.listActive()[0].delay, 125);

    // Hiding document immediately disarms timer (zero idle ticks while hidden).
    doc.hidden = true;
    doc.dispatchEvent({ type: "visibilitychange" });
    assert.equal(controller.isStatusAnimTimerArmed(), false);
    assert.equal(timers.activeCount, 0);
    assert.equal(timers.advanceBy(500), 0, "no ticks may fire while document.hidden is true");

    // Becoming visible immediately syncs current frame in-place without rebuilding DOM and re-arms timer.
    const replaceBeforeResume = getReplaceChildrenCount();
    const useEl = tabListEl.querySelector(".tab-status-icon")?.querySelector("use");
    assert.ok(useEl);
    doc.hidden = false;
    doc.dispatchEvent({ type: "visibilitychange" });
    assert.equal(getReplaceChildrenCount(), replaceBeforeResume, "visibility resume must update in-place");
    assert.equal(useEl.getAttribute("href"), "#status-icon-working-4");
    assert.equal(controller.isStatusAnimTimerArmed(), true);
    assert.equal(timers.activeCount, 1);

    // Clearing visible tab back to "none" disarms timer completely.
    controller.applyTabStatus({ type: "tab_status", tab_id: "tab-1", status: "none" });
    assert.equal(controller.isStatusAnimTimerArmed(), false);
    assert.equal(timers.activeCount, 0);

    // Switching from a workspace with active status to a workspace with all-"none" disarms timer.
    state.viewedWorkspaceId = "ws-2";
    state.viewedTabId = "tab-2";
    controller.renderTabStrip();
    assert.equal(controller.isStatusAnimTimerArmed(), true);
    assert.equal(timers.activeCount, 1);

    state.viewedWorkspaceId = "ws-1";
    state.viewedTabId = "tab-1";
    controller.renderTabStrip();
    assert.equal(controller.isStatusAnimTimerArmed(), false);
    assert.equal(timers.activeCount, 0);

    controller.dispose();
    assert.equal(doc.listenerCount("visibilitychange"), 0);
});

test("uses 250ms cadence for idle-only tabs and 125ms cadence when working/done/error/blocked is visible", () => {
    const timers = createFakeTimerHarness(0);
    const { doc, tabListEl, newTabBtnEl, fitBtnEl } = createMockTabStripDom();
    const state = createInitialViewState();

    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: "Main", tab_ids: ["tab-1", "tab-2"], last_active_tab_id: "tab-1" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "claude", agent_status: "idle" },
            { id: "tab-2", workspace_id: "ws-1", title: "shell", agent_status: "none" },
        ],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });

    const controller = createTabStripController({
        state,
        tabListEl,
        newTabBtnEl,
        fitBtnEl,
        doc,
        now: timers.now,
        setTimeoutImpl: timers.setTimeoutImpl,
        clearTimeoutImpl: timers.clearTimeoutImpl,
    });
    controller.renderTabStrip();

    // Idle-only -> 250ms cadence, single timer.
    assert.equal(controller.getActiveStatusAnimIntervalMs(), 250);
    assert.equal(timers.activeCount, 1);
    assert.equal(timers.listActive()[0].delay, 250);

    // Advancing 125ms does not fire idle timer yet.
    assert.equal(timers.advanceBy(125), 0);
    // Advancing another 125ms (total 250ms) fires 1 tick and schedules next at 250ms.
    assert.equal(timers.advanceBy(125), 1);
    assert.equal(tabListEl.children[0].querySelector("use")?.getAttribute("href"), "#status-icon-idle-1");
    assert.equal(timers.activeCount, 1);
    assert.equal(timers.listActive()[0].delay, 250);

    // Each fast status escalates cadence to 125ms, and returning to none drops back to 250ms.
    for (const fastStatus of ["working", "done", "error", "blocked"]) {
        controller.applyTabStatus({ type: "tab_status", tab_id: "tab-2", status: fastStatus });
        assert.equal(controller.getActiveStatusAnimIntervalMs(), 125);
        assert.equal(timers.activeCount, 1, `must keep exactly 1 timer for ${fastStatus}`);
        assert.equal(timers.listActive()[0].delay, 125, `${fastStatus} must schedule 125ms cadence`);

        const useFast = tabListEl.children[1].querySelector("use");
        const hrefBefore = useFast?.getAttribute("href");
        assert.equal(timers.advanceBy(125), 1);
        assert.notEqual(useFast?.getAttribute("href"), hrefBefore, `${fastStatus} must advance after 125ms`);
        assert.equal(timers.activeCount, 1);
        assert.equal(timers.listActive()[0].delay, 125);

        // Advance another 125ms so clock stays aligned on a 250ms boundary before dropping back to idle-only.
        assert.equal(timers.advanceBy(125), 1);

        controller.applyTabStatus({ type: "tab_status", tab_id: "tab-2", status: "none" });
        assert.equal(controller.getActiveStatusAnimIntervalMs(), 250);
        assert.equal(timers.activeCount, 1);
        assert.equal(timers.listActive()[0].delay, 250);
    }

    // Re-rendering mid-interval (e.g. from tab_title update) must NOT reset/starve the active timer.
    const timerBeforeRerender = timers.listActive()[0];
    assert.equal(timers.advanceBy(100), 0);
    controller.renderTabStrip();
    assert.equal(timers.activeCount, 1);
    assert.equal(timers.listActive()[0].id, timerBeforeRerender.id, "mid-interval renderTabStrip must keep active timer");
    assert.equal(timers.advanceBy(150), 1, "original timer must still fire at the 250ms boundary");

    controller.dispose();
});

test("web/js/app.js and web/style.css wire tab_status, sprite preload, and .tab-status-icon styles", () => {
    const dir = path.dirname(fileURLToPath(import.meta.url));
    const appSrc = fs.readFileSync(path.join(dir, "..", "js", "app.js"), "utf8");
    const cssSrc = fs.readFileSync(path.join(dir, "..", "style.css"), "utf8");

    assert.match(appSrc, /ensureStatusIconSpriteLoaded/);
    assert.match(appSrc, /case\s+"tab_status"\s*:/);
    assert.match(appSrc, /visibilitychange/);
    assert.match(cssSrc, /\.tab-status-icon\s*\{/);
    assert.match(cssSrc, /pointer-events:\s*none/);
});

test("sanitizeTabDisplayTitle and formatTabTitle match Rust spinner/emoji stripping rules", () => {
    assert.equal(sanitizeTabDisplayTitle("◐ Claude Code", false), "Claude Code");
    assert.equal(sanitizeTabDisplayTitle("✳ Claude Code", true), "Claude Code");
    assert.equal(sanitizeTabDisplayTitle("⠐ 🐋 Greeting", true), "Greeting");
    assert.equal(sanitizeTabDisplayTitle("✦ 🐋 Greeting", false), "🐋 Greeting");
    assert.equal(sanitizeTabDisplayTitle("✓ Build passed", false), "✓ Build passed");
    assert.equal(sanitizeTabDisplayTitle("✓ Build passed", true), "Build passed");
    assert.equal(sanitizeTabDisplayTitle("✳", true), "✳");
    assert.equal(
        formatTabTitle({ title: "⠐ 🐋 Greeting", agent_status: "working" }),
        "Greeting",
    );
    assert.equal(
        formatTabTitle({ title: "⠐ 🐋 Greeting", custom_title: "🐋 Custom", agent_status: "working" }),
        "🐋 Custom",
    );
});

test("formatTabTitle priority: custom_title > sanitized title > initial_title > cwd leaf > default", () => {
    assert.equal(
        formatTabTitle({
            custom_title: "Pinned",
            title: "Live",
            initial_title: "repo-1",
            cwd: "/tmp/other",
        }),
        "Pinned",
    );
    assert.equal(
        formatTabTitle({
            title: "⠐ Live",
            agent_status: "working",
            initial_title: "repo-1",
            cwd: "/tmp/other",
        }),
        "Live",
    );
    assert.equal(
        formatTabTitle({
            title: "",
            initial_title: "repo-1",
            cwd: "/tmp/other",
        }),
        "repo-1",
    );
    assert.equal(
        formatTabTitle({
            title: "   ",
            initial_title: "   ",
            cwd: "/tmp/other",
        }),
        "other",
    );
    assert.equal(
        formatTabTitle({
            title: "",
            initial_title: null,
            cwd: null,
        }, 0),
        "Tab 1",
    );
});

test("performCreateTab sends source_tab_id and cwd only when active tab belongs to target workspace", () => {
    const state = createInitialViewState();
    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws1", name: "Work", tab_ids: ["tab1"], last_active_tab_id: "tab1" },
            { id: "ws2", name: "Empty", tab_ids: [], last_active_tab_id: null },
        ],
        tabs: [
            { id: "tab1", workspace_id: "ws1", title: "Shell", cwd: "/tmp/ws1-proj" },
        ],
        active_workspace_id: "ws1",
    });

    const sent = [];
    const target = { cols: 100, rows: 30, cell_w_px: 9, cell_h_px: 18 };

    assert.equal(performCreateTab(state, "ws1", target, (msg) => sent.push(msg)), true);
    assert.deepEqual(sent[0], {
        type: "create_tab",
        workspace_id: "ws1",
        source_tab_id: "tab1",
        cwd: "/tmp/ws1-proj",
        cols: 100,
        rows: 30,
        cell_w_px: 9,
        cell_h_px: 18,
    });

    // When target workspace has no active tab (empty ws2 while viewedTabId still belongs to ws1 or is null):
    assert.equal(performCreateTab(state, "ws2", target, (msg) => sent.push(msg)), true);
    assert.deepEqual(sent[1], {
        type: "create_tab",
        workspace_id: "ws2",
        source_tab_id: null,
        cwd: null,
        cols: 100,
        rows: 30,
        cell_w_px: 9,
        cell_h_px: 18,
    });

    state.viewedWorkspaceId = "ws2";
    state.viewedTabId = null;
    assert.equal(performCreateTab(state, "ws2", target, (msg) => sent.push(msg)), true);
    assert.deepEqual(sent[2], {
        type: "create_tab",
        workspace_id: "ws2",
        source_tab_id: null,
        cwd: null,
        cols: 100,
        rows: 30,
        cell_w_px: 9,
        cell_h_px: 18,
    });
});

test("formatWorkspaceLabel returns trimmed name or plain Workspace without numeric index, and popover omits ws-row-count", () => {
    assert.equal(formatWorkspaceLabel({ name: "  Backend  " }, 0), "Backend");
    assert.equal(formatWorkspaceLabel({ name: "Workspace-1" }, 1), "Workspace-1");
    assert.equal(formatWorkspaceLabel({ name: null }, 0), "Workspace");
    assert.equal(formatWorkspaceLabel({ name: "   " }, 3), "Workspace");
    assert.equal(formatWorkspaceLabel(null, 5), "Workspace");

    const dir = path.dirname(fileURLToPath(import.meta.url));
    const appSrc = fs.readFileSync(path.join(dir, "..", "js", "app.js"), "utf8");
    assert.doesNotMatch(appSrc, /ws-row-count/);
});

test("createTerminalPane auto-copies drag selection on left mouseup without clearing selection or duplicating on plain click", () => {
    const stageListeners = new Map();
    const globalListeners = new Map();
    const origAdd = globalThis.addEventListener;
    const origRemove = globalThis.removeEventListener;

    globalThis.addEventListener = (type, fn) => {
        if (!globalListeners.has(type)) globalListeners.set(type, new Set());
        globalListeners.get(type).add(fn);
    };
    globalThis.removeEventListener = (type, fn) => {
        globalListeners.get(type)?.delete(fn);
    };

    try {
        const stageEl = {
            clientWidth: 960,
            clientHeight: 600,
            getBoundingClientRect: () => ({ width: 960, height: 600 }),
            classList: { toggle() {} },
            addEventListener(type, fn) {
                if (!stageListeners.has(type)) stageListeners.set(type, new Set());
                stageListeners.get(type).add(fn);
            },
            removeEventListener(type, fn) {
                stageListeners.get(type)?.delete(fn);
            },
        };
        const mountEl = { style: {}, replaceChildren() {} };
        const wsClient = {
            isConnected: () => true,
            attachTab() {},
            detachTab() {},
            resizeTab() {},
            setFocus() {},
            sendPtyInput() {},
        };

        let termInst = null;
        let clearCount = 0;
        class SelectableTerminal {
            constructor(opts) {
                this.cols = opts.cols;
                this.rows = opts.rows;
                this.options = { ...opts };
                this._sel = "";
                this._selListeners = new Set();
                this._core = { _renderService: { dimensions: { css: { cell: { width: 8, height: 16 } } } } };
                this.parser = {
                    registerCsiHandler: () => ({ dispose() {} }),
                    registerOscHandler: () => ({ dispose() {} }),
                    registerDcsHandler: () => ({ dispose() {} }),
                };
                termInst = this;
            }
            loadAddon() {}
            open() {}
            onData() { return { dispose() {} }; }
            onBinary() { return { dispose() {} }; }
            onSelectionChange(cb) {
                this._selListeners.add(cb);
                return { dispose: () => this._selListeners.delete(cb) };
            }
            triggerSelection(text) {
                this._sel = text;
                for (const cb of this._selListeners) cb();
            }
            hasSelection() { return this._sel.length > 0; }
            getSelection() { return this._sel; }
            clearSelection() {
                clearCount += 1;
                this._sel = "";
            }
            resize(c, r) { this.cols = c; this.rows = r; }
            reset() {}
            write(_d, cb) { cb?.(); }
            focus() {}
            dispose() {}
        }

        const copied = [];
        const pane = createTerminalPane({
            stageEl,
            mountEl,
            wsClient,
            allowScale: false,
            onAutoCopySelection: (text) => copied.push(text),
            TerminalImpl: SelectableTerminal,
            FitAddonImpl: class { activate() {} dispose() {} },
        });
        pane.attachTab("tab-auto-copy", { isReconnect: false });

        const fireStage = (type, ev) => {
            for (const fn of stageListeners.get(type) ?? []) fn(ev);
        };
        const fireGlobal = (type, ev) => {
            for (const fn of globalListeners.get(type) ?? []) fn(ev);
        };

        // 1. Left-mouse drag selection -> copies once on mouseup, does NOT clear selection.
        fireStage("mousedown", { button: 0 });
        termInst.triggerSelection("cargo test -p dorat-pty");
        fireGlobal("mouseup", { button: 0 });
        assert.deepEqual(copied, ["cargo test -p dorat-pty"]);
        assert.equal(clearCount, 0);
        assert.equal(pane.getSelectedText(), "cargo test -p dorat-pty");

        // 2. Plain left click without selection change -> must NOT re-copy existing selection.
        fireStage("mousedown", { button: 0 });
        fireGlobal("mouseup", { button: 0 });
        assert.deepEqual(copied, ["cargo test -p dorat-pty"]);

        // 3. Right-click -> ignored.
        fireStage("mousedown", { button: 2 });
        termInst.triggerSelection("ignored right click");
        fireGlobal("mouseup", { button: 2 });
        assert.deepEqual(copied, ["cargo test -p dorat-pty"]);

        // 4. Left-drag ending in empty selection -> must NOT copy.
        fireStage("mousedown", { button: 0 });
        termInst.triggerSelection("");
        fireGlobal("mouseup", { button: 0 });
        assert.deepEqual(copied, ["cargo test -p dorat-pty"]);

        pane.dispose();
    } finally {
        globalThis.addEventListener = origAdd;
        globalThis.removeEventListener = origRemove;
    }
});

test("copyTextToClipboard HTTP fallback restores terminal focus only when terminal was focused", async () => {
    let restoreCount = 0;
    let copiedViaExec = "";
    const termInput = { id: "xterm-textarea" };
    const modalInput = { id: "modal-input" };
    const terminalMountEl = {
        contains(el) {
            return el === termInput;
        },
    };
    const makeDoc = (activeEl) => ({
        activeElement: activeEl,
        body: {
            appendChild(el) {
                this.lastChild = el;
            },
        },
        createElement(tag) {
            assert.equal(tag, "textarea");
            return {
                value: "",
                style: {},
                setAttribute() {},
                select() {
                    copiedViaExec = this.value;
                },
                remove() {
                    this.removed = true;
                },
            };
        },
        execCommand(cmd) {
            return cmd === "copy";
        },
    });

    const ok1 = await copyTextToClipboard("hello http", {
        nav: {},
        doc: makeDoc(termInput),
        terminalMountEl,
        onRestoreFocus: () => {
            restoreCount += 1;
        },
    });
    assert.equal(ok1, true);
    assert.equal(copiedViaExec, "hello http");
    assert.equal(restoreCount, 1);

    // When focus was elsewhere (e.g. a modal input), fallback must NOT steal focus back to terminal.
    const ok2 = await copyTextToClipboard("from modal", {
        nav: {},
        doc: makeDoc(modalInput),
        terminalMountEl,
        onRestoreFocus: () => {
            restoreCount += 1;
        },
    });
    assert.equal(ok2, true);
    assert.equal(restoreCount, 1);
});

test("resolveTabStatusIcon and applyTabStatusMessage handle runtime_status.task_state strictly below agent_status", () => {
    // Active agent_status always wins over runtime_status.task_state
    assert.equal(
        resolveTabStatusIcon({
            agent_status: "idle",
            runtime_status: { task_state: "blocked" },
        }),
        "idle",
    );
    assert.equal(
        resolveTabStatusIcon({
            agent_status: "working",
            runtime_status: { task_state: "error" },
        }),
        "working",
    );

    // When agent_status is "none", runtime_status.task_state resolves blocked/error/done/working
    for (const ts of ["blocked", "error", "done", "working"]) {
        assert.equal(
            resolveTabStatusIcon({
                agent_status: "none",
                runtime_status: { task_state: ts },
            }),
            ts,
        );
    }
    assert.equal(
        resolveTabStatusIcon({
            agent_status: "none",
            runtime_status: { task_state: "none" },
        }),
        "none",
    );

    // applyTabStatusMessage updates runtime_status and triggers tab strip render + animation timer
    const timers = createFakeTimerHarness(1000);
    const { doc, tabListEl, newTabBtnEl, fitBtnEl } = createMockTabStripDom();
    const state = createInitialViewState();
    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: "Main", tab_ids: ["tab-1"], last_active_tab_id: "tab-1" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "cargo test", agent_status: "none" },
        ],
        active_workspace_id: "ws-1",
    });

    const controller = createTabStripController({
        state,
        tabListEl,
        newTabBtnEl,
        fitBtnEl,
        doc,
        now: timers.now,
        setTimeoutImpl: timers.setTimeoutImpl,
        clearTimeoutImpl: timers.clearTimeoutImpl,
    });
    controller.renderTabStrip();
    assert.equal(tabListEl.children[0].querySelector(".tab-status-icon"), null);
    assert.equal(controller.isStatusAnimTimerArmed(), false);

    const res = controller.applyTabStatus({
        type: "tab_status",
        tab_id: "tab-1",
        status: "none",
        runtime_status: { task_state: "blocked", task_name: "sudo" },
    });
    assert.equal(res.changed, true);
    assert.equal(res.resolvedStatus, "blocked");
    const icon = tabListEl.children[0].querySelector(".tab-status-icon");
    assert.ok(icon);
    assert.equal(icon.getAttribute("data-status-state"), "blocked");
    assert.equal(controller.isStatusAnimTimerArmed(), true);

    controller.dispose();
});

test("createDesktopNotificationManager overwrites slots by tag, includes subtitle, and closes on withdrawForTab", () => {
    const created = [];
    class FakeNotification {
        static permission = "granted";
        constructor(title, options) {
            this.title = title;
            this.options = options;
            this.closed = false;
            this.onclick = null;
            this.onclose = null;
            created.push(this);
        }
        close() {
            this.closed = true;
            this.onclose?.();
        }
    }

    let hidden = false;
    let viewedTabId = "tab-1";
    const selected = [];
    const manager = createDesktopNotificationManager({
        NotificationImpl: FakeNotification,
        getViewedTabId: () => viewedTabId,
        isDocumentHidden: () => hidden,
        onSelectTab: (id) => selected.push(id),
        onFocusWindow: () => {},
    });

    // Focused active tab when visible -> suppressed
    assert.equal(
        manager.deliver({
            tab_id: "tab-1",
            title: "Claude Code",
            subtitle: "Needs approval",
            body: "Run rm -rf?",
            slot_id: "agent:tab-1",
        }),
        null,
    );
    assert.equal(created.length, 0);

    // Background tab when visible -> delivered with tag = slot_id and subtitle + body
    const n1 = manager.deliver({
        tab_id: "tab-2",
        title: "Claude Code",
        subtitle: "Needs input",
        body: "Approve tool call?",
        slot_id: "agent:tab-2",
    });
    assert.ok(n1);
    assert.equal(n1.title, "Claude Code");
    assert.equal(n1.options.tag, "agent:tab-2");
    assert.equal(n1.options.body, "Needs input\nApprove tool call?");
    assert.equal(manager.getActiveCount(), 1);

    // Subsequent notification for same slot_id overwrites same slot key
    const n2 = manager.deliver({
        tab_id: "tab-2",
        title: "Claude Code",
        body: "Finished",
        slot_id: "agent:tab-2",
    });
    assert.ok(n2);
    assert.equal(n2.options.tag, "agent:tab-2");
    assert.equal(n2.options.body, "Finished");
    assert.equal(manager.getActiveCount(), 1);

    // Switching to tab-2 withdraws its notifications via .close()
    assert.equal(manager.withdrawForTab("tab-2"), 1);
    assert.equal(n2.closed, true);
    assert.equal(manager.getActiveCount(), 0);

    // Hidden document delivers even for viewedTabId, and focus regain withdraws it
    hidden = true;
    const n3 = manager.deliver({
        tab_id: "tab-1",
        title: "cargo test",
        subtitle: "Tests failed",
        body: "2 failed",
        slot_id: "task:tab-1",
    });
    assert.ok(n3);
    assert.equal(n3.options.tag, "task:tab-1");
    assert.equal(manager.withdrawForTab("tab-1"), 1);
    assert.equal(n3.closed, true);

    // P2-07: Visible (hidden=false) but unfocused browser window MUST deliver notifications
    // even for the currently viewed tab (e.g. browser side-by-side with an editor)!
    let focused = false;
    const unfocusedCreated = [];
    class MockUnfocusedNotification {
        static permission = "granted";
        constructor(title, options) {
            this.title = title;
            this.options = options;
            this.closed = false;
            unfocusedCreated.push(this);
        }
        close() {
            this.closed = true;
        }
    }
    const unfocusedMgr = createDesktopNotificationManager({
        NotificationImpl: MockUnfocusedNotification,
        getViewedTabId: () => "tab-1",
        isDocumentHidden: () => false,
        isWindowFocused: () => focused,
    });
    const nUnfocused = unfocusedMgr.deliver({
        tab_id: "tab-1",
        title: "Codex",
        subtitle: "Needs input",
        body: "Approve?",
        slot_id: "agent:tab-1",
    });
    assert.ok(nUnfocused, "P2-07: visible unfocused window must deliver active-tab notification");
    assert.equal(unfocusedCreated.length, 1);

    // Once window regains focus (visible + focused), active-tab notifications are suppressed again.
    focused = true;
    assert.equal(
        unfocusedMgr.deliver({
            tab_id: "tab-1",
            title: "Codex",
            body: "Should be suppressed",
            slot_id: "agent:tab-1",
        }),
        null,
    );
});

test("performReopenClosedTab and reconcileStateSnapshot track closed_tab_count and reopened tab switching", () => {
    const state = createInitialViewState();
    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: "Main", tab_ids: ["tab-1"], last_active_tab_id: "tab-1" },
        ],
        tabs: [{ id: "tab-1", workspace_id: "ws-1", title: "zsh" }],
        active_workspace_id: "ws-1",
        closed_tab_count: 0,
    });

    const sent = [];
    const target = { cols: 120, rows: 40, cell_w_px: 9, cell_h_px: 18 };
    assert.equal(state.closedTabCount, 0);
    assert.equal(performReopenClosedTab(state, target, (m) => sent.push(m)), false);
    assert.equal(sent.length, 0);

    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: "Main", tab_ids: ["tab-1"], last_active_tab_id: "tab-1" },
        ],
        tabs: [{ id: "tab-1", workspace_id: "ws-1", title: "zsh" }],
        active_workspace_id: "ws-1",
        closed_tab_count: 3,
    });
    assert.equal(state.closedTabCount, 3);
    assert.equal(performReopenClosedTab(state, target, (m) => sent.push(m)), true);
    assert.deepEqual(sent[0], {
        type: "reopen_closed_tab",
        workspace_id: "ws-1",
        cols: 120,
        rows: 40,
        cell_w_px: 9,
        cell_h_px: 18,
    });

    // Pending reopened tab switches active workspace and tab upon next snapshot
    state.pendingReopenedTabId = "tab-reopened";
    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: "Main", tab_ids: ["tab-1"], last_active_tab_id: "tab-1" },
            { id: "ws-2", name: "API", tab_ids: ["tab-reopened"], last_active_tab_id: "tab-reopened" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "zsh" },
            { id: "tab-reopened", workspace_id: "ws-2", title: "api" },
        ],
        active_workspace_id: "ws-1",
        closed_tab_count: 2,
    });
    assert.equal(state.viewedWorkspaceId, "ws-2");
    assert.equal(state.viewedTabId, "tab-reopened");
    assert.equal(state.closedTabCount, 2);
});

test("shouldConfirmCloseTab and describeCloseTabGuard enforce P1-3 structured close guard and never show idle root shell", () => {
    // 1. Idle running shell -> no confirmation
    const idleShell = {
        id: "t1",
        cwd: "/Users/dev/project",
        exit_state: { kind: "running" },
        agent_status: "none",
        runtime_status: {
            shell_state: "prompt",
            foreground_process: "zsh",
            foreground_is_child: false,
            high_output: false,
            task_state: "none",
        },
    };
    assert.equal(shouldConfirmCloseTab(idleShell), false);
    assert.equal(describeCloseTabGuard(idleShell), null);

    // 2. Exited tab -> no confirmation even if agent_status was working
    assert.equal(
        shouldConfirmCloseTab({
            ...idleShell,
            exit_state: { kind: "exited_abnormal", code: 1 },
            agent_status: "working",
        }),
        false,
    );

    // 3. Done / Error agent without running command -> no confirmation
    assert.equal(shouldConfirmCloseTab({ ...idleShell, agent_status: "done" }), false);
    assert.equal(shouldConfirmCloseTab({ ...idleShell, agent_status: "error" }), false);

    // 4. Active Coding Agent + child process + cwd -> all 3 structured rows
    const activeAgentAndChild = {
        id: "t2",
        cwd: "/Users/dev/dorat",
        exit_state: { kind: "running" },
        agent_status: "blocked",
        runtime_status: {
            active_agent_name: "Claude Code",
            foreground_process: "cargo",
            foreground_is_child: true,
            shell_state: "running",
            high_output: false,
            task_state: "none",
        },
    };
    assert.equal(shouldConfirmCloseTab(activeAgentAndChild), true);
    const guard1 = describeCloseTabGuard(activeAgentAndChild);
    assert.deepEqual(guard1.activeAgent, { name: "Claude Code", status: "blocked" });
    assert.equal(guard1.programName, "cargo");
    assert.equal(guard1.cwd, "/Users/dev/dorat");
    assert.match(guard1.rows.agent, /Claude Code/);
    assert.match(guard1.rows.program, /cargo/);
    assert.match(guard1.rows.directory, /\/Users\/dev\/dorat/);

    // 5. Running shell command WITHOUT foreground_is_child -> NEVER shows "zsh"; uses generic program text
    const shellRunningNoChild = {
        id: "t3",
        cwd: "/tmp/work",
        exit_state: { kind: "running" },
        agent_status: "none",
        runtime_status: {
            foreground_process: "zsh",
            foreground_is_child: false,
            shell_state: "running",
            high_output: false,
            task_state: "none",
        },
    };
    const guard2 = describeCloseTabGuard(shellRunningNoChild);
    assert.ok(guard2);
    assert.equal(guard2.activeAgent, null);
    assert.equal(guard2.programName, null);
    assert.equal(guard2.hasRunningCommand, true);
    assert.doesNotMatch(guard2.rows.program, /zsh/i);
    assert.match(guard2.rows.program, /Running command/);

    // 6. Active task_state without child uses task_name; idle agent defaults to "Coding Agent"
    const taskAndDefaultAgent = {
        id: "t4",
        cwd: "",
        exit_state: { kind: "running" },
        agent_status: "idle",
        runtime_status: {
            foreground_process: "bash",
            foreground_is_child: false,
            shell_state: "prompt",
            high_output: false,
            task_state: "working",
            task_name: "pytest",
        },
    };
    const guard3 = describeCloseTabGuard(taskAndDefaultAgent);
    assert.deepEqual(guard3.activeAgent, { name: "Coding Agent", status: "idle" });
    assert.equal(guard3.programName, "pytest");
    assert.equal(guard3.cwd, null);
    assert.equal(guard3.rows.directory, null);
    assert.match(guard3.rows.agent, /Coding Agent/);
    assert.match(guard3.rows.program, /pytest/);

    // 7. High output triggers close guard without exposing root shell
    assert.equal(
        shouldConfirmCloseTab({
            ...idleShell,
            runtime_status: { ...idleShell.runtime_status, high_output: true },
        }),
        true,
    );

    // 8. Verify index.html wires #reopen-tab-btn and #confirm-close-tab-modal offline
    const dir = path.dirname(fileURLToPath(import.meta.url));
    const htmlSrc = fs.readFileSync(path.join(dir, "..", "index.html"), "utf8");
    assert.match(htmlSrc, /id="reopen-tab-btn"/);
    assert.match(htmlSrc, /id="confirm-close-tab-modal"/);
    assert.match(htmlSrc, /id="tab-context-menu"/);
    assert.match(htmlSrc, /id="tab-context-submenu"/);
    assert.doesNotMatch(htmlSrc, /https?:\/\//i);
});

test("tab right-click dispatches onTabContextMenu and pure tab menu helpers emit create/move controls", () => {
    const timers = createFakeTimerHarness();
    const { doc, tabListEl, newTabBtnEl, fitBtnEl } = createMockTabStripDom();
    const state = createInitialViewState();
    reconcileStateSnapshot(state, {
        workspaces: [
            { id: "ws-1", name: "Frontend", icon: "code", tab_ids: ["tab-1", "tab-2"] },
            { id: "ws-2", name: "Backend", icon: "server", tab_ids: ["tab-3"] },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "zsh", cwd: "/tmp/fe1", exit_state: { kind: "running" } },
            { id: "tab-2", workspace_id: "ws-1", title: "claude", cwd: "/tmp/fe2", exit_state: { kind: "running" } },
            { id: "tab-3", workspace_id: "ws-2", title: "cargo", cwd: "/tmp/be", exit_state: { kind: "running" } },
        ],
        active_workspace_id: "ws-1",
    });

    const ctxCalls = [];
    const controller = createTabStripController({
        state,
        tabListEl,
        newTabBtnEl,
        fitBtnEl,
        doc,
        onTabContextMenu: (tabId, x, y) => ctxCalls.push({ tabId, x, y }),
        now: timers.now,
        setTimeoutImpl: timers.setTimeoutImpl,
        clearTimeoutImpl: timers.clearTimeoutImpl,
    });
    controller.renderTabStrip();

    const ev = tabListEl.children[1].dispatchEvent({
        type: "contextmenu",
        clientX: 240,
        clientY: 22,
    });
    assert.equal(ev.defaultPrevented, true);
    assert.equal(ev.propagationStopped, true);
    assert.deepEqual(ctxCalls, [{ tabId: "tab-2", x: 240, y: 22 }]);

    // performCreateTabFromSource prefers the right-clicked tab over viewedTabId.
    state.viewedTabId = "tab-1";
    const sent = [];
    assert.equal(
        performCreateTabFromSource(
            state,
            "ws-1",
            "tab-2",
            { cols: 100, rows: 30, cell_w_px: 9, cell_h_px: 18 },
            (msg) => sent.push(msg),
        ),
        true,
    );
    assert.deepEqual(sent[0], {
        type: "create_tab",
        workspace_id: "ws-1",
        source_tab_id: "tab-2",
        cwd: "/tmp/fe2",
        cols: 100,
        rows: 30,
        cell_w_px: 9,
        cell_h_px: 18,
    });

    // performMoveTabToWorkspace rejects same-workspace & unknown workspace, emits move_tab_to_workspace otherwise.
    assert.equal(
        performMoveTabToWorkspace(state, "tab-2", "ws-1", (msg) => sent.push(msg)),
        false,
    );
    assert.equal(
        performMoveTabToWorkspace(state, "tab-2", "ws-missing", (msg) => sent.push(msg)),
        false,
    );
    assert.equal(
        performMoveTabToWorkspace(state, "tab-2", "ws-2", (msg) => sent.push(msg)),
        true,
    );
    assert.deepEqual(sent[1], {
        type: "move_tab_to_workspace",
        tab_id: "tab-2",
        target_workspace_id: "ws-2",
    });

    // computeSubmenuPosition opens to the right when room exists and flips left near viewport edge.
    const posRight = computeSubmenuPosition(
        { left: 100, right: 276, top: 36 },
        90,
        180,
        120,
        1024,
        720,
    );
    assert.deepEqual(posRight, { left: 280, top: 90 });

    const posFlipped = computeSubmenuPosition(
        { left: 820, right: 996, top: 36 },
        660,
        180,
        120,
        1024,
        720,
    );
    assert.deepEqual(posFlipped, { left: 636, top: 592 });

    controller.dispose();
});
