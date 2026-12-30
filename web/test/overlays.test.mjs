import test from "node:test";
import assert from "node:assert/strict";

import { setLanguage } from "../js/i18n.js";
import { createOverlayController } from "../js/overlays.js";

function createClassList() {
    const set = new Set();
    return {
        add(...names) {
            for (const n of names) set.add(n);
        },
        remove(...names) {
            for (const n of names) set.delete(n);
        },
        toggle(name, force) {
            if (force === undefined) {
                if (set.has(name)) {
                    set.delete(name);
                    return false;
                }
                set.add(name);
                return true;
            }
            if (force) {
                set.add(name);
            } else {
                set.delete(name);
            }
            return Boolean(force);
        },
        contains(name) {
            return set.has(name);
        },
    };
}

function createFakeEl(tag = "div", initial = {}, docRef = null) {
    const listeners = new Map();
    const attrs = new Map();
    const children = [];
    const el = {
        tagName: String(tag).toUpperCase(),
        hidden: false,
        disabled: false,
        value: "",
        textContent: "",
        title: "",
        type: "",
        className: "",
        style: {},
        dataset: {},
        classList: createClassList(),
        children,
        get childNodes() {
            return children;
        },
        rect: { left: 10, right: 186, top: 20, bottom: 52, width: 176, height: 32 },
        focusCount: 0,
        selectCount: 0,
        ...initial,
        addEventListener(type, fn) {
            if (!listeners.has(type)) {
                listeners.set(type, []);
            }
            listeners.get(type).push(fn);
        },
        removeEventListener(type, fn) {
            const list = listeners.get(type);
            if (!list) return;
            const idx = list.indexOf(fn);
            if (idx !== -1) list.splice(idx, 1);
        },
        listenerCount(type) {
            return (listeners.get(type) ?? []).length;
        },
        async dispatch(type, event = {}) {
            const list = [...(listeners.get(type) ?? [])];
            const ev = {
                target: this,
                defaultPrevented: false,
                stopped: false,
                preventDefault() {
                    this.defaultPrevented = true;
                },
                stopPropagation() {
                    this.stopped = true;
                },
                ...event,
            };
            for (const fn of list) {
                await fn(ev);
            }
            return ev;
        },
        setAttribute(name, val) {
            attrs.set(name, String(val));
        },
        getAttribute(name) {
            return attrs.get(name) ?? null;
        },
        appendChild(node) {
            if (node?.isFragment) {
                for (const c of node.children) children.push(c);
                node.children.length = 0;
            } else if (node) {
                children.push(node);
            }
            return node;
        },
        append(...nodes) {
            for (const n of nodes) this.appendChild(n);
        },
        replaceChildren(...nodes) {
            children.length = 0;
            for (const n of nodes) this.appendChild(n);
        },
        contains(target) {
            if (target === this) return true;
            return children.some((c) => c === target || c.contains?.(target));
        },
        querySelectorAll(selector) {
            const out = [];
            const walk = (node) => {
                for (const c of node.children ?? []) {
                    if (selector === "button:not(:disabled)" && c.tagName === "BUTTON" && !c.disabled) {
                        out.push(c);
                    }
                    walk(c);
                }
            };
            walk(this);
            return out;
        },
        getBoundingClientRect() {
            return this.rect;
        },
        focus() {
            this.focusCount += 1;
            if (docRef) docRef.activeElement = this;
        },
        select() {
            this.selectCount += 1;
        },
    };
    return el;
}

function createFakeDocument() {
    const doc = {
        activeElement: null,
        createElement(tag) {
            return createFakeEl(tag, {}, doc);
        },
        createElementNS(_ns, tag) {
            return createFakeEl(tag, {}, doc);
        },
        createDocumentFragment() {
            return {
                isFragment: true,
                children: [],
                appendChild(node) {
                    this.children.push(node);
                    return node;
                },
                append(...nodes) {
                    for (const n of nodes) this.appendChild(n);
                },
            };
        },
    };
    return doc;
}

