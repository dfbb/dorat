import { createWsClient } from "./ws.js";
import { createTerminalPane } from "./terminal.js";
import { mountKeypad } from "./keypad.js";
import {
    DEFAULT_WORKSPACE_ICON_ID,
    WORKSPACE_ICONS,
    resolveWorkspaceIcon,
    ensureIconSpriteLoaded,
    createWorkspaceIconSvg,
} from "./icons.js";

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
    popoverOpen: false,
    iconPickerWsId: null,
    renamingWsId: null,
    confirmDeleteWsId: null,
    modalSelectedIconId: DEFAULT_WORKSPACE_ICON_ID,
    modalIconPickerOpen: false,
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

function formatIconCaption(iconMeta) {
    return `${iconMeta.label} · ${iconMeta.category}`;
}

function buildIconGridElement(selectedIconId, captionEl, onSelect) {
    const activeMeta = resolveWorkspaceIcon(selectedIconId);
    if (captionEl) {
        captionEl.textContent = formatIconCaption(activeMeta);
    }
    const grid = document.createElement("div");
    grid.className = "ws-icon-grid";
    grid.setAttribute("role", "grid");
    grid.setAttribute("aria-label", "Choose workspace icon");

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
            const showHovered = () => {
                captionEl.textContent = formatIconCaption(icon);
            };
            const restoreActive = () => {
                captionEl.textContent = formatIconCaption(activeMeta);
            };
            btn.addEventListener("mouseenter", showHovered);
            btn.addEventListener("focus", showHovered);
            btn.addEventListener("mouseleave", restoreActive);
            btn.addEventListener("blur", restoreActive);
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
    const left = Math.min(maxLeft, Math.max(8, Math.round(rect.left)));
    dom.wsPopover.style.top = `${top}px`;
    dom.wsPopover.style.left = `${left}px`;
}

function renderWorkspaceButton() {
    if (!dom.wsPickerBtn) {
        return;
    }
    const currentWs = getViewedWorkspace();
    const currentIdx = currentWs ? state.workspaces.indexOf(currentWs) : -1;
    const iconMeta = resolveWorkspaceIcon(currentWs?.icon);
    dom.wsPickerBtn.replaceChildren(createWorkspaceIconSvg(iconMeta.id, 20));

    if (currentWs) {
        const wsLabel = formatWorkspaceLabel(currentWs, Math.max(0, currentIdx));
        const tabCount = Array.isArray(currentWs.tab_ids) ? currentWs.tab_ids.length : 0;
        const tabWord = tabCount === 1 ? "tab" : "tabs";
        dom.wsPickerBtn.title = `Workspace: ${wsLabel}`;
        dom.wsPickerBtn.setAttribute("aria-label", `Workspace: ${wsLabel} (${tabCount} ${tabWord})`);
    } else {
        dom.wsPickerBtn.title = "Workspaces";
        dom.wsPickerBtn.setAttribute("aria-label", "Workspaces");
    }
    dom.wsPickerBtn.setAttribute("aria-expanded", state.popoverOpen ? "true" : "false");
    dom.wsPickerBtn.classList.toggle("is-open", state.popoverOpen);
}

function openWorkspacePopover() {
    state.popoverOpen = true;
    state.confirmDeleteWsId = null;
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
    state.renamingWsId = null;
    state.confirmDeleteWsId = null;
    renderWorkspaceButton();
    if (dom.wsPopover) {
        dom.wsPopover.hidden = true;
    }
    if (restoreFocus) {
        dom.wsPickerBtn?.focus();
    }
}

function updateWorkspaceIcon(workspaceId, iconId) {
    const normalized = resolveWorkspaceIcon(iconId).id;
    const ws = state.workspaces.find((w) => w.id === workspaceId);
    if (ws) {
        ws.icon = normalized;
    }
    wsClient?.sendControl({
        type: "update_workspace",
        workspace_id: workspaceId,
        icon: normalized,
    });
    state.iconPickerWsId = null;
    renderWorkspaceButton();
    renderWorkspacePopover();
}

function renameWorkspace(workspaceId, nextName) {
    const trimmed = typeof nextName === "string" ? nextName.trim() : "";
    const ws = state.workspaces.find((w) => w.id === workspaceId);
    if (ws) {
        ws.name = trimmed || null;
    }
    wsClient?.sendControl({
        type: "update_workspace",
        workspace_id: workspaceId,
        name: trimmed || null,
    });
    state.renamingWsId = null;
    renderAllChrome();
}

