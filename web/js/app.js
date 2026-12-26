import { createWsClient } from "./ws.js";
import { createTerminalPane } from "./terminal.js";
import { mountKeypad } from "./keypad.js";
import { resolveLanguage, setLanguage, t, applyDomTranslations } from "./i18n.js";
import {
    WORKSPACE_ICONS,
    STATUS_FRAMES_PER_STATE,
    resolveWorkspaceIcon,
    pickRandomWorkspaceIconId,
    statusStepMs,
    ensureIconSpriteLoaded,
    ensureUiIconSpriteLoaded,
    ensureStatusIconSpriteLoaded,
    createWorkspaceIconSvg,
    createUiIconSvg,
    createStatusIconSvg,
    updateStatusIconSvgFrame,
} from "./icons.js";
import {
    MAX_DROP_BATCH_FILES,
    createWindowView,
    extractHashToken,
    bootstrapRemoteAuth,
    resolveBootstrapRequest,
    deriveThemeCssVars,
} from "./window_view.js";

const STORAGE_KEY_FONT_SIZE = "dorat_web_font_size";
const DEFAULT_WEB_FONT_SIZE = 14;

function readInitialWebFontSize() {
    try {
        const raw = globalThis.localStorage?.getItem(STORAGE_KEY_FONT_SIZE);
        return raw != null ? raw : DEFAULT_WEB_FONT_SIZE;
    } catch {
        return DEFAULT_WEB_FONT_SIZE;
    }
}

export async function copyTextToClipboard(
    text,
    {
        nav = globalThis.navigator,
        doc = globalThis.document,
        terminalMountEl = null,
        onRestoreFocus = null,
    } = {},
) {
    if (!text) {
        return false;
    }
    try {
        if (nav?.clipboard && typeof nav.clipboard.writeText === "function") {
            await nav.clipboard.writeText(text);
            return true;
        }
    } catch {
        // Fallback below when Clipboard API is blocked over non-HTTPS origins.
    }
    if (!doc || typeof doc.createElement !== "function" || !doc.body) {
        return false;
    }
    const wasTerminalFocused = Boolean(
        terminalMountEl &&
            typeof terminalMountEl.contains === "function" &&
            doc.activeElement &&
            terminalMountEl.contains(doc.activeElement),
    );
    try {
        const ta = doc.createElement("textarea");
        ta.value = text;
        ta.setAttribute("readonly", "readonly");
        ta.style.position = "fixed";
        ta.style.top = "-9999px";
        ta.style.left = "-9999px";
        doc.body.appendChild(ta);
        ta.select();
        const ok = doc.execCommand?.("copy") ?? false;
        ta.remove();
        if (wasTerminalFocused) {
            onRestoreFocus?.();
        }
        return Boolean(ok);
    } catch {
        if (wasTerminalFocused) {
            onRestoreFocus?.();
        }
        return false;
    }
}

export function createTabStripController({
    windowView,
    tabListEl,
    newTabBtnEl = null,
    fitBtnEl = null,
    isConnected = () => true,
    onBeforeBeginRename = null,
    onSelectTab = null,
    onCloseTab = null,
    onRenameTab = null,
    onTabContextMenu = null,
    doc = globalThis.document,
    now = () =>
        typeof globalThis.performance?.now === "function"
            ? globalThis.performance.now()
            : Date.now(),
    setTimeoutImpl = (fn, ms) => globalThis.setTimeout(fn, ms),
    clearTimeoutImpl = (id) => globalThis.clearTimeout(id),
}) {
    const state = windowView.getState();
    let isRerenderingTabStrip = false;
    let activeRenameInput = null;
    let activeRenameTabId = null;
    let animEpochMs = null;
    let animTimerId = null;
    let animTimerIntervalMs = null;
    let disposed = false;

    function getViewedWorkspace() {
        return state.workspaces.find((w) => w.id === state.viewedWorkspaceId) ?? null;
    }

    function currentFrameFor(status, nowMs = now()) {
        const stepMs = statusStepMs(status);
        if (!stepMs || animEpochMs === null) {
            return 0;
        }
        const elapsed = Math.max(0, nowMs - animEpochMs);
        return Math.floor(elapsed / stepMs) % STATUS_FRAMES_PER_STATE;
    }

    function nextStepDelayMs(intervalMs, nowMs) {
        if (animEpochMs === null) {
            return intervalMs;
        }
        const elapsed = Math.max(0, nowMs - animEpochMs);
        const remainder = elapsed % intervalMs;
        const remaining = intervalMs - remainder;
        return Math.min(intervalMs, Math.max(1, Math.floor(remaining) + 1));
    }

    function collectStatusIconElements(root) {
        if (!root) {
            return [];
        }
        if (typeof root.querySelectorAll === "function") {
            return Array.from(root.querySelectorAll(".tab-status-icon"));
        }
        const found = [];
        const walk = (node) => {
            for (const child of node?.children ?? []) {
                if (child.classList?.contains?.("tab-status-icon")) {
                    found.push(child);
                }
                walk(child);
            }
        };
        walk(root);
        return found;
    }

    function updateStatusIconFramesInPlace(nowMs = now()) {
        const icons = collectStatusIconElements(tabListEl);
        let updated = 0;
        for (const svgEl of icons) {
            const status =
                typeof svgEl.getAttribute === "function"
                    ? svgEl.getAttribute("data-status-state")
                    : svgEl.attrs?.get?.("data-status-state");
            if (!status) {
                continue;
            }
            if (updateStatusIconSvgFrame(svgEl, status, currentFrameFor(status, nowMs))) {
                updated += 1;
            }
        }
        return updated;
    }

    function disarmStatusAnimTimer() {
        if (animTimerId !== null) {
            clearTimeoutImpl(animTimerId);
            animTimerId = null;
        }
        animTimerIntervalMs = null;
    }

    function onStatusAnimTick() {
        animTimerId = null;
        animTimerIntervalMs = null;
        if (disposed || doc?.hidden) {
            return;
        }
        const nowMs = now();
        if (state.statusAnimIntervalMs === null) {
            animEpochMs = null;
            return;
        }
        updateStatusIconFramesInPlace(nowMs);
        syncStatusAnimTimer(nowMs);
    }

    function syncStatusAnimTimer(nowMs = now()) {
        const intervalMs = state.statusAnimIntervalMs;
        if (intervalMs === null) {
            animEpochMs = null;
            disarmStatusAnimTimer();
            return null;
        }
        if (disposed || doc?.hidden) {
            disarmStatusAnimTimer();
            return null;
        }
        if (animEpochMs === null) {
            animEpochMs = nowMs;
        }
        if (animTimerId !== null && animTimerIntervalMs === intervalMs) {
            return intervalMs;
        }
        disarmStatusAnimTimer();
        animTimerIntervalMs = intervalMs;
        animTimerId = setTimeoutImpl(onStatusAnimTick, nextStepDelayMs(intervalMs, nowMs));
        return intervalMs;
    }

    function onVisibilityChange() {
        if (disposed) {
            return;
        }
        if (doc?.hidden) {
            disarmStatusAnimTimer();
            return;
        }
        const nowMs = now();
        if (state.statusAnimIntervalMs !== null) {
            if (animEpochMs === null) {
                animEpochMs = nowMs;
            }
            updateStatusIconFramesInPlace(nowMs);
        }
        syncStatusAnimTimer(nowMs);
    }

    if (typeof doc?.addEventListener === "function") {
        doc.addEventListener("visibilitychange", onVisibilityChange);
    }

    function beginInlineTabRename(tabId) {
        if (!tabId || !state.tabsById.has(tabId) || !isConnected()) {
            return;
        }
        onBeforeBeginRename?.();
        windowView.dispatch({ type: "begin_tab_rename", tabId, connected: true });
        renderTabStrip();
    }

    function commitInlineTabRename(tabId, rawValue) {
        const { effects } = windowView.dispatch({
            type: "commit_tab_rename",
            tabId,
            rawTitle: rawValue,
        });
        const sendFx = effects.find((e) => e.type === "send_control" && e.msg?.type === "rename_tab");
        if (sendFx) {
            onRenameTab?.(sendFx.msg.tab_id, sendFx.msg.custom_title);
        }
        renderTabStrip();
    }

    function cancelInlineTabRename() {
        if (!state.renamingTabId) {
            state.renamingDraftValue = null;
            return;
        }
        windowView.dispatch({ type: "cancel_tab_rename" });
        renderTabStrip();
    }

    function renderTabStrip() {
        const ws = getViewedWorkspace();
        const tabIds = Array.isArray(ws?.tab_ids) ? ws.tab_ids : [];
        const nodes = [];
        let renameInputToFocus = null;
        const nowMs = now();
        if (state.statusAnimIntervalMs === null) {
            animEpochMs = null;
        } else if (animEpochMs === null) {
            animEpochMs = nowMs;
        }

        const prevInput =
            typeof tabListEl.querySelector === "function"
                ? tabListEl.querySelector(".tab-rename-input")
                : activeRenameInput;
        const wasRenamingSameTab = Boolean(
            prevInput && state.renamingTabId && activeRenameTabId === state.renamingTabId,
        );
        const prevInputHadFocus = Boolean(
            prevInput && state.renamingTabId && doc?.activeElement === prevInput,
        );
        let savedSelectionStart = null;
        let savedSelectionEnd = null;
        let savedSelectionDirection;
        if (prevInputHadFocus && wasRenamingSameTab) {
            if (typeof prevInput.selectionStart === "number") {
                savedSelectionStart = prevInput.selectionStart;
            }
            if (typeof prevInput.selectionEnd === "number") {
                savedSelectionEnd = prevInput.selectionEnd;
            }
            if (typeof prevInput.selectionDirection === "string") {
                savedSelectionDirection = prevInput.selectionDirection;
            }
        }

        for (let i = 0; i < tabIds.length; i++) {
            const tabId = tabIds[i];
            const tab = state.tabsById.get(tabId);
            const status = tab?.statusIcon ?? "none";
            const displayTitle = tab?.displayTitle ?? t("tab.default_name", { index: i + 1 });
            const isActive = state.viewedTabId === tabId;
            const isExited = tab?.exit_state?.kind === "exited_abnormal";
            const hasAttention = Boolean(tab?.attention) && !isActive;
            const isRenaming = state.renamingTabId === tabId;

            const pill = doc.createElement("div");
            pill.className = "tab-pill";
            pill.classList.toggle("is-active", isActive);
            pill.classList.toggle("is-exited", isExited);
            pill.classList.toggle("is-renaming", isRenaming);
            pill.classList.toggle("has-status-icon", status !== "none");
            pill.setAttribute("role", "tab");
            pill.setAttribute("aria-selected", isActive ? "true" : "false");

            if (isRenaming) {
                if (status !== "none") {
                    const statusSvg = createStatusIconSvg(doc, status, currentFrameFor(status, nowMs));
                    if (statusSvg) {
                        pill.appendChild(statusSvg);
                    }
                }
                const draftValue =
                    typeof state.renamingDraftValue === "string"
                        ? state.renamingDraftValue
                        : tab?.custom_title?.trim() || tab?.title?.trim() || "";
                state.renamingDraftValue = draftValue;

                const input = doc.createElement("input");
                input.type = "text";
                input.className = "tab-rename-input";
                input.maxLength = 64;
                input.value = draftValue;
                input.placeholder = t("tab.default_name", { index: i + 1 });
                input.setAttribute("aria-label", t("tab.rename_aria"));

                let settled = false;
                input.addEventListener("input", () => {
                    windowView.dispatch({ type: "update_tab_rename_draft", value: input.value });
                });
                input.addEventListener("keydown", (e) => {
                    e.stopPropagation();
                    if (e.key === "Enter") {
                        e.preventDefault();
                        settled = true;
                        commitInlineTabRename(tabId, input.value);
                    } else if (e.key === "Escape") {
                        e.preventDefault();
                        settled = true;
                        cancelInlineTabRename();
                    }
                });
                input.addEventListener("blur", () => {
                    if (isRerenderingTabStrip || input !== activeRenameInput) {
                        return;
                    }
                    if (!settled) {
                        settled = true;
                        cancelInlineTabRename();
                    }
                });
                input.addEventListener("click", (e) => e.stopPropagation());
                input.addEventListener("dblclick", (e) => e.stopPropagation());

                pill.appendChild(input);
                renameInputToFocus = input;
            } else {
                if (status !== "none") {
                    const statusSvg = createStatusIconSvg(doc, status, currentFrameFor(status, nowMs));
                    if (statusSvg) {
                        pill.appendChild(statusSvg);
                    }
                } else if (hasAttention) {
                    const dot = doc.createElement("span");
                    dot.className = "tab-attention-dot";
                    dot.setAttribute("aria-label", t("tab.attention_aria"));
                    pill.appendChild(dot);
                }

                const selectBtn = doc.createElement("button");
                selectBtn.type = "button";
                selectBtn.className = "tab-select-btn";
                selectBtn.textContent = displayTitle;
                selectBtn.title = tab?.cwd
                    ? t("tab.title_with_cwd", { title: displayTitle, cwd: tab.cwd })
                    : t("tab.title_no_cwd", { title: displayTitle });
                selectBtn.addEventListener("click", () => onSelectTab?.(tabId));
                selectBtn.addEventListener("dblclick", (e) => {
                    e.preventDefault();
                    e.stopPropagation();
                    beginInlineTabRename(tabId);
                });

                const closeBtn = doc.createElement("button");
                closeBtn.type = "button";
                closeBtn.className = "tab-close-btn";
                closeBtn.appendChild(createUiIconSvg("close", 16, doc));
                closeBtn.title = t("tab.close_title");
                closeBtn.setAttribute("aria-label", t("tab.close_aria", { title: displayTitle }));
                closeBtn.addEventListener("click", (e) => {
                    e.stopPropagation();
                    onCloseTab?.(tabId);
                });

                pill.addEventListener("contextmenu", (e) => {
                    e.preventDefault();
                    e.stopPropagation();
                    onTabContextMenu?.(tabId, e.clientX, e.clientY);
                });

                pill.append(selectBtn, closeBtn);
            }
            nodes.push(pill);
        }

        isRerenderingTabStrip = true;
        try {
            tabListEl.replaceChildren(...nodes);
            activeRenameInput = renameInputToFocus;
            activeRenameTabId = renameInputToFocus ? state.renamingTabId : null;
        } finally {
            isRerenderingTabStrip = false;
        }

        const connected = Boolean(isConnected());
        if (newTabBtnEl) {
            newTabBtnEl.disabled = !ws || !connected;
        }
        if (fitBtnEl) {
            fitBtnEl.disabled = !state.viewedTabId || !connected;
        }

        if (state.renamingTabId && renameInputToFocus) {
            const restoredValue =
                typeof state.renamingDraftValue === "string" ? state.renamingDraftValue : "";
            renameInputToFocus.value = restoredValue;
            renameInputToFocus.focus();
            if (wasRenamingSameTab) {
                if (savedSelectionStart !== null && savedSelectionEnd !== null) {
                    const maxLen = restoredValue.length;
                    const start = Math.max(0, Math.min(savedSelectionStart, maxLen));
                    const end = Math.max(start, Math.min(savedSelectionEnd, maxLen));
                    if (typeof renameInputToFocus.setSelectionRange === "function") {
                        if (savedSelectionDirection) {
                            renameInputToFocus.setSelectionRange(start, end, savedSelectionDirection);
                        } else {
                            renameInputToFocus.setSelectionRange(start, end);
                        }
                    } else {
                        renameInputToFocus.selectionStart = start;
                        renameInputToFocus.selectionEnd = end;
                    }
                }
            } else {
                renameInputToFocus.select?.();
            }
        }

        syncStatusAnimTimer(nowMs);
    }

    function applyTabStatus(msg) {
        const prevTab = msg?.tab_id ? state.tabsById.get(msg.tab_id) : null;
        const prevStatus = prevTab?.agent_status ?? "none";
        const prevResolved = prevTab?.statusIcon ?? "none";
        const { effects } = windowView.handleServerMessage(msg);
        const nextTab = msg?.tab_id ? state.tabsById.get(msg.tab_id) : null;
        const nextStatus = nextTab?.agent_status ?? "none";
        const nextResolved = nextTab?.statusIcon ?? "none";
        if (effects.some((e) => e.type === "render_tab_strip")) {
            renderTabStrip();
        } else if (effects.some((e) => e.type === "sync_status_anim")) {
            syncStatusAnimTimer();
        }
        return {
            changed: prevStatus !== nextStatus || prevResolved !== nextResolved,
            tab: nextTab,
            status: nextStatus,
            resolvedStatus: nextResolved,
        };
    }

    function dispose() {
        disposed = true;
        disarmStatusAnimTimer();
        if (typeof doc?.removeEventListener === "function") {
            doc.removeEventListener("visibilitychange", onVisibilityChange);
        }
    }

    return {
        beginInlineTabRename,
        commitInlineTabRename,
        cancelInlineTabRename,
        renderTabStrip,
        applyTabStatus,
        syncStatusAnimTimer,
        updateStatusIconFramesInPlace,
        getActiveStatusAnimIntervalMs: () => state.statusAnimIntervalMs,
        isStatusAnimTimerArmed: () => animTimerId !== null,
        dispose,
    };
}

