import { createWsClient } from "./ws.js";
import { createTerminalPane } from "./terminal.js";
import { mountKeypad } from "./keypad.js";

const dom = {
    themeColorMeta: document.getElementById("theme-color-meta"),
    loginView: document.getElementById("login-view"),
    loginForm: document.getElementById("login-form"),
    loginPassword: document.getElementById("login-password"),
    loginSubmit: document.getElementById("login-submit"),
    loginError: document.getElementById("login-error"),

    appView: document.getElementById("app-view"),
    wsColorDot: document.getElementById("ws-color-dot"),
    wsSelect: document.getElementById("ws-select"),
    newWsBtn: document.getElementById("new-ws-btn"),
    tabList: document.getElementById("tab-list"),
    newTabBtn: document.getElementById("new-tab-btn"),
    fontDecBtn: document.getElementById("font-dec-btn"),
    fontIncBtn: document.getElementById("font-inc-btn"),
    fitBtn: document.getElementById("fit-btn"),
    wsStatusDot: document.getElementById("ws-status-dot"),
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

    workspaceModal: document.getElementById("workspace-modal"),
    workspaceForm: document.getElementById("workspace-form"),
    workspaceNameInput: document.getElementById("workspace-name-input"),
    workspaceCancelBtn: document.getElementById("workspace-cancel-btn"),

    pasteModal: document.getElementById("paste-modal"),
    pasteForm: document.getElementById("paste-form"),
    pasteTextarea: document.getElementById("paste-textarea"),
    pasteCancelBtn: document.getElementById("paste-cancel-btn"),
};

const darkMediaQuery = globalThis.matchMedia?.("(prefers-color-scheme: dark)") ?? null;

function isDarkPreferred() {
    return darkMediaQuery ? darkMediaQuery.matches : true;
}

function syncThemeColorMeta() {
    if (dom.themeColorMeta) {
        dom.themeColorMeta.content = isDarkPreferred() ? "#0d1117" : "#ffffff";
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

async function fetchRemoteStatus() {
    const resp = await fetch("/_remote/status", {
        method: "GET",
        credentials: "same-origin",
        cache: "no-store",
    });
    if (resp.status === 401) {
        return { authenticated: false, status: null };
    }
    if (!resp.ok) {
        throw await readErrorDetails(resp, `Status check failed (${resp.status})`);
    }
    let json = null;
    try {
        json = await resp.json();
    } catch {
        json = null;
    }
    const authenticated =
        json && typeof json.authenticated === "boolean" ? json.authenticated : true;
    return { authenticated, status: json };
}

async function postLogin(password) {
    const resp = await fetch("/_remote/login", {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ password }),
    });
    if (!resp.ok) {
        throw await readErrorDetails(resp, `Login failed (${resp.status})`);
    }
    try {
        return await resp.json();
    } catch {
        return { ok: true };
    }
}

async function postLogout() {
    const resp = await fetch("/_remote/logout", {
        method: "POST",
        credentials: "same-origin",
    });
    if (!resp.ok && resp.status !== 401) {
        throw await readErrorDetails(resp, `Logout failed (${resp.status})`);
    }
}

// Local per-client view state (Decision 2A: independent of desktop windows)
const state = {
    sessionActive: false,
    workspaces: [],
    tabsById: new Map(),
    tabSizes: new Map(),
    viewedWorkspaceId: null,
    viewedTabId: null,
    attachedTabId: null,
    pendingReconnectAttach: false,
    pendingNewWorkspacePrevIds: null,
    pendingNewTabPrevIds: null,
    pendingNewTabWsId: null,
};

let wsClient = null;
let terminalPane = null;
let keypad = null;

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

function showAppView() {
    dom.loginView.hidden = true;
    dom.appView.hidden = false;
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
        connected: "Connected",
        connecting: "Connecting...",
        reconnecting: "Reconnecting (click to retry now)",
        disconnected: "Disconnected (click to reconnect)",
    };
    const label = labels[status] || labels.disconnected;
    dom.wsStatusDot.dataset.status = status || "disconnected";
    dom.wsStatusDot.title = label;
    dom.wsStatusDot.setAttribute("aria-label", `Connection status: ${label}`);
}