function deleteWorkspace(workspaceId) {
    wsClient?.sendControl({
        type: "delete_workspace",
        workspace_id: workspaceId,
    });
    if (state.iconPickerWsId === workspaceId) {
        state.iconPickerWsId = null;
    }
    if (state.renamingWsId === workspaceId) {
        state.renamingWsId = null;
    }
    state.confirmDeleteWsId = null;
    renderWorkspacePopover();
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
        empty.textContent = "No workspaces yet.";
        dom.wsPopoverList.replaceChildren(empty);
        return;
    }

    const fragment = document.createDocumentFragment();
    let renameInputToFocus = null;

    for (let i = 0; i < state.workspaces.length; i++) {
        const ws = state.workspaces[i];
        const isActive = ws.id === state.viewedWorkspaceId;
        const isPickerOpen = state.iconPickerWsId === ws.id;
        const isRenaming = state.renamingWsId === ws.id;
        const isConfirmDelete = state.confirmDeleteWsId === ws.id;
        const wsLabel = formatWorkspaceLabel(ws, i);
        const tabCount = Array.isArray(ws.tab_ids) ? ws.tab_ids.length : 0;
        const iconMeta = resolveWorkspaceIcon(ws.icon);

        const group = document.createElement("div");
        group.className = "ws-row-group";

        const row = document.createElement("div");
        row.className = "ws-row";
        row.classList.toggle("is-active", isActive);

        const iconBtn = document.createElement("button");
        iconBtn.type = "button";
        iconBtn.className = "ws-row-icon-btn";
        iconBtn.classList.toggle("is-picker-open", isPickerOpen);
        iconBtn.title = `Change icon (${iconMeta.label})`;
        iconBtn.setAttribute("aria-label", `Change icon for ${wsLabel}`);
        iconBtn.setAttribute("aria-expanded", isPickerOpen ? "true" : "false");
        iconBtn.appendChild(createWorkspaceIconSvg(iconMeta.id, 20));
        iconBtn.addEventListener("click", (e) => {
            e.stopPropagation();
            state.iconPickerWsId = isPickerOpen ? null : ws.id;
            state.renamingWsId = null;
            state.confirmDeleteWsId = null;
            renderWorkspacePopover();
        });
        row.appendChild(iconBtn);

        if (isRenaming) {
            const form = document.createElement("form");
            form.className = "ws-rename-form";
            form.addEventListener("click", (e) => e.stopPropagation());

            const input = document.createElement("input");
            input.type = "text";
            input.className = "ws-rename-input";
            input.maxLength = 64;
            input.value = ws.name || "";
            input.placeholder = `Workspace ${i + 1}`;
            input.setAttribute("aria-label", `Rename ${wsLabel}`);
            input.addEventListener("keydown", (e) => {
                if (e.key === "Escape") {
                    e.stopPropagation();
                    state.renamingWsId = null;
                    renderWorkspacePopover();
                }
            });
            renameInputToFocus = input;

            const saveBtn = document.createElement("button");
            saveBtn.type = "submit";
            saveBtn.className = "ws-row-action-btn";
            saveBtn.title = "Save name";
            saveBtn.setAttribute("aria-label", "Save workspace name");
            saveBtn.textContent = "✓";

            const cancelBtn = document.createElement("button");
            cancelBtn.type = "button";
            cancelBtn.className = "ws-row-action-btn";
            cancelBtn.title = "Cancel rename";
            cancelBtn.setAttribute("aria-label", "Cancel rename");
            cancelBtn.textContent = "✕";
            cancelBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                state.renamingWsId = null;
                renderWorkspacePopover();
            });

            form.addEventListener("submit", (e) => {
                e.preventDefault();
                renameWorkspace(ws.id, input.value);
            });

            form.append(input, saveBtn, cancelBtn);
            row.appendChild(form);
        } else {
            const mainBtn = document.createElement("button");
            mainBtn.type = "button";
            mainBtn.className = "ws-row-main";
            mainBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                selectWorkspace(ws.id);
                closeWorkspacePopover();
            });

            const nameSpan = document.createElement("span");
            nameSpan.className = "ws-row-name";
            nameSpan.textContent = wsLabel;

            const countSpan = document.createElement("span");
            countSpan.className = "ws-row-count";
            countSpan.textContent = `${tabCount} ${tabCount === 1 ? "tab" : "tabs"}`;

            mainBtn.append(nameSpan, countSpan);
            row.appendChild(mainBtn);

            const actions = document.createElement("div");
            actions.className = "ws-row-actions";

            const renameBtn = document.createElement("button");
            renameBtn.type = "button";
            renameBtn.className = "ws-row-action-btn";
            renameBtn.title = "Rename workspace";
            renameBtn.setAttribute("aria-label", `Rename ${wsLabel}`);
            renameBtn.textContent = "✎";
            renameBtn.disabled = !wsClient?.isConnected();
            renameBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                state.renamingWsId = ws.id;
                state.iconPickerWsId = null;
                state.confirmDeleteWsId = null;
                renderWorkspacePopover();
            });

            const deleteBtn = document.createElement("button");
            deleteBtn.type = "button";
            deleteBtn.className = isConfirmDelete
                ? "ws-row-action-btn is-confirm"
                : "ws-row-action-btn is-danger";
            deleteBtn.title = isConfirmDelete ? "Click again to delete" : "Delete workspace";
            deleteBtn.setAttribute(
                "aria-label",
                isConfirmDelete ? `Confirm delete ${wsLabel}` : `Delete ${wsLabel}`,
            );
            deleteBtn.textContent = isConfirmDelete ? "Sure?" : "×";
            deleteBtn.disabled = !wsClient?.isConnected();
            deleteBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                if (isConfirmDelete) {
                    deleteWorkspace(ws.id);
                } else {
                    state.confirmDeleteWsId = ws.id;
                    state.iconPickerWsId = null;
                    renderWorkspacePopover();
                }
            });

            actions.append(renameBtn, deleteBtn);
            row.appendChild(actions);
        }

        group.appendChild(row);

        if (isPickerOpen) {
            const panel = document.createElement("div");
            panel.className = "ws-icon-picker-panel";
            panel.addEventListener("click", (e) => e.stopPropagation());

            const caption = document.createElement("div");
            caption.className = "ws-icon-picker-caption";

            const grid = buildIconGridElement(iconMeta.id, caption, (chosenId) => {
                updateWorkspaceIcon(ws.id, chosenId);
            });

            panel.append(caption, grid);
            group.appendChild(panel);
        }

        fragment.appendChild(group);
    }

    dom.wsPopoverList.replaceChildren(fragment);

    if (renameInputToFocus) {
        renameInputToFocus.focus();
        renameInputToFocus.select();
    }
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
    dom.workspaceModalIconBtn.setAttribute("aria-expanded", state.modalIconPickerOpen ? "true" : "false");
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
    renderWorkspaceButton();
    renderWorkspacePopover();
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
    if (state.iconPickerWsId && !state.workspaces.some((w) => w.id === state.iconPickerWsId)) {
        state.iconPickerWsId = null;
    }
    if (state.renamingWsId && !state.workspaces.some((w) => w.id === state.renamingWsId)) {
        state.renamingWsId = null;
    }
    if (state.confirmDeleteWsId && !state.workspaces.some((w) => w.id === state.confirmDeleteWsId)) {
        state.confirmDeleteWsId = null;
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
            terminalPane?.handleServerWelcome(msg);
            state.pendingReconnectAttach = Boolean(isReconnect);
            if (!isReconnect) {
                state.attachedTabId = null;
            }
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
                // Control-plane TabResized updates metadata ONLY; never resizes attached xterm out-of-band.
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

function createWorkspace(name, iconId = DEFAULT_WORKSPACE_ICON_ID) {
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
    const icon = resolveWorkspaceIcon(iconId).id;
    wsClient.sendControl({
        type: "create_workspace",
        name: trimmed || null,
        color: "#89b4fa",
        icon,
        cwd: null,
        cols: target.cols,
        rows: target.rows,
        cell_w_px: target.cell_w_px,
        cell_h_px: target.cell_h_px,
    });
}

function openWorkspaceModal() {
    closeWorkspacePopover();
    dom.workspaceNameInput.value = "";
    state.modalSelectedIconId = DEFAULT_WORKSPACE_ICON_ID;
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
                terminalPane?.paste(text);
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
                renderWorkspacePopover();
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
    terminalPane?.resetSessionState();
    closeWorkspacePopover();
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

dom.wsPickerBtn.addEventListener("click", (e) => {
    e.stopPropagation();
    if (state.popoverOpen) {
        closeWorkspacePopover();
    } else {
        openWorkspacePopover();
    }
});

dom.wsPopoverNewBtn.addEventListener("click", () => {
    openWorkspaceModal();
});

dom.workspaceModalIconBtn.addEventListener("click", () => {
    state.modalIconPickerOpen = !state.modalIconPickerOpen;
    renderWorkspaceModalIconPicker();
});

document.addEventListener("click", (e) => {
    if (!state.popoverOpen) {
        return;
    }
    const target = e.target;
    if (
        dom.wsPopover &&
        dom.wsPickerBtn &&
        !dom.wsPopover.contains(target) &&
        !dom.wsPickerBtn.contains(target)
    ) {
        closeWorkspacePopover();
    }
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
    if (state.viewedTabId && !state.popoverOpen) {
        terminalPane?.focus();
    }
});

dom.workspaceForm.addEventListener("submit", (e) => {
    e.preventDefault();
    const name = dom.workspaceNameInput.value;
    const iconId = state.modalSelectedIconId;
    closeWorkspaceModal();
    createWorkspace(name, iconId);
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
        terminalPane?.paste(text);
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
        } else if (state.popoverOpen) {
            closeWorkspacePopover({ restoreFocus: true });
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

globalThis.addEventListener("resize", () => {
    syncViewportHeight();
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

// Boot: preload inline SVG icon sprite and probe authentication status via GET /_remote/status
async function boot() {
    syncThemeColorMeta();
    syncViewportHeight();
    updateWsStatusDot("disconnected");
    renderWorkspaceButton();
    ensureIconSpriteLoaded()
        .then(() => {
            renderWorkspaceButton();
            if (state.popoverOpen) {
                renderWorkspacePopover();
            }
        })
        .catch(() => {});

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
