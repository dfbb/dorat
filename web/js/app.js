import { createWsClient } from "./ws.js";
import { createTerminalPane } from "./terminal.js";
import { mountKeypad } from "./keypad.js";
import { resolveLanguage, setLanguage, t, applyDomTranslations } from "./i18n.js";
import {
    DEFAULT_WORKSPACE_ICON_ID,
    WORKSPACE_ICONS,
    STATUS_FRAMES_PER_STATE,
    resolveWorkspaceIcon,
    pickRandomWorkspaceIconId,
    normalizeTabAgentStatus,
    statusStepMs,
    ensureIconSpriteLoaded,
    ensureUiIconSpriteLoaded,
    ensureStatusIconSpriteLoaded,
    createWorkspaceIconSvg,
    createUiIconSvg,
    createStatusIconSvg,
    updateStatusIconSvgFrame,
} from "./icons.js";

export const DEFAULT_SEARCH_URL_TEMPLATE = "https://www.google.com/search?q={query}";
export const MAX_SEARCH_QUERY_BYTES = 2048;
export const MAX_DROP_BATCH_FILES = 16;
export const MAX_ATTACHMENT_BATCH_BYTES = 64 * 1024 * 1024;
export const WORKSPACE_COLORS = Object.freeze([
    "#89b4fa",
    "#a6e3a1",
    "#f9e2af",
    "#f38ba8",
    "#cba6f7",
    "#94e2d5",
    "#fab387",
]);

const DEFAULT_WEB_FONT_SIZE = 14;
const utf8Encoder = new TextEncoder();

/**
 * Validate a search URL template:
 * - Strict `http://` or `https://` scheme allowlist (rejects `javascript:`, `file:`, `data:`, etc.)
 * - Must contain `{query}` placeholder
 * - Must not contain ASCII control characters or whitespace
 * - Must parse as a valid HTTP(S) URL with a non-empty hostname
 */
export function isValidSearchUrlTemplate(template) {
    if (typeof template !== "string") {
        return false;
    }
    const trimmed = template.trim();
    if (!trimmed || !trimmed.includes("{query}")) {
        return false;
    }
    if (/[\u0000-\u0020\u007f]/.test(trimmed)) {
        return false;
    }
    if (!/^https?:\/\//i.test(trimmed)) {
        return false;
    }
    try {
        const probe = new URL(trimmed.replaceAll("{query}", "dorat"));
        if (probe.protocol !== "http:" && probe.protocol !== "https:") {
            return false;
        }
        return Boolean(probe.hostname);
    } catch {
        return false;
    }
}

/**
 * Normalize selected text for external search:
 * trim, collapse newlines/whitespace into single spaces, and truncate safely
 * to at most `maxBytes` UTF-8 bytes without splitting multi-byte code points.
 */
export function normalizeSearchQuery(query, maxBytes = MAX_SEARCH_QUERY_BYTES) {
    if (typeof query !== "string") {
        return "";
    }
    const collapsed = query.trim().replace(/\s+/g, " ");
    if (!collapsed) {
        return "";
    }
    if (utf8Encoder.encode(collapsed).byteLength <= maxBytes) {
        return collapsed;
    }
    let out = "";
    let usedBytes = 0;
    for (const ch of collapsed) {
        const chBytes = utf8Encoder.encode(ch).byteLength;
        if (usedBytes + chBytes > maxBytes) {
            break;
        }
        out += ch;
        usedBytes += chBytes;
    }
    return out.trimEnd();
}

/**
 * Strict RFC 3986 percent-encoding using `encodeURIComponent` plus escaping `! ' ( ) *`.
 */
export function encodeRfc3986(input) {
    return encodeURIComponent(String(input)).replace(
        /[!'()*]/g,
        (ch) => `%${ch.charCodeAt(0).toString(16).toUpperCase()}`,
    );
}

/**
 * Build a validated external search URL from `template` and raw selected `query`.
 * Returns `null` if the template fails the strict `http://`/`https://` allowlist
 * or if the normalized query is empty.
 */
export function buildSearchUrl(template, query) {
    if (!isValidSearchUrlTemplate(template)) {
        return null;
    }
    const normalized = normalizeSearchQuery(query);
    if (!normalized) {
        return null;
    }
    const encoded = encodeRfc3986(normalized);
    const url = template.trim().replaceAll("{query}", encoded);
    if (/[\u0000-\u0020\u007f]/.test(url)) {
        return null;
    }
    try {
        const parsed = new URL(url);
        if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
            return null;
        }
        if (!parsed.hostname) {
            return null;
        }
        return url;
    } catch {
        return null;
    }
}

/**
 * Resolve `Welcome.search_url_template`, falling back to `DEFAULT_SEARCH_URL_TEMPLATE`
 * only when omitted or blank. Non-empty strings are kept so `buildSearchUrl` enforces
 * the strict `http://`/`https://` scheme allowlist explicitly.
 */
export function resolveWelcomeSearchTemplate(welcomeMsg) {
    const raw = welcomeMsg?.search_url_template;
    if (typeof raw === "string" && raw.trim().length > 0) {
        return raw.trim();
    }
    return DEFAULT_SEARCH_URL_TEMPLATE;
}

/**
 * Open an external search URL safely in a new tab with `noopener,noreferrer`.
 */
export function openExternalSearchUrl(template, query, openImpl = globalThis.open) {
    const url = buildSearchUrl(template, query);
    if (!url) {
        return { ok: false, url: null };
    }
    if (typeof openImpl === "function") {
        openImpl(url, "_blank", "noopener,noreferrer");
    }
    return { ok: true, url };
}

/**
 * Normalize an inline tab rename input string: trimmed non-empty string, or `null`
 * to clear custom title and restore shell dynamic title.
 */
export function normalizeTabCustomTitle(rawTitle) {
    if (typeof rawTitle !== "string") {
        return null;
    }
    const trimmed = rawTitle.trim();
    return trimmed.length > 0 ? trimmed : null;
}