function createOverlayHarness({
    connected = true,
    coarsePointer = false,
    terminalPane = null,
    localTarget = { cols: 120, rows: 40, cell_w_px: 8, cell_h_px: 16 },
    workspaces = [
        { id: "ws-1", name: "Main", displayLabel: "Main", icon: "terminal", tab_ids: ["tab-1"] },
        { id: "ws-2", name: "Ops", displayLabel: "Ops", icon: "rocket", tab_ids: [] },
    ],
} = {}) {
    const doc = createFakeDocument();
    const dom = {
        wsPickerBtn: createFakeEl("button", {}, doc),
        wsPopover: createFakeEl("div", { hidden: true }, doc),
        wsPopoverList: createFakeEl("div", {}, doc),
        wsPopoverNewBtn: createFakeEl("button", {}, doc),

        contextMenu: createFakeEl("div", { hidden: true }, doc),
        ctxCopyBtn: createFakeEl("button", {}, doc),
        ctxSearchBtn: createFakeEl("button", {}, doc),
        tabContextMenu: createFakeEl("div", { hidden: true }, doc),
        tabCtxNewBtn: createFakeEl("button", {}, doc),
        tabCtxRenameBtn: createFakeEl("button", {}, doc),
        tabCtxMoveBtn: createFakeEl("button", {}, doc),
        tabContextSubmenu: createFakeEl("div", { hidden: true }, doc),

        workspaceModal: createFakeEl("div", { hidden: true }, doc),
        workspaceForm: createFakeEl("form", {}, doc),
        workspaceNameInput: createFakeEl("input", {}, doc),
        workspaceModalIconBtn: createFakeEl("button", {}, doc),
        workspaceModalIconPreview: createFakeEl("span", {}, doc),
        workspaceModalIconLabel: createFakeEl("span", {}, doc),
        workspaceModalIconGrid: createFakeEl("div", { hidden: true }, doc),
        workspaceModalIconCaption: createFakeEl("span", {}, doc),
        workspaceModalIconCells: createFakeEl("div", {}, doc),
        workspaceCancelBtn: createFakeEl("button", {}, doc),

        pasteModal: createFakeEl("div", { hidden: true }, doc),
        pasteForm: createFakeEl("form", {}, doc),
        pasteTextarea: createFakeEl("textarea", {}, doc),
        pasteCancelBtn: createFakeEl("button", {}, doc),

        wsRenameModal: createFakeEl("div", { hidden: true }, doc),
        wsRenameForm: createFakeEl("form", {}, doc),
        wsRenameInput: createFakeEl("input", {}, doc),
        wsRenameCancelBtn: createFakeEl("button", {}, doc),

        wsIconModal: createFakeEl("div", { hidden: true }, doc),
        wsIconModalTitle: createFakeEl("h2", {}, doc),
        wsIconModalCaption: createFakeEl("span", {}, doc),
        wsIconModalGrid: createFakeEl("div", {}, doc),
        wsIconModalCancelBtn: createFakeEl("button", {}, doc),

        confirmDeleteModal: createFakeEl("div", { hidden: true }, doc),
        confirmDeleteTitle: createFakeEl("h2", {}, doc),
        confirmDeleteMessage: createFakeEl("p", {}, doc),
        confirmDeleteCancelBtn: createFakeEl("button", {}, doc),
        confirmDeleteConfirmBtn: createFakeEl("button", {}, doc),

        confirmCloseTabModal: createFakeEl("div", { hidden: true }, doc),
        confirmCloseTabTitle: createFakeEl("h2", {}, doc),
        confirmCloseTabPrompt: createFakeEl("p", {}, doc),
        confirmCloseTabDetails: createFakeEl("ul", {}, doc),
        confirmCloseTabCancelBtn: createFakeEl("button", {}, doc),
        confirmCloseTabConfirmBtn: createFakeEl("button", {}, doc),

        noticeModal: createFakeEl("div", { hidden: true }, doc),
        noticeTitle: createFakeEl("h2", {}, doc),
        noticeMessage: createFakeEl("p", {}, doc),
        noticeOkBtn: createFakeEl("button", {}, doc),

        settingsBtn: createFakeEl("button", {}, doc),
        settingsModal: createFakeEl("div", { hidden: true }, doc),
        settingsCloseBtn: createFakeEl("button", {}, doc),
        settingsDoneBtn: createFakeEl("button", {}, doc),
        settingsFontDecBtn: createFakeEl("button", {}, doc),
        settingsFontIncBtn: createFakeEl("button", {}, doc),
        settingsFontResetBtn: createFakeEl("button", {}, doc),
        settingsFontValue: createFakeEl("span", {}, doc),
        settingsFitBtn: createFakeEl("button", {}, doc),
        settingsSearchTemplate: createFakeEl("span", {}, doc),
        settingsServerInfo: createFakeEl("span", {}, doc),

        exitBanner: createFakeEl("div", { hidden: false }, doc),
    };

    const state = {
        workspaces,
        viewedWorkspaceId: workspaces[0]?.id ?? null,
        viewedTabId: "tab-1",
        popoverOpen: false,
        contextMenu: null,
        iconPickerWsId: null,
        renameModalWsId: null,
        noticeModal: null,
        confirmDeleteModalWsId: null,
        confirmCloseTabId: null,
        reopenPopoverAfterWorkspaceModal: false,
        modalSelectedIconId: "terminal",
        modalIconPickerOpen: false,
        settingsModalOpen: false,
        fontSize: 14,
        searchUrlTemplate: "https://example.com/?q={query}",
        serverInfo: { serverVersion: "1.2.3", vtBuildId: "vt-9" },
    };

    const dispatched = [];
    const executed = [];
    const copied = [];
    const renamed = [];

    const windowView = {
        dispatch(action) {
            dispatched.push(action);
            if (action.type === "close_context_menu") {
                state.contextMenu = null;
                return { effects: [{ type: "hide_context_menu" }] };
            }
            if (action.type === "close_tab_workspace_submenu") {
                if (state.contextMenu?.kind === "tab") state.contextMenu.submenuOpen = false;
                return { effects: [{ type: "hide_tab_submenu" }] };
            }
            if (action.type === "cancel_close_tab") {
                return {
                    effects: [{ type: "close_confirm_close_tab_modal", restoreFocus: action.restoreFocus }],
                };
            }
            if (action.type === "open_tab_workspace_submenu") {
                if (state.contextMenu?.kind === "tab") state.contextMenu.submenuOpen = true;
                return {
                    effects: [
                        {
                            type: "show_tab_submenu",
                            left: 190,
                            top: 30,
                            focusFirst: action.focusFirst,
                            items: [
                                { workspaceId: "ws-1", label: "Main", iconId: "terminal", isCurrent: true },
                                { workspaceId: "ws-2", label: "Ops", iconId: "rocket", isCurrent: false },
                            ],
                        },
                    ],
                };
            }
            return { effects: [{ type: "fx_for", action }] };
        },
    };

    let currentPane = terminalPane;
    const wsClient = { isConnected: () => connected };

    const controller = createOverlayController({
        dom,
        state,
        windowView,
        executeEffects(effects) {
            executed.push(...effects);
            for (const fx of effects) {
                controller.execute(fx);
            }
        },
        getWsClient: () => wsClient,
        getTerminalPane: () => currentPane,
        getLocalTarget: () => localTarget,
        getViewedWorkspace: () => state.workspaces.find((w) => w.id === state.viewedWorkspaceId) ?? null,
        isCoarsePointer: () => coarsePointer,
        copyToClipboard: async (text) => {
            copied.push(text);
        },
        beginInlineTabRename: (tabId) => {
            renamed.push(tabId);
        },
    });

    return {
        doc,
        dom,
        state,
        dispatched,
        executed,
        copied,
        renamed,
        controller,
        setTerminalPane(pane) {
            currentPane = pane;
        },
    };
}