export function applyServerTheme(
    themePayload,
    {
        doc = globalThis.document,
        themeColorMeta = null,
        terminalPane = null,
    } = {},
) {
    const derived = deriveThemeCssVars(themePayload);
    if (!derived) {
        return null;
    }

    const rootEl = doc?.documentElement;
    if (rootEl) {
        if (!rootEl.dataset) {
            rootEl.dataset = {};
        }
        rootEl.dataset.theme = derived.isDark ? "dark" : "light";
        if (rootEl.style && typeof rootEl.style.setProperty === "function") {
            for (const [prop, value] of Object.entries(derived.cssVars)) {
                rootEl.style.setProperty(prop, value);
            }
        }
    }

    const metaEl =
        themeColorMeta ||
        (typeof doc?.getElementById === "function" ? doc.getElementById("theme-color-meta") : null);
    if (metaEl) {
        metaEl.content = derived.background;
    }
    const colorSchemeMeta =
        typeof doc?.querySelector === "function" ? doc.querySelector('meta[name="color-scheme"]') : null;
    if (colorSchemeMeta) {
        colorSchemeMeta.content = derived.isDark ? "dark" : "light";
    }

    terminalPane?.setServerTheme?.(themePayload);
    return derived;
}

function initApp() {
    const hashToken =
        typeof window !== "undefined"
            ? extractHashToken(window.location, window.history)
            : null;
    const dom = {
        themeColorMeta: document.getElementById("theme-color-meta"),
        loginView: document.getElementById("login-view"),
        loginForm: document.getElementById("login-form"),
        loginPassword: document.getElementById("login-password"),
        loginSubmit: document.getElementById("login-submit"),
        loginError: document.getElementById("login-error"),

        appView: document.getElementById("app-view"),
        wsPickerBtn: document.getElementById("ws-picker-btn"),
        wsPopover: document.getElementById("ws-popover"),
        wsPopoverList: document.getElementById("ws-popover-list"),
        wsPopoverNewBtn: document.getElementById("ws-popover-new-btn"),
        tabList: document.getElementById("tab-list"),
        newTabBtn: document.getElementById("new-tab-btn"),
        reopenTabBtn: document.getElementById("reopen-tab-btn"),
        fontDecBtn: document.getElementById("font-dec-btn"),
        fontIncBtn: document.getElementById("font-inc-btn"),
        fitBtn: document.getElementById("fit-btn"),
        wsStatusDot: document.getElementById("ws-status-dot"),
        settingsBtn: document.getElementById("settings-btn"),
        logoutBtn: document.getElementById("logout-btn"),

        exitBanner: document.getElementById("exit-banner"),
        exitBannerText: document.getElementById("exit-banner-text"),
        exitRestartBtn: document.getElementById("exit-restart-btn"),

        errorBanner: document.getElementById("error-banner"),
        errorBannerText: document.getElementById("error-banner-text"),
        errorDismissBtn: document.getElementById("error-dismiss-btn"),

        terminalStage: document.getElementById("terminal-stage"),
        terminalMount: document.getElementById("terminal-mount"),
        emptyState: document.getElementById("empty-state"),
        emptyStateTitle: document.getElementById("empty-state-title"),
        emptyStateDesc: document.getElementById("empty-state-desc"),
        emptyActionBtn: document.getElementById("empty-action-btn"),

        keypadContainer: document.getElementById("keypad-container"),

        contextMenu: document.getElementById("context-menu"),
        ctxCopyBtn: document.getElementById("ctx-copy-btn"),
        ctxSearchBtn: document.getElementById("ctx-search-btn"),
        tabContextMenu: document.getElementById("tab-context-menu"),
        tabCtxNewBtn: document.getElementById("tab-ctx-new-btn"),
        tabCtxRenameBtn: document.getElementById("tab-ctx-rename-btn"),
        tabCtxMoveBtn: document.getElementById("tab-ctx-move-btn"),
        tabContextSubmenu: document.getElementById("tab-context-submenu"),

        workspaceModal: document.getElementById("workspace-modal"),
        workspaceForm: document.getElementById("workspace-form"),
        workspaceNameInput: document.getElementById("workspace-name-input"),
        workspaceModalIconBtn: document.getElementById("workspace-modal-icon-btn"),
        workspaceModalIconPreview: document.getElementById("workspace-modal-icon-preview"),
        workspaceModalIconLabel: document.getElementById("workspace-modal-icon-label"),
        workspaceModalIconGrid: document.getElementById("workspace-modal-icon-grid"),
        workspaceModalIconCaption: document.getElementById("workspace-modal-icon-caption"),
        workspaceModalIconCells: document.getElementById("workspace-modal-icon-cells"),
        workspaceCancelBtn: document.getElementById("workspace-cancel-btn"),

        pasteModal: document.getElementById("paste-modal"),
        pasteForm: document.getElementById("paste-form"),
        pasteTextarea: document.getElementById("paste-textarea"),
        pasteCancelBtn: document.getElementById("paste-cancel-btn"),

        wsRenameModal: document.getElementById("ws-rename-modal"),
        wsRenameForm: document.getElementById("ws-rename-form"),
        wsRenameInput: document.getElementById("ws-rename-input"),
        wsRenameCancelBtn: document.getElementById("ws-rename-cancel-btn"),

        wsIconModal: document.getElementById("ws-icon-modal"),
        wsIconModalTitle: document.getElementById("ws-icon-modal-title"),
        wsIconModalCaption: document.getElementById("ws-icon-modal-caption"),
        wsIconModalGrid: document.getElementById("ws-icon-modal-grid"),
        wsIconModalCancelBtn: document.getElementById("ws-icon-modal-cancel-btn"),

        confirmDeleteModal: document.getElementById("confirm-delete-modal"),
        confirmDeleteTitle: document.getElementById("confirm-delete-title"),
        confirmDeleteMessage: document.getElementById("confirm-delete-message"),
        confirmDeleteCancelBtn: document.getElementById("confirm-delete-cancel-btn"),
        confirmDeleteConfirmBtn: document.getElementById("confirm-delete-confirm-btn"),

        confirmCloseTabModal: document.getElementById("confirm-close-tab-modal"),
        confirmCloseTabTitle: document.getElementById("confirm-close-tab-title"),
        confirmCloseTabPrompt: document.getElementById("confirm-close-tab-prompt"),
        confirmCloseTabDetails: document.getElementById("confirm-close-tab-details"),
        confirmCloseTabCancelBtn: document.getElementById("confirm-close-tab-cancel-btn"),
        confirmCloseTabConfirmBtn: document.getElementById("confirm-close-tab-confirm-btn"),

        noticeModal: document.getElementById("notice-modal"),
        noticeTitle: document.getElementById("notice-title"),
        noticeMessage: document.getElementById("notice-message"),
        noticeOkBtn: document.getElementById("notice-ok-btn"),

        settingsModal: document.getElementById("settings-modal"),
        settingsCloseBtn: document.getElementById("settings-close-btn"),
        settingsDoneBtn: document.getElementById("settings-done-btn"),
        settingsFontDecBtn: document.getElementById("settings-font-dec-btn"),
        settingsFontIncBtn: document.getElementById("settings-font-inc-btn"),
        settingsFontResetBtn: document.getElementById("settings-font-reset-btn"),
        settingsFontValue: document.getElementById("settings-font-value"),
        settingsFitBtn: document.getElementById("settings-fit-btn"),
        settingsSearchTemplate: document.getElementById("settings-search-template"),
        settingsServerInfo: document.getElementById("settings-server-info"),
    };

    const browserLanguages =
        typeof navigator !== "undefined"
            ? navigator.languages?.length
                ? navigator.languages
                : navigator.language
                  ? [navigator.language]
                  : []
            : [];
    setLanguage(resolveLanguage(browserLanguages));
    applyDomTranslations(document);

    const windowView = createWindowView({ fontSize: readInitialWebFontSize() });
    const state = windowView.getState();

    let wsClient = null;
    let terminalPane = null;
    let keypad = null;
    const activeNotifications = new Map();

    function getBootstrap() {
        const winBoot = globalThis.__DORAT_BOOTSTRAP__;
        return winBoot && typeof winBoot === "object" ? winBoot : null;
    }

    function clearBootstrapCredentials() {
        const boot = getBootstrap();
        if (!boot) {
            return;
        }
        if (typeof boot.clearCredentials === "function") {
            boot.clearCredentials();
        } else if (typeof boot.setSessionToken === "function") {
            boot.setSessionToken(null);
        }
    }

    function isDarkPreferred() {
        return state.theme ? state.theme.isDark : true;
    }

    function isForegroundWindow() {
        return (
            !document.hidden &&
            (typeof document.hasFocus !== "function" || document.hasFocus())
        );
    }

    function isCoarsePointer() {
        return Boolean(globalThis.matchMedia?.("(pointer: coarse)")?.matches);
    }

    function syncThemeColorMeta() {
        if (dom.themeColorMeta) {
            dom.themeColorMeta.content = state.theme?.background || (isDarkPreferred() ? "#0d1117" : "#ffffff");
        }
    }

    function syncViewportHeight() {
        const vv = globalThis.visualViewport;
        const height = vv ? vv.height : globalThis.innerHeight;
        document.documentElement.style.setProperty("--app-height", `${Math.round(height)}px`);
        if (vv && globalThis.scrollY !== 0) {
            globalThis.scrollTo(0, 0);
        }
        terminalPane?.applyViewportTransform();
    }

    async function readErrorDetails(resp, fallback) {
        let message = fallback;
        let retryAfter = null;
        const retryHeader = resp.headers?.get("Retry-After");
        if (retryHeader && /^\d+$/.test(retryHeader.trim())) {
            retryAfter = Number(retryHeader.trim());
        }
        try {
            const json = await resp.json();
            if (json) {
                if (typeof json.error === "string" && json.error) {
                    message = json.error;
                } else if (typeof json.message === "string" && json.message) {
                    message = json.message;
                }
                if (typeof json.retry_after_secs === "number") {
                    retryAfter = json.retry_after_secs;
                }
            }
        } catch {
            // Non-JSON response body.
        }
        const err = new Error(message);
        err.status = resp.status;
        err.retryAfter = retryAfter;
        return err;
    }

    function applyThemeFromServer(themePayload) {
        const { effects } = windowView.dispatch({ type: "apply_theme", theme: themePayload });
        executeEffects(effects);
    }

    async function fetchRemoteStatus() {
        const req = resolveBootstrapRequest(
            "/_remote/status",
            { method: "GET", cache: "no-store" },
            getBootstrap(),
            {
                apiBaseOverride: state.bootstrapApiBase,
                tokenOverride: state.bootstrapSessionToken,
            },
        );
        const resp = await fetch(req.url, req.init);
        if (resp.status === 401) {
            let unauthJson = null;
            try {
                unauthJson = await resp.json();
            } catch {
                unauthJson = null;
            }
            if (unauthJson?.theme) {
                applyThemeFromServer(unauthJson.theme);
            }
            return { authenticated: false, status: unauthJson };
        }
        if (!resp.ok) {
            throw await readErrorDetails(
                resp,
                t("login.status_check_failed", { status: resp.status }),
            );
        }
        let json = null;
        try {
            json = await resp.json();
        } catch {
            json = null;
        }
        if (json?.theme) {
            applyThemeFromServer(json.theme);
        }
        const authenticated =
            json && typeof json.authenticated === "boolean" ? json.authenticated : true;
        return { authenticated, status: json };
    }

    async function postLogin(password) {
        const boot = getBootstrap();
        const req = resolveBootstrapRequest(
            "/_remote/login",
            {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ password }),
            },
            boot,
            {
                apiBaseOverride: state.bootstrapApiBase,
                tokenOverride: state.bootstrapSessionToken,
                isLogin: true,
            },
        );
        const resp = await fetch(req.url, req.init);
        if (!resp.ok) {
            throw await readErrorDetails(resp, t("login.failed_status", { status: resp.status }));
        }
        let json = null;
        try {
            json = await resp.json();
        } catch {
            json = { ok: true };
        }
        if (boot) {
            if (typeof json?.session_token === "string" && json.session_token.length > 0) {
                executeEffects(
                    windowView.dispatch({ type: "bootstrap_token_captured", token: json.session_token }).effects,
                );
            }
            if (typeof boot.setPassword === "function") {
                boot.setPassword(password);
            }
        }
        return json || { ok: true };
    }

    async function postLogout() {
        const boot = getBootstrap();
        const req = resolveBootstrapRequest(
            "/_remote/logout",
            { method: "POST" },
            boot,
            {
                apiBaseOverride: state.bootstrapApiBase,
                tokenOverride: state.bootstrapSessionToken,
            },
        );
        const resp = await fetch(req.url, req.init);
        if (boot) {
            clearBootstrapCredentials();
        }
        if (!resp.ok && resp.status !== 401) {
            throw await readErrorDetails(resp, t("login.logout_failed", { status: resp.status }));
        }
    }

    function copyToClipboard(text) {
        return copyTextToClipboard(text, {
            terminalMountEl: dom.terminalMount,
            onRestoreFocus: () => terminalPane?.focus?.(),
        });
    }

    function isAnyModalOpen() {
        return Boolean(
            !dom.workspaceModal.hidden ||
                !dom.pasteModal.hidden ||
                !dom.wsRenameModal.hidden ||
                (dom.wsIconModal && !dom.wsIconModal.hidden) ||
                !dom.confirmDeleteModal.hidden ||
                (dom.confirmCloseTabModal && !dom.confirmCloseTabModal.hidden) ||
                !dom.noticeModal.hidden ||
                !dom.settingsModal.hidden,
        );
    }

    function getLocalTarget() {
        return (
            terminalPane?.computeLocalTarget() ?? {
                cols: 80,
                rows: 25,
                cell_w_px: 8,
                cell_h_px: 16,
            }
        );
    }

    function withdrawNotificationSlot(slotKey) {
        const notification = activeNotifications.get(slotKey);
        if (!notification) {
            return;
        }
        activeNotifications.delete(slotKey);
        try {
            notification.close?.();
        } catch {
            // Ignore browser Notification.close() errors.
        }
    }

    function showBrowserNotification({ slotKey, tabId, title, body }) {
        const NotifCtor = globalThis.Notification;
        if (typeof NotifCtor !== "function" || NotifCtor.permission !== "granted") {
            return;
        }
        const notification = new NotifCtor(title, { body, tag: slotKey });
        activeNotifications.set(slotKey, notification);
        notification.onclick = () => {
            globalThis.focus?.();
            if (tabId) {
                executeEffects(windowView.dispatch({ type: "select_tab", tabId }).effects);
            }
            withdrawNotificationSlot(slotKey);
        };
        notification.onclose = () => {
            if (activeNotifications.get(slotKey) === notification) {
                activeNotifications.delete(slotKey);
            }
        };
    }

    function renderStaticUiIcons() {
        dom.newTabBtn?.replaceChildren(createUiIconSvg("plus", 16));
        renderReopenTabButton();
        dom.settingsBtn?.replaceChildren(createUiIconSvg("settings", 16));
        dom.settingsCloseBtn?.replaceChildren(createUiIconSvg("close", 14));

        if (dom.wsPopoverNewBtn) {
            const label = document.createElement("span");
            label.textContent = t("workspace.new");
            dom.wsPopoverNewBtn.replaceChildren(createUiIconSvg("plus", 14), label);
        }
        if (dom.ctxCopyBtn) {
            const label = document.createElement("span");
            label.className = "context-menu-label";
            label.textContent = t("context.copy");
            dom.ctxCopyBtn.replaceChildren(createUiIconSvg("copy", 15), label);
        }
        if (dom.ctxSearchBtn) {
            const label = document.createElement("span");
            label.className = "context-menu-label";
            label.textContent = t("context.search");
            const ext = createUiIconSvg("external-link", 12);
            ext.classList?.add("context-menu-trailing");
            dom.ctxSearchBtn.replaceChildren(createUiIconSvg("search", 15), label, ext);
        }
        if (dom.tabCtxNewBtn) {
            const label = document.createElement("span");
            label.className = "context-menu-label";
            label.textContent = t("tab.menu_new");
            dom.tabCtxNewBtn.replaceChildren(createUiIconSvg("plus", 15), label);
        }
        if (dom.tabCtxRenameBtn) {
            const label = document.createElement("span");
            label.className = "context-menu-label";
            label.textContent = t("tab.menu_rename");
            dom.tabCtxRenameBtn.replaceChildren(createUiIconSvg("rename", 15), label);
        }
        if (dom.tabCtxMoveBtn) {
            const label = document.createElement("span");
            label.className = "context-menu-label";
            label.textContent = t("tab.menu_move_to");
            const chev = document.createElement("span");
            chev.className = "context-menu-trailing";
            chev.textContent = "›";
            dom.tabCtxMoveBtn.replaceChildren(createUiIconSvg("external-link", 15), label, chev);
        }
    }

    function showLoginView(errorMessage = "") {
        dom.appView.hidden = true;
        dom.loginView.hidden = false;
        if (errorMessage) {
            dom.loginError.textContent = errorMessage;
            dom.loginError.hidden = false;
        } else {
            dom.loginError.textContent = "";
            dom.loginError.hidden = true;
        }
        dom.loginPassword.focus();
    }

    function showErrorBanner(message) {
        if (!message) {
            dom.errorBanner.hidden = true;
            dom.errorBannerText.textContent = "";
            return;
        }
        dom.errorBannerText.textContent = message;
        dom.errorBanner.hidden = false;
    }

    function updateWsStatusDot(status) {
        const labels = {
            connected: t("status.connected"),
            connecting: t("status.connecting"),
            reconnecting: t("status.reconnecting"),
            disconnected: t("status.disconnected"),
        };
        const label = labels[status] || labels.disconnected;
        dom.wsStatusDot.dataset.status = status || "disconnected";
        dom.wsStatusDot.title = label;
        dom.wsStatusDot.setAttribute("aria-label", t("status.aria", { label }));
    }

    function getViewedWorkspace() {
        return state.workspaces.find((w) => w.id === state.viewedWorkspaceId) ?? null;
    }

    function getViewedTab() {
        return state.viewedTabId ? (state.tabsById.get(state.viewedTabId) ?? null) : null;
    }

    function renderReopenTabButton() {
        if (!dom.reopenTabBtn) {
            return;
        }
        const count = Number(state.closedTabCount) || 0;
        const connected = Boolean(wsClient?.isConnected());
        if (count <= 0) {
            dom.reopenTabBtn.hidden = true;
            dom.reopenTabBtn.disabled = true;
            const label = t("topbar.reopen_closed_tab");
            dom.reopenTabBtn.title = label;
            dom.reopenTabBtn.setAttribute("aria-label", label);
            dom.reopenTabBtn.replaceChildren(createUiIconSvg("history", 15));
            return;
        }
        dom.reopenTabBtn.hidden = false;
        dom.reopenTabBtn.disabled = !connected;
        const label = t("topbar.reopen_closed_tab_count", { count });
        dom.reopenTabBtn.title = label;
        dom.reopenTabBtn.setAttribute("aria-label", label);
        const badge = document.createElement("span");
        badge.className = "reopen-tab-badge";
        badge.setAttribute("aria-hidden", "true");
        badge.textContent = String(count);
        dom.reopenTabBtn.replaceChildren(createUiIconSvg("history", 15), badge);
    }

    function buildIconGridElement(selectedIconId, captionEl, onSelect) {
        const activeMeta = resolveWorkspaceIcon(selectedIconId);
        const formatCaption = (m) => `${m.label} · ${m.category}`;
        if (captionEl) {
            captionEl.textContent = formatCaption(activeMeta);
        }
        const grid = document.createElement("div");
        grid.className = "ws-icon-grid";
        grid.setAttribute("role", "grid");
        grid.setAttribute("aria-label", t("workspace.choose_icon_aria"));
        for (const icon of WORKSPACE_ICONS) {
            const btn = document.createElement("button");
            btn.type = "button";
            btn.className = "ws-icon-cell";
            const isSelected = icon.id === activeMeta.id;
            btn.classList.toggle("is-selected", isSelected);
            btn.title = `${icon.label} (${icon.category})`;
            btn.setAttribute("aria-label", icon.label);
            btn.setAttribute("aria-pressed", isSelected ? "true" : "false");
            btn.dataset.iconId = icon.id;
            btn.appendChild(createWorkspaceIconSvg(icon.id, 20));
            if (captionEl) {
                btn.addEventListener("mouseenter", () => {
                    captionEl.textContent = formatCaption(icon);
                });
                btn.addEventListener("focus", () => {
                    captionEl.textContent = formatCaption(icon);
                });
                btn.addEventListener("mouseleave", () => {
                    captionEl.textContent = formatCaption(activeMeta);
                });
                btn.addEventListener("blur", () => {
                    captionEl.textContent = formatCaption(activeMeta);
                });
            }
            btn.addEventListener("click", (e) => {
                e.stopPropagation();
                onSelect(icon.id);
            });
            grid.appendChild(btn);
        }
        return grid;
    }

    function positionWorkspacePopover() {
        if (!dom.wsPopover || !dom.wsPickerBtn) {
            return;
        }
        const rect = dom.wsPickerBtn.getBoundingClientRect?.();
        if (!rect || (rect.width === 0 && rect.height === 0)) {
            return;
        }
        const top = Math.max(8, Math.round(rect.bottom + 6));
        const maxLeft = Math.max(8, (globalThis.innerWidth || 360) - 324);
        dom.wsPopover.style.top = `${top}px`;
        dom.wsPopover.style.left = `${Math.min(maxLeft, Math.max(8, Math.round(rect.left)))}px`;
    }

    function renderWorkspaceButton() {
        if (!dom.wsPickerBtn) {
            return;
        }
        const currentWs = getViewedWorkspace();
        const iconMeta = resolveWorkspaceIcon(currentWs?.icon);
        dom.wsPickerBtn.replaceChildren(createWorkspaceIconSvg(iconMeta.id, 20));
        if (currentWs) {
            const wsLabel = currentWs.displayLabel || "Workspace";
            const tabCount = Array.isArray(currentWs.tab_ids) ? currentWs.tab_ids.length : 0;
            const tabCountLabel =
                tabCount === 1
                    ? t("workspace.tab_count_one")
                    : t("workspace.tab_count_other", { count: tabCount });
            dom.wsPickerBtn.title = t("workspace.button_title", { name: wsLabel });
            dom.wsPickerBtn.setAttribute(
                "aria-label",
                t("workspace.button_aria", { name: wsLabel, tabs: tabCountLabel }),
            );
        } else {
            const label = t("topbar.workspaces");
            dom.wsPickerBtn.title = label;
            dom.wsPickerBtn.setAttribute("aria-label", label);
        }
        dom.wsPickerBtn.setAttribute("aria-expanded", state.popoverOpen ? "true" : "false");
        dom.wsPickerBtn.classList.toggle("is-open", state.popoverOpen);
    }

    function openWorkspacePopover() {
        hideContextMenuDom();
        state.popoverOpen = true;
        renderWorkspaceButton();
        renderWorkspacePopover();
        positionWorkspacePopover();
    }

    function closeWorkspacePopover({ restoreFocus = false } = {}) {
        if (!state.popoverOpen && dom.wsPopover?.hidden) {
            return;
        }
        state.popoverOpen = false;
        state.iconPickerWsId = null;
        renderWorkspaceButton();
        if (dom.wsPopover) {
            dom.wsPopover.hidden = true;
        }
        if (restoreFocus) {
            dom.wsPickerBtn?.focus();
        }
    }

    function hideTabWorkspaceSubmenuDom() {
        if (dom.tabContextSubmenu) {
            dom.tabContextSubmenu.hidden = true;
            dom.tabContextSubmenu.replaceChildren();
        }
        if (dom.tabCtxMoveBtn) {
            dom.tabCtxMoveBtn.classList.remove("is-submenu-open");
            dom.tabCtxMoveBtn.setAttribute("aria-expanded", "false");
        }
    }

    function hideContextMenuDom() {
        hideTabWorkspaceSubmenuDom();
        if (dom.contextMenu) {
            dom.contextMenu.hidden = true;
        }
        if (dom.tabContextMenu) {
            dom.tabContextMenu.hidden = true;
        }
    }

    function renderTabSubmenuItems(items, { focusFirst = false } = {}) {
        if (!dom.tabContextSubmenu || !dom.tabCtxMoveBtn) {
            return;
        }
        dom.tabCtxMoveBtn.classList.add("is-submenu-open");
        dom.tabCtxMoveBtn.setAttribute("aria-expanded", "true");
        const fragment = document.createDocumentFragment();
        let firstEnabledBtn = null;
        const tabId = state.contextMenu?.kind === "tab" ? state.contextMenu.tabId : null;
        for (const item of items) {
            const btn = document.createElement("button");
            btn.type = "button";
            btn.className = "context-menu-item";
            btn.setAttribute("role", "menuitem");
            btn.disabled = item.isCurrent;
            const label = document.createElement("span");
            label.className = "context-menu-label";
            label.textContent = item.label;
            btn.append(createWorkspaceIconSvg(item.iconId, 16), label);
            if (item.isCurrent) {
                const check = document.createElement("span");
                check.className = "context-menu-trailing";
                check.textContent = "✓";
                btn.appendChild(check);
            } else {
                if (!firstEnabledBtn) {
                    firstEnabledBtn = btn;
                }
                btn.addEventListener("click", (e) => {
                    e.stopPropagation();
                    executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
                    executeEffects(
                        windowView.dispatch({
                            type: "move_tab_to_workspace",
                            tabId,
                            targetWorkspaceId: item.workspaceId,
                            connected: Boolean(wsClient?.isConnected()),
                        }).effects,
                    );
                });
            }
            fragment.appendChild(btn);
        }
        dom.tabContextSubmenu.replaceChildren(fragment);
        dom.tabContextSubmenu.hidden = false;
        if (focusFirst && firstEnabledBtn) {
            firstEnabledBtn.focus();
        }
    }

    function openWorkspaceRenameModal(ws) {
        if (!ws) {
            return;
        }
        closeWorkspacePopover();
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        state.renameModalWsId = ws.id;
        dom.wsRenameInput.value = ws.name || "";
        dom.wsRenameModal.hidden = false;
        dom.wsRenameInput.focus();
        dom.wsRenameInput.select();
    }

    function closeWorkspaceRenameModal() {
        state.renameModalWsId = null;
        dom.wsRenameModal.hidden = true;
        dom.wsRenameInput.value = "";
    }

    function openWorkspaceIconModal(ws, index = 0) {
        if (!ws || !dom.wsIconModal || !dom.wsIconModalGrid) {
            return;
        }
        closeWorkspacePopover();
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        state.iconPickerWsId = ws.id;
        const iconMeta = resolveWorkspaceIcon(ws.icon);
        if (dom.wsIconModalTitle) {
            dom.wsIconModalTitle.textContent = t("workspace.choose_icon_for", {
                name: ws.displayLabel || "Workspace",
            });
        }
        const grid = buildIconGridElement(iconMeta.id, dom.wsIconModalCaption, (chosenId) => {
            executeEffects(
                windowView.dispatch({ type: "update_workspace_icon", workspaceId: ws.id, iconId: chosenId })
                    .effects,
            );
            closeWorkspaceIconModal();
        });
        dom.wsIconModalGrid.replaceChildren(grid);
        dom.wsIconModal.hidden = false;
        dom.wsIconModalCancelBtn?.focus();
    }

    function closeWorkspaceIconModal() {
        state.iconPickerWsId = null;
        if (dom.wsIconModal) {
            dom.wsIconModal.hidden = true;
        }
        dom.wsIconModalGrid?.replaceChildren();
    }

    function openNoticeModal(title, message) {
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        dom.noticeTitle.textContent = title || t("common.notice");
        dom.noticeMessage.textContent = message || "";
        dom.noticeModal.hidden = false;
        dom.noticeOkBtn.focus();
    }

    function closeNoticeModal() {
        state.noticeModal = null;
        dom.noticeModal.hidden = true;
    }

    function closeConfirmDeleteModal() {
        state.confirmDeleteModalWsId = null;
        dom.confirmDeleteModal.hidden = true;
    }

    function closeConfirmCloseTabModal({ restoreFocus = false } = {}) {
        state.confirmCloseTabId = null;
        if (dom.confirmCloseTabModal) {
            dom.confirmCloseTabModal.hidden = true;
        }
        dom.confirmCloseTabDetails?.replaceChildren();
        if (restoreFocus && !isCoarsePointer()) {
            terminalPane?.focus();
        }
    }

    function openWorkspaceModal({ reopenPopover = false } = {}) {
        closeWorkspacePopover();
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        state.reopenPopoverAfterWorkspaceModal = Boolean(reopenPopover);
        dom.workspaceNameInput.value = "";
        state.modalSelectedIconId = pickRandomWorkspaceIconId(state.workspaces.map((w) => w.icon));
        state.modalIconPickerOpen = false;
        renderWorkspaceModalIconPicker();
        dom.workspaceModal.hidden = false;
        dom.workspaceNameInput.focus();
    }

    function closeWorkspaceModal() {
        dom.workspaceModal.hidden = true;
        dom.workspaceNameInput.value = "";
        state.modalIconPickerOpen = false;
        renderWorkspaceModalIconPicker();
    }

    function openPasteModal() {
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        dom.pasteTextarea.value = "";
        dom.pasteModal.hidden = false;
        dom.pasteTextarea.focus();
    }

    function closePasteModal() {
        dom.pasteModal.hidden = true;
        dom.pasteTextarea.value = "";
        terminalPane?.focus();
    }

    function renderSettingsModalContent() {
        const fontSize = terminalPane?.getFontSize?.() ?? state.fontSize;
        if (dom.settingsFontValue) {
            dom.settingsFontValue.textContent = `${fontSize}px`;
        }
        if (dom.settingsSearchTemplate) {
            dom.settingsSearchTemplate.textContent = state.searchUrlTemplate;
        }
        if (dom.settingsFitBtn) {
            dom.settingsFitBtn.disabled = !state.viewedTabId || !wsClient?.isConnected();
        }
        if (dom.settingsServerInfo) {
            if (state.serverInfo && wsClient?.isConnected()) {
                const ver = state.serverInfo.serverVersion || "dorat";
                const vt = state.serverInfo.vtBuildId ? ` · ${state.serverInfo.vtBuildId}` : "";
                dom.settingsServerInfo.textContent = t("settings.connected_info", {
                    info: `${ver}${vt}`,
                });
            } else {
                dom.settingsServerInfo.textContent = t("settings.disconnected");
            }
        }
    }

    function openSettingsModal() {
        closeWorkspacePopover();
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        state.settingsModalOpen = true;
        renderSettingsModalContent();
        dom.settingsModal.hidden = false;
        dom.settingsDoneBtn?.focus();
    }

    function closeSettingsModal() {
        state.settingsModalOpen = false;
        dom.settingsModal.hidden = true;
    }

    function renderWorkspacePopover() {
        if (!dom.wsPopover || !dom.wsPopoverList) {
            return;
        }
        dom.wsPopover.hidden = !state.popoverOpen;
        if (dom.wsPopoverNewBtn) {
            dom.wsPopoverNewBtn.disabled = !wsClient?.isConnected();
        }
        if (!state.popoverOpen) {
            return;
        }
        if (state.workspaces.length === 0) {
            const empty = document.createElement("div");
            empty.className = "ws-popover-empty";
            empty.textContent = t("workspace.empty_list");
            dom.wsPopoverList.replaceChildren(empty);
            return;
        }

        const fragment = document.createDocumentFragment();
        const connected = Boolean(wsClient?.isConnected());
        for (let i = 0; i < state.workspaces.length; i++) {
            const ws = state.workspaces[i];
            const wsLabel = ws.displayLabel || "Workspace";
            const tabCount = Array.isArray(ws.tab_ids) ? ws.tab_ids.length : 0;
            const iconMeta = resolveWorkspaceIcon(ws.icon);

            const group = document.createElement("div");
            group.className = "ws-row-group";
            const row = document.createElement("div");
            row.className = "ws-row";
            row.classList.toggle("is-active", ws.id === state.viewedWorkspaceId);

            const iconBtn = document.createElement("button");
            iconBtn.type = "button";
            iconBtn.className = "ws-row-icon-btn";
            iconBtn.title = t("workspace.change_icon_title", { icon: iconMeta.label });
            iconBtn.setAttribute("aria-label", t("workspace.change_icon_aria", { name: wsLabel }));
            iconBtn.appendChild(createWorkspaceIconSvg(iconMeta.id, 20));
            iconBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                openWorkspaceIconModal(ws, i);
            });
            row.appendChild(iconBtn);

            const mainBtn = document.createElement("button");
            mainBtn.type = "button";
            mainBtn.className = "ws-row-main";
            mainBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                executeEffects(windowView.dispatch({ type: "select_workspace", workspaceId: ws.id }).effects);
                closeWorkspacePopover();
            });
            const nameSpan = document.createElement("span");
            nameSpan.className = "ws-row-name";
            nameSpan.textContent = wsLabel;
            mainBtn.append(nameSpan);
            row.appendChild(mainBtn);

            const actions = document.createElement("div");
            actions.className = "ws-row-actions";

            const renameBtn = document.createElement("button");
            renameBtn.type = "button";
            renameBtn.className = "ws-row-action-btn";
            renameBtn.title = t("workspace.rename_action");
            renameBtn.setAttribute("aria-label", t("workspace.rename_aria", { name: wsLabel }));
            renameBtn.appendChild(createUiIconSvg("rename", 15));
            renameBtn.disabled = !connected;
            renameBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                openWorkspaceRenameModal(ws);
            });

            const deleteBtn = document.createElement("button");
            deleteBtn.type = "button";
            deleteBtn.className = "ws-row-action-btn is-danger";
            deleteBtn.title =
                tabCount > 0 ? t("workspace.close_tabs_before_delete") : t("workspace.delete_action");
            deleteBtn.setAttribute("aria-label", t("workspace.delete_aria", { name: wsLabel }));
            deleteBtn.appendChild(createUiIconSvg("trash", 15));
            deleteBtn.disabled = !connected;
            deleteBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                executeEffects(
                    windowView.dispatch({ type: "request_delete_workspace", workspaceId: ws.id, index: i })
                        .effects,
                );
            });

            actions.append(renameBtn, deleteBtn);
            row.appendChild(actions);
            group.appendChild(row);
            fragment.appendChild(group);
        }
        dom.wsPopoverList.replaceChildren(fragment);
    }

    function renderWorkspaceModalIconPicker() {
        if (!dom.workspaceModalIconBtn) {
            return;
        }
        const meta = resolveWorkspaceIcon(state.modalSelectedIconId);
        dom.workspaceModalIconPreview?.replaceChildren(createWorkspaceIconSvg(meta.id, 20));
        if (dom.workspaceModalIconLabel) {
            dom.workspaceModalIconLabel.textContent = meta.label;
        }
        dom.workspaceModalIconBtn.setAttribute(
            "aria-expanded",
            state.modalIconPickerOpen ? "true" : "false",
        );
        if (dom.workspaceModalIconGrid) {
            dom.workspaceModalIconGrid.hidden = !state.modalIconPickerOpen;
        }
        if (state.modalIconPickerOpen && dom.workspaceModalIconCells) {
            const grid = buildIconGridElement(meta.id, dom.workspaceModalIconCaption, (chosenId) => {
                state.modalSelectedIconId = chosenId;
                state.modalIconPickerOpen = false;
                renderWorkspaceModalIconPicker();
            });
            dom.workspaceModalIconCells.replaceChildren(...grid.childNodes);
        }
    }

    function renderExitBanner() {
        const tab = getViewedTab();
        if (!tab || tab.exit_state?.kind !== "exited_abnormal") {
            dom.exitBanner.hidden = true;
            dom.exitBannerText.textContent = "";
            return;
        }
        const { code, signal } = tab.exit_state;
        dom.exitBannerText.textContent = signal
            ? t("banner.exited_signal", { signal, code })
            : t("banner.exited_code", { code });
        dom.exitBanner.hidden = false;
    }

    function renderEmptyState() {
        const ws = getViewedWorkspace();
        const hasTab = Boolean(state.viewedTabId && state.tabsById.has(state.viewedTabId));
        dom.emptyState.hidden = !state.firstSnapshotApplied || hasTab;
        dom.terminalMount.hidden = !hasTab;
        if (!state.firstSnapshotApplied || hasTab) {
            return;
        }
        const labelSpan = document.createElement("span");
        if (!ws) {
            dom.emptyStateTitle.textContent = t("empty.no_workspaces_title");
            dom.emptyStateDesc.textContent = t("empty.no_workspaces_desc");
            labelSpan.textContent = t("workspace.new");
        } else {
            dom.emptyStateTitle.textContent = t("empty.no_tabs_title");
            dom.emptyStateDesc.textContent = ws.name
                ? t("empty.workspace_no_tabs_named", { name: ws.name })
                : t("empty.workspace_no_tabs_unnamed");
            labelSpan.textContent = t("topbar.new_tab");
        }
        dom.emptyActionBtn.classList.add("btn-with-icon");
        dom.emptyActionBtn.replaceChildren(createUiIconSvg("plus", 14), labelSpan);
    }

    function renderAllChrome() {
        renderWorkspaceButton();
        renderWorkspacePopover();
        renderTabStrip();
        renderReopenTabButton();
        renderExitBanner();
        renderEmptyState();
        if (state.settingsModalOpen) {
            renderSettingsModalContent();
        }
    }

    const {
        beginInlineTabRename,
        renderTabStrip,
        syncStatusAnimTimer,
        updateStatusIconFramesInPlace,
    } = createTabStripController({
        windowView,
        tabListEl: dom.tabList,
        newTabBtnEl: dom.newTabBtn,
        fitBtnEl: dom.fitBtn,
        isConnected: () => Boolean(wsClient?.isConnected()),
        onBeforeBeginRename: () => executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects),
        onSelectTab: (tabId) => executeEffects(windowView.dispatch({ type: "select_tab", tabId }).effects),
        onCloseTab: (tabId) =>
            executeEffects(
                windowView.dispatch({
                    type: "request_close_tab",
                    tabId,
                    connected: Boolean(wsClient?.isConnected()),
                }).effects,
            ),
        onRenameTab: (tabId, customTitle) => {
            wsClient?.sendControl({ type: "rename_tab", tab_id: tabId, custom_title: customTitle });
        },
        onTabContextMenu: (tabId, clientX, clientY) => {
            if (!dom.tabContextMenu) {
                return;
            }
            const rect = dom.tabContextMenu.getBoundingClientRect?.() ?? { width: 176, height: 110 };
            executeEffects(
                windowView.dispatch({
                    type: "open_tab_context_menu",
                    tabId,
                    clientX,
                    clientY,
                    menuW: rect.width || 176,
                    menuH: rect.height || 110,
                    viewW: globalThis.innerWidth || 360,
                    viewH: globalThis.innerHeight || 360,
                    connected: Boolean(wsClient?.isConnected()),
                    isModalOpen: isAnyModalOpen(),
                }).effects,
            );
        },
        doc: document,
    });

    function executeEffects(effects) {
        for (const fx of effects) {
            switch (fx.type) {
                case "show_app_view":
                    dom.loginView.hidden = true;
                    dom.appView.hidden = false;
                    break;
                case "show_login":
                    if (dom.loginPassword) {
                        dom.loginPassword.value = "";
                    }
                    showLoginView(fx.message || "");
                    break;
                case "show_error_banner":
                    showErrorBanner(fx.message);
                    break;
                case "sync_viewport_height":
                    syncViewportHeight();
                    break;
                case "update_ws_status":
                    updateWsStatusDot(fx.status);
                    break;
                case "connect_ws":
                    ensureTransportAndTerminal();
                    wsClient.connect();
                    break;
                case "disconnect_ws":
                    wsClient?.disconnect();
                    break;
                case "reset_terminal":
                    terminalPane?.resetSessionState();
                    break;
                case "apply_theme":
                    applyServerTheme(fx.themePayload, {
                        doc: document,
                        themeColorMeta: dom.themeColorMeta,
                        terminalPane,
                    });
                    break;
                case "terminal_welcome":
                    terminalPane?.handleServerWelcome(fx.msg);
                    break;
                case "terminal_resized":
                    terminalPane?.handleTabResized(fx.msg);
                    break;
                case "terminal_resync_required":
                    terminalPane?.handleResyncRequired(fx.msg);
                    break;
                case "attach_terminal":
                    if (fx.tabId === null) {
                        terminalPane?.attachTab(null);
                    } else {
                        terminalPane?.attachTab(fx.tabId, {
                            isReconnect: Boolean(fx.isReconnect),
                            authoritativeSize: fx.authoritativeSize ?? null,
                        });
                    }
                    break;
                case "sync_terminal_attachment":
                    if (terminalPane && wsClient?.isConnected()) {
                        executeEffects(
                            windowView.dispatch({ type: "sync_terminal_attachment", connected: true }).effects,
                        );
                    }
                    break;
                case "set_terminal_font_size":
                    terminalPane?.setFontSize(fx.fontSize);
                    break;
                case "paste_terminal":
                    terminalPane?.paste(fx.text);
                    if (!fx.focusIfDesktop || !isCoarsePointer()) {
                        terminalPane?.focus();
                    }
                    break;
                case "focus_terminal":
                    terminalPane?.focus();
                    break;
                case "focus_terminal_if_desktop":
                    if (!isCoarsePointer()) {
                        terminalPane?.focus();
                    }
                    break;
                case "send_control":
                    wsClient?.sendControl(fx.msg);
                    break;
                case "send_attachment_upload": {
                    const sent = wsClient?.sendAttachmentUpload(
                        fx.requestId,
                        fx.tabId,
                        fx.filenameHint,
                        fx.bytes,
                    );
                    if (!sent) {
                        executeEffects(
                            windowView.dispatch({
                                type: "attachment_send_failed",
                                requestId: fx.requestId,
                                tabId: fx.tabId,
                                isModalOpen: isAnyModalOpen(),
                            }).effects,
                        );
                    }
                    break;
                }
                case "upload_attachments":
                    void uploadImageFiles(fx.files);
                    break;
                case "clipboard_write":
                    if (navigator.clipboard?.writeText) {
                        navigator.clipboard.writeText(fx.text).catch(() => {});
                    }
                    break;
                case "open_url":
                    if (typeof globalThis.open === "function") {
                        globalThis.open(fx.url, fx.target, fx.features);
                    }
                    break;
                case "notify":
                    showBrowserNotification(fx);
                    break;
                case "withdraw_notifications":
                    for (const slotKey of fx.slotKeys ?? []) {
                        withdrawNotificationSlot(slotKey);
                    }
                    break;
                case "withdraw_all_notifications":
                    for (const slotKey of Array.from(activeNotifications.keys())) {
                        withdrawNotificationSlot(slotKey);
                    }
                    break;
                case "sync_bootstrap_token": {
                    const boot = getBootstrap();
                    if (boot && typeof boot.setSessionToken === "function") {
                        boot.setSessionToken(fx.token);
                    }
                    break;
                }
                case "clear_bootstrap_credentials":
                    clearBootstrapCredentials();
                    break;
                case "ensure_status_sprite":
                    ensureStatusIconSpriteLoaded().catch(() => {});
                    break;
                case "render_all_chrome":
                    renderAllChrome();
                    break;
                case "render_workspace_button":
                    renderWorkspaceButton();
                    break;
                case "render_workspace_popover":
                    renderWorkspacePopover();
                    break;
                case "render_tab_strip":
                    renderTabStrip();
                    break;
                case "sync_status_anim":
                    syncStatusAnimTimer();
                    break;
                case "render_reopen_tab_btn":
                    renderReopenTabButton();
                    break;
                case "render_exit_banner":
                    renderExitBanner();
                    break;
                case "render_settings":
                    renderSettingsModalContent();
                    break;
                case "show_context_menu":
                    if (dom.contextMenu) {
                        closeWorkspacePopover();
                        hideContextMenuDom();
                        dom.contextMenu.hidden = false;
                        dom.contextMenu.style.left = `${fx.left}px`;
                        dom.contextMenu.style.top = `${fx.top}px`;
                        dom.ctxCopyBtn?.focus();
                    }
                    break;
                case "show_tab_context_menu":
                    if (dom.tabContextMenu) {
                        closeWorkspacePopover();
                        hideContextMenuDom();
                        dom.tabContextMenu.hidden = false;
                        dom.tabContextMenu.style.left = `${fx.left}px`;
                        dom.tabContextMenu.style.top = `${fx.top}px`;
                        dom.tabCtxNewBtn?.focus();
                    }
                    break;
                case "show_tab_submenu":
                    renderTabSubmenuItems(fx.items, { focusFirst: fx.focusFirst });
                    if (dom.tabContextSubmenu) {
                        dom.tabContextSubmenu.style.left = `${fx.left}px`;
                        dom.tabContextSubmenu.style.top = `${fx.top}px`;
                    }
                    break;
                case "refresh_tab_submenu":
                    renderTabSubmenuItems(fx.items);
                    break;
                case "hide_tab_submenu":
                    hideTabWorkspaceSubmenuDom();
                    break;
                case "hide_context_menu":
                    hideContextMenuDom();
                    break;
                case "close_workspace_popover":
                    closeWorkspacePopover();
                    break;
                case "open_notice_modal":
                    openNoticeModal(fx.title, fx.message);
                    break;
                case "open_confirm_delete_modal":
                    closeWorkspacePopover();
                    hideContextMenuDom();
                    dom.confirmDeleteTitle.textContent = fx.title;
                    dom.confirmDeleteMessage.textContent = fx.message;
                    dom.confirmDeleteModal.hidden = false;
                    dom.confirmDeleteCancelBtn.focus();
                    break;
                case "close_delete_modal":
                    closeConfirmDeleteModal();
                    break;
                case "close_rename_modal":
                    closeWorkspaceRenameModal();
                    break;
                case "open_confirm_close_tab_modal":
                    if (dom.confirmCloseTabModal) {
                        closeWorkspacePopover();
                        hideContextMenuDom();
                        if (dom.confirmCloseTabTitle) {
                            dom.confirmCloseTabTitle.textContent = fx.title;
                        }
                        if (dom.confirmCloseTabPrompt) {
                            dom.confirmCloseTabPrompt.textContent = fx.prompt;
                        }
                        if (dom.confirmCloseTabDetails) {
                            const detailItems = fx.detailRows.map((line) => {
                                const li = document.createElement("li");
                                li.className = "close-guard-detail-row";
                                li.textContent = line;
                                return li;
                            });
                            dom.confirmCloseTabDetails.replaceChildren(...detailItems);
                        }
                        dom.confirmCloseTabModal.hidden = false;
                        dom.confirmCloseTabConfirmBtn?.focus();
                    }
                    break;
                case "close_confirm_close_tab_modal":
                    closeConfirmCloseTabModal({ restoreFocus: Boolean(fx.restoreFocus) });
                    break;
                case "close_overlays":
                    hideContextMenuDom();
                    closeWorkspacePopover();
                    closeWorkspaceModal();
                    closeWorkspaceRenameModal();
                    closeWorkspaceIconModal();
                    closeConfirmDeleteModal();
                    closeConfirmCloseTabModal();
                    closeNoticeModal();
                    closeSettingsModal();
                    closePasteModal();
                    dom.exitBanner.hidden = true;
                    break;
                default:
                    break;
            }
        }
    }

    async function uploadImageFiles(files) {
        if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen() || !wsClient?.isConnected()) {
            return;
        }
        const list = Array.isArray(files) ? files.slice(0, MAX_DROP_BATCH_FILES) : [];
        if (list.length === 0) {
            return;
        }
        const startConnGen = state.connGen;
        const targetTabId = state.viewedTabId;
        const staged = [];
        for (const file of list) {
            if (!file) {
                continue;
            }
            if (
                state.maxAttachmentBytes > 0 &&
                typeof file.size === "number" &&
                file.size > state.maxAttachmentBytes
            ) {
                staged.push({ name: file.name, size: file.size, bytes: null });
                continue;
            }
            try {
                const bytes = new Uint8Array(await file.arrayBuffer());
                staged.push({ name: file.name, size: file.size ?? bytes.byteLength, bytes });
            } catch {
                staged.push({ name: file.name, size: file.size ?? 0, error: "read_failed" });
            }
        }
        executeEffects(
            windowView.dispatch({
                type: "stage_attachments",
                connGen: startConnGen,
                targetTabId,
                files: staged,
                isModalOpen: isAnyModalOpen(),
                connected: Boolean(wsClient?.isConnected()),
            }).effects,
        );
    }

    function openTabWorkspaceSubmenu({ focusFirst = false } = {}) {
        if (state.contextMenu?.kind !== "tab" || !dom.tabContextMenu || !dom.tabCtxMoveBtn) {
            return;
        }
        const parentRect = dom.tabContextMenu.getBoundingClientRect?.() ?? {
            left: 8,
            right: 184,
            top: 8,
        };
        const moveBtnRect = dom.tabCtxMoveBtn.getBoundingClientRect?.() ?? { top: parentRect.top };
        const subRect = dom.tabContextSubmenu?.getBoundingClientRect?.() ?? { width: 176, height: 80 };
        executeEffects(
            windowView.dispatch({
                type: "open_tab_workspace_submenu",
                parentRect,
                anchorTop: (moveBtnRect.top || parentRect.top) - 5,
                subW: subRect.width || 176,
                subH: subRect.height || 80,
                viewW: globalThis.innerWidth || 360,
                viewH: globalThis.innerHeight || 360,
                focusFirst,
            }).effects,
        );
    }

    async function handlePasteRequest() {
        try {
            if (navigator.clipboard && typeof navigator.clipboard.readText === "function") {
                const text = await navigator.clipboard.readText();
                if (text) {
                    terminalPane?.paste(text);
                    terminalPane?.focus();
                    return;
                }
            }
        } catch {
            // Fall through to check clipboard images or fallback modal.
        }
        try {
            if (navigator.clipboard && typeof navigator.clipboard.read === "function") {
                const clipItems = await navigator.clipboard.read();
                const imageBlobs = [];
                for (const item of clipItems) {
                    const imageMime = (item?.types ?? []).find((mime) =>
                        ["image/png", "image/jpeg", "image/webp", "image/gif"].includes(
                            String(mime).toLowerCase(),
                        ),
                    );
                    if (imageMime) {
                        const blob = await item.getType(imageMime);
                        if (blob) {
                            imageBlobs.push(blob);
                        }
                    }
                }
                if (imageBlobs.length > 0) {
                    await uploadImageFiles(imageBlobs);
                    return;
                }
            }
        } catch {
            // Fallback modal when browser blocks clipboard read on HTTP or mobile Safari.
        }
        openPasteModal();
    }

    function ensureTransportAndTerminal() {
        if (!keypad) {
            keypad = mountKeypad(dom.keypadContainer, {
                onSend(seq) {
                    terminalPane?.sendInput(seq);
                },
                onRequestPaste() {
                    handlePasteRequest();
                },
                onToggleCollapse() {
                    requestAnimationFrame(() => terminalPane?.applyViewportTransform());
                },
            });
        }
        if (!wsClient) {
            wsClient = createWsClient({
                getDark: isDarkPreferred,
                getSessionToken: () => {
                    if (state.bootstrapSessionToken) {
                        return state.bootstrapSessionToken;
                    }
                    const boot = getBootstrap();
                    if (typeof boot?.getSessionToken === "function") {
                        return boot.getSessionToken() || null;
                    }
                    return boot?.sessionToken || null;
                },
                onEndpointChange({ apiBase, sessionToken }) {
                    windowView.dispatch({ type: "bootstrap_endpoint_changed", apiBase, sessionToken });
                },
                checkAuth: async () => (await fetchRemoteStatus()).authenticated,
                onStatusChange(status) {
                    executeEffects(windowView.dispatch({ type: "connection_status", status }).effects);
                },
                onControl(msg, meta) {
                    executeEffects(
                        windowView.handleServerMessage(msg, {
                            isReconnect: meta?.isReconnect,
                            isForegroundWindow: isForegroundWindow(),
                            isModalOpen: isAnyModalOpen(),
                        }).effects,
                    );
                },
                onFrame(frame) {
                    terminalPane?.handleWireFrame(frame);
                },
                onAuthLost(info) {
                    clearBootstrapCredentials();
                    executeEffects(
                        windowView.dispatch({ type: "auth_lost", code: info?.code, reason: info?.reason })
                            .effects,
                    );
                },
            });
        }
        if (!terminalPane) {
            terminalPane = createTerminalPane({
                stageEl: dom.terminalStage,
                mountEl: dom.terminalMount,
                wsClient,
                isDark: isDarkPreferred(),
                onInputTransform(str) {
                    return keypad ? keypad.consumeModifiers(str) : str;
                },
                onTransformChange(tf) {
                    if (tf && tf.cols > 0 && tf.rows > 0) {
                        const pct = Math.round(tf.scale * 100);
                        dom.fitBtn.title = t("topbar.fit_title_with_size", {
                            cols: tf.cols,
                            rows: tf.rows,
                            pct,
                        });
                    }
                },
                onAutoCopySelection(text) {
                    void copyToClipboard(text);
                },
            });
            if (state.themePayload) {
                terminalPane.setServerTheme(state.themePayload);
            }
            windowView.dispatch({ type: "set_font_size", size: terminalPane.getFontSize() });
        }
    }

    function startSession() {
        executeEffects(windowView.dispatch({ type: "start_session" }).effects);
    }

    // Event bindings
    dom.loginForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const password = dom.loginPassword.value;
        if (!password) {
            return;
        }
        dom.loginSubmit.disabled = true;
        dom.loginError.hidden = true;
        try {
            await postLogin(password);
            dom.loginPassword.value = "";
            startSession();
        } catch (err) {
            let msg = err?.message || t("login.failed");
            if (err?.status === 429 && err.retryAfter) {
                msg = t("login.too_many_attempts", { sec: err.retryAfter });
            } else if (err?.status === 401) {
                msg = t("login.invalid_password");
            }
            dom.loginError.textContent = msg;
            dom.loginError.hidden = false;
            dom.loginPassword.select();
        } finally {
            dom.loginSubmit.disabled = false;
        }
    });

    dom.wsPickerBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        if (state.popoverOpen) {
            closeWorkspacePopover();
        } else {
            openWorkspacePopover();
        }
    });

    dom.wsPopoverNewBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        openWorkspaceModal({ reopenPopover: true });
    });

    dom.workspaceModalIconBtn.addEventListener("click", () => {
        state.modalIconPickerOpen = !state.modalIconPickerOpen;
        renderWorkspaceModalIconPicker();
    });

    document.addEventListener("click", (e) => {
        const target = e.target;
        if (state.contextMenu) {
            const insideSelectionMenu = Boolean(dom.contextMenu?.contains(target));
            const insideTabMenu = Boolean(dom.tabContextMenu?.contains(target));
            if (!insideSelectionMenu && !insideTabMenu) {
                executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
            }
        }
        if (
            state.popoverOpen &&
            dom.wsPopover &&
            dom.wsPickerBtn &&
            !dom.wsPopover.contains(target) &&
            !dom.wsPickerBtn.contains(target)
        ) {
            closeWorkspacePopover();
        }
    });

    const handleNewTabClick = () => {
        if (state.viewedWorkspaceId) {
            executeEffects(
                windowView.dispatch({
                    type: "create_tab",
                    workspaceId: state.viewedWorkspaceId,
                    target: getLocalTarget(),
                    connected: Boolean(wsClient?.isConnected()),
                }).effects,
            );
        } else {
            openWorkspaceModal();
        }
    };
    dom.newTabBtn.addEventListener("click", handleNewTabClick);
    dom.emptyActionBtn.addEventListener("click", handleNewTabClick);

    dom.reopenTabBtn?.addEventListener("click", () => {
        executeEffects(
            windowView.dispatch({
                type: "reopen_closed_tab",
                target: getLocalTarget(),
                connected: Boolean(wsClient?.isConnected()),
            }).effects,
        );
    });

    dom.fontDecBtn.addEventListener("click", () => {
        if (!terminalPane) return;
        executeEffects(windowView.dispatch({ type: "adjust_font_size", delta: -1 }).effects);
    });
    dom.fontIncBtn.addEventListener("click", () => {
        if (!terminalPane) return;
        executeEffects(windowView.dispatch({ type: "adjust_font_size", delta: 1 }).effects);
    });
    dom.fitBtn.addEventListener("click", () => {
        terminalPane?.fitNow();
        if (!isCoarsePointer()) {
            terminalPane?.focus();
        }
    });
    dom.wsStatusDot.addEventListener("click", () => {
        if (wsClient && !wsClient.isConnected()) {
            wsClient.reconnectNow();
        }
    });
    dom.settingsBtn?.addEventListener("click", (e) => {
        e.stopPropagation();
        if (state.settingsModalOpen) {
            closeSettingsModal();
        } else {
            openSettingsModal();
        }
    });
    dom.logoutBtn.addEventListener("click", async () => {
        try {
            await postLogout();
        } catch {
            // Proceed with local teardown even if logout request failed.
        }
        executeEffects(windowView.dispatch({ type: "logout" }).effects);
    });
    dom.exitRestartBtn.addEventListener("click", () => {
        if (state.viewedTabId) {
            wsClient?.sendControl({ type: "restart_tab", tab_id: state.viewedTabId });
        }
    });
    dom.errorDismissBtn.addEventListener("click", () => showErrorBanner(""));

    dom.terminalStage.addEventListener("pointerdown", () => {
        if (state.contextMenu) {
            executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        }
        if (state.viewedTabId && !state.popoverOpen && !isAnyModalOpen()) {
            terminalPane?.focus();
        }
    });

    dom.terminalStage.addEventListener("contextmenu", (e) => {
        const selectedText = terminalPane?.getSelectedText?.() || "";
        const mouseTracking = terminalPane?.isMouseTrackingEnabled?.() ?? false;
        if (selectedText.length > 0 && (!mouseTracking || e.shiftKey)) {
            e.preventDefault();
            e.stopPropagation();
            const rect = dom.contextMenu?.getBoundingClientRect?.() ?? { width: 176, height: 76 };
            executeEffects(
                windowView.dispatch({
                    type: "open_context_menu",
                    clientX: e.clientX,
                    clientY: e.clientY,
                    selectedText,
                    menuW: rect.width || 176,
                    menuH: rect.height || 76,
                    viewW: globalThis.innerWidth || 360,
                    viewH: globalThis.innerHeight || 360,
                }).effects,
            );
        } else {
            executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        }
    });

    dom.terminalStage.addEventListener(
        "paste",
        (e) => {
            if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen()) {
                return;
            }
            const { effects } = windowView.dispatch({
                type: "extract_clipboard_images",
                clipboardData: e.clipboardData,
            });
            if (effects.length === 0) {
                return;
            }
            e.preventDefault();
            e.stopPropagation();
            executeEffects(effects);
        },
        true,
    );

    let dragEnterDepth = 0;
    function setDropActive(active) {
        const isActive = Boolean(active);
        dom.terminalStage.classList.toggle("is-drop-active", isActive);
        dom.terminalStage.classList.toggle("drop-active", isActive);
        if (isActive) {
            dom.terminalStage.dataset.dropHint = t("attachment.drop_hint");
        } else {
            delete dom.terminalStage.dataset.dropHint;
        }
    }
    dom.terminalStage.addEventListener("dragenter", (e) => {
        if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen()) return;
        e.preventDefault();
        dragEnterDepth += 1;
        setDropActive(true);
    });
    dom.terminalStage.addEventListener("dragover", (e) => {
        if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen()) return;
        e.preventDefault();
        if (e.dataTransfer) {
            e.dataTransfer.dropEffect = "copy";
        }
        setDropActive(true);
    });
    dom.terminalStage.addEventListener("dragleave", () => {
        dragEnterDepth = Math.max(0, dragEnterDepth - 1);
        if (dragEnterDepth === 0) {
            setDropActive(false);
        }
    });
    dom.terminalStage.addEventListener("drop", (e) => {
        e.preventDefault();
        e.stopPropagation();
        dragEnterDepth = 0;
        setDropActive(false);
        if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen()) return;
        const files = e.dataTransfer?.files ? Array.from(e.dataTransfer.files) : [];
        if (files.length > 0) {
            void uploadImageFiles(files);
            return;
        }
        const plainText = e.dataTransfer?.getData?.("text/plain") || "";
        if (plainText) {
            terminalPane?.paste(plainText);
            if (!isCoarsePointer()) {
                terminalPane?.focus();
            }
        }
    });

    dom.ctxCopyBtn?.addEventListener("click", async (e) => {
        e.stopPropagation();
        const text = state.contextMenu?.selectedText || "";
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        await copyToClipboard(text);
        terminalPane?.focus();
    });
    dom.ctxSearchBtn?.addEventListener("click", (e) => {
        e.stopPropagation();
        const query = state.contextMenu?.selectedText || "";
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        executeEffects(windowView.dispatch({ type: "open_search", query }).effects);
    });
    dom.contextMenu?.addEventListener("keydown", (e) => {
        if (e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            const items = [dom.ctxCopyBtn, dom.ctxSearchBtn].filter(Boolean);
            const idx = items.indexOf(document.activeElement);
            const nextIdx =
                e.key === "ArrowDown"
                    ? (idx + 1) % items.length
                    : (idx - 1 + items.length) % items.length;
            items[nextIdx]?.focus();
        } else if (e.key === "Escape") {
            e.preventDefault();
            executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
            terminalPane?.focus();
        }
    });

    dom.tabCtxNewBtn?.addEventListener("pointerenter", () => {
        if (state.contextMenu?.kind === "tab" && state.contextMenu.submenuOpen) {
            executeEffects(windowView.dispatch({ type: "close_tab_workspace_submenu" }).effects);
        }
    });
    dom.tabCtxRenameBtn?.addEventListener("pointerenter", () => {
        if (state.contextMenu?.kind === "tab" && state.contextMenu.submenuOpen) {
            executeEffects(windowView.dispatch({ type: "close_tab_workspace_submenu" }).effects);
        }
    });
    dom.tabCtxMoveBtn?.addEventListener("pointerenter", () => {
        if (state.contextMenu?.kind === "tab") {
            openTabWorkspaceSubmenu();
        }
    });
    dom.tabCtxNewBtn?.addEventListener("click", (e) => {
        e.stopPropagation();
        const ctx = state.contextMenu?.kind === "tab" ? state.contextMenu : null;
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        if (ctx?.sourceWorkspaceId) {
            executeEffects(
                windowView.dispatch({
                    type: "create_tab",
                    workspaceId: ctx.sourceWorkspaceId,
                    sourceTabId: ctx.tabId,
                    target: getLocalTarget(),
                    connected: Boolean(wsClient?.isConnected()),
                }).effects,
            );
        }
    });
    dom.tabCtxRenameBtn?.addEventListener("click", (e) => {
        e.stopPropagation();
        const ctx = state.contextMenu?.kind === "tab" ? state.contextMenu : null;
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        if (ctx?.tabId) {
            beginInlineTabRename(ctx.tabId);
        }
    });
    dom.tabCtxMoveBtn?.addEventListener("click", (e) => {
        e.stopPropagation();
        if (state.contextMenu?.kind === "tab") {
            openTabWorkspaceSubmenu({ focusFirst: true });
        }
    });
    dom.tabContextMenu?.addEventListener("keydown", (e) => {
        if (state.contextMenu?.kind !== "tab") return;
        const inSubmenu = Boolean(dom.tabContextSubmenu?.contains(document.activeElement));
        if (e.key === "Escape") {
            e.preventDefault();
            executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
            terminalPane?.focus();
            return;
        }
        if (inSubmenu) {
            if (e.key === "ArrowLeft") {
                e.preventDefault();
                executeEffects(windowView.dispatch({ type: "close_tab_workspace_submenu" }).effects);
                dom.tabCtxMoveBtn?.focus();
            } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
                e.preventDefault();
                const items = Array.from(
                    dom.tabContextSubmenu?.querySelectorAll("button:not(:disabled)") ?? [],
                );
                if (items.length > 0) {
                    const idx = items.indexOf(document.activeElement);
                    const nextIdx =
                        e.key === "ArrowDown"
                            ? (idx + 1) % items.length
                            : (idx - 1 + items.length) % items.length;
                    items[nextIdx]?.focus();
                }
            }
            return;
        }
        const mainItems = [dom.tabCtxNewBtn, dom.tabCtxRenameBtn, dom.tabCtxMoveBtn].filter(Boolean);
        if (e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            const idx = mainItems.indexOf(document.activeElement);
            const nextIdx =
                e.key === "ArrowDown"
                    ? (idx + 1) % mainItems.length
                    : (idx - 1 + mainItems.length) % mainItems.length;
            const nextEl = mainItems[nextIdx];
            if (nextEl !== dom.tabCtxMoveBtn && state.contextMenu.submenuOpen) {
                executeEffects(windowView.dispatch({ type: "close_tab_workspace_submenu" }).effects);
            }
            nextEl?.focus();
        } else if (e.key === "ArrowRight" && document.activeElement === dom.tabCtxMoveBtn) {
            e.preventDefault();
            openTabWorkspaceSubmenu({ focusFirst: true });
        }
    });

    dom.workspaceForm.addEventListener("submit", (e) => {
        e.preventDefault();
        const name = dom.workspaceNameInput.value;
        const iconId = state.modalSelectedIconId;
        const shouldReopen = state.reopenPopoverAfterWorkspaceModal;
        state.reopenPopoverAfterWorkspaceModal = false;
        closeWorkspaceModal();
        executeEffects(
            windowView.dispatch({
                type: "create_workspace",
                name,
                iconId,
                target: getLocalTarget(),
                connected: Boolean(wsClient?.isConnected()),
            }).effects,
        );
        if (shouldReopen) {
            openWorkspacePopover();
        }
    });
    dom.workspaceCancelBtn.addEventListener("click", () => {
        state.reopenPopoverAfterWorkspaceModal = false;
        closeWorkspaceModal();
    });
    dom.workspaceModal.addEventListener("click", (e) => {
        if (e.target === dom.workspaceModal) {
            state.reopenPopoverAfterWorkspaceModal = false;
            closeWorkspaceModal();
        }
    });
    dom.wsRenameForm.addEventListener("submit", (e) => {
        e.preventDefault();
        const wsId = state.renameModalWsId;
        const nextName = dom.wsRenameInput.value;
        closeWorkspaceRenameModal();
        if (wsId) {
            executeEffects(
                windowView.dispatch({ type: "rename_workspace", workspaceId: wsId, name: nextName }).effects,
            );
        }
    });
    dom.wsRenameCancelBtn.addEventListener("click", closeWorkspaceRenameModal);
    dom.wsRenameModal.addEventListener("click", (e) => {
        if (e.target === dom.wsRenameModal) closeWorkspaceRenameModal();
    });
    dom.confirmDeleteCancelBtn.addEventListener("click", closeConfirmDeleteModal);
    dom.confirmDeleteConfirmBtn.addEventListener("click", () => {
        executeEffects(
            windowView.dispatch({
                type: "confirm_delete_workspace",
                connected: Boolean(wsClient?.isConnected()),
            }).effects,
        );
    });
    dom.confirmCloseTabCancelBtn?.addEventListener("click", () => {
        executeEffects(windowView.dispatch({ type: "cancel_close_tab", restoreFocus: true }).effects);
    });
    dom.confirmCloseTabConfirmBtn?.addEventListener("click", () => {
        executeEffects(
            windowView.dispatch({
                type: "confirm_close_tab",
                connected: Boolean(wsClient?.isConnected()),
            }).effects,
        );
    });
    dom.confirmCloseTabModal?.addEventListener("click", (e) => {
        if (e.target === dom.confirmCloseTabModal) {
            executeEffects(windowView.dispatch({ type: "cancel_close_tab", restoreFocus: true }).effects);
        }
    });
    dom.noticeOkBtn.addEventListener("click", closeNoticeModal);
    dom.noticeModal.addEventListener("click", (e) => {
        if (e.target === dom.noticeModal) closeNoticeModal();
    });
    dom.settingsCloseBtn?.addEventListener("click", closeSettingsModal);
    dom.settingsDoneBtn?.addEventListener("click", closeSettingsModal);
    dom.settingsFontDecBtn?.addEventListener("click", () => {
        if (!terminalPane) return;
        executeEffects(windowView.dispatch({ type: "adjust_font_size", delta: -1 }).effects);
    });
    dom.settingsFontIncBtn?.addEventListener("click", () => {
        if (!terminalPane) return;
        executeEffects(windowView.dispatch({ type: "adjust_font_size", delta: 1 }).effects);
    });
    dom.settingsFontResetBtn?.addEventListener("click", () => {
        if (!terminalPane) return;
        executeEffects(windowView.dispatch({ type: "reset_font_size" }).effects);
    });
    dom.settingsFitBtn?.addEventListener("click", () => {
        terminalPane?.fitNow();
        closeSettingsModal();
    });
    dom.pasteForm.addEventListener("submit", (e) => {
        e.preventDefault();
        const text = dom.pasteTextarea.value;
        closePasteModal();
        if (text) {
            terminalPane?.paste(text);
        }
    });
    dom.pasteCancelBtn.addEventListener("click", closePasteModal);
    dom.pasteModal.addEventListener("click", (e) => {
        if (e.target === dom.pasteModal) closePasteModal();
    });
    dom.wsIconModalCancelBtn?.addEventListener("click", closeWorkspaceIconModal);
    dom.wsIconModal?.addEventListener("click", (e) => {
        if (e.target === dom.wsIconModal) closeWorkspaceIconModal();
    });

    document.addEventListener("keydown", (e) => {
        if (
            dom.confirmCloseTabModal &&
            !dom.confirmCloseTabModal.hidden &&
            e.key === "Enter" &&
            document.activeElement !== dom.confirmCloseTabCancelBtn
        ) {
            e.preventDefault();
            e.stopPropagation();
            executeEffects(
                windowView.dispatch({
                    type: "confirm_close_tab",
                    connected: Boolean(wsClient?.isConnected()),
                }).effects,
            );
            return;
        }
        if (e.key === "Escape") {
            if (state.contextMenu) {
                executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
                terminalPane?.focus();
            } else if (!dom.noticeModal.hidden) {
                closeNoticeModal();
            } else if (dom.confirmCloseTabModal && !dom.confirmCloseTabModal.hidden) {
                executeEffects(
                    windowView.dispatch({ type: "cancel_close_tab", restoreFocus: true }).effects,
                );
            } else if (!dom.confirmDeleteModal.hidden) {
                closeConfirmDeleteModal();
            } else if (!dom.wsRenameModal.hidden) {
                closeWorkspaceRenameModal();
            } else if (dom.wsIconModal && !dom.wsIconModal.hidden) {
                closeWorkspaceIconModal();
            } else if (!dom.settingsModal.hidden) {
                closeSettingsModal();
            } else if (!dom.workspaceModal.hidden) {
                closeWorkspaceModal();
            } else if (!dom.pasteModal.hidden) {
                closePasteModal();
            } else if (state.popoverOpen) {
                closeWorkspacePopover({ restoreFocus: true });
            }
            return;
        }
        if (
            state.sessionActive &&
            !isAnyModalOpen() &&
            !state.renamingTabId &&
            !state.popoverOpen &&
            e.altKey &&
            e.shiftKey &&
            !e.metaKey &&
            (e.key === "T" || e.key === "t" || e.code === "KeyT")
        ) {
            const { effects } = windowView.dispatch({
                type: "reopen_closed_tab",
                target: getLocalTarget(),
                connected: Boolean(wsClient?.isConnected()),
            });
            if (effects.length > 0) {
                executeEffects(effects);
                e.preventDefault();
                e.stopPropagation();
            }
        }
    });

    document.addEventListener("visibilitychange", () => {
        if (isForegroundWindow()) {
            executeEffects(windowView.dispatch({ type: "focus_active_tab" }).effects);
        }
    });
    globalThis.addEventListener("focus", () => {
        executeEffects(windowView.dispatch({ type: "focus_active_tab" }).effects);
    });
    globalThis.addEventListener("resize", () => {
        syncViewportHeight();
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        if (state.popoverOpen) {
            positionWorkspacePopover();
        }
    });
    globalThis.visualViewport?.addEventListener("resize", syncViewportHeight);
    globalThis.addEventListener("online", () => {
        if (state.sessionActive && wsClient && !wsClient.isConnected()) {
            wsClient.reconnectNow();
        }
    });

    async function boot() {
        syncThemeColorMeta();
        syncViewportHeight();
        updateWsStatusDot("disconnected");
        renderStaticUiIcons();
        renderWorkspaceButton();

        ensureIconSpriteLoaded()
            .then(() => {
                renderWorkspaceButton();
                if (state.popoverOpen) {
                    renderWorkspacePopover();
                }
            })
            .catch(() => {});
        ensureUiIconSpriteLoaded()
            .then(() => {
                renderStaticUiIcons();
                renderAllChrome();
            })
            .catch(() => {});
        ensureStatusIconSpriteLoaded()
            .then(() => {
                if (!state.renamingTabId) {
                    renderTabStrip();
                } else {
                    updateStatusIconFramesInPlace();
                }
            })
            .catch(() => {});

        try {
            const auth = await bootstrapRemoteAuth({
                hashToken,
                fetchStatus: fetchRemoteStatus,
                login: postLogin,
            });
            if (auth.status?.status?.theme) {
                applyThemeFromServer(auth.status.status.theme);
            }
            if (auth.authenticated) {
                startSession();
            } else {
                showLoginView(auth.errorMessage || "");
            }
        } catch (err) {
            showLoginView(err?.message || t("login.unreachable"));
        }
    }

    boot();
}

if (
    typeof document !== "undefined" &&
    typeof document.getElementById === "function" &&
    document.getElementById("app-view")
) {
    initApp();
}