function getViewedWorkspace() {
    return state.workspaces.find((w) => w.id === state.viewedWorkspaceId) ?? null;
}

function getViewedTab() {
    return state.viewedTabId ? state.tabsById.get(state.viewedTabId) ?? null : null;
}

function formatWorkspaceLabel(ws, index) {
    if (ws.name && ws.name.trim()) {
        return ws.name.trim();
    }
    return `Workspace ${index + 1}`;
}

function formatTabTitle(tab, index) {
    if (tab?.custom_title && tab.custom_title.trim()) {
        return tab.custom_title.trim();
    }
    if (tab?.title && tab.title.trim()) {
        return tab.title.trim();
    }
    return `Tab ${index + 1}`;
}

function renderWorkspaceSelect() {
    const options = [];
    for (let i = 0; i < state.workspaces.length; i++) {
        const ws = state.workspaces[i];
        const opt = document.createElement("option");
        opt.value = ws.id;
        opt.textContent = formatWorkspaceLabel(ws, i);
        options.push(opt);
    }
    dom.wsSelect.replaceChildren(...options);
    dom.wsSelect.value = state.viewedWorkspaceId ?? "";
    dom.wsSelect.disabled = options.length === 0;

    const currentWs = getViewedWorkspace();
    dom.wsColorDot.style.background = currentWs?.color || "var(--accent)";
}

function renderTabStrip() {
    const ws = getViewedWorkspace();
    const tabIds = Array.isArray(ws?.tab_ids) ? ws.tab_ids : [];
    const nodes = [];

    for (let i = 0; i < tabIds.length; i++) {
        const tabId = tabIds[i];
        const tab = state.tabsById.get(tabId);
        const isActive = state.viewedTabId === tabId;
        const isExited = tab?.exit_state?.kind === "exited_abnormal";
        const hasAttention = Boolean(tab?.attention) && !isActive;

        const pill = document.createElement("div");
        pill.className = "tab-pill";
        pill.classList.toggle("is-active", isActive);
        pill.classList.toggle("is-exited", isExited);
        pill.setAttribute("role", "tab");
        pill.setAttribute("aria-selected", isActive ? "true" : "false");

        if (hasAttention) {
            const dot = document.createElement("span");
            dot.className = "tab-attention-dot";
            dot.setAttribute("aria-label", "Attention");
            pill.appendChild(dot);
        }

        const selectBtn = document.createElement("button");
        selectBtn.type = "button";
        selectBtn.className = "tab-select-btn";
        selectBtn.textContent = formatTabTitle(tab, i);
        selectBtn.title = tab?.cwd ? `${selectBtn.textContent} — ${tab.cwd}` : selectBtn.textContent;
        selectBtn.addEventListener("click", () => {
            selectTab(tabId);
        });

        const closeBtn = document.createElement("button");
        closeBtn.type = "button";
        closeBtn.className = "tab-close-btn";
        closeBtn.textContent = "×";
        closeBtn.title = "Close tab";
        closeBtn.setAttribute("aria-label", `Close ${selectBtn.textContent}`);
        closeBtn.addEventListener("click", (e) => {
            e.stopPropagation();
            wsClient?.sendControl({ type: "close_tab", tab_id: tabId });
        });

        pill.append(selectBtn, closeBtn);
        nodes.push(pill);
    }

    dom.tabList.replaceChildren(...nodes);
    dom.newTabBtn.disabled = !ws || !wsClient?.isConnected();
    dom.fitBtn.disabled = !state.viewedTabId || !wsClient?.isConnected();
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
        ? `Process exited with signal ${signal} (code ${code})`
        : `Process exited with code ${code}`;
    dom.exitBanner.hidden = false;
}