async function withFakeGlobals(doc, fn) {
    const origDoc = globalThis.document;
    const origW = globalThis.innerWidth;
    const origH = globalThis.innerHeight;
    globalThis.document = doc;
    globalThis.innerWidth = 400;
    globalThis.innerHeight = 600;
    try {
        await fn();
    } finally {
        globalThis.document = origDoc;
        globalThis.innerWidth = origW;
        globalThis.innerHeight = origH;
    }
}

test("execute handles all overlay effects and returns false for unhandled effects", async () => {
    setLanguage("en");
    const h = createOverlayHarness();
    await withFakeGlobals(h.doc, () => {
        const { controller, dom, state } = h;

        assert.equal(controller.execute({ type: "show_app_view" }), false);
        assert.equal(controller.execute({ type: "render_tab_strip" }), false);
        assert.equal(controller.execute({ type: "send_control", msg: {} }), false);

        state.popoverOpen = true;
        assert.equal(controller.execute({ type: "render_workspace_button" }), true);
        assert.equal(dom.wsPickerBtn.getAttribute("aria-expanded"), "true");

        assert.equal(controller.execute({ type: "render_workspace_popover" }), true);
        assert.equal(dom.wsPopover.hidden, false);
        assert.equal(dom.wsPopoverList.children.length, 2);

        assert.equal(controller.execute({ type: "render_settings" }), true);
        assert.equal(dom.settingsFontValue.textContent, "14px");
        assert.equal(dom.settingsServerInfo.textContent, "Connected (1.2.3 · vt-9)");

        assert.equal(controller.execute({ type: "show_context_menu", left: 12, top: 34 }), true);
        assert.equal(dom.contextMenu.hidden, false);
        assert.equal(dom.contextMenu.style.left, "12px");
        assert.equal(dom.ctxCopyBtn.focusCount, 1);

        assert.equal(controller.execute({ type: "show_tab_context_menu", left: 56, top: 78 }), true);
        assert.equal(dom.tabContextMenu.hidden, false);
        assert.equal(dom.tabCtxNewBtn.focusCount, 1);

        assert.equal(
            controller.execute({
                type: "show_tab_submenu",
                left: 100,
                top: 20,
                focusFirst: true,
                items: [{ workspaceId: "ws-2", label: "Ops", iconId: "rocket", isCurrent: false }],
            }),
            true,
        );
        assert.equal(dom.tabContextSubmenu.hidden, false);
        assert.equal(dom.tabContextSubmenu.children[0].focusCount, 1);

        assert.equal(
            controller.execute({
                type: "refresh_tab_submenu",
                items: [{ workspaceId: "ws-1", label: "Main", iconId: "terminal", isCurrent: true }],
            }),
            true,
        );
        assert.equal(controller.execute({ type: "hide_tab_submenu" }), true);
        assert.equal(dom.tabContextSubmenu.hidden, true);
        assert.equal(controller.execute({ type: "hide_context_menu" }), true);
        assert.equal(dom.tabContextMenu.hidden, true);

        state.popoverOpen = true;
        assert.equal(controller.execute({ type: "close_workspace_popover" }), true);
        assert.equal(state.popoverOpen, false);

        assert.equal(controller.execute({ type: "open_notice_modal", title: "Heads up", message: "Bad URL" }), true);
        assert.equal(dom.noticeModal.hidden, false);
        assert.equal(dom.noticeTitle.textContent, "Heads up");
        assert.equal(dom.noticeMessage.textContent, "Bad URL");

        assert.equal(
            controller.execute({ type: "open_confirm_delete_modal", title: "Delete?", message: "Sure?" }),
            true,
        );
        assert.equal(dom.confirmDeleteModal.hidden, false);
        assert.equal(controller.execute({ type: "close_delete_modal" }), true);
        assert.equal(dom.confirmDeleteModal.hidden, true);

        dom.wsRenameModal.hidden = false;
        assert.equal(controller.execute({ type: "close_rename_modal" }), true);
        assert.equal(dom.wsRenameModal.hidden, true);

        assert.equal(
            controller.execute({
                type: "open_confirm_close_tab_modal",
                title: "Close tab?",
                prompt: "Running jobs:",
                detailRows: ["vim"],
            }),
            true,
        );
        assert.equal(dom.confirmCloseTabModal.hidden, false);
        assert.equal(dom.confirmCloseTabDetails.children[0].textContent, "vim");
        assert.equal(controller.execute({ type: "close_confirm_close_tab_modal", restoreFocus: false }), true);
        assert.equal(dom.confirmCloseTabModal.hidden, true);

        dom.workspaceModal.hidden = false;
        dom.pasteModal.hidden = false;
        dom.settingsModal.hidden = false;
        dom.exitBanner.hidden = false;
        assert.equal(controller.execute({ type: "close_overlays" }), true);
        assert.equal(controller.isAnyModalOpen(), false);
        assert.equal(dom.exitBanner.hidden, true);
    });
    h.controller.dispose();
});