export function formatWorkspaceLabel(ws) {
    if (ws?.name && ws.name.trim()) {
        return ws.name.trim();
    }
    return "Workspace";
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

const LEADING_SPINNER_GLYPH_RE =
    /^(?:[\u2800-\u28FF\u25D0-\u25D3✳✻✦✧✴✸✺✽✶✢✣✤✥][\uFE0E\uFE0F]?)\s+/u;
const LEADING_STATUS_OR_EMOJI_PREFIX_RE =
    /^(?:[●○◉◎◌◍✓✔✗✘⚠⏳⌛⚡\u{1F300}-\u{1FAFF}\u{2600}-\u{27BF}][\uFE0E\uFE0F]?)\s+/u;

export function sanitizeTabDisplayTitle(raw, stripLeadingEmoji = false) {
    let cur = typeof raw === "string" ? raw.trim() : "";
    if (!cur) {
        return "";
    }
    for (let i = 0; i < 4; i += 1) {
        let next = cur.replace(LEADING_SPINNER_GLYPH_RE, "");
        if (next === cur && stripLeadingEmoji) {
            next = cur.replace(LEADING_STATUS_OR_EMOJI_PREFIX_RE, "");
        }
        next = next.trimStart();
        if (!next || next === cur) {
            break;
        }
        cur = next;
    }
    return cur;
}

const TASK_STATE_SET = new Set(["working", "blocked", "done", "error"]);
const IMAGE_EXT_RE = /\.(?:png|jpe?g|webp|gif)$/i;

/**
 * Normalize a raw `PaneRuntimeStatus.task_state` wire string to one of
 * `working | blocked | done | error`, or `"none"`.
 */
export function normalizeTaskState(raw) {
    if (typeof raw === "string") {
        const normalized = raw.trim().toLowerCase();
        if (TASK_STATE_SET.has(normalized)) {
            return normalized;
        }
    }
    return "none";
}

/**
 * Resolve the effective animated status icon state for a tab, matching Rust
 * `TabStatusIcon::resolve` priority:
 * `agent_status != "none"` (highest) > `runtime_status.task_state` (`blocked` / `error` / `done` / `working`) > `"none"`.
 */
export function resolveTabStatusIcon(tab) {
    const agentStatus = normalizeTabAgentStatus(tab?.agent_status);
    if (agentStatus !== "none") {
        return agentStatus;
    }
    const taskState = normalizeTaskState(tab?.runtime_status?.task_state);
    if (taskState !== "none") {
        return taskState;
    }
    return "none";
}

/**
 * Detect supported image format strictly from magic bytes (PNG, JPEG, WebP, GIF).
 * Returns `{ ext, mime }` or `null` for unsupported / truncated / non-image payloads.
 */
export function detectImageFormat(input) {
    let bytes;
    if (input instanceof Uint8Array) {
        bytes = input;
    } else if (input instanceof ArrayBuffer) {
        bytes = new Uint8Array(input);
    } else if (ArrayBuffer.isView(input)) {
        bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
    } else {
        return null;
    }
    if (bytes.byteLength >= 8) {
        if (
            bytes[0] === 0x89 &&
            bytes[1] === 0x50 &&
            bytes[2] === 0x4e &&
            bytes[3] === 0x47 &&
            bytes[4] === 0x0d &&
            bytes[5] === 0x0a &&
            bytes[6] === 0x1a &&
            bytes[7] === 0x0a
        ) {
            return { ext: "png", mime: "image/png" };
        }
    }
    if (bytes.byteLength >= 3 && bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff) {
        return { ext: "jpg", mime: "image/jpeg" };
    }
    if (bytes.byteLength >= 6) {
        const isGif87 =
            bytes[0] === 0x47 &&
            bytes[1] === 0x49 &&
            bytes[2] === 0x46 &&
            bytes[3] === 0x38 &&
            bytes[4] === 0x37 &&
            bytes[5] === 0x61;
        const isGif89 =
            bytes[0] === 0x47 &&
            bytes[1] === 0x49 &&
            bytes[2] === 0x46 &&
            bytes[3] === 0x38 &&
            bytes[4] === 0x39 &&
            bytes[5] === 0x61;
        if (isGif87 || isGif89) {
            return { ext: "gif", mime: "image/gif" };
        }
    }
    if (bytes.byteLength >= 12) {
        const isRiff =
            bytes[0] === 0x52 &&
            bytes[1] === 0x49 &&
            bytes[2] === 0x46 &&
            bytes[3] === 0x46;
        const isWebp =
            bytes[8] === 0x57 &&
            bytes[9] === 0x45 &&
            bytes[10] === 0x42 &&
            bytes[11] === 0x50;
        if (isRiff && isWebp) {
            return { ext: "webp", mime: "image/webp" };
        }
    }
    return null;
}

/**
 * Extract clipboard image files from a `ClipboardEvent.clipboardData`.
 * Preserves normal text paste priority: returns `[]` whenever `text/plain` is non-empty.
 */
export function extractClipboardImageFiles(clipboardData) {
    if (!clipboardData) {
        return [];
    }
    const plainText =
        typeof clipboardData.getData === "function"
            ? clipboardData.getData("text/plain") || ""
            : "";
    if (plainText.length > 0) {
        return [];
    }
    const out = [];
    const seen = new Set();
    const items = clipboardData.items ? Array.from(clipboardData.items) : [];
    for (const item of items) {
        if (!item || item.kind !== "file") {
            continue;
        }
        const itemType = typeof item.type === "string" ? item.type.toLowerCase() : "";
        const file = typeof item.getAsFile === "function" ? item.getAsFile() : null;
        if (!file || seen.has(file)) {
            continue;
        }
        const fileType = (typeof file.type === "string" ? file.type : itemType).toLowerCase();
        if (
            fileType.startsWith("image/") ||
            (!fileType && IMAGE_EXT_RE.test(typeof file.name === "string" ? file.name : ""))
        ) {
            seen.add(file);
            out.push(file);
        }
    }
    if (out.length === 0 && clipboardData.files) {
        for (const file of Array.from(clipboardData.files)) {
            if (!file || seen.has(file)) {
                continue;
            }
            const fileType = (typeof file.type === "string" ? file.type : "").toLowerCase();
            if (
                fileType.startsWith("image/") ||
                (!fileType && IMAGE_EXT_RE.test(typeof file.name === "string" ? file.name : ""))
            ) {
                seen.add(file);
                out.push(file);
            }
        }
    }
    return out;
}

/**
 * Track ordered multi-image attachment upload batches across out-of-order
 * `attachment_uploaded` / `attachment_upload_failed` server responses and disconnects.
 */
export function createAttachmentBatchTracker({ onComplete, onError, onCancel } = {}) {
    let nextBatchId = 1;
    let nextRequestId = 1;
    const batches = new Map();
    const requestToSlot = new Map();

    function createBatch(tabId, slotCount) {
        const count = Math.max(0, Math.floor(Number(slotCount) || 0));
        if (!tabId || count === 0) {
            return { batchId: null, requestIds: [] };
        }
        const batchId = nextBatchId++;
        const requestIds = [];
        for (let i = 0; i < count; i += 1) {
            const reqId = nextRequestId++;
            requestIds.push(reqId);
            requestToSlot.set(reqId, { batchId, slotIndex: i });
        }
        batches.set(batchId, {
            batchId,
            tabId,
            requestIds,
            results: new Array(count).fill(null),
            settledCount: 0,
            firstError: null,
        });
        return { batchId, requestIds };
    }

    function finalizeBatchIfReady(batch) {
        if (batch.settledCount < batch.requestIds.length) {
            return;
        }
        batches.delete(batch.batchId);
        for (const reqId of batch.requestIds) {
            requestToSlot.delete(reqId);
        }
        const escapedPaths = [];
        for (const entry of batch.results) {
            if (entry && entry.ok && entry.escapedPath) {
                escapedPaths.push(entry.escapedPath);
            }
        }
        if (escapedPaths.length > 0) {
            onComplete?.({
                batchId: batch.batchId,
                tabId: batch.tabId,
                escapedPaths,
                text: escapedPaths.join(" "),
            });
        }
        if (batch.firstError) {
            onError?.(batch.firstError);
        }
    }

    function handleUploaded(msg) {
        const reqId = msg?.request_id;
        const slot = requestToSlot.get(reqId);
        if (!slot) {
            return false;
        }
        requestToSlot.delete(reqId);
        const batch = batches.get(slot.batchId);
        if (!batch) {
            return false;
        }
        const escapedPath = typeof msg?.escaped_path === "string" ? msg.escaped_path.trim() : "";
        if (escapedPath) {
            batch.results[slot.slotIndex] = { ok: true, escapedPath };
        } else {
            batch.results[slot.slotIndex] = { ok: false };
            if (!batch.firstError) {
                batch.firstError = {
                    batchId: batch.batchId,
                    tabId: batch.tabId,
                    requestId: reqId,
                    code: "invalid_response",
                    message: "",
                };
            }
        }
        batch.settledCount += 1;
        finalizeBatchIfReady(batch);
        return true;
    }

    function handleFailed(msg) {
        const reqId = msg?.request_id;
        const slot = requestToSlot.get(reqId);
        if (!slot) {
            return false;
        }
        requestToSlot.delete(reqId);
        const batch = batches.get(slot.batchId);
        if (!batch) {
            return false;
        }
        batch.results[slot.slotIndex] = { ok: false };
        if (!batch.firstError) {
            batch.firstError = {
                batchId: batch.batchId,
                tabId: batch.tabId,
                requestId: reqId,
                code: typeof msg?.code === "string" ? msg.code : "upload_failed",
                message: typeof msg?.message === "string" ? msg.message : "",
            };
        }
        batch.settledCount += 1;
        finalizeBatchIfReady(batch);
        return true;
    }

    function cancelMatching(predicate, reason) {
        let cancelledCount = 0;
        for (const [batchId, batch] of Array.from(batches.entries())) {
            if (!predicate(batch)) {
                continue;
            }
            batches.delete(batchId);
            for (const reqId of batch.requestIds) {
                requestToSlot.delete(reqId);
            }
            cancelledCount += 1;
        }
        if (cancelledCount > 0) {
            onCancel?.({ count: cancelledCount, reason });
        }
        return cancelledCount;
    }

    return {
        createBatch,
        handleUploaded,
        handleFailed,
        cancelForTab(tabId, reason = "tab_switched") {
            return cancelMatching((batch) => batch.tabId === tabId, reason);
        },
        cancelAll(reason = "disconnected") {
            return cancelMatching(() => true, reason);
        },
        hasPending: () => batches.size > 0,
    };
}

/**
 * Manage Web `Notification` instances with slot overwrite via `tag: slot_id` and
 * automatic `.close()` withdrawal on tab switch, focus regain, or status clear.
 */
export function createDesktopNotificationManager({
    NotificationImpl = () => globalThis.Notification,
    getViewedTabId = () => null,
    isDocumentHidden = () => Boolean(globalThis.document?.hidden),
    isWindowFocused = () =>
        typeof globalThis.document?.hasFocus === "function"
            ? Boolean(globalThis.document.hasFocus())
            : true,
    onSelectTab = null,
    onFocusWindow = () => globalThis.focus?.(),
} = {}) {
    const activeBySlot = new Map();

    function resolveNotificationCtor() {
        if (typeof NotificationImpl === "function" && "permission" in NotificationImpl) {
            return NotificationImpl;
        }
        if (typeof NotificationImpl === "function") {
            return NotificationImpl();
        }
        return null;
    }

    function withdrawSlot(slotKey) {
        const entry = activeBySlot.get(slotKey);
        if (!entry) {
            return false;
        }
        activeBySlot.delete(slotKey);
        try {
            entry.notification?.close?.();
        } catch {
            // Ignore browser Notification.close() errors.
        }
        return true;
    }

    function deliver(msg) {
        if (!msg || typeof msg !== "object") {
            return null;
        }
        const NotifCtor = resolveNotificationCtor();
        if (typeof NotifCtor !== "function" || NotifCtor.permission !== "granted") {
            return null;
        }
        const tabId = typeof msg.tab_id === "string" && msg.tab_id ? msg.tab_id : null;
        const hidden = Boolean(isDocumentHidden?.());
        const focused = Boolean(isWindowFocused?.());
        const isForegroundWindow = !hidden && focused;
        const isBackgroundTab = Boolean(tabId && tabId !== getViewedTabId?.());
        if (isForegroundWindow && !isBackgroundTab) {
            return null;
        }

        const slotKey =
            typeof msg.slot_id === "string" && msg.slot_id.trim()
                ? msg.slot_id.trim()
                : (tabId || "dorat");
        const subtitle = typeof msg.subtitle === "string" ? msg.subtitle.trim() : "";
        const rawBody = typeof msg.body === "string" ? msg.body.trim() : "";
        const body = subtitle && rawBody ? `${subtitle}\n${rawBody}` : subtitle || rawBody;
        const title = typeof msg.title === "string" && msg.title.trim() ? msg.title.trim() : "dorat";

        const notification = new NotifCtor(title, {
            body,
            tag: slotKey,
        });
        const entry = { slotKey, tabId, notification };
        activeBySlot.set(slotKey, entry);

        notification.onclick = () => {
            onFocusWindow?.();
            if (tabId) {
                onSelectTab?.(tabId);
            }
            withdrawSlot(slotKey);
        };
        notification.onclose = () => {
            if (activeBySlot.get(slotKey)?.notification === notification) {
                activeBySlot.delete(slotKey);
            }
        };
        return notification;
    }

    function withdrawForTab(tabId) {
        if (!tabId) {
            return 0;
        }
        let closed = 0;
        for (const [slotKey, entry] of Array.from(activeBySlot.entries())) {
            if (entry.tabId === tabId || slotKey === tabId) {
                if (withdrawSlot(slotKey)) {
                    closed += 1;
                }
            }
        }
        return closed;
    }

    function withdrawAll() {
        let closed = 0;
        for (const slotKey of Array.from(activeBySlot.keys())) {
            if (withdrawSlot(slotKey)) {
                closed += 1;
            }
        }
        return closed;
    }

    return {
        deliver,
        withdrawSlot,
        withdrawForTab,
        withdrawAll,
        getActiveCount: () => activeBySlot.size,
        getActiveTabIds: () => {
            const ids = new Set();
            for (const entry of activeBySlot.values()) {
                if (entry.tabId) {
                    ids.add(entry.tabId);
                }
            }
            return Array.from(ids);
        },
    };
}

/**
 * Evaluate structured close-tab guard info matching Rust `tab_close_guard_info`
 * (Blueprint P1-3 / #23) under `RunningProcess` protection.
 *
 * Returns `null` when closing `tab` needs no confirmation (e.g. exited tab or idle shell),
 * or structured Coding Agent / Program (never idle root shell) / Directory details.
 */
export function describeCloseTabGuard(tab) {
    if (!tab || tab.exit_state?.kind !== "running") {
        return null;
    }
    const agentStatus = normalizeTabAgentStatus(tab.agent_status);
    const rt = tab.runtime_status && typeof tab.runtime_status === "object" ? tab.runtime_status : {};

    let activeAgent = null;
    if (agentStatus === "working" || agentStatus === "blocked" || agentStatus === "idle") {
        const rawAgentName =
            typeof rt.active_agent_name === "string" ? rt.active_agent_name.trim() : "";
        activeAgent = {
            name: rawAgentName || "Coding Agent",
            status: agentStatus,
        };
    }

    const taskState = normalizeTaskState(rt.task_state);
    const taskActive = taskState === "working" || taskState === "blocked";
    const foregroundIsChild = rt.foreground_is_child === true;
    const shellRunning =
        typeof rt.shell_state === "string" && rt.shell_state.trim().toLowerCase() === "running";
    const highOutput = Boolean(rt.high_output);
    const hasRunningCommand = foregroundIsChild || shellRunning || highOutput || taskActive;

    if (!activeAgent && !hasRunningCommand) {
        return null;
    }

    let programName = null;
    if (foregroundIsChild) {
        const fg =
            typeof rt.foreground_process === "string" ? rt.foreground_process.trim() : "";
        if (fg) {
            programName = fg;
        }
    }
    if (!programName && taskActive) {
        const taskName = typeof rt.task_name === "string" ? rt.task_name.trim() : "";
        if (taskName) {
            programName = taskName;
        }
    }

    const cwd = typeof tab.cwd === "string" && tab.cwd.trim() ? tab.cwd.trim() : null;

    return {
        activeAgent,
        programName,
        hasRunningCommand,
        cwd,
        rows: {
            agent: activeAgent
                ? t("tab.close_confirm_row_agent", {
                      agent: activeAgent.name,
                      status: t(`tab.close_confirm_agent_${activeAgent.status}`),
                  })
                : null,
            program: hasRunningCommand
                ? t("tab.close_confirm_row_program", {
                      program: programName || t("tab.close_confirm_program_generic"),
                  })
                : null,
            directory: cwd ? t("tab.close_confirm_row_directory", { cwd }) : null,
        },
    };
}

/**
 * Return `true` iff closing `tab` should prompt with the structured close confirmation modal.
 */
export function shouldConfirmCloseTab(tab) {
    return describeCloseTabGuard(tab) !== null;
}

/**
 * Send `reopen_closed_tab` if there is at least one closed tab on the server stack.
 */
export function performReopenClosedTab(targetState, target, sendControl) {
    const count = Number(targetState?.closedTabCount) || 0;
    if (count <= 0) {
        return false;
    }
    sendControl?.({
        type: "reopen_closed_tab",
        workspace_id: targetState?.viewedWorkspaceId ?? null,
        cols: target?.cols ?? 80,
        rows: target?.rows ?? 25,
        cell_w_px: target?.cell_w_px ?? 8,
        cell_h_px: target?.cell_h_px ?? 16,
    });
    return true;
}

export function formatTabTitle(tab, index = 0) {
    if (tab?.custom_title && tab.custom_title.trim()) {
        return tab.custom_title.trim();
    }
    if (tab?.title && tab.title.trim()) {
        const hasStatus = resolveTabStatusIcon(tab) !== "none";
        const cleaned = sanitizeTabDisplayTitle(tab.title, hasStatus);
        return cleaned || tab.title.trim();
    }
    if (tab?.initial_title && tab.initial_title.trim()) {
        return tab.initial_title.trim();
    }
    if (typeof tab?.cwd === "string" && tab.cwd.trim()) {
        const trimmed = tab.cwd.trim();
        const stripped = trimmed.replace(/[\\/]+$/, "");
        if (!stripped) {
            return trimmed.startsWith("\\") ? "\\" : "/";
        }
        const parts = stripped.split(/[\\/]/).filter(Boolean);
        if (parts.length > 0) {
            return parts[parts.length - 1];
        }
    }
    return t("tab.default_name", { index: index + 1 });
}

/**
 * Create a fresh local view state (independent of desktop windows after initial connect).
 */
export function createInitialViewState() {
    return {
        sessionActive: false,
        hasReceivedInitialSnapshot: false,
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
        pendingReopenedTabId: null,
        pendingReopenedWorkspaceId: null,
        closedTabCount: 0,
        confirmCloseTabId: null,
        searchUrlTemplate: DEFAULT_SEARCH_URL_TEMPLATE,
        serverOs: null,
        maxAttachmentBytes: 0,
        serverInfo: null,
        popoverOpen: false,
        iconPickerWsId: null,
        reopenPopoverAfterWorkspaceModal: false,
        renamingTabId: null,
        renamingDraftValue: null,
        renameModalWsId: null,
        confirmDeleteModalWsId: null,
        noticeModal: null,
        settingsModalOpen: false,
        contextMenu: null,
        modalSelectedIconId: DEFAULT_WORKSPACE_ICON_ID,
        modalIconPickerOpen: false,
    };
}

/**
 * Reconcile an incoming `StateSnapshot` against local per-client view state:
 * - Honors `StateSnapshot.active_workspace_id` on initial connection.
 * - Preserves independent local workspace focus on subsequent snapshots while that workspace exists.
 * - Supports 0-tab empty workspaces cleanly without switching away or closing the view.
 */
export function reconcileStateSnapshot(targetState, msg) {
    const nextWorkspaces = Array.isArray(msg?.workspaces) ? msg.workspaces : [];
    const nextTabs = Array.isArray(msg?.tabs) ? msg.tabs : [];
    const nextTabSizes = msg?.tab_sizes && typeof msg.tab_sizes === "object" ? msg.tab_sizes : {};
    const snapshotActiveWsId =
        typeof msg?.active_workspace_id === "string" && msg.active_workspace_id.length > 0
            ? msg.active_workspace_id
            : null;

    targetState.workspaces = nextWorkspaces;
    targetState.tabsById.clear();
    for (const tab of nextTabs) {
        if (tab?.id) {
            targetState.tabsById.set(tab.id, {
                ...tab,
                agent_status: normalizeTabAgentStatus(tab.agent_status),
            });
        }
    }
    targetState.tabSizes.clear();
    for (const [tabId, size] of Object.entries(nextTabSizes)) {
        if (size && size.cols > 0 && size.rows > 0) {
            targetState.tabSizes.set(tabId, size);
        }
    }
    targetState.closedTabCount =
        typeof msg?.closed_tab_count === "number" && msg.closed_tab_count > 0
            ? Math.floor(msg.closed_tab_count)
            : 0;

    // If user just created a workspace, switch local view to it automatically.
    let switchedToCreatedWs = false;
    if (targetState.pendingReopenedTabId && targetState.tabsById.has(targetState.pendingReopenedTabId)) {
        const reopenedTab = targetState.tabsById.get(targetState.pendingReopenedTabId);
        if (
            reopenedTab?.workspace_id &&
            nextWorkspaces.some((w) => w.id === reopenedTab.workspace_id)
        ) {
            targetState.viewedWorkspaceId = reopenedTab.workspace_id;
            targetState.viewedTabId = reopenedTab.id;
            switchedToCreatedWs = true;
        }
        targetState.pendingReopenedTabId = null;
        targetState.pendingReopenedWorkspaceId = null;
    }
    if (!switchedToCreatedWs && targetState.pendingNewWorkspacePrevIds) {
        const createdWs = nextWorkspaces.find((w) => !targetState.pendingNewWorkspacePrevIds.has(w.id));
        if (createdWs) {
            targetState.viewedWorkspaceId = createdWs.id;
            targetState.viewedTabId = createdWs.tab_ids?.[0] ?? null;
            targetState.pendingNewWorkspacePrevIds = null;
            switchedToCreatedWs = true;
        }
    }

    const isInitialSnapshot = !targetState.hasReceivedInitialSnapshot;
    targetState.hasReceivedInitialSnapshot = true;

    const hasSnapshotActive =
        Boolean(snapshotActiveWsId) && nextWorkspaces.some((w) => w.id === snapshotActiveWsId);

    if (!switchedToCreatedWs) {
        if (isInitialSnapshot && hasSnapshotActive) {
            // Honor persisted active_workspace_id on first connection.
            targetState.viewedWorkspaceId = snapshotActiveWsId;
        } else if (!nextWorkspaces.some((w) => w.id === targetState.viewedWorkspaceId)) {
            targetState.viewedWorkspaceId = hasSnapshotActive
                ? snapshotActiveWsId
                : (nextWorkspaces[0]?.id ?? null);
        }
    }

    if (targetState.iconPickerWsId && !nextWorkspaces.some((w) => w.id === targetState.iconPickerWsId)) {
        targetState.iconPickerWsId = null;
    }
    if (targetState.renameModalWsId && !nextWorkspaces.some((w) => w.id === targetState.renameModalWsId)) {
        targetState.renameModalWsId = null;
    }
    if (
        targetState.confirmDeleteModalWsId &&
        !nextWorkspaces.some((w) => w.id === targetState.confirmDeleteModalWsId)
    ) {
        targetState.confirmDeleteModalWsId = null;
    }
    if (targetState.renamingTabId && !targetState.tabsById.has(targetState.renamingTabId)) {
        targetState.renamingTabId = null;
        targetState.renamingDraftValue = null;
    }
    if (targetState.confirmCloseTabId && !targetState.tabsById.has(targetState.confirmCloseTabId)) {
        targetState.confirmCloseTabId = null;
    }

    const ws = nextWorkspaces.find((w) => w.id === targetState.viewedWorkspaceId) ?? null;
    if (!ws) {
        targetState.viewedTabId = null;
        targetState.renamingTabId = null;
        targetState.renamingDraftValue = null;
    } else {
        const wsTabIds = Array.isArray(ws.tab_ids) ? ws.tab_ids : [];
        if (targetState.renamingTabId && !wsTabIds.includes(targetState.renamingTabId)) {
            targetState.renamingTabId = null;
            targetState.renamingDraftValue = null;
        }
        // If user just created a tab in this workspace, switch local view to it.
        if (targetState.pendingNewTabPrevIds && targetState.pendingNewTabWsId === ws.id) {
            const createdTabId = wsTabIds.find((id) => !targetState.pendingNewTabPrevIds.has(id));
            if (createdTabId) {
                targetState.viewedTabId = createdTabId;
                targetState.pendingNewTabPrevIds = null;
                targetState.pendingNewTabWsId = null;
            }
        }
        if (wsTabIds.length === 0) {
            // Preserve 0-tab empty workspace cleanly without closing or switching away.
            targetState.viewedTabId = null;
        } else if (!wsTabIds.includes(targetState.viewedTabId)) {
            targetState.viewedTabId =
                (ws.last_active_tab_id && wsTabIds.includes(ws.last_active_tab_id)
                    ? ws.last_active_tab_id
                    : wsTabIds[0]) ?? null;
        }
    }

    return {
        viewedWorkspaceId: targetState.viewedWorkspaceId,
        viewedTabId: targetState.viewedTabId,
        isEmptyWorkspace: Boolean(ws && (!Array.isArray(ws.tab_ids) || ws.tab_ids.length === 0)),
    };
}

/**
 * Evaluate whether deleting workspace `ws` is permitted or must display a self-drawn notice:
 * - `ws.tab_ids.length > 0` -> blocked (`kind: "notice"`), instructing user to close all tabs first.
 * - `ws.tab_ids.length === 0` -> permitted (`kind: "confirm"`), requiring self-drawn confirmation modal.
 */
export function evaluateWorkspaceDelete(ws, index = 0) {
    const activeTabs = Array.isArray(ws?.tab_ids) ? ws.tab_ids.length : 0;
    const workspaceName = formatWorkspaceLabel(ws, index);
    if (activeTabs > 0) {
        return {
            allowed: false,
            kind: "notice",
            activeTabs,
            workspaceId: ws?.id ?? null,
            workspaceName,
            title: t("workspace.cannot_delete_title"),
            message:
                activeTabs === 1
                    ? t("workspace.cannot_delete_single", { name: workspaceName })
                    : t("workspace.cannot_delete_plural", {
                          name: workspaceName,
                          count: activeTabs,
                      }),
        };
    }
    return {
        allowed: true,
        kind: "confirm",
        activeTabs: 0,
        workspaceId: ws?.id ?? null,
        workspaceName,
        title: t("workspace.delete_title"),
        message: t("workspace.delete_confirm_message", { name: workspaceName }),
    };
}

/**
 * Execute `CloseTab` for the currently viewed tab.
 * Strictly a no-op when the active workspace has 0 tabs (never closes view or sends empty tab_id).
 */
export function performCloseActiveTab(targetState, sendControl) {
    const tabId = targetState?.viewedTabId;
    if (!tabId || !targetState?.tabsById?.has(tabId)) {
        return false;
    }
    sendControl?.({ type: "close_tab", tab_id: tabId });
    return true;
}

/**
 * Execute `CreateTab` for `workspaceId`, passing `source_tab_id` and `cwd` only when
 * `targetState.viewedTabId` belongs to `workspaceId`.
 */
export function performCreateTab(targetState, workspaceId, target, sendControl) {
    return performCreateTabFromSource(targetState, workspaceId, null, target, sendControl);
}

/**
 * Emit `create_tab` in `workspaceId`, preferring `explicitSourceTabId` when provided
 * and present in `workspaceId`, otherwise falling back to `viewedTabId`.
 */
export function performCreateTabFromSource(
    targetState,
    workspaceId,
    explicitSourceTabId,
    target,
    sendControl,
) {
    if (!workspaceId) {
        return false;
    }
    const explicitTab = explicitSourceTabId
        ? targetState?.tabsById?.get(explicitSourceTabId)
        : null;
    const activeTab = targetState?.viewedTabId
        ? targetState?.tabsById?.get(targetState.viewedTabId)
        : null;
    const chosenTab =
        explicitTab && explicitTab.workspace_id === workspaceId
            ? explicitTab
            : activeTab && activeTab.workspace_id === workspaceId
              ? activeTab
              : null;
    const sourceTabId = chosenTab ? chosenTab.id : null;
    const cwd = chosenTab ? (chosenTab.cwd ?? null) : null;
    sendControl?.({
        type: "create_tab",
        workspace_id: workspaceId,
        source_tab_id: sourceTabId,
        cwd,
        cols: target?.cols ?? 80,
        rows: target?.rows ?? 25,
        cell_w_px: target?.cell_w_px ?? 8,
        cell_h_px: target?.cell_h_px ?? 16,
    });
    return true;
}

/**
 * Emit `move_tab_to_workspace` when `tabId` exists and is not already in `targetWorkspaceId`.
 */
export function performMoveTabToWorkspace(targetState, tabId, targetWorkspaceId, sendControl) {
    if (!tabId || !targetWorkspaceId) {
        return false;
    }
    const tab = targetState?.tabsById?.get(tabId);
    if (!tab || tab.workspace_id === targetWorkspaceId) {
        return false;
    }
    const existsWs = Array.isArray(targetState?.workspaces)
        ? targetState.workspaces.some((w) => w.id === targetWorkspaceId)
        : false;
    if (!existsWs) {
        return false;
    }
    sendControl?.({
        type: "move_tab_to_workspace",
        tab_id: tabId,
        target_workspace_id: targetWorkspaceId,
    });
    return true;
}

/**
 * Clamp/flip context menu coordinates so the menu stays completely inside the viewport.
 */
export function computeContextMenuPosition(clientX, clientY, menuW, menuH, viewW, viewH, margin = 8) {
    const safeViewW = Math.max(margin * 2, Number(viewW) || 360);
    const safeViewH = Math.max(margin * 2, Number(viewH) || 360);
    const safeMenuW = Math.max(0, Number(menuW) || 176);
    const safeMenuH = Math.max(0, Number(menuH) || 76);

    let x = Number(clientX) || margin;
    let y = Number(clientY) || margin;

    if (x + safeMenuW + margin > safeViewW) {
        x = Math.max(margin, safeViewW - safeMenuW - margin);
    }
    if (y + safeMenuH + margin > safeViewH) {
        y = Math.max(margin, safeViewH - safeMenuH - margin);
    }
    return {
        left: Math.max(margin, Math.round(x)),
        top: Math.max(margin, Math.round(y)),
    };
}

/**
 * Position a flyout submenu beside `parentRect` (preferring right, flipping left near the
 * viewport edge) while keeping it strictly inside `[margin, view - margin]`.
 */
export function computeSubmenuPosition(
    parentRect,
    anchorTop,
    subW,
    subH,
    viewW,
    viewH,
    gap = 4,
    margin = 8,
) {
    const safeViewW = Math.max(margin * 2, Number(viewW) || 360);
    const safeViewH = Math.max(margin * 2, Number(viewH) || 360);
    const safeSubW = Math.max(0, Number(subW) || 176);
    const safeSubH = Math.max(0, Number(subH) || 76);
    const pLeft = Number(parentRect?.left) || margin;
    const pRight = Number(parentRect?.right) || pLeft + 176;

    let left = pRight + gap;
    if (left + safeSubW + margin > safeViewW) {
        left = Math.max(margin, pLeft - safeSubW - gap);
    }
    let top = Number(anchorTop) || Number(parentRect?.top) || margin;
    if (top + safeSubH + margin > safeViewH) {
        top = Math.max(margin, safeViewH - safeSubH - margin);
    }
    return {
        left: Math.max(margin, Math.round(left)),
        top: Math.max(margin, Math.round(top)),
    };
}

/**
 * Apply an incoming `tab_status` control message to `targetState.tabsById`,
 * normalizing `status` to one of the 5 active agent states or `"none"`, and
 * updating `runtime_status` (including `task_state`) when provided.
 */
export function applyTabStatusMessage(targetState, msg) {
    if (!msg?.tab_id || !targetState?.tabsById) {
        return { changed: false, tab: null, status: "none", resolvedStatus: "none" };
    }
    const tab = targetState.tabsById.get(msg.tab_id);
    if (!tab) {
        return { changed: false, tab: null, status: "none", resolvedStatus: "none" };
    }
    const prevStatus = normalizeTabAgentStatus(tab.agent_status);
    const prevResolved = resolveTabStatusIcon(tab);
    const nextStatus = normalizeTabAgentStatus(msg.status);
    tab.agent_status = nextStatus;
    if (msg.runtime_status && typeof msg.runtime_status === "object") {
        tab.runtime_status = { ...msg.runtime_status };
    }
    const nextResolved = resolveTabStatusIcon(tab);
    return {
        changed: prevStatus !== nextStatus || prevResolved !== nextResolved,
        tab,
        status: nextStatus,
        resolvedStatus: nextResolved,
    };
}

/**
 * Compute the demand-only animation interval (ms) for visible tabs in the currently
 * viewed workspace: `125` if any visible tab resolves to `working|done|error|blocked`,
 * `250` if only `idle` is visible, or `null` when no visible tab needs animation.
 */
export function computeActiveStatusAnimIntervalMs(targetState) {
    const ws = targetState?.workspaces?.find((w) => w.id === targetState.viewedWorkspaceId) ?? null;
    const tabIds = Array.isArray(ws?.tab_ids) ? ws.tab_ids : [];
    let hasIdle = false;
    for (const tabId of tabIds) {
        const tab = targetState.tabsById?.get(tabId);
        const step = statusStepMs(resolveTabStatusIcon(tab));
        if (step === 125) {
            return 125;
        }
        if (step === 250) {
            hasIdle = true;
        }
    }
    return hasIdle ? 250 : null;
}

/**
 * Create a tab strip renderer and inline-rename controller that preserves active
 * rename state (`state.renamingTabId`, `state.renamingDraftValue`), focus, and
 * selection range across `renderTabStrip()` DOM re-renders triggered by incoming
 * server updates (`state_snapshot`, `tab_title`, `tab_cwd`, `tab_attention`, `tab_status`, etc.).
 *
 * Animated tab status icons are driven by a single demand-only `setTimeout` ticker
 * that updates existing `<svg class="tab-status-icon"><use href=...>` elements in-place
 * without rebuilding the tab strip DOM or disturbing active inline tab renames.
 */
export function createTabStripController({
    state,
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
        const intervalMs = computeActiveStatusAnimIntervalMs(state);
        if (intervalMs === null) {
            animEpochMs = null;
            return;
        }
        updateStatusIconFramesInPlace(nowMs);
        syncStatusAnimTimer(nowMs);
    }

    function syncStatusAnimTimer(nowMs = now()) {
        const intervalMs = computeActiveStatusAnimIntervalMs(state);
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
        const intervalMs = computeActiveStatusAnimIntervalMs(state);
        if (intervalMs !== null) {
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

    function getInitialRenameValue(tab) {
        return tab?.custom_title?.trim() || tab?.title?.trim() || "";
    }

    function beginInlineTabRename(tabId) {
        if (!tabId || !state.tabsById.has(tabId) || !isConnected()) {
            return;
        }
        onBeforeBeginRename?.();
        const tab = state.tabsById.get(tabId);
        state.renamingTabId = tabId;
        state.renamingDraftValue = getInitialRenameValue(tab);
        renderTabStrip();
    }

    function commitInlineTabRename(tabId, rawValue) {
        const customTitle = normalizeTabCustomTitle(rawValue);
        const tab = state.tabsById.get(tabId);
        if (tab) {
            tab.custom_title = customTitle;
        }
        state.renamingTabId = null;
        state.renamingDraftValue = null;
        onRenameTab?.(tabId, customTitle);
        renderTabStrip();
    }

    function cancelInlineTabRename() {
        if (!state.renamingTabId) {
            state.renamingDraftValue = null;
            return;
        }
        state.renamingTabId = null;
        state.renamingDraftValue = null;
        renderTabStrip();
    }

    function renderTabStrip() {
        const ws = getViewedWorkspace();
        const tabIds = Array.isArray(ws?.tab_ids) ? ws.tab_ids : [];
        const nodes = [];
        let renameInputToFocus = null;
        const nowMs = now();
        const activeIntervalMs = computeActiveStatusAnimIntervalMs(state);
        if (activeIntervalMs === null) {
            animEpochMs = null;
        } else if (animEpochMs === null) {
            animEpochMs = nowMs;
        }

        const prevInput =
            typeof tabListEl.querySelector === "function"
                ? tabListEl.querySelector(".tab-rename-input")
                : activeRenameInput;
        const wasRenamingSameTab = Boolean(
            prevInput &&
            state.renamingTabId &&
            activeRenameTabId === state.renamingTabId,
        );
        const prevInputHadFocus = Boolean(
            prevInput &&
            state.renamingTabId &&
            doc?.activeElement === prevInput,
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
            const status = resolveTabStatusIcon(tab);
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
                        : getInitialRenameValue(tab);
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
                    if (state.renamingTabId === tabId) {
                        state.renamingDraftValue = input.value;
                    }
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
                selectBtn.textContent = formatTabTitle(tab, i);
                selectBtn.title = tab?.cwd
                    ? t("tab.title_with_cwd", { title: selectBtn.textContent, cwd: tab.cwd })
                    : t("tab.title_no_cwd", { title: selectBtn.textContent });
                selectBtn.addEventListener("click", () => {
                    onSelectTab?.(tabId);
                });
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
                closeBtn.setAttribute(
                    "aria-label",
                    t("tab.close_aria", { title: selectBtn.textContent }),
                );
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
                typeof state.renamingDraftValue === "string"
                    ? state.renamingDraftValue
                    : "";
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
        const res = applyTabStatusMessage(state, msg);
        if (!res.changed) {
            return res;
        }
        const ws = getViewedWorkspace();
        const isVisible = Boolean(
            ws && Array.isArray(ws.tab_ids) && ws.tab_ids.includes(msg.tab_id),
        );
        if (isVisible) {
            renderTabStrip();
        } else {
            syncStatusAnimTimer();
        }
        return res;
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
        getActiveStatusAnimIntervalMs: () => computeActiveStatusAnimIntervalMs(state),
        isStatusAnimTimerArmed: () => animTimerId !== null,
        dispose,
    };
}

/**
 * Extract `#token=<secret>` from `locationLike.hash` and immediately scrub the fragment
 * from browser address bar and history via `historyLike.replaceState`.
 *
 * Security invariant (Spec §2.3): if `historyLike.replaceState` is unavailable or throws,
 * defensively invoke `locationLike.replace(cleanUrl)` to drop the fragment and return `null`
 * so auto-login aborts rather than keeping `#token=` in browser history.
 */
export function extractHashToken(locationLike, historyLike) {
    const hash = locationLike?.hash;
    if (typeof hash !== "string" || !hash.startsWith("#")) {
        return null;
    }
    const params = new URLSearchParams(hash.slice(1));
    const token = params.get("token");
    if (!token) {
        return null;
    }
    const cleanUrl = `${locationLike.pathname || "/"}${locationLike.search || ""}`;
    if (typeof historyLike?.replaceState !== "function") {
        try {
            locationLike?.replace?.(cleanUrl);
        } catch {
            // Ignore navigation fallback errors; abort auto-login.
        }
        return null;
    }
    try {
        historyLike.replaceState(null, "", cleanUrl);
    } catch {
        try {
            locationLike?.replace?.(cleanUrl);
        } catch {
            // Ignore navigation fallback errors; abort auto-login.
        }
        return null;
    }
    return token;
}

/**
 * Bootstrap remote web authentication:
 * 1. Probe existing session via `fetchStatus()`. If already authenticated, skip `login`.
 * 2. Otherwise, if `hashToken` is present, silently exchange it via `login(hashToken)`.
 * 3. Never throw on login rejection and never echo or log `hashToken` in error messages.
 */
export async function bootstrapRemoteAuth({ hashToken, fetchStatus, login } = {}) {
    const status = await fetchStatus();
    if (status?.authenticated) {
        return { authenticated: true, status, errorMessage: null };
    }
    if (typeof hashToken === "string" && hashToken.length > 0) {
        try {
            await login(hashToken);
            return { authenticated: true, status, errorMessage: null };
        } catch (err) {
            const authFailedText = t("login.auth_failed");
            let errorMessage =
                typeof err?.message === "string" && err.message.trim().length > 0
                    ? err.message.trim()
                    : authFailedText;
            if (
                err?.status === 429 &&
                typeof err.retryAfter === "number" &&
                err.retryAfter > 0 &&
                !errorMessage.includes(String(err.retryAfter))
            ) {
                errorMessage = t("login.rate_limited_suffix", {
                    message: errorMessage.replace(/\.$/, ""),
                    sec: err.retryAfter,
                });
            }
            let encodedToken = "";
            try {
                encodedToken = encodeURIComponent(hashToken);
            } catch {
                encodedToken = "";
            }
            if (
                !authFailedText.includes(hashToken) &&
                (errorMessage.includes(hashToken) ||
                    (encodedToken.length > 0 && errorMessage.includes(encodedToken)))
            ) {
                errorMessage = authFailedText;
            }
            return { authenticated: false, status, errorMessage };
        }
    }
    return { authenticated: false, status, errorMessage: null };
}

/**
 * Resolve the localized login notice shown when the remote server broadcasts
 * `server_shutting_down` (`remote_disabled` vs `host_stopped`).
 */
export function resolveServerShutdownMessage(msg) {
    return msg?.reason === "remote_disabled"
        ? t("remote.disabled")
        : t("remote.server_stopped");
}

/**
 * Resolve the localized login notice shown on WebSocket auth loss, distinguishing
 * WS Close `1008` (password change / credential revocation) from normal session expiry.
 */
export function resolveAuthLostMessage(info) {
    return info?.code === 1008
        ? t("remote.credentials_revoked")
        : t("login.session_expired");
}

/**
 * Handle an incoming `server_shutting_down` control message by permanently stopping
 * auto-reconnect, clearing all local workspace/tab/terminal state, and returning
 * the localized notice for `#login-view`.
 */
export function handleServerShuttingDown(
    msg,
    { state, wsClient, terminalPane, onTeardown } = {},
) {
    const reasonText = resolveServerShutdownMessage(msg);
    if (typeof onTeardown === "function") {
        onTeardown(reasonText);
        return reasonText;
    }
    if (state && typeof state === "object") {
        Object.assign(state, createInitialViewState());
    }
    wsClient?.disconnect?.();
    terminalPane?.resetSessionState?.();
    return reasonText;
}

function parseHexRgb(value) {
    if (typeof value !== "string") {
        return null;
    }
    const trimmed = value.trim();
    if (/^#[0-9a-fA-F]{6}$/.test(trimmed)) {
        return {
            r: parseInt(trimmed.slice(1, 3), 16),
            g: parseInt(trimmed.slice(3, 5), 16),
            b: parseInt(trimmed.slice(5, 7), 16),
        };
    }
    if (/^#[0-9a-fA-F]{3}$/.test(trimmed)) {
        return {
            r: parseInt(trimmed[1] + trimmed[1], 16),
            g: parseInt(trimmed[2] + trimmed[2], 16),
            b: parseInt(trimmed[3] + trimmed[3], 16),
        };
    }
    return null;
}

function rgbToHex({ r, g, b }) {
    const clamp = (n) => Math.max(0, Math.min(255, Math.round(n)));
    return (
        "#" +
        clamp(r).toString(16).padStart(2, "0") +
        clamp(g).toString(16).padStart(2, "0") +
        clamp(b).toString(16).padStart(2, "0")
    );
}

function mixRgb(a, b, t) {
    const k = Math.max(0, Math.min(1, t));
    return {
        r: a.r + (b.r - a.r) * k,
        g: a.g + (b.g - a.g) * k,
        b: a.b + (b.b - a.b) * k,
    };
}

/**
 * Derive chrome CSS variables from a server `WebThemePayload` so `#login-view`
 * and `#app-view` visibly match the Dorat desktop client's Ghostty theme.
 */
export function deriveThemeCssVars(themePayload) {
    if (!themePayload || typeof themePayload !== "object") {
        return null;
    }
    const bgRgb = parseHexRgb(themePayload.background);
    if (!bgRgb) {
        return null;
    }
    const isDark =
        typeof themePayload.is_dark === "boolean"
            ? themePayload.is_dark
            : 0.2126 * bgRgb.r + 0.7152 * bgRgb.g + 0.0722 * bgRgb.b < 128;
    const fgRgb =
        parseHexRgb(themePayload.foreground) ||
        (isDark ? { r: 230, g: 237, b: 243 } : { r: 31, g: 35, b: 40 });
    const bg = rgbToHex(bgRgb);
    const fg = rgbToHex(fgRgb);
    const surfaceRgb = mixRgb(bgRgb, fgRgb, isDark ? 0.05 : 0.04);
    const surface2Rgb = mixRgb(bgRgb, fgRgb, isDark ? 0.1 : 0.08);
    const surfaceHoverRgb = mixRgb(bgRgb, fgRgb, isDark ? 0.15 : 0.12);
    const borderRgb = mixRgb(bgRgb, fgRgb, isDark ? 0.18 : 0.16);
    const textMutedRgb = mixRgb(fgRgb, bgRgb, isDark ? 0.38 : 0.36);
    const glowSeed =
        (Array.isArray(themePayload.palette) && parseHexRgb(themePayload.palette[4])) ||
        parseHexRgb(themePayload.cursor) ||
        fgRgb;
    const loginGlowRgb = mixRgb(bgRgb, glowSeed, isDark ? 0.16 : 0.1);

    const cssVars = {
        "--bg": bg,
        "--surface": rgbToHex(surfaceRgb),
        "--surface-2": rgbToHex(surface2Rgb),
        "--surface-hover": rgbToHex(surfaceHoverRgb),
        "--border": rgbToHex(borderRgb),
        "--text": fg,
        "--text-muted": rgbToHex(textMutedRgb),
        "--login-glow": rgbToHex(loginGlowRgb),
        "--restore-bg": `rgba(${Math.round(surface2Rgb.r)}, ${Math.round(surface2Rgb.g)}, ${Math.round(surface2Rgb.b)}, ${isDark ? "0.86" : "0.88"})`,
    };

    return {
        name: typeof themePayload.name === "string" ? themePayload.name : "",
        isDark,
        background: bg,
        foreground: fg,
        cssVars,
    };
}

/**
 * Apply a server `WebThemePayload` to the document root, theme-color meta tag,
 * and active xterm.js terminal pane.
 */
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

/**
 * Resolve a fetch URL and init options for either normal same-origin cookie mode
 * or fixed-URL bootstrap mode (`window.__DORAT_BOOTSTRAP__`).
 */
export function resolveBootstrapRequest(
    path,
    init = {},
    bootstrap = globalThis.__DORAT_BOOTSTRAP__,
    { apiBaseOverride = null, tokenOverride = null, isLogin = false } = {},
) {
    const boot = bootstrap && typeof bootstrap === "object" ? bootstrap : null;
    if (!boot) {
        return {
            url: path,
            init: {
                credentials: "same-origin",
                ...init,
            },
        };
    }

    const rawBase =
        typeof apiBaseOverride === "string" && apiBaseOverride.trim()
            ? apiBaseOverride
            : typeof boot.apiBase === "string"
              ? boot.apiBase
              : "";
    const trimmedBase = rawBase.trim().replace(/\/+$/, "");
    const resolvedUrl =
        trimmedBase && typeof path === "string" && path.startsWith("/")
            ? `${trimmedBase}${path}`
            : path;

    const rawToken =
        typeof tokenOverride === "string" && tokenOverride.length > 0
            ? tokenOverride
            : typeof boot.getSessionToken === "function"
              ? boot.getSessionToken()
              : boot.sessionToken;
    const token = typeof rawToken === "string" && rawToken.length > 0 ? rawToken : null;

    const headers = { ...(init?.headers || {}) };
    if (token && !Object.keys(headers).some((k) => k.toLowerCase() === "authorization")) {
        headers.Authorization = `Bearer ${token}`;
    }
    if (
        (isLogin || path === "/_remote/login") &&
        !Object.keys(headers).some((k) => k.toLowerCase() === "x-dorat-bootstrap")
    ) {
        headers["X-Dorat-Bootstrap"] = "1";
    }

    return {
        url: resolvedUrl,
        init: {
            ...init,
            credentials: "omit",
            headers,
        },
    };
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

    let currentThemeIsDark = true;
    let currentThemeBg = "#0d1117";
    let currentThemePayload = null;
    let activeBootstrapApiBase = null;
    let activeBootstrapSessionToken = null;

    function getBootstrap() {
        const winBoot = globalThis.__DORAT_BOOTSTRAP__;
        return winBoot && typeof winBoot === "object" ? winBoot : null;
    }

    function captureBootstrapToken(token) {
        const normalized = typeof token === "string" && token.length > 0 ? token : null;
        activeBootstrapSessionToken = normalized;
        const boot = getBootstrap();
        if (boot && typeof boot.setSessionToken === "function") {
            boot.setSessionToken(normalized);
        }
    }

    function clearBootstrapCredentials() {
        activeBootstrapSessionToken = null;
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
        return currentThemeIsDark;
    }

    function syncThemeColorMeta() {
        if (dom.themeColorMeta) {
            dom.themeColorMeta.content = currentThemeBg || (currentThemeIsDark ? "#0d1117" : "#ffffff");
        }
    }

    function applyThemeFromServer(themePayload) {
        const applied = applyServerTheme(themePayload, {
            doc: document,
            themeColorMeta: dom.themeColorMeta,
            terminalPane,
        });
        if (applied) {
            currentThemePayload = themePayload;
            currentThemeIsDark = applied.isDark;
            currentThemeBg = applied.background;
        }
        return applied;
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
        const req = resolveBootstrapRequest(
            "/_remote/status",
            { method: "GET", cache: "no-store" },
            getBootstrap(),
            {
                apiBaseOverride: activeBootstrapApiBase,
                tokenOverride: activeBootstrapSessionToken,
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
                apiBaseOverride: activeBootstrapApiBase,
                tokenOverride: activeBootstrapSessionToken,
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
                captureBootstrapToken(json.session_token);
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
                apiBaseOverride: activeBootstrapApiBase,
                tokenOverride: activeBootstrapSessionToken,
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

    async function copyToClipboard(text) {
        return copyTextToClipboard(text, {
            terminalMountEl: dom.terminalMount,
            onRestoreFocus: () => terminalPane?.focus?.(),
        });
    }

    // Local per-client view state
    const state = createInitialViewState();

    let wsClient = null;
    let terminalPane = null;
    let keypad = null;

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

    const notificationManager = createDesktopNotificationManager({
        getViewedTabId: () => state.viewedTabId,
        isDocumentHidden: () => Boolean(document.hidden),
        isWindowFocused: () => (typeof document.hasFocus === "function" ? document.hasFocus() : true),
        onSelectTab: (tabId) => selectTab(tabId),
        onFocusWindow: () => globalThis.focus?.(),
    });
    let wsConnectionGen = 0;

    function formatAttachmentErrorMessage(code, message) {
        if (code === "too_large") {
            const limitMb = Math.max(
                1,
                Math.round((state.maxAttachmentBytes || 10 * 1024 * 1024) / (1024 * 1024)),
            );
            return t("attachment.too_large", { limit: limitMb });
        }
        if (code === "unsupported_type") {
            return t("attachment.unsupported_type");
        }
        if (code === "server_unsupported") {
            return t("attachment.server_unsupported");
        }
        return t("attachment.upload_failed", { reason: message || code || "upload_failed" });
    }

    const attachmentTracker = createAttachmentBatchTracker({
        onComplete({ tabId, text }) {
            if (!text || tabId !== state.viewedTabId || isAnyModalOpen()) {
                return;
            }
            terminalPane?.paste(`${text} `);
            if (!globalThis.matchMedia?.("(pointer: coarse)")?.matches) {
                terminalPane?.focus();
            }
        },
        onError(err) {
            showErrorBanner(formatAttachmentErrorMessage(err?.code, err?.message));
        },
        onCancel({ reason }) {
            if (reason === "disconnected") {
                showErrorBanner(t("attachment.upload_cancelled"));
            }
        },
    });

    async function uploadImageFiles(files) {
        if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen() || !wsClient?.isConnected()) {
            return;
        }
        const list = Array.isArray(files) ? files.slice(0, MAX_DROP_BATCH_FILES) : [];
        if (list.length === 0) {
            return;
        }
        const maxBytes = Number(state.maxAttachmentBytes) || 0;
        if (maxBytes <= 0) {
            showErrorBanner(t("attachment.server_unsupported"));
            return;
        }

        const targetTabId = state.viewedTabId;
        const startConnGen = wsConnectionGen;
        const limitMb = Math.max(1, Math.round(maxBytes / (1024 * 1024)));
        const batchLimitMb = Math.max(1, Math.round(MAX_ATTACHMENT_BATCH_BYTES / (1024 * 1024)));
        const validItems = [];
        let batchBytes = 0;
        let firstValidationError = null;

        for (const file of list) {
            if (!file) {
                continue;
            }
            if (typeof file.size === "number" && file.size > maxBytes) {
                if (!firstValidationError) {
                    firstValidationError = t("attachment.too_large", { limit: limitMb });
                }
                continue;
            }
            let rawBytes;
            try {
                rawBytes = new Uint8Array(await file.arrayBuffer());
            } catch {
                if (!firstValidationError) {
                    firstValidationError = t("attachment.upload_failed", { reason: "read_failed" });
                }
                continue;
            }
            if (rawBytes.byteLength === 0) {
                if (!firstValidationError) {
                    firstValidationError = t("attachment.unsupported_type");
                }
                continue;
            }
            if (rawBytes.byteLength > maxBytes) {
                if (!firstValidationError) {
                    firstValidationError = t("attachment.too_large", { limit: limitMb });
                }
                continue;
            }
            const fmt = detectImageFormat(rawBytes);
            if (!fmt) {
                if (!firstValidationError) {
                    firstValidationError = t("attachment.unsupported_type");
                }
                continue;
            }
            if (batchBytes + rawBytes.byteLength > MAX_ATTACHMENT_BATCH_BYTES) {
                if (!firstValidationError) {
                    firstValidationError = t("attachment.too_large", { limit: batchLimitMb });
                }
                continue;
            }
            const rawName = typeof file.name === "string" && file.name.trim() ? file.name.trim() : "";
            const filenameHint = rawName || `clipboard.${fmt.ext}`;
            batchBytes += rawBytes.byteLength;
            validItems.push({ bytes: rawBytes, filenameHint });
        }

        if (validItems.length === 0) {
            if (firstValidationError && wsConnectionGen === startConnGen) {
                showErrorBanner(firstValidationError);
            }
            return;
        }

        // Bail if tab switched, modal opened, or disconnected/reconnected while reading blobs.
        if (
            wsConnectionGen !== startConnGen ||
            targetTabId !== state.viewedTabId ||
            isAnyModalOpen() ||
            !wsClient?.isConnected()
        ) {
            return;
        }
        if (firstValidationError) {
            showErrorBanner(firstValidationError);
        }

        const { requestIds } = attachmentTracker.createBatch(targetTabId, validItems.length);
        for (let i = 0; i < validItems.length; i += 1) {
            const reqId = requestIds[i];
            const item = validItems[i];
            const sent = wsClient.sendAttachmentUpload(
                reqId,
                targetTabId,
                item.filenameHint,
                item.bytes,
            );
            if (!sent) {
                attachmentTracker.handleFailed({
                    request_id: reqId,
                    tab_id: targetTabId,
                    code: "send_failed",
                    message: t("attachment.upload_cancelled"),
                });
            }
        }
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
            const workspacesLabel = t("topbar.workspaces");
            dom.wsPickerBtn.title = workspacesLabel;
            dom.wsPickerBtn.setAttribute("aria-label", workspacesLabel);
        }
        dom.wsPickerBtn.setAttribute("aria-expanded", state.popoverOpen ? "true" : "false");
        dom.wsPickerBtn.classList.toggle("is-open", state.popoverOpen);
    }

    function openWorkspacePopover() {
        closeContextMenu();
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

    function commitWorkspaceRename(workspaceId, nextName) {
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
        renderAllChrome();
    }

    function openWorkspaceRenameModal(ws) {
        if (!ws) {
            return;
        }
        closeWorkspacePopover();
        closeContextMenu();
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
        closeContextMenu();
        state.iconPickerWsId = ws.id;
        const iconMeta = resolveWorkspaceIcon(ws.icon);
        const wsLabel = formatWorkspaceLabel(ws, index);
        if (dom.wsIconModalTitle) {
            dom.wsIconModalTitle.textContent = t("workspace.choose_icon_for", { name: wsLabel });
        }
        const grid = buildIconGridElement(iconMeta.id, dom.wsIconModalCaption, (chosenId) => {
            updateWorkspaceIcon(ws.id, chosenId);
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
        closeContextMenu();
        state.noticeModal = { title, message };
        dom.noticeTitle.textContent = title || t("common.notice");
        dom.noticeMessage.textContent = message || "";
        dom.noticeModal.hidden = false;
        dom.noticeOkBtn.focus();
    }

    function closeNoticeModal() {
        state.noticeModal = null;
        dom.noticeModal.hidden = true;
    }

    function openConfirmDeleteModal(decision) {
        closeWorkspacePopover();
        closeContextMenu();
        state.confirmDeleteModalWsId = decision.workspaceId;
        dom.confirmDeleteTitle.textContent = decision.title;
        dom.confirmDeleteMessage.textContent = decision.message;
        dom.confirmDeleteModal.hidden = false;
        dom.confirmDeleteCancelBtn.focus();
    }

    function closeConfirmDeleteModal() {
        state.confirmDeleteModalWsId = null;
        dom.confirmDeleteModal.hidden = true;
    }

    function openConfirmCloseTabModal(tab, guard) {
        if (!tab || !guard || !dom.confirmCloseTabModal) {
            return;
        }
        closeWorkspacePopover();
        closeContextMenu();
        state.confirmCloseTabId = tab.id;
        const tabTitle = formatTabTitle(tab, 0);
        if (dom.confirmCloseTabTitle) {
            dom.confirmCloseTabTitle.textContent = t("tab.close_confirm_title");
        }
        if (dom.confirmCloseTabPrompt) {
            dom.confirmCloseTabPrompt.textContent = t("tab.close_confirm_prompt_active", {
                title: tabTitle,
            });
        }
        if (dom.confirmCloseTabDetails) {
            const detailItems = [];
            for (const line of [guard.rows.agent, guard.rows.program, guard.rows.directory]) {
                if (!line) {
                    continue;
                }
                const li = document.createElement("li");
                li.className = "close-guard-detail-row";
                li.textContent = line;
                detailItems.push(li);
            }
            dom.confirmCloseTabDetails.replaceChildren(...detailItems);
        }
        dom.confirmCloseTabModal.hidden = false;
        dom.confirmCloseTabConfirmBtn?.focus();
    }

    function closeConfirmCloseTabModal({ restoreFocus = false } = {}) {
        state.confirmCloseTabId = null;
        if (dom.confirmCloseTabModal) {
            dom.confirmCloseTabModal.hidden = true;
        }
        dom.confirmCloseTabDetails?.replaceChildren();
        if (restoreFocus && !globalThis.matchMedia?.("(pointer: coarse)")?.matches) {
            terminalPane?.focus();
        }
    }

    function requestCloseTab(tabId) {
        if (!tabId || !wsClient?.isConnected()) {
            return;
        }
        const tab = state.tabsById.get(tabId);
        const guard = describeCloseTabGuard(tab);
        if (!guard) {
            wsClient.sendControl({ type: "close_tab", tab_id: tabId });
            return;
        }
        openConfirmCloseTabModal(tab, guard);
    }

    function executeConfirmedCloseTab() {
        const tabId = state.confirmCloseTabId;
        closeConfirmCloseTabModal();
        if (!tabId || !wsClient?.isConnected()) {
            return;
        }
        wsClient.sendControl({ type: "close_tab", tab_id: tabId });
    }

    function reopenClosedTab() {
        if (!wsClient?.isConnected() || (Number(state.closedTabCount) || 0) <= 0) {
            return false;
        }
        const target = terminalPane?.computeLocalTarget() ?? {
            cols: 80,
            rows: 25,
            cell_w_px: 8,
            cell_h_px: 16,
        };
        return performReopenClosedTab(state, target, (msg) => wsClient.sendControl(msg));
    }

    function requestWorkspaceDelete(ws, index) {
        const decision = evaluateWorkspaceDelete(ws, index);
        if (!decision.allowed) {
            closeWorkspacePopover();
            openNoticeModal(decision.title, decision.message);
            return;
        }
        openConfirmDeleteModal(decision);
    }

    function confirmWorkspaceDelete() {
        const workspaceId = state.confirmDeleteModalWsId;
        closeConfirmDeleteModal();
        if (!workspaceId || !wsClient?.isConnected()) {
            return;
        }
        const ws = state.workspaces.find((w) => w.id === workspaceId);
        if (ws && Array.isArray(ws.tab_ids) && ws.tab_ids.length > 0) {
            const decision = evaluateWorkspaceDelete(ws, state.workspaces.indexOf(ws));
            openNoticeModal(decision.title, decision.message);
            return;
        }
        wsClient.sendControl({
            type: "delete_workspace",
            workspace_id: workspaceId,
        });
    }

    function renderSettingsModalContent() {
        const fontSize = terminalPane?.getFontSize?.() ?? DEFAULT_WEB_FONT_SIZE;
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
        closeContextMenu();
        state.settingsModalOpen = true;
        renderSettingsModalContent();
        dom.settingsModal.hidden = false;
        dom.settingsDoneBtn?.focus();
    }

    function closeSettingsModal() {
        state.settingsModalOpen = false;
        dom.settingsModal.hidden = true;
    }

    function openContextMenu(clientX, clientY, selectedText) {
        if (!selectedText || !dom.contextMenu) {
            return;
        }
        closeWorkspacePopover();
        closeContextMenu();
        state.contextMenu = { kind: "selection", selectedText };
        dom.contextMenu.hidden = false;

        const rect = dom.contextMenu.getBoundingClientRect?.() ?? { width: 176, height: 76 };
        const pos = computeContextMenuPosition(
            clientX,
            clientY,
            rect.width || 176,
            rect.height || 76,
            globalThis.innerWidth || 360,
            globalThis.innerHeight || 360,
        );
        dom.contextMenu.style.left = `${pos.left}px`;
        dom.contextMenu.style.top = `${pos.top}px`;
        dom.ctxCopyBtn?.focus();
    }

    function closeTabWorkspaceSubmenu() {
        if (state.contextMenu?.kind === "tab") {
            state.contextMenu.submenuOpen = false;
        }
        if (dom.tabContextSubmenu) {
            dom.tabContextSubmenu.hidden = true;
            dom.tabContextSubmenu.replaceChildren();
        }
        if (dom.tabCtxMoveBtn) {
            dom.tabCtxMoveBtn.classList.remove("is-submenu-open");
            dom.tabCtxMoveBtn.setAttribute("aria-expanded", "false");
        }
    }

    function openTabWorkspaceSubmenu({ focusFirst = false } = {}) {
        if (
            state.contextMenu?.kind !== "tab" ||
            !dom.tabContextMenu ||
            !dom.tabContextSubmenu ||
            !dom.tabCtxMoveBtn
        ) {
            return;
        }
        const { tabId, sourceWorkspaceId } = state.contextMenu;
        state.contextMenu.submenuOpen = true;
        dom.tabCtxMoveBtn.classList.add("is-submenu-open");
        dom.tabCtxMoveBtn.setAttribute("aria-expanded", "true");

        const fragment = document.createDocumentFragment();
        let firstEnabledBtn = null;
        for (let i = 0; i < state.workspaces.length; i++) {
            const ws = state.workspaces[i];
            const isCurrent = ws.id === sourceWorkspaceId;
            const wsLabel = formatWorkspaceLabel(ws, i);
            const iconMeta = resolveWorkspaceIcon(ws.icon);

            const btn = document.createElement("button");
            btn.type = "button";
            btn.className = "context-menu-item";
            btn.setAttribute("role", "menuitem");
            btn.disabled = isCurrent;

            const label = document.createElement("span");
            label.className = "context-menu-label";
            label.textContent = wsLabel;
            btn.append(createWorkspaceIconSvg(iconMeta.id, 16), label);

            if (isCurrent) {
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
                    closeContextMenu();
                    moveTabToWorkspace(tabId, ws.id);
                });
            }
            fragment.appendChild(btn);
        }

        dom.tabContextSubmenu.replaceChildren(fragment);
        dom.tabContextSubmenu.hidden = false;

        const parentRect = dom.tabContextMenu.getBoundingClientRect?.() ?? {
            left: 8,
            right: 184,
            top: 8,
        };
        const moveBtnRect = dom.tabCtxMoveBtn.getBoundingClientRect?.() ?? {
            top: parentRect.top,
        };
        const subRect = dom.tabContextSubmenu.getBoundingClientRect?.() ?? {
            width: 176,
            height: 80,
        };
        const pos = computeSubmenuPosition(
            parentRect,
            (moveBtnRect.top || parentRect.top) - 5,
            subRect.width || 176,
            subRect.height || 80,
            globalThis.innerWidth || 360,
            globalThis.innerHeight || 360,
        );
        dom.tabContextSubmenu.style.left = `${pos.left}px`;
        dom.tabContextSubmenu.style.top = `${pos.top}px`;

        if (focusFirst && firstEnabledBtn) {
            firstEnabledBtn.focus();
        }
    }

    function openTabContextMenu(tabId, clientX, clientY) {
        if (!tabId || !dom.tabContextMenu || !wsClient?.isConnected() || isAnyModalOpen()) {
            return;
        }
        const tab = state.tabsById.get(tabId);
        if (!tab) {
            return;
        }
        closeWorkspacePopover();
        closeContextMenu();
        state.contextMenu = {
            kind: "tab",
            tabId,
            sourceWorkspaceId: tab.workspace_id,
            submenuOpen: false,
        };
        dom.tabContextMenu.hidden = false;

        const rect = dom.tabContextMenu.getBoundingClientRect?.() ?? { width: 176, height: 110 };
        const pos = computeContextMenuPosition(
            clientX,
            clientY,
            rect.width || 176,
            rect.height || 110,
            globalThis.innerWidth || 360,
            globalThis.innerHeight || 360,
        );
        dom.tabContextMenu.style.left = `${pos.left}px`;
        dom.tabContextMenu.style.top = `${pos.top}px`;
        dom.tabCtxNewBtn?.focus();
    }

    function closeContextMenu() {
        if (
            !state.contextMenu &&
            (!dom.contextMenu || dom.contextMenu.hidden) &&
            (!dom.tabContextMenu || dom.tabContextMenu.hidden)
        ) {
            return;
        }
        closeTabWorkspaceSubmenu();
        state.contextMenu = null;
        if (dom.contextMenu) {
            dom.contextMenu.hidden = true;
        }
        if (dom.tabContextMenu) {
            dom.tabContextMenu.hidden = true;
        }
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
            const isActive = ws.id === state.viewedWorkspaceId;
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
                selectWorkspace(ws.id);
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
                tabCount > 0
                    ? t("workspace.close_tabs_before_delete")
                    : t("workspace.delete_action");
            deleteBtn.setAttribute("aria-label", t("workspace.delete_aria", { name: wsLabel }));
            deleteBtn.appendChild(createUiIconSvg("trash", 15));
            deleteBtn.disabled = !connected;
            deleteBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                requestWorkspaceDelete(ws, i);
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

    const {
        beginInlineTabRename,
        renderTabStrip,
        applyTabStatus,
        updateStatusIconFramesInPlace,
    } = createTabStripController({
        state,
        tabListEl: dom.tabList,
        newTabBtnEl: dom.newTabBtn,
        fitBtnEl: dom.fitBtn,
        isConnected: () => Boolean(wsClient?.isConnected()),
        onBeforeBeginRename: () => closeContextMenu(),
        onSelectTab: (tabId) => selectTab(tabId),
        onCloseTab: (tabId) => {
            requestCloseTab(tabId);
        },
        onRenameTab: (tabId, customTitle) => {
            wsClient?.sendControl({
                type: "rename_tab",
                tab_id: tabId,
                custom_title: customTitle,
            });
        },
        onTabContextMenu: (tabId, clientX, clientY) => {
            openTabContextMenu(tabId, clientX, clientY);
        },
        doc: document,
    });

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
        closeContextMenu();
        state.renamingTabId = null;
        state.renamingDraftValue = null;
        const prevTabId = state.viewedTabId;
        state.viewedWorkspaceId = ws.id;
        const tabIds = Array.isArray(ws.tab_ids) ? ws.tab_ids : [];
        const candidateTab =
            (ws.last_active_tab_id && tabIds.includes(ws.last_active_tab_id)
                ? ws.last_active_tab_id
                : tabIds[0]) ?? null;
        state.viewedTabId = candidateTab;
        if (prevTabId && prevTabId !== candidateTab) {
            attachmentTracker.cancelForTab(prevTabId, "tab_switched");
        }
        if (candidateTab) {
            const tab = state.tabsById.get(candidateTab);
            if (tab) {
                tab.attention = false;
            }
            notificationManager.withdrawForTab(candidateTab);
        }
        renderAllChrome();
        syncTerminalAttachment();
    }

    function selectTab(tabId) {
        const tab = state.tabsById.get(tabId);
        if (!tab) {
            return;
        }
        closeContextMenu();
        if (state.renamingTabId && state.renamingTabId !== tabId) {
            state.renamingTabId = null;
            state.renamingDraftValue = null;
        }
        const prevTabId = state.viewedTabId;
        if (prevTabId && prevTabId !== tabId) {
            attachmentTracker.cancelForTab(prevTabId, "tab_switched");
        }
        state.viewedWorkspaceId = tab.workspace_id;
        state.viewedTabId = tabId;
        tab.attention = false;
        notificationManager.withdrawForTab(tabId);
        renderAllChrome();
        syncTerminalAttachment();
        if (!globalThis.matchMedia?.("(pointer: coarse)")?.matches) {
            terminalPane?.focus();
        }
    }

    function handleStateSnapshot(msg) {
        const prevRenameWsId = state.renameModalWsId;
        const prevDeleteWsId = state.confirmDeleteModalWsId;
        const prevCloseTabId = state.confirmCloseTabId;
        const prevViewedTabId = state.viewedTabId;

        reconcileStateSnapshot(state, msg);

        for (const tab of state.tabsById.values()) {
            if (resolveTabStatusIcon(tab) !== "none") {
                ensureStatusIconSpriteLoaded().catch(() => {});
                break;
            }
        }

        for (const notifTabId of notificationManager.getActiveTabIds()) {
            if (!state.tabsById.has(notifTabId)) {
                notificationManager.withdrawForTab(notifTabId);
            }
        }
        if (prevViewedTabId && prevViewedTabId !== state.viewedTabId) {
            attachmentTracker.cancelForTab(prevViewedTabId, "tab_switched");
        }

        if (prevRenameWsId && !state.renameModalWsId) {
            closeWorkspaceRenameModal();
        }
        if (prevDeleteWsId && !state.confirmDeleteModalWsId) {
            closeConfirmDeleteModal();
        }
        if (prevCloseTabId && !state.confirmCloseTabId) {
            closeConfirmCloseTabModal();
        }
        if (state.contextMenu?.kind === "tab") {
            const viewedWs = getViewedWorkspace();
            const viewedTabIds = Array.isArray(viewedWs?.tab_ids) ? viewedWs.tab_ids : [];
            if (!viewedTabIds.includes(state.contextMenu.tabId)) {
                closeContextMenu();
            } else if (state.contextMenu.submenuOpen) {
                openTabWorkspaceSubmenu();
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
                state.searchUrlTemplate = resolveWelcomeSearchTemplate(msg);
                state.serverOs =
                    typeof msg.server_os === "string" && msg.server_os.trim()
                        ? msg.server_os.trim()
                        : null;
                state.maxAttachmentBytes =
                    Number.isInteger(msg.max_attachment_bytes) && msg.max_attachment_bytes > 0
                        ? msg.max_attachment_bytes
                        : 0;
                state.serverInfo = {
                    serverVersion: msg.server_version ?? "",
                    vtBuildId: msg.vt_build_id ?? "",
                    serverPid: msg.server_pid ?? null,
                };
                if (msg.theme) {
                    applyThemeFromServer(msg.theme);
                }
                terminalPane?.handleServerWelcome(msg);
                state.pendingReconnectAttach = Boolean(isReconnect);
                if (!isReconnect) {
                    state.attachedTabId = null;
                }
                if (state.settingsModalOpen) {
                    renderSettingsModalContent();
                }
                break;
            }
            case "theme_changed": {
                if (msg.theme) {
                    applyThemeFromServer(msg.theme);
                }
                break;
            }
            case "config_updated": {
                if (msg.theme) {
                    applyThemeFromServer(msg.theme);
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
                if (!msg.attention && msg.tab_id) {
                    notificationManager.withdrawForTab(msg.tab_id);
                }
                break;
            }
            case "tab_status": {
                const res = applyTabStatus(msg);
                if (res.changed && res.resolvedStatus !== "none") {
                    ensureStatusIconSpriteLoaded().catch(() => {});
                }
                if (
                    msg.tab_id &&
                    res.resolvedStatus !== "blocked" &&
                    res.resolvedStatus !== "done" &&
                    res.resolvedStatus !== "error"
                ) {
                    notificationManager.withdrawForTab(msg.tab_id);
                }
                break;
            }
            case "desktop_notification": {
                const tab = state.tabsById.get(msg.tab_id);
                const isForegroundWindow =
                    !document.hidden &&
                    (typeof document.hasFocus !== "function" || document.hasFocus());
                if (tab && (msg.tab_id !== state.viewedTabId || !isForegroundWindow)) {
                    tab.attention = true;
                    renderTabStrip();
                }
                notificationManager.deliver(msg);
                break;
            }
            case "tab_reopened": {
                state.closedTabCount =
                    typeof msg.closed_tab_count === "number" && msg.closed_tab_count >= 0
                        ? Math.floor(msg.closed_tab_count)
                        : Math.max(0, (Number(state.closedTabCount) || 0) - 1);
                if (msg.tab_id && state.tabsById.has(msg.tab_id)) {
                    state.pendingReopenedTabId = null;
                    state.pendingReopenedWorkspaceId = null;
                    selectTab(msg.tab_id);
                } else if (msg.tab_id) {
                    state.pendingReopenedTabId = msg.tab_id;
                    state.pendingReopenedWorkspaceId = msg.workspace_id ?? null;
                    renderReopenTabButton();
                } else {
                    renderReopenTabButton();
                }
                break;
            }
            case "attachment_uploaded": {
                attachmentTracker.handleUploaded(msg);
                break;
            }
            case "attachment_upload_failed": {
                attachmentTracker.handleFailed(msg);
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
            case "server_shutting_down": {
                handleServerShuttingDown(msg, {
                    onTeardown: (reasonText) => teardownSession(reasonText),
                });
                break;
            }
            case "error": {
                if (msg.code === "workspace_not_empty") {
                    openNoticeModal(
                        t("workspace.cannot_delete_title"),
                        msg.message || t("workspace.cannot_delete_fallback"),
                    );
                } else {
                    showErrorBanner(msg.message || msg.code || t("error.server_error"));
                }
                break;
            }
            default:
                break;
        }
    }

    function createTabInWorkspace(workspaceId, explicitSourceTabId = null) {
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
        performCreateTabFromSource(
            state,
            workspaceId,
            explicitSourceTabId,
            target,
            (msg) => wsClient.sendControl(msg),
        );
    }

    function moveTabToWorkspace(tabId, targetWorkspaceId) {
        if (!tabId || !targetWorkspaceId || !wsClient?.isConnected()) {
            return;
        }
        performMoveTabToWorkspace(state, tabId, targetWorkspaceId, (msg) =>
            wsClient.sendControl(msg),
        );
    }

    function createWorkspace(name, iconId) {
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
        const chosenIcon =
            typeof iconId === "string" && iconId.trim()
                ? resolveWorkspaceIcon(iconId).id
                : pickRandomWorkspaceIconId(state.workspaces.map((w) => w.icon));
        wsClient.sendControl({
            type: "create_workspace",
            name: trimmed || null,
            color: WORKSPACE_COLORS[0],
            icon: chosenIcon,
            cwd: null,
            cols: target.cols,
            rows: target.rows,
            cell_w_px: target.cell_w_px,
            cell_h_px: target.cell_h_px,
        });
    }

    function openWorkspaceModal({ reopenPopover = false } = {}) {
        closeWorkspacePopover();
        closeContextMenu();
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
        closeContextMenu();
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

    function startSession() {
        if (state.sessionActive) {
            return;
        }
        state.sessionActive = true;
        state.hasReceivedInitialSnapshot = false;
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
                getSessionToken: () => {
                    if (activeBootstrapSessionToken) {
                        return activeBootstrapSessionToken;
                    }
                    const boot = getBootstrap();
                    if (typeof boot?.getSessionToken === "function") {
                        return boot.getSessionToken() || null;
                    }
                    return boot?.sessionToken || null;
                },
                onEndpointChange({ apiBase, sessionToken }) {
                    if (typeof apiBase === "string" && apiBase.trim()) {
                        activeBootstrapApiBase = apiBase.trim().replace(/\/+$/, "");
                    }
                    if (typeof sessionToken === "string" && sessionToken.length > 0) {
                        activeBootstrapSessionToken = sessionToken;
                    }
                },
                checkAuth: async () => {
                    const res = await fetchRemoteStatus();
                    return res.authenticated;
                },
                onStatusChange(status) {
                    updateWsStatusDot(status);
                    if (status === "disconnected" || status === "reconnecting") {
                        wsConnectionGen += 1;
                        attachmentTracker.cancelAll("disconnected");
                    } else if (status === "connected") {
                        wsConnectionGen += 1;
                    }
                    renderTabStrip();
                    renderReopenTabButton();
                    renderWorkspacePopover();
                    if (state.settingsModalOpen) {
                        renderSettingsModalContent();
                    }
                },
                onControl(msg, meta) {
                    handleServerControl(msg, meta);
                },
                onFrame(frame) {
                    terminalPane?.handleWireFrame(frame);
                },
                onAuthLost(info) {
                    clearBootstrapCredentials();
                    teardownSession(resolveAuthLostMessage(info));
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
            if (currentThemePayload) {
                terminalPane.setServerTheme(currentThemePayload);
            }
        }

        wsClient.connect();
    }

    function teardownSession(loginError = "") {
        const fresh = createInitialViewState();
        Object.assign(state, fresh);

        wsConnectionGen += 1;
        attachmentTracker.cancelAll("teardown");
        notificationManager.withdrawAll();
        clearBootstrapCredentials();
        wsClient?.disconnect();
        terminalPane?.resetSessionState();
        closeContextMenu();
        closeWorkspacePopover();
        closeWorkspaceModal();
        closeWorkspaceRenameModal();
        closeWorkspaceIconModal();
        closeConfirmDeleteModal();
        closeConfirmCloseTabModal();
        closeNoticeModal();
        closeSettingsModal();
        closePasteModal();
        showErrorBanner("");
        dom.exitBanner.hidden = true;
        if (dom.loginPassword) {
            dom.loginPassword.value = "";
        }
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
                closeContextMenu();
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

    dom.newTabBtn.addEventListener("click", () => {
        if (state.viewedWorkspaceId) {
            createTabInWorkspace(state.viewedWorkspaceId);
        } else {
            openWorkspaceModal();
        }
    });

    dom.reopenTabBtn?.addEventListener("click", () => {
        reopenClosedTab();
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
        if (state.settingsModalOpen) renderSettingsModalContent();
    });

    dom.fontIncBtn.addEventListener("click", () => {
        if (!terminalPane) return;
        terminalPane.setFontSize(terminalPane.getFontSize() + 1);
        if (state.settingsModalOpen) renderSettingsModalContent();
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
        if (state.contextMenu) {
            closeContextMenu();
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
            openContextMenu(e.clientX, e.clientY, selectedText);
        } else {
            closeContextMenu();
        }
    });

    // Track 3: Capture-phase clipboard image paste on #terminal-stage.
    // Normal plain-text paste passes straight through to xterm.js untouched.
    dom.terminalStage.addEventListener(
        "paste",
        (e) => {
            if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen()) {
                return;
            }
            const imageFiles = extractClipboardImageFiles(e.clipboardData);
            if (imageFiles.length === 0) {
                return;
            }
            e.preventDefault();
            e.stopPropagation();
            void uploadImageFiles(imageFiles);
        },
        true,
    );

    // Track 3: Drag-and-drop image upload & plain text drop on #terminal-stage.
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
        if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen()) {
            return;
        }
        e.preventDefault();
        dragEnterDepth += 1;
        setDropActive(true);
    });

    dom.terminalStage.addEventListener("dragover", (e) => {
        if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen()) {
            return;
        }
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
        if (!state.sessionActive || !state.viewedTabId || isAnyModalOpen()) {
            return;
        }
        const files = e.dataTransfer?.files ? Array.from(e.dataTransfer.files) : [];
        if (files.length > 0) {
            void uploadImageFiles(files);
            return;
        }
        const plainText = e.dataTransfer?.getData?.("text/plain") || "";
        if (plainText) {
            terminalPane?.paste(plainText);
            if (!globalThis.matchMedia?.("(pointer: coarse)")?.matches) {
                terminalPane?.focus();
            }
        }
    });

    dom.ctxCopyBtn?.addEventListener("click", async (e) => {
        e.stopPropagation();
        const text = state.contextMenu?.selectedText || "";
        closeContextMenu();
        await copyToClipboard(text);
        terminalPane?.focus();
    });

    dom.ctxSearchBtn?.addEventListener("click", (e) => {
        e.stopPropagation();
        const text = state.contextMenu?.selectedText || "";
        closeContextMenu();
        const res = openExternalSearchUrl(state.searchUrlTemplate, text);
        if (!res.ok) {
            openNoticeModal(
                t("search.unavailable_title"),
                t("search.unavailable_desc"),
            );
        } else {
            terminalPane?.focus();
        }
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
            closeContextMenu();
            terminalPane?.focus();
        }
    });

    dom.tabCtxNewBtn?.addEventListener("pointerenter", () => {
        if (state.contextMenu?.kind === "tab" && state.contextMenu.submenuOpen) {
            closeTabWorkspaceSubmenu();
        }
    });

    dom.tabCtxRenameBtn?.addEventListener("pointerenter", () => {
        if (state.contextMenu?.kind === "tab" && state.contextMenu.submenuOpen) {
            closeTabWorkspaceSubmenu();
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
        closeContextMenu();
        if (ctx?.sourceWorkspaceId) {
            createTabInWorkspace(ctx.sourceWorkspaceId, ctx.tabId);
        }
    });

    dom.tabCtxRenameBtn?.addEventListener("click", (e) => {
        e.stopPropagation();
        const ctx = state.contextMenu?.kind === "tab" ? state.contextMenu : null;
        closeContextMenu();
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
        if (state.contextMenu?.kind !== "tab") {
            return;
        }
        const inSubmenu = Boolean(dom.tabContextSubmenu?.contains(document.activeElement));
        if (e.key === "Escape") {
            e.preventDefault();
            closeContextMenu();
            terminalPane?.focus();
            return;
        }
        if (inSubmenu) {
            if (e.key === "ArrowLeft") {
                e.preventDefault();
                closeTabWorkspaceSubmenu();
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
                closeTabWorkspaceSubmenu();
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
        createWorkspace(name, iconId);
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
            commitWorkspaceRename(wsId, nextName);
        }
    });

    dom.wsRenameCancelBtn.addEventListener("click", () => {
        closeWorkspaceRenameModal();
    });

    dom.wsRenameModal.addEventListener("click", (e) => {
        if (e.target === dom.wsRenameModal) {
            closeWorkspaceRenameModal();
        }
    });

    dom.confirmDeleteCancelBtn.addEventListener("click", () => {
        closeConfirmDeleteModal();
    });

    dom.confirmDeleteConfirmBtn.addEventListener("click", () => {
        confirmWorkspaceDelete();
    });

    dom.confirmCloseTabCancelBtn?.addEventListener("click", () => {
        closeConfirmCloseTabModal({ restoreFocus: true });
    });

    dom.confirmCloseTabConfirmBtn?.addEventListener("click", () => {
        executeConfirmedCloseTab();
    });

    dom.confirmCloseTabModal?.addEventListener("click", (e) => {
        if (e.target === dom.confirmCloseTabModal) {
            closeConfirmCloseTabModal({ restoreFocus: true });
        }
    });

    dom.noticeOkBtn.addEventListener("click", () => {
        closeNoticeModal();
    });

    dom.noticeModal.addEventListener("click", (e) => {
        if (e.target === dom.noticeModal) {
            closeNoticeModal();
        }
    });

    dom.settingsCloseBtn?.addEventListener("click", () => {
        closeSettingsModal();
    });

    dom.settingsDoneBtn?.addEventListener("click", () => {
        closeSettingsModal();
    });

    dom.settingsFontDecBtn?.addEventListener("click", () => {
        if (!terminalPane) return;
        terminalPane.setFontSize(terminalPane.getFontSize() - 1);
        renderSettingsModalContent();
    });

    dom.settingsFontIncBtn?.addEventListener("click", () => {
        if (!terminalPane) return;
        terminalPane.setFontSize(terminalPane.getFontSize() + 1);
        renderSettingsModalContent();
    });

    dom.settingsFontResetBtn?.addEventListener("click", () => {
        if (!terminalPane) return;
        terminalPane.setFontSize(DEFAULT_WEB_FONT_SIZE);
        renderSettingsModalContent();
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

    dom.pasteCancelBtn.addEventListener("click", () => {
        closePasteModal();
    });

    dom.pasteModal.addEventListener("click", (e) => {
        if (e.target === dom.pasteModal) {
            closePasteModal();
        }
    });

    dom.wsIconModalCancelBtn?.addEventListener("click", () => {
        closeWorkspaceIconModal();
    });

    dom.wsIconModal?.addEventListener("click", (e) => {
        if (e.target === dom.wsIconModal) {
            closeWorkspaceIconModal();
        }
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
            executeConfirmedCloseTab();
            return;
        }
        if (e.key === "Escape") {
            if (state.contextMenu) {
                closeContextMenu();
                terminalPane?.focus();
            } else if (!dom.noticeModal.hidden) {
                closeNoticeModal();
            } else if (dom.confirmCloseTabModal && !dom.confirmCloseTabModal.hidden) {
                closeConfirmCloseTabModal({ restoreFocus: true });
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
            if (reopenClosedTab()) {
                e.preventDefault();
                e.stopPropagation();
            }
        }
    });

    document.addEventListener("visibilitychange", () => {
        const focused = typeof document.hasFocus !== "function" || document.hasFocus();
        if (!document.hidden && focused && state.viewedTabId) {
            notificationManager.withdrawForTab(state.viewedTabId);
        }
    });

    globalThis.addEventListener("focus", () => {
        if (state.viewedTabId) {
            notificationManager.withdrawForTab(state.viewedTabId);
        }
    });

    globalThis.addEventListener("resize", () => {
        syncViewportHeight();
        closeContextMenu();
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

    // Boot: preload inline SVG sprites (workspace + UI icons) and probe auth via GET /_remote/status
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