function renderEmptyState() {
    const ws = getViewedWorkspace();
    const hasTab = Boolean(state.viewedTabId && state.tabsById.has(state.viewedTabId));
    dom.emptyState.hidden = hasTab;
    dom.terminalMount.hidden = !hasTab;
    if (hasTab) {
        return;
    }

    if (!ws) {
        dom.emptyStateTitle.textContent = "No Workspaces";
        dom.emptyStateDesc.textContent = "Create a workspace to start a new terminal session.";
        dom.emptyActionBtn.textContent = "New Workspace";
    } else {
        const wsLabel = ws.name ? `"${ws.name}"` : "This workspace";
        dom.emptyStateTitle.textContent = "No Tabs Open";
        dom.emptyStateDesc.textContent = `${wsLabel} has no running tabs.`;
        dom.emptyActionBtn.textContent = "New Tab";
    }
}

function renderAllChrome() {
    renderWorkspaceSelect();
    renderTabStrip();
    renderExitBanner();
    renderEmptyState();
}

function syncTerminalAttachment() {
    if (!terminalPane || !wsClient?.isConnected()) {
        return;
    }

    if (!state.viewedTabId) {
        if (state.attachedTabId) {
            terminalPane.attachTab(null);
            state.attachedTabId = null;
        }
        state.pendingReconnectAttach = false;
        return;
    }

    const size = state.tabSizes.get(state.viewedTabId) ?? null;

    if (state.pendingReconnectAttach) {
        state.pendingReconnectAttach = false;
        state.attachedTabId = state.viewedTabId;
        // Auto-reconnect NEVER hijacks desktop PTY dimensions.
        terminalPane.attachTab(state.viewedTabId, {
            isReconnect: true,
            authoritativeSize: size,
        });
        return;
    }

    if (state.attachedTabId !== state.viewedTabId) {
        state.attachedTabId = state.viewedTabId;
        terminalPane.attachTab(state.viewedTabId, {
            isReconnect: false,
            authoritativeSize: size,
        });
        return;
    }

    if (size) {
        terminalPane.applyAuthoritativeSize(size.cols, size.rows);
    }
}

function selectWorkspace(workspaceId) {
    const ws = state.workspaces.find((w) => w.id === workspaceId);
    if (!ws) {
        return;
    }
    state.viewedWorkspaceId = ws.id;
    const candidateTab =
        (ws.last_active_tab_id && ws.tab_ids.includes(ws.last_active_tab_id)
            ? ws.last_active_tab_id
            : ws.tab_ids[0]) ?? null;
    state.viewedTabId = candidateTab;
    if (candidateTab) {
        const tab = state.tabsById.get(candidateTab);
        if (tab) {
            tab.attention = false;
        }
    }
    renderAllChrome();
    syncTerminalAttachment();
}

function selectTab(tabId) {
    const tab = state.tabsById.get(tabId);
    if (!tab) {
        return;
    }
    state.viewedWorkspaceId = tab.workspace_id;
    state.viewedTabId = tabId;
    tab.attention = false;
    renderAllChrome();
    syncTerminalAttachment();
    if (!globalThis.matchMedia?.("(pointer: coarse)")?.matches) {
        terminalPane?.focus();
    }
}

function handleStateSnapshot(msg) {
    const nextWorkspaces = Array.isArray(msg.workspaces) ? msg.workspaces : [];
    const nextTabs = Array.isArray(msg.tabs) ? msg.tabs : [];
    const nextTabSizes = msg.tab_sizes && typeof msg.tab_sizes === "object" ? msg.tab_sizes : {};

    state.workspaces = nextWorkspaces;
    state.tabsById.clear();
    for (const tab of nextTabs) {
        if (tab?.id) {
            state.tabsById.set(tab.id, tab);
        }
    }
    state.tabSizes.clear();
    for (const [tabId, size] of Object.entries(nextTabSizes)) {
        if (size && size.cols > 0 && size.rows > 0) {
            state.tabSizes.set(tabId, size);
        }
    }

    // If user just created a workspace, switch local view to it automatically.
    if (state.pendingNewWorkspacePrevIds) {
        const createdWs = nextWorkspaces.find((w) => !state.pendingNewWorkspacePrevIds.has(w.id));
        if (createdWs) {
            state.viewedWorkspaceId = createdWs.id;
            state.viewedTabId = createdWs.tab_ids?.[0] ?? null;
            state.pendingNewWorkspacePrevIds = null;
        }
    }

    // Reconcile viewedWorkspaceId independently of other clients.
    if (!state.workspaces.some((w) => w.id === state.viewedWorkspaceId)) {
        state.viewedWorkspaceId = state.workspaces[0]?.id ?? null;
    }

    const ws = getViewedWorkspace();
    if (!ws) {
        state.viewedTabId = null;
    } else {
        // If user just created a tab in this workspace, switch local view to it.
        if (state.pendingNewTabPrevIds && state.pendingNewTabWsId === ws.id) {
            const createdTabId = ws.tab_ids.find((id) => !state.pendingNewTabPrevIds.has(id));
            if (createdTabId) {
                state.viewedTabId = createdTabId;
                state.pendingNewTabPrevIds = null;
                state.pendingNewTabWsId = null;
            }
        }
        if (!ws.tab_ids.includes(state.viewedTabId)) {
            state.viewedTabId =
                (ws.last_active_tab_id && ws.tab_ids.includes(ws.last_active_tab_id)
                    ? ws.last_active_tab_id
                    : ws.tab_ids[0]) ?? null;
        }
    }

    renderAllChrome();
    syncTerminalAttachment();
}