test("modal open/close, focus restore, isAnyModalOpen, and closeTopmost Escape cascade", async () => {
    setLanguage("en");
    const pane = {
        focusCount: 0,
        focus() {
            this.focusCount += 1;
        },
        getFontSize: () => 18,
        fitNow() {},
        paste() {},
    };
    const h = createOverlayHarness({ terminalPane: pane });
    await withFakeGlobals(h.doc, () => {
        const { controller, dom, state } = h;

        assert.equal(controller.isAnyModalOpen(), false);
        controller.openPasteModal();
        assert.equal(controller.isAnyModalOpen(), true);
        assert.equal(dom.pasteTextarea.focusCount, 1);

        // Open every layer to verify exact Escape cascade order.
        controller.openWorkspaceModal({ reopenPopover: true });
        state.settingsModalOpen = true;
        dom.settingsModal.hidden = false;
        dom.wsIconModal.hidden = false;
        dom.wsRenameModal.hidden = false;
        dom.confirmDeleteModal.hidden = false;
        dom.confirmCloseTabModal.hidden = false;
        dom.noticeModal.hidden = false;
        state.popoverOpen = true;
        state.contextMenu = { kind: "selection", selectedText: "hi" };

        // 1. contextMenu closes first and focuses terminal.
        controller.closeTopmost();
        assert.equal(state.contextMenu, null);
        assert.equal(pane.focusCount, 1);
        assert.equal(dom.noticeModal.hidden, false);

        // 2. noticeModal
        controller.closeTopmost();
        assert.equal(dom.noticeModal.hidden, true);

        // 3. confirmCloseTabModal (desktop restores focus)
        controller.closeTopmost();
        assert.equal(dom.confirmCloseTabModal.hidden, true);
        assert.equal(pane.focusCount, 2);

        // 4. confirmDeleteModal
        controller.closeTopmost();
        assert.equal(dom.confirmDeleteModal.hidden, true);

        // 5. wsRenameModal
        controller.closeTopmost();
        assert.equal(dom.wsRenameModal.hidden, true);

        // 6. wsIconModal
        controller.closeTopmost();
        assert.equal(dom.wsIconModal.hidden, true);

        // 7. settingsModal
        controller.closeTopmost();
        assert.equal(dom.settingsModal.hidden, true);

        // 8. workspaceModal
        controller.closeTopmost();
        assert.equal(dom.workspaceModal.hidden, true);

        // 9. pasteModal (restores focus to terminal)
        controller.closeTopmost();
        assert.equal(dom.pasteModal.hidden, true);
        assert.equal(pane.focusCount, 3);

        // 10. popoverOpen (restores focus to wsPickerBtn)
        controller.closeTopmost();
        assert.equal(state.popoverOpen, false);
        assert.equal(dom.wsPickerBtn.focusCount, 1);
    });
    h.controller.dispose();
});

test("MF-8 listener triggers call injected collaborators with exact arguments and handle null terminalPane", async () => {
    setLanguage("en");
    const calls = { pasted: [], fitted: 0, focused: 0 };
    const pane = {
        getFontSize: () => 16,
        paste(text) {
            calls.pasted.push(text);
        },
        fitNow() {
            calls.fitted += 1;
        },
        focus() {
            calls.focused += 1;
        },
    };
    const h = createOverlayHarness({ terminalPane: pane });

    await withFakeGlobals(h.doc, async () => {
        const { dom, state, dispatched, copied, renamed, controller, setTerminalPane } = h;

        // Paste-form submit -> getTerminalPane().paste(text) + focus restore.
        dom.pasteModal.hidden = false;
        dom.pasteTextarea.value = "hello world";
        await dom.pasteForm.dispatch("submit");
        assert.deepEqual(calls.pasted, ["hello world"]);
        assert.equal(dom.pasteModal.hidden, true);
        assert.equal(calls.focused, 1);

        // Settings font buttons + Fit button.
        dom.settingsModal.hidden = false;
        state.settingsModalOpen = true;
        await dom.settingsFontDecBtn.dispatch("click");
        await dom.settingsFontIncBtn.dispatch("click");
        await dom.settingsFontResetBtn.dispatch("click");
        await dom.settingsFitBtn.dispatch("click");
        assert.deepEqual(
            dispatched.slice(-3),
            [
                { type: "adjust_font_size", delta: -1 },
                { type: "adjust_font_size", delta: 1 },
                { type: "reset_font_size" },
            ],
        );
        assert.equal(calls.fitted, 1);
        assert.equal(dom.settingsModal.hidden, true);

        // Null terminalPane -> font buttons no-op, fit/paste do not throw.
        setTerminalPane(null);
        const beforeCount = dispatched.length;
        await dom.settingsFontDecBtn.dispatch("click");
        await dom.settingsFontIncBtn.dispatch("click");
        await dom.settingsFontResetBtn.dispatch("click");
        assert.equal(dispatched.length, beforeCount);
        await dom.settingsFitBtn.dispatch("click");
        dom.pasteTextarea.value = "ignored";
        await dom.pasteForm.dispatch("submit");

        // Restore pane for context-menu checks.
        setTerminalPane(pane);

        // Tab-menu Rename -> beginInlineTabRename(tabId).
        state.contextMenu = { kind: "tab", tabId: "tab-42", sourceWorkspaceId: "ws-1", submenuOpen: false };
        await dom.tabCtxRenameBtn.dispatch("click");
        assert.deepEqual(renamed, ["tab-42"]);

        // Tab-menu New -> create_tab carrying getLocalTarget().
        state.contextMenu = { kind: "tab", tabId: "tab-42", sourceWorkspaceId: "ws-1", submenuOpen: false };
        await dom.tabCtxNewBtn.dispatch("click");
        assert.deepEqual(dispatched[dispatched.length - 1], {
            type: "create_tab",
            workspaceId: "ws-1",
            sourceTabId: "tab-42",
            target: { cols: 120, rows: 40, cell_w_px: 8, cell_h_px: 16 },
            connected: true,
        });

        // Tab-menu Move -> submenu item click dispatches move_tab_to_workspace.
        state.contextMenu = { kind: "tab", tabId: "tab-42", sourceWorkspaceId: "ws-1", submenuOpen: false };
        await dom.tabCtxMoveBtn.dispatch("click");
        const opsItem = dom.tabContextSubmenu.children[1];
        await opsItem.dispatch("click");
        assert.deepEqual(dispatched[dispatched.length - 1], {
            type: "move_tab_to_workspace",
            tabId: "tab-42",
            targetWorkspaceId: "ws-2",
            connected: true,
        });

        // Selection-menu Copy -> copyToClipboard(text) + focus terminal.
        state.contextMenu = { kind: "selection", selectedText: "copied text" };
        await dom.ctxCopyBtn.dispatch("click");
        assert.deepEqual(copied, ["copied text"]);
        assert.equal(calls.focused, 2);

        // Selection-menu Search -> open_search.
        state.contextMenu = { kind: "selection", selectedText: "dorat" };
        await dom.ctxSearchBtn.dispatch("click");
        assert.deepEqual(dispatched[dispatched.length - 1], {
            type: "open_search",
            query: "dorat",
        });

        // Workspace modal submit carries getLocalTarget() and reopens popover when requested.
        controller.openWorkspaceModal({ reopenPopover: true });
        dom.workspaceNameInput.value = "Scratch";
        await dom.workspaceForm.dispatch("submit");
        assert.equal(state.popoverOpen, true);
        assert.deepEqual(dispatched[dispatched.length - 1], {
            type: "create_workspace",
            name: "Scratch",
            iconId: state.modalSelectedIconId,
            target: { cols: 120, rows: 40, cell_w_px: 8, cell_h_px: 16 },
            connected: true,
        });

        // Popover positioning clamps within viewport.
        dom.wsPickerBtn.rect = { left: 350, right: 390, top: 10, bottom: 42, width: 40, height: 32 };
        controller.positionWorkspacePopover();
        assert.equal(dom.wsPopover.style.top, "48px");
        assert.equal(dom.wsPopover.style.left, "76px");
    });

    h.controller.dispose();
});