function handleServerControl(msg, { isReconnect }) {
    if (!msg || typeof msg.type !== "string") {
        return;
    }

    switch (msg.type) {
        case "welcome": {
            showErrorBanner("");
            state.pendingReconnectAttach = Boolean(isReconnect);
            if (!isReconnect) {
                state.attachedTabId = null;
            }
            wsClient?.sendControl({ type: "list_state" });
            break;
        }
        case "state_snapshot": {
            handleStateSnapshot(msg);
            break;
        }
        case "tab_resized": {
            if (msg.tab_id && msg.cols > 0 && msg.rows > 0) {
                state.tabSizes.set(msg.tab_id, {
                    cols: msg.cols,
                    rows: msg.rows,
                    cell_w_px: msg.cell_w_px,
                    cell_h_px: msg.cell_h_px,
                });
                terminalPane?.handleTabResized(msg);
            }
            break;
        }
        case "tab_exited": {
            const tab = state.tabsById.get(msg.tab_id);
            if (msg.auto_closed) {
                wsClient?.sendControl({ type: "list_state" });
            } else if (tab) {
                tab.exit_state = {
                    kind: "exited_abnormal",
                    code: msg.code,
                    signal: msg.signal ?? null,
                };
                renderTabStrip();
                renderExitBanner();
            }
            break;
        }
        case "tab_attention": {
            const tab = state.tabsById.get(msg.tab_id);
            if (tab) {
                tab.attention = Boolean(msg.attention);
                renderTabStrip();
            }
            break;
        }
        case "desktop_notification": {
            const tab = state.tabsById.get(msg.tab_id);
            if (tab && (msg.tab_id !== state.viewedTabId || document.hidden)) {
                tab.attention = true;
                renderTabStrip();
            }
            if (
                document.hidden &&
                typeof globalThis.Notification === "function" &&
                globalThis.Notification.permission === "granted"
            ) {
                const n = new globalThis.Notification(msg.title || "dorat", {
                    body: msg.body || "",
                });
                n.onclick = () => {
                    globalThis.focus?.();
                    if (msg.tab_id) {
                        selectTab(msg.tab_id);
                    }
                };
            }
            break;
        }
        case "clipboard_write": {
            if (typeof msg.text === "string" && navigator.clipboard?.writeText) {
                navigator.clipboard.writeText(msg.text).catch(() => {});
            }
            break;
        }
        case "resync_required": {
            terminalPane?.handleResyncRequired(msg);
            break;
        }
        case "error": {
            showErrorBanner(msg.message || msg.code || "Server error");
            break;
        }
        default:
            break;
    }
}

function createTabInWorkspace(workspaceId) {
    if (!workspaceId || !wsClient?.isConnected()) {
        return;
    }
    const ws = state.workspaces.find((w) => w.id === workspaceId);
    state.pendingNewTabPrevIds = new Set(ws?.tab_ids ?? []);
    state.pendingNewTabWsId = workspaceId;

    const target = terminalPane?.computeLocalTarget() ?? {
        cols: 80,
        rows: 25,
        cell_w_px: 8,
        cell_h_px: 16,
    };
    wsClient.sendControl({
        type: "create_tab",
        workspace_id: workspaceId,
        cwd: null,
        cols: target.cols,
        rows: target.rows,
        cell_w_px: target.cell_w_px,
        cell_h_px: target.cell_h_px,
    });
}