test("keyboard navigation inside context menus and dispose() listener teardown", async () => {
    setLanguage("en");
    const pane = { focusCount: 0, focus() { this.focusCount += 1; } };
    const h = createOverlayHarness({ terminalPane: pane });

    await withFakeGlobals(h.doc, async () => {
        const { doc, dom, state, controller } = h;

        // Selection menu ArrowDown/ArrowUp/Escape.
        state.contextMenu = { kind: "selection", selectedText: "x" };
        dom.ctxCopyBtn.focus();
        await dom.contextMenu.dispatch("keydown", { key: "ArrowDown" });
        assert.equal(doc.activeElement, dom.ctxSearchBtn);
        await dom.contextMenu.dispatch("keydown", { key: "ArrowUp" });
        assert.equal(doc.activeElement, dom.ctxCopyBtn);
        await dom.contextMenu.dispatch("keydown", { key: "Escape" });
        assert.equal(state.contextMenu, null);
        assert.equal(pane.focusCount, 1);

        // Tab menu ArrowRight opens submenu; ArrowLeft returns to Move button.
        state.contextMenu = { kind: "tab", tabId: "tab-1", sourceWorkspaceId: "ws-1", submenuOpen: false };
        dom.tabCtxMoveBtn.focus();
        await dom.tabContextMenu.dispatch("keydown", { key: "ArrowRight" });
        assert.equal(state.contextMenu.submenuOpen, true);
        await dom.tabContextMenu.dispatch("keydown", { key: "ArrowLeft" });
        assert.equal(state.contextMenu.submenuOpen, false);
        assert.equal(doc.activeElement, dom.tabCtxMoveBtn);

        // Verify dispose removes listeners across overlay elements.
        assert.equal(dom.wsPickerBtn.listenerCount("click"), 1);
        assert.equal(dom.pasteForm.listenerCount("submit"), 1);
        assert.equal(dom.settingsFontIncBtn.listenerCount("click"), 1);
        assert.equal(dom.tabCtxRenameBtn.listenerCount("click"), 1);
        assert.equal(dom.ctxCopyBtn.listenerCount("click"), 1);
        assert.equal(dom.tabContextMenu.listenerCount("keydown"), 1);

        controller.dispose();

        assert.equal(dom.wsPickerBtn.listenerCount("click"), 0);
        assert.equal(dom.wsPopoverNewBtn.listenerCount("click"), 0);
        assert.equal(dom.workspaceModalIconBtn.listenerCount("click"), 0);
        assert.equal(dom.settingsBtn.listenerCount("click"), 0);
        assert.equal(dom.pasteForm.listenerCount("submit"), 0);
        assert.equal(dom.settingsFontIncBtn.listenerCount("click"), 0);
        assert.equal(dom.settingsFontDecBtn.listenerCount("click"), 0);
        assert.equal(dom.settingsFontResetBtn.listenerCount("click"), 0);
        assert.equal(dom.settingsFitBtn.listenerCount("click"), 0);
        assert.equal(dom.tabCtxRenameBtn.listenerCount("click"), 0);
        assert.equal(dom.ctxCopyBtn.listenerCount("click"), 0);
        assert.equal(dom.tabContextMenu.listenerCount("keydown"), 0);
        assert.equal(dom.contextMenu.listenerCount("keydown"), 0);
        assert.equal(dom.workspaceForm.listenerCount("submit"), 0);
        assert.equal(dom.wsRenameForm.listenerCount("submit"), 0);
    });
});