function createWorkspace(name) {
    if (!wsClient?.isConnected()) {
        return;
    }
    state.pendingNewWorkspacePrevIds = new Set(state.workspaces.map((w) => w.id));
    const target = terminalPane?.computeLocalTarget() ?? {
        cols: 80,
        rows: 25,
        cell_w_px: 8,
        cell_h_px: 16,
    };
    const trimmed = typeof name === "string" ? name.trim() : "";
    wsClient.sendControl({
        type: "create_workspace",
        name: trimmed || null,
        color: "#89b4fa",
        icon: "terminal",
        cwd: null,
        cols: target.cols,
        rows: target.rows,
        cell_w_px: target.cell_w_px,
        cell_h_px: target.cell_h_px,
    });
}

function openWorkspaceModal() {
    dom.workspaceNameInput.value = "";
    dom.workspaceModal.hidden = false;
    dom.workspaceNameInput.focus();
}

function closeWorkspaceModal() {
    dom.workspaceModal.hidden = true;
    dom.workspaceNameInput.value = "";
}

function openPasteModal() {
    dom.pasteTextarea.value = "";
    dom.pasteModal.hidden = false;
    dom.pasteTextarea.focus();
}

function closePasteModal() {
    dom.pasteModal.hidden = true;
    dom.pasteTextarea.value = "";
    terminalPane?.focus();
}

async function handlePasteRequest() {
    try {
        if (navigator.clipboard && typeof navigator.clipboard.readText === "function") {
            const text = await navigator.clipboard.readText();
            if (text) {
                terminalPane?.sendInput(text);
                terminalPane?.focus();
                return;
            }
        }
    } catch {
        // Fallback modal when browser blocks clipboard read on HTTP or mobile Safari.
    }
    openPasteModal();
}

function startSession() {
    if (state.sessionActive) {
        return;
    }
    state.sessionActive = true;
    showAppView();
    showErrorBanner("");
    syncViewportHeight();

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
            checkAuth: async () => {
                const res = await fetchRemoteStatus();
                return res.authenticated;
            },
            onStatusChange(status) {
                updateWsStatusDot(status);
                renderTabStrip();
            },
            onControl(msg, meta) {
                handleServerControl(msg, meta);
            },
            onFrame(frame) {
                terminalPane?.handleWireFrame(frame);
            },
            onAuthLost() {
                teardownSession("Session expired. Please log in again.");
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
                    dom.fitBtn.title = `Fit server PTY to viewport (current ${tf.cols}×${tf.rows} @ ${pct}%)`;
                }
            },
        });
    }

    wsClient.connect();
}

function teardownSession(loginError = "") {
    state.sessionActive = false;
    state.workspaces = [];
    state.tabsById.clear();
    state.tabSizes.clear();
    state.viewedWorkspaceId = null;
    state.viewedTabId = null;
    state.attachedTabId = null;
    state.pendingReconnectAttach = false;
    state.pendingNewWorkspacePrevIds = null;
    state.pendingNewTabPrevIds = null;
    state.pendingNewTabWsId = null;

    wsClient?.disconnect();
    terminalPane?.attachTab(null);
    closeWorkspaceModal();
    closePasteModal();
    showErrorBanner("");
    dom.exitBanner.hidden = true;
    renderAllChrome();
    showLoginView(loginError);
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
        let msg = err?.message || "Login failed";
        if (err?.status === 429 && err.retryAfter) {
            msg = `Too many attempts. Try again in ${err.retryAfter}s.`;
        } else if (err?.status === 401) {
            msg = "Invalid password.";
        }
        dom.loginError.textContent = msg;
        dom.loginError.hidden = false;
        dom.loginPassword.select();
    } finally {
        dom.loginSubmit.disabled = false;
    }
});

dom.wsSelect.addEventListener("change", () => {
    if (dom.wsSelect.value) {
        selectWorkspace(dom.wsSelect.value);
    }
});

dom.newWsBtn.addEventListener("click", () => {
    openWorkspaceModal();
});

dom.newTabBtn.addEventListener("click", () => {
    if (state.viewedWorkspaceId) {
        createTabInWorkspace(state.viewedWorkspaceId);
    } else {
        openWorkspaceModal();
    }
});

dom.emptyActionBtn.addEventListener("click", () => {
    if (state.viewedWorkspaceId) {
        createTabInWorkspace(state.viewedWorkspaceId);
    } else {
        openWorkspaceModal();
    }
});

dom.fontDecBtn.addEventListener("click", () => {
    if (!terminalPane) return;
    terminalPane.setFontSize(terminalPane.getFontSize() - 1);
});

dom.fontIncBtn.addEventListener("click", () => {
    if (!terminalPane) return;
    terminalPane.setFontSize(terminalPane.getFontSize() + 1);
});

dom.fitBtn.addEventListener("click", () => {
    terminalPane?.fitNow();
    if (!globalThis.matchMedia?.("(pointer: coarse)")?.matches) {
        terminalPane?.focus();
    }
});

dom.wsStatusDot.addEventListener("click", () => {
    if (wsClient && !wsClient.isConnected()) {
        wsClient.reconnectNow();
    }
});

dom.logoutBtn.addEventListener("click", async () => {
    try {
        await postLogout();
    } catch {
        // Proceed with local teardown even if logout request failed.
    }
    teardownSession("");
});

dom.exitRestartBtn.addEventListener("click", () => {
    if (state.viewedTabId) {
        wsClient?.sendControl({ type: "restart_tab", tab_id: state.viewedTabId });
    }
});

dom.errorDismissBtn.addEventListener("click", () => {
    showErrorBanner("");
});

dom.terminalStage.addEventListener("pointerdown", () => {
    if (state.viewedTabId) {
        terminalPane?.focus();
    }
});

dom.workspaceForm.addEventListener("submit", (e) => {
    e.preventDefault();
    const name = dom.workspaceNameInput.value;
    closeWorkspaceModal();
    createWorkspace(name);
});

dom.workspaceCancelBtn.addEventListener("click", () => {
    closeWorkspaceModal();
});

dom.workspaceModal.addEventListener("click", (e) => {
    if (e.target === dom.workspaceModal) {
        closeWorkspaceModal();
    }
});

dom.pasteForm.addEventListener("submit", (e) => {
    e.preventDefault();
    const text = dom.pasteTextarea.value;
    closePasteModal();
    if (text) {
        terminalPane?.sendInput(text);
    }
});

dom.pasteCancelBtn.addEventListener("click", () => {
    closePasteModal();
});

dom.pasteModal.addEventListener("click", (e) => {
    if (e.target === dom.pasteModal) {
        closePasteModal();
    }
});

document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
        if (!dom.workspaceModal.hidden) {
            closeWorkspaceModal();
        } else if (!dom.pasteModal.hidden) {
            closePasteModal();
        }
    }
});

if (darkMediaQuery) {
    const onSchemeChange = () => {
        const dark = isDarkPreferred();
        syncThemeColorMeta();
        terminalPane?.setDarkMode(dark);
        if (wsClient?.isConnected()) {
            wsClient.setAppearance(dark);
        }
    };
    darkMediaQuery.addEventListener?.("change", onSchemeChange);
}

globalThis.addEventListener("resize", syncViewportHeight);
globalThis.visualViewport?.addEventListener("resize", syncViewportHeight);
globalThis.addEventListener("online", () => {
    if (state.sessionActive && wsClient && !wsClient.isConnected()) {
        wsClient.reconnectNow();
    }
});

// Boot: probe authentication status via GET /_remote/status
async function boot() {
    syncThemeColorMeta();
    syncViewportHeight();
    updateWsStatusDot("disconnected");

    try {
        const res = await fetchRemoteStatus();
        if (res.authenticated) {
            startSession();
        } else {
            showLoginView("");
        }
    } catch (err) {
        showLoginView(err?.message || "Unable to reach host server.");
    }
}

boot();
