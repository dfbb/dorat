import { t } from "./i18n.js";
import {
    DEFAULT_WORKSPACE_ICON_ID,
    normalizeTabAgentStatus,
    statusStepMs,
    resolveWorkspaceIcon,
    pickRandomWorkspaceIconId,
} from "./icons.js";

const DEFAULT_SEARCH_URL_TEMPLATE = "https://www.google.com/search?q={query}";
const MAX_SEARCH_QUERY_BYTES = 2048;
export const MAX_DROP_BATCH_FILES = 16;
const MAX_ATTACHMENT_BATCH_BYTES = 64 * 1024 * 1024;
const IMAGE_EXT_RE = /\.(?:png|jpe?g|webp|gif)$/i;
const utf8Encoder = new TextEncoder();
const WORKSPACE_COLORS = Object.freeze([
    "#89b4fa",
    "#a6e3a1",
    "#f9e2af",
    "#f38ba8",
    "#cba6f7",
    "#94e2d5",
    "#fab387",
]);
const DEFAULT_WEB_FONT_SIZE = 14;
const MIN_WEB_FONT_SIZE = 10;
const MAX_WEB_FONT_SIZE = 32;
const TASK_STATE_SET = new Set(["working", "blocked", "done", "error"]);
const UNICODE_CTRL_OR_WS_RE = /[\p{Cc}\p{White_Space}]/u;
const FORBIDDEN_HOST_CHARS_RE = /[\[\]\\%<>"`^|]/;
const LEADING_SPINNER_GLYPH_RE =
    /^(?:[\u2800-\u28FF\u25D0-\u25D3✳✻✦✧✴✸✺✽✶✢✣✤✥][\uFE0E\uFE0F]*)\s+/u;
const LEADING_STATUS_OR_EMOJI_PREFIX_RE =
    /^(?:[●○◉◎◌◍✓✔✗✘⚠⏳⌛⚡\u{1F300}-\u{1FAFF}\u{2600}-\u{27BF}][\uFE0E\uFE0F]*)\s+/u;

function clampFontSize(value) {
    const num = Number(value);
    if (!Number.isFinite(num)) {
        return DEFAULT_WEB_FONT_SIZE;
    }
    return Math.max(MIN_WEB_FONT_SIZE, Math.min(MAX_WEB_FONT_SIZE, Math.round(num)));
}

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
    if (
        bytes.byteLength >= 8 &&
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

function mixRgb(a, b, factor) {
    const k = Math.max(0, Math.min(1, factor));
    return {
        r: a.r + (b.r - a.r) * k,
        g: a.g + (b.g - a.g) * k,
        b: a.b + (b.b - a.b) * k,
    };
}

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

function resolveWelcomeSearchTemplate(welcomeMsg) {
    const raw = welcomeMsg?.search_url_template;
    if (typeof raw === "string" && raw.trim().length > 0) {
        return raw.trim();
    }
    return DEFAULT_SEARCH_URL_TEMPLATE;
}

function formatWorkspaceLabel(ws) {
    if (ws?.name && ws.name.trim()) {
        return ws.name.trim();
    }
    return "Workspace";
}

export function sanitizeTabDisplayTitle(raw, stripLeadingEmoji = false) {
    let cur = typeof raw === "string" ? raw.trim() : "";
    if (!cur) {
        return "";
    }
    while (true) {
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

function normalizeTaskState(raw) {
    if (typeof raw === "string") {
        const normalized = raw.trim().toLowerCase();
        if (TASK_STATE_SET.has(normalized)) {
            return normalized;
        }
    }
    return "none";
}

function resolveTabStatusIcon(tab) {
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

function formatTabTitle(tab, index = 0) {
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

function normalizeTabCustomTitle(rawTitle) {
    if (typeof rawTitle !== "string") {
        return null;
    }
    const trimmed = rawTitle.trim();
    return trimmed.length > 0 ? trimmed : null;
}

function describeCloseTabGuard(tab) {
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

function evaluateWorkspaceDelete(ws, index = 0) {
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

function isValidStrictPort(portStr) {
    if (!/^[0-9]{1,5}$/.test(portStr)) {
        return false;
    }
    const port = Number(portStr);
    return port >= 1 && port <= 65535;
}

function hasValidPunycodeLabels(host) {
    for (const label of host.split(".")) {
        if (/^xn--/i.test(label)) {
            const suffix = label.slice(4);
            if (
                !suffix ||
                suffix.startsWith("-") ||
                suffix.endsWith("-") ||
                !/^[a-zA-Z0-9-]+$/.test(suffix)
            ) {
                return false;
            }
        }
    }
    return true;
}

function isNumericOrHexLabel(label) {
    return /^(?:[0-9]+|0[xX][0-9a-fA-F]*)$/.test(label);
}

function isStrictIpv4(host) {
    const parts = host.split(".");
    if (parts.length !== 4) {
        return false;
    }
    return parts.every((part) => /^(?:0|[1-9][0-9]{0,2})$/.test(part) && Number(part) <= 255);
}

function isValidAuthority(authority) {
    if (!authority || /[@{}]/.test(authority)) {
        return false;
    }
    if (authority.startsWith("[")) {
        const closeIdx = authority.indexOf("]");
        if (closeIdx === -1) {
            return false;
        }
        const ipv6Raw = authority.slice(1, closeIdx);
        if (!ipv6Raw || !/^[0-9a-fA-F:.]+$/.test(ipv6Raw)) {
            return false;
        }
        const after = authority.slice(closeIdx + 1);
        if (after.length > 0 && (!after.startsWith(":") || !isValidStrictPort(after.slice(1)))) {
            return false;
        }
        try {
            const parsed = new URL(`http://[${ipv6Raw}]/`);
            return parsed.hostname.startsWith("[") && parsed.hostname.endsWith("]");
        } catch {
            return false;
        }
    }
    const colonCount = (authority.match(/:/g) || []).length;
    if (colonCount > 1) {
        return false;
    }
    let host = authority;
    if (colonCount === 1) {
        const sep = authority.indexOf(":");
        host = authority.slice(0, sep);
        if (!isValidStrictPort(authority.slice(sep + 1))) {
            return false;
        }
    }
    if (!host || FORBIDDEN_HOST_CHARS_RE.test(host) || !hasValidPunycodeLabels(host)) {
        return false;
    }
    const stripped = host.endsWith(".") ? host.slice(0, -1) : host;
    const parts = stripped.split(".");
    let lastLabel = "";
    for (let i = parts.length - 1; i >= 0; i -= 1) {
        if (parts[i]) {
            lastLabel = parts[i];
            break;
        }
    }
    if (isNumericOrHexLabel(lastLabel) && !isStrictIpv4(host)) {
        return false;
    }
    return true;
}

export function isValidSearchUrlTemplate(template) {
    if (typeof template !== "string") {
        return false;
    }
    const trimmed = template.trim();
    if (!trimmed || !trimmed.includes("{query}")) {
        return false;
    }
    if (UNICODE_CTRL_OR_WS_RE.test(trimmed)) {
        return false;
    }
    const schemeSep = trimmed.indexOf("://");
    if (schemeSep === -1) {
        return false;
    }
    const scheme = trimmed.slice(0, schemeSep).toLowerCase();
    if (scheme !== "http" && scheme !== "https") {
        return false;
    }
    const rest = trimmed.slice(schemeSep + 3);
    const authority = rest.split(/[/?#\\]/, 1)[0];
    if (!isValidAuthority(authority)) {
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

function normalizeSearchQuery(query, maxBytes = MAX_SEARCH_QUERY_BYTES) {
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

function encodeRfc3986(input) {
    return encodeURIComponent(String(input)).replace(
        /[!'()*]/g,
        (ch) => `%${ch.charCodeAt(0).toString(16).toUpperCase()}`,
    );
}

function buildSearchUrl(template, query) {
    if (!isValidSearchUrlTemplate(template)) {
        return null;
    }
    const normalized = normalizeSearchQuery(query);
    if (!normalized) {
        return null;
    }
    const url = template.trim().replaceAll("{query}", encodeRfc3986(normalized));
    if (UNICODE_CTRL_OR_WS_RE.test(url)) {
        return null;
    }
    try {
        const parsed = new URL(url);
        if ((parsed.protocol !== "http:" && parsed.protocol !== "https:") || !parsed.hostname) {
            return null;
        }
        return url;
    } catch {
        return null;
    }
}

function extractClipboardImageFiles(clipboardData) {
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

function computeContextMenuPosition(clientX, clientY, menuW, menuH, viewW, viewH, margin = 8) {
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

function computeSubmenuPosition(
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

function computeActiveStatusAnimIntervalMs(targetState) {
    const ws = targetState.workspaces.find((w) => w.id === targetState.viewedWorkspaceId) ?? null;
    const tabIds = Array.isArray(ws?.tab_ids) ? ws.tab_ids : [];
    let hasIdle = false;
    for (const tabId of tabIds) {
        const tab = targetState.tabsById.get(tabId);
        const step = statusStepMs(tab?.statusIcon ?? resolveTabStatusIcon(tab));
        if (step === 125) {
            return 125;
        }
        if (step === 250) {
            hasIdle = true;
        }
    }
    return hasIdle ? 250 : null;
}

function refreshTabDerived(tab, index = 0) {
    if (!tab) {
        return;
    }
    tab.statusIcon = resolveTabStatusIcon(tab);
    tab.displayTitle = formatTabTitle(tab, index);
}

function refreshAllDerived(state) {
    const tabIndexById = new Map();
    for (const ws of state.workspaces) {
        ws.displayLabel = formatWorkspaceLabel(ws);
        const ids = Array.isArray(ws.tab_ids) ? ws.tab_ids : [];
        for (let i = 0; i < ids.length; i += 1) {
            tabIndexById.set(ids[i], i);
        }
    }
    for (const [tabId, tab] of state.tabsById.entries()) {
        refreshTabDerived(tab, tabIndexById.get(tabId) ?? 0);
    }
    state.statusAnimIntervalMs = computeActiveStatusAnimIntervalMs(state);
}

function createInitialState(fontSize = DEFAULT_WEB_FONT_SIZE) {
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
        fontSize: clampFontSize(fontSize),
        theme: null,
        themePayload: null,
        bootstrapApiBase: null,
        bootstrapSessionToken: null,
        connGen: 0,
        statusAnimIntervalMs: null,
        notificationSlots: new Map(),
    };
}

export function createWindowView(init = {}) {
    const state = createInitialState(init.fontSize);
    let nextBatchId = 1;
    let nextRequestId = 1;
    const attachmentBatches = new Map();
    const requestToSlot = new Map();

    function getViewedWorkspace() {
        return state.workspaces.find((w) => w.id === state.viewedWorkspaceId) ?? null;
    }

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

    function createAttachmentBatch(tabId, slotCount) {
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
        attachmentBatches.set(batchId, {
            batchId,
            tabId,
            requestIds,
            results: new Array(count).fill(null),
            settledCount: 0,
            firstError: null,
        });
        return { batchId, requestIds };
    }

    function finalizeAttachmentBatch(batch, meta, effects) {
        if (batch.settledCount < batch.requestIds.length) {
            return;
        }
        attachmentBatches.delete(batch.batchId);
        for (const reqId of batch.requestIds) {
            requestToSlot.delete(reqId);
        }
        const escapedPaths = [];
        for (const entry of batch.results) {
            if (entry && entry.ok && entry.escapedPath) {
                escapedPaths.push(entry.escapedPath);
            }
        }
        if (escapedPaths.length > 0 && batch.tabId === state.viewedTabId && !meta?.isModalOpen) {
            effects.push({
                type: "paste_terminal",
                text: `${escapedPaths.join(" ")} `,
                focusIfDesktop: true,
            });
        }
        if (batch.firstError) {
            effects.push({
                type: "show_error_banner",
                message: formatAttachmentErrorMessage(batch.firstError.code, batch.firstError.message),
            });
        }
    }

    function cancelAttachmentBatches(predicate, reason, effects) {
        let cancelledCount = 0;
        for (const [batchId, batch] of Array.from(attachmentBatches.entries())) {
            if (!predicate(batch)) {
                continue;
            }
            attachmentBatches.delete(batchId);
            for (const reqId of batch.requestIds) {
                requestToSlot.delete(reqId);
            }
            cancelledCount += 1;
        }
        if (cancelledCount > 0 && reason === "disconnected") {
            effects.push({ type: "show_error_banner", message: t("attachment.upload_cancelled") });
        }
    }

    function handleAttachmentUploaded(msg, meta, effects) {
        const reqId = msg?.request_id;
        const slot = requestToSlot.get(reqId);
        if (!slot) {
            return;
        }
        requestToSlot.delete(reqId);
        const batch = attachmentBatches.get(slot.batchId);
        if (!batch) {
            return;
        }
        const escapedPath = typeof msg?.escaped_path === "string" ? msg.escaped_path.trim() : "";
        if (escapedPath) {
            batch.results[slot.slotIndex] = { ok: true, escapedPath };
        } else {
            batch.results[slot.slotIndex] = { ok: false };
            if (!batch.firstError) {
                batch.firstError = { code: "invalid_response", message: "" };
            }
        }
        batch.settledCount += 1;
        finalizeAttachmentBatch(batch, meta, effects);
    }

    function handleAttachmentFailed(msg, meta, effects) {
        const reqId = msg?.request_id;
        const slot = requestToSlot.get(reqId);
        if (!slot) {
            return;
        }
        requestToSlot.delete(reqId);
        const batch = attachmentBatches.get(slot.batchId);
        if (!batch) {
            return;
        }
        batch.results[slot.slotIndex] = { ok: false };
        if (!batch.firstError) {
            batch.firstError = {
                code: typeof msg?.code === "string" ? msg.code : "upload_failed",
                message: typeof msg?.message === "string" ? msg.message : "",
            };
        }
        batch.settledCount += 1;
        finalizeAttachmentBatch(batch, meta, effects);
    }

    function buildSubmenuItems(sourceWorkspaceId) {
        return state.workspaces.map((ws) => ({
            workspaceId: ws.id,
            label: ws.displayLabel ?? formatWorkspaceLabel(ws),
            iconId: resolveWorkspaceIcon(ws.icon).id,
            isCurrent: ws.id === sourceWorkspaceId,
        }));
    }

    function withdrawNotificationsForTab(tabId, effects) {
        if (!tabId) {
            return;
        }
        const slotKeys = [];
        for (const [slotKey, entry] of Array.from(state.notificationSlots.entries())) {
            if (entry.tabId === tabId || slotKey === tabId) {
                state.notificationSlots.delete(slotKey);
                slotKeys.push(slotKey);
            }
        }
        if (slotKeys.length > 0) {
            effects.push({ type: "withdraw_notifications", tabId, slotKeys });
        }
    }

    function teardown(reason, effects) {
        const preservedFontSize = state.fontSize;
        const nextConnGen = state.connGen + 1;
        Object.assign(state, createInitialState(preservedFontSize));
        state.connGen = nextConnGen;
        cancelAttachmentBatches(() => true, "teardown", effects);
        effects.push({ type: "withdraw_all_notifications" });
        effects.push({ type: "clear_bootstrap_credentials" });
        effects.push({ type: "disconnect_ws" });
        effects.push({ type: "reset_terminal" });
        effects.push({ type: "close_overlays" });
        effects.push({ type: "show_error_banner", message: "" });
        effects.push({ type: "render_all_chrome" });
        effects.push({ type: "show_login", message: reason || "" });
    }

    function selectTabInternal(tabId, effects) {
        const tab = state.tabsById.get(tabId);
        if (!tab) {
            return;
        }
        if (state.contextMenu) {
            state.contextMenu = null;
            effects.push({ type: "hide_context_menu" });
        }
        if (state.renamingTabId && state.renamingTabId !== tabId) {
            state.renamingTabId = null;
            state.renamingDraftValue = null;
        }
        const prevTabId = state.viewedTabId;
        if (prevTabId && prevTabId !== tabId) {
            cancelAttachmentBatches((b) => b.tabId === prevTabId, "tab_switched", effects);
        }
        state.viewedWorkspaceId = tab.workspace_id;
        state.viewedTabId = tabId;
        tab.attention = false;
        state.statusAnimIntervalMs = computeActiveStatusAnimIntervalMs(state);
        withdrawNotificationsForTab(tabId, effects);
        effects.push({ type: "render_all_chrome" });
        effects.push({ type: "sync_terminal_attachment" });
        effects.push({ type: "focus_terminal_if_desktop" });
    }

    function applyTheme(themePayload, effects) {
        const derived = deriveThemeCssVars(themePayload);
        if (!derived) {
            return;
        }
        state.themePayload = themePayload;
        state.theme = derived;
        effects.push({ type: "apply_theme", themePayload, derived });
    }

    function reconcileSnapshot(msg, effects) {
        const prevViewedTabId = state.viewedTabId;
        const nextWorkspaces = Array.isArray(msg?.workspaces) ? msg.workspaces : [];
        const nextTabs = Array.isArray(msg?.tabs) ? msg.tabs : [];
        const nextTabSizes = msg?.tab_sizes && typeof msg.tab_sizes === "object" ? msg.tab_sizes : {};
        const snapshotActiveWsId =
            typeof msg?.active_workspace_id === "string" && msg.active_workspace_id.length > 0
                ? msg.active_workspace_id
                : null;

        state.workspaces = nextWorkspaces.map((ws) => ({ ...ws }));
        state.tabsById.clear();
        for (const tab of nextTabs) {
            if (tab?.id) {
                state.tabsById.set(tab.id, {
                    ...tab,
                    agent_status: normalizeTabAgentStatus(tab.agent_status),
                });
            }
        }
        state.tabSizes.clear();
        for (const [tabId, size] of Object.entries(nextTabSizes)) {
            if (size && size.cols > 0 && size.rows > 0) {
                state.tabSizes.set(tabId, size);
            }
        }
        state.closedTabCount =
            typeof msg?.closed_tab_count === "number" && msg.closed_tab_count > 0
                ? Math.floor(msg.closed_tab_count)
                : 0;

        let switchedToCreatedWs = false;
        if (state.pendingReopenedTabId && state.tabsById.has(state.pendingReopenedTabId)) {
            const reopenedTab = state.tabsById.get(state.pendingReopenedTabId);
            if (
                reopenedTab?.workspace_id &&
                state.workspaces.some((w) => w.id === reopenedTab.workspace_id)
            ) {
                state.viewedWorkspaceId = reopenedTab.workspace_id;
                state.viewedTabId = reopenedTab.id;
                switchedToCreatedWs = true;
            }
            state.pendingReopenedTabId = null;
            state.pendingReopenedWorkspaceId = null;
        }
        if (!switchedToCreatedWs && state.pendingNewWorkspacePrevIds) {
            const createdWs = state.workspaces.find((w) => !state.pendingNewWorkspacePrevIds.has(w.id));
            if (createdWs) {
                state.viewedWorkspaceId = createdWs.id;
                state.viewedTabId = createdWs.tab_ids?.[0] ?? null;
                state.pendingNewWorkspacePrevIds = null;
                switchedToCreatedWs = true;
            }
        }

        const isInitialSnapshot = !state.hasReceivedInitialSnapshot;
        state.hasReceivedInitialSnapshot = true;

        const hasSnapshotActive =
            Boolean(snapshotActiveWsId) && state.workspaces.some((w) => w.id === snapshotActiveWsId);

        if (!switchedToCreatedWs) {
            if (isInitialSnapshot && hasSnapshotActive) {
                state.viewedWorkspaceId = snapshotActiveWsId;
            } else if (!state.workspaces.some((w) => w.id === state.viewedWorkspaceId)) {
                state.viewedWorkspaceId = hasSnapshotActive
                    ? snapshotActiveWsId
                    : (state.workspaces[0]?.id ?? null);
            }
        }

        if (state.iconPickerWsId && !state.workspaces.some((w) => w.id === state.iconPickerWsId)) {
            state.iconPickerWsId = null;
        }
        if (state.renameModalWsId && !state.workspaces.some((w) => w.id === state.renameModalWsId)) {
            state.renameModalWsId = null;
            effects.push({ type: "close_rename_modal" });
        }
        if (
            state.confirmDeleteModalWsId &&
            !state.workspaces.some((w) => w.id === state.confirmDeleteModalWsId)
        ) {
            state.confirmDeleteModalWsId = null;
            effects.push({ type: "close_delete_modal" });
        }
        if (state.renamingTabId && !state.tabsById.has(state.renamingTabId)) {
            state.renamingTabId = null;
            state.renamingDraftValue = null;
        }
        if (state.confirmCloseTabId && !state.tabsById.has(state.confirmCloseTabId)) {
            state.confirmCloseTabId = null;
            effects.push({ type: "close_confirm_close_tab_modal" });
        }

        const ws = state.workspaces.find((w) => w.id === state.viewedWorkspaceId) ?? null;
        if (!ws) {
            state.viewedTabId = null;
            state.renamingTabId = null;
            state.renamingDraftValue = null;
        } else {
            const wsTabIds = Array.isArray(ws.tab_ids) ? ws.tab_ids : [];
            if (state.renamingTabId && !wsTabIds.includes(state.renamingTabId)) {
                state.renamingTabId = null;
                state.renamingDraftValue = null;
            }
            if (state.pendingNewTabPrevIds && state.pendingNewTabWsId === ws.id) {
                const createdTabId = wsTabIds.find((id) => !state.pendingNewTabPrevIds.has(id));
                if (createdTabId) {
                    state.viewedTabId = createdTabId;
                    state.pendingNewTabPrevIds = null;
                    state.pendingNewTabWsId = null;
                }
            }
            if (wsTabIds.length === 0) {
                state.viewedTabId = null;
            } else if (!wsTabIds.includes(state.viewedTabId)) {
                state.viewedTabId =
                    (ws.last_active_tab_id && wsTabIds.includes(ws.last_active_tab_id)
                        ? ws.last_active_tab_id
                        : wsTabIds[0]) ?? null;
            }
        }

        refreshAllDerived(state);

        for (const tab of state.tabsById.values()) {
            if (tab.statusIcon !== "none") {
                effects.push({ type: "ensure_status_sprite" });
                break;
            }
        }
        for (const entry of Array.from(state.notificationSlots.values())) {
            if (entry.tabId && !state.tabsById.has(entry.tabId)) {
                withdrawNotificationsForTab(entry.tabId, effects);
            }
        }
        if (prevViewedTabId && prevViewedTabId !== state.viewedTabId) {
            cancelAttachmentBatches((b) => b.tabId === prevViewedTabId, "tab_switched", effects);
        }
        if (state.contextMenu?.kind === "tab") {
            const viewedWs = getViewedWorkspace();
            const viewedTabIds = Array.isArray(viewedWs?.tab_ids) ? viewedWs.tab_ids : [];
            if (!viewedTabIds.includes(state.contextMenu.tabId)) {
                state.contextMenu = null;
                effects.push({ type: "hide_context_menu" });
            } else if (state.contextMenu.submenuOpen) {
                effects.push({
                    type: "refresh_tab_submenu",
                    items: buildSubmenuItems(state.contextMenu.sourceWorkspaceId),
                });
            }
        }
        effects.push({ type: "render_all_chrome" });
        effects.push({ type: "sync_terminal_attachment" });
    }

    function handleServerMessage(msg, meta = {}) {
        const effects = [];
        if (!msg || typeof msg.type !== "string") {
            return { state, effects };
        }
        switch (msg.type) {
            case "welcome": {
                effects.push({ type: "show_error_banner", message: "" });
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
                    applyTheme(msg.theme, effects);
                }
                effects.push({ type: "terminal_welcome", msg });
                state.pendingReconnectAttach = Boolean(meta.isReconnect);
                if (!meta.isReconnect) {
                    state.attachedTabId = null;
                }
                if (state.settingsModalOpen) {
                    effects.push({ type: "render_settings" });
                }
                break;
            }
            case "theme_changed":
            case "config_updated": {
                if (msg.theme) {
                    applyTheme(msg.theme, effects);
                }
                break;
            }
            case "state_snapshot": {
                reconcileSnapshot(msg, effects);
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
                    effects.push({ type: "terminal_resized", msg });
                }
                break;
            }
            case "tab_exited": {
                const tab = state.tabsById.get(msg.tab_id);
                if (msg.auto_closed) {
                    effects.push({ type: "send_control", msg: { type: "list_state" } });
                } else if (tab) {
                    tab.exit_state = {
                        kind: "exited_abnormal",
                        code: msg.code,
                        signal: msg.signal ?? null,
                    };
                    effects.push({ type: "render_tab_strip" });
                    effects.push({ type: "render_exit_banner" });
                }
                break;
            }
            case "tab_attention": {
                const tab = state.tabsById.get(msg.tab_id);
                if (tab) {
                    tab.attention = Boolean(msg.attention);
                    effects.push({ type: "render_tab_strip" });
                }
                if (!msg.attention && msg.tab_id) {
                    withdrawNotificationsForTab(msg.tab_id, effects);
                }
                break;
            }
            case "tab_status": {
                const tab = msg.tab_id ? state.tabsById.get(msg.tab_id) : null;
                if (!tab) {
                    break;
                }
                const prevStatus = normalizeTabAgentStatus(tab.agent_status);
                const prevResolved = tab.statusIcon ?? resolveTabStatusIcon(tab);
                const nextStatus = normalizeTabAgentStatus(msg.status);
                tab.agent_status = nextStatus;
                if (msg.runtime_status && typeof msg.runtime_status === "object") {
                    tab.runtime_status = { ...msg.runtime_status };
                }
                const ws = getViewedWorkspace();
                const tabIdx = Array.isArray(ws?.tab_ids) ? Math.max(0, ws.tab_ids.indexOf(msg.tab_id)) : 0;
                refreshTabDerived(tab, tabIdx);
                const nextResolved = tab.statusIcon;
                const changed = prevStatus !== nextStatus || prevResolved !== nextResolved;
                state.statusAnimIntervalMs = computeActiveStatusAnimIntervalMs(state);
                if (changed) {
                    const isVisible = Boolean(
                        ws && Array.isArray(ws.tab_ids) && ws.tab_ids.includes(msg.tab_id),
                    );
                    if (isVisible) {
                        effects.push({ type: "render_tab_strip" });
                    } else {
                        effects.push({ type: "sync_status_anim" });
                    }
                    if (nextResolved !== "none") {
                        effects.push({ type: "ensure_status_sprite" });
                    }
                }
                if (
                    msg.tab_id &&
                    nextResolved !== "blocked" &&
                    nextResolved !== "done" &&
                    nextResolved !== "error"
                ) {
                    withdrawNotificationsForTab(msg.tab_id, effects);
                }
                break;
            }
            case "desktop_notification": {
                const tabId = typeof msg.tab_id === "string" && msg.tab_id ? msg.tab_id : null;
                const isForegroundWindow = meta.isForegroundWindow !== false;
                const isBackgroundTab = Boolean(tabId && tabId !== state.viewedTabId);
                const tab = tabId ? state.tabsById.get(tabId) : null;
                if (tab && (tabId !== state.viewedTabId || !isForegroundWindow)) {
                    tab.attention = true;
                    effects.push({ type: "render_tab_strip" });
                }
                if (!isForegroundWindow || isBackgroundTab) {
                    const slotKey =
                        typeof msg.slot_id === "string" && msg.slot_id.trim()
                            ? msg.slot_id.trim()
                            : (tabId || "dorat");
                    const subtitle = typeof msg.subtitle === "string" ? msg.subtitle.trim() : "";
                    const rawBody = typeof msg.body === "string" ? msg.body.trim() : "";
                    const body = subtitle && rawBody ? `${subtitle}\n${rawBody}` : subtitle || rawBody;
                    const title = typeof msg.title === "string" && msg.title.trim() ? msg.title.trim() : "dorat";
                    state.notificationSlots.set(slotKey, { slotKey, tabId, title, body });
                    effects.push({ type: "notify", slotKey, tabId, title, body });
                }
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
                    selectTabInternal(msg.tab_id, effects);
                } else if (msg.tab_id) {
                    state.pendingReopenedTabId = msg.tab_id;
                    state.pendingReopenedWorkspaceId = msg.workspace_id ?? null;
                    effects.push({ type: "render_reopen_tab_btn" });
                } else {
                    effects.push({ type: "render_reopen_tab_btn" });
                }
                break;
            }
            case "attachment_uploaded": {
                handleAttachmentUploaded(msg, meta, effects);
                break;
            }
            case "attachment_upload_failed": {
                handleAttachmentFailed(msg, meta, effects);
                break;
            }
            case "clipboard_write": {
                if (typeof msg.text === "string") {
                    effects.push({ type: "clipboard_write", text: msg.text });
                }
                break;
            }
            case "resync_required": {
                effects.push({ type: "terminal_resync_required", msg });
                break;
            }
            case "server_shutting_down": {
                const reasonText =
                    msg.reason === "remote_disabled"
                        ? t("remote.disabled")
                        : t("remote.server_stopped");
                teardown(reasonText, effects);
                break;
            }
            case "error": {
                if (msg.code === "workspace_not_empty") {
                    const title = t("workspace.cannot_delete_title");
                    const message = msg.message || t("workspace.cannot_delete_fallback");
                    state.noticeModal = { title, message };
                    effects.push({ type: "open_notice_modal", title, message });
                } else {
                    effects.push({
                        type: "show_error_banner",
                        message: msg.message || msg.code || t("error.server_error"),
                    });
                }
                break;
            }
            default:
                break;
        }
        return { state, effects };
    }

    function dispatch(cmd) {
        const effects = [];
        if (!cmd || typeof cmd.type !== "string") {
            return { state, effects };
        }
        switch (cmd.type) {
            case "start_session": {
                if (state.sessionActive) {
                    break;
                }
                state.sessionActive = true;
                state.hasReceivedInitialSnapshot = false;
                effects.push({ type: "show_app_view" });
                effects.push({ type: "show_error_banner", message: "" });
                effects.push({ type: "sync_viewport_height" });
                effects.push({ type: "connect_ws" });
                break;
            }
            case "focus_active_tab": {
                if (state.viewedTabId) {
                    withdrawNotificationsForTab(state.viewedTabId, effects);
                }
                break;
            }
            case "select_workspace": {
                const ws = state.workspaces.find((w) => w.id === cmd.workspaceId);
                if (!ws) {
                    break;
                }
                if (state.contextMenu) {
                    state.contextMenu = null;
                    effects.push({ type: "hide_context_menu" });
                }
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
                    cancelAttachmentBatches((b) => b.tabId === prevTabId, "tab_switched", effects);
                }
                if (candidateTab) {
                    const tab = state.tabsById.get(candidateTab);
                    if (tab) {
                        tab.attention = false;
                    }
                    withdrawNotificationsForTab(candidateTab, effects);
                }
                state.statusAnimIntervalMs = computeActiveStatusAnimIntervalMs(state);
                effects.push({ type: "render_all_chrome" });
                effects.push({ type: "sync_terminal_attachment" });
                break;
            }
            case "select_tab": {
                selectTabInternal(cmd.tabId, effects);
                break;
            }
            case "create_tab": {
                if (!cmd.workspaceId || cmd.connected === false) {
                    break;
                }
                const ws = state.workspaces.find((w) => w.id === cmd.workspaceId);
                state.pendingNewTabPrevIds = new Set(ws?.tab_ids ?? []);
                state.pendingNewTabWsId = cmd.workspaceId;
                const explicitTab = cmd.sourceTabId ? state.tabsById.get(cmd.sourceTabId) : null;
                const activeTab = state.viewedTabId ? state.tabsById.get(state.viewedTabId) : null;
                const chosenTab =
                    explicitTab && explicitTab.workspace_id === cmd.workspaceId
                        ? explicitTab
                        : activeTab && activeTab.workspace_id === cmd.workspaceId
                          ? activeTab
                          : null;
                const target = cmd.target ?? null;
                effects.push({
                    type: "send_control",
                    msg: {
                        type: "create_tab",
                        workspace_id: cmd.workspaceId,
                        source_tab_id: chosenTab ? chosenTab.id : null,
                        cwd: chosenTab ? (chosenTab.cwd ?? null) : null,
                        cols: target?.cols ?? 80,
                        rows: target?.rows ?? 25,
                        cell_w_px: target?.cell_w_px ?? 8,
                        cell_h_px: target?.cell_h_px ?? 16,
                    },
                });
                break;
            }
            case "request_close_tab": {
                if (!cmd.tabId || cmd.connected === false) {
                    break;
                }
                const tab = state.tabsById.get(cmd.tabId);
                const guard = describeCloseTabGuard(tab);
                if (!guard) {
                    effects.push({
                        type: "send_control",
                        msg: { type: "close_tab", tab_id: cmd.tabId },
                    });
                    break;
                }
                if (state.popoverOpen) {
                    state.popoverOpen = false;
                    state.iconPickerWsId = null;
                    effects.push({ type: "close_workspace_popover" });
                }
                if (state.contextMenu) {
                    state.contextMenu = null;
                    effects.push({ type: "hide_context_menu" });
                }
                state.confirmCloseTabId = cmd.tabId;
                const tabTitle = tab.displayTitle ?? formatTabTitle(tab, 0);
                effects.push({
                    type: "open_confirm_close_tab_modal",
                    tabId: cmd.tabId,
                    title: t("tab.close_confirm_title"),
                    prompt: t("tab.close_confirm_prompt_active", { title: tabTitle }),
                    detailRows: [guard.rows.agent, guard.rows.program, guard.rows.directory].filter(Boolean),
                });
                break;
            }
            case "confirm_close_tab": {
                const tabId = state.confirmCloseTabId;
                state.confirmCloseTabId = null;
                effects.push({ type: "close_confirm_close_tab_modal", restoreFocus: false });
                if (tabId && cmd.connected !== false) {
                    effects.push({
                        type: "send_control",
                        msg: { type: "close_tab", tab_id: tabId },
                    });
                }
                break;
            }
            case "cancel_close_tab": {
                state.confirmCloseTabId = null;
                effects.push({
                    type: "close_confirm_close_tab_modal",
                    restoreFocus: Boolean(cmd.restoreFocus),
                });
                break;
            }
            case "close_active_tab": {
                const tabId = state.viewedTabId;
                if (!tabId || !state.tabsById.has(tabId)) {
                    break;
                }
                effects.push({
                    type: "send_control",
                    msg: { type: "close_tab", tab_id: tabId },
                });
                break;
            }
            case "reopen_closed_tab": {
                if (cmd.connected === false || (Number(state.closedTabCount) || 0) <= 0) {
                    break;
                }
                const target = cmd.target ?? null;
                effects.push({
                    type: "send_control",
                    msg: {
                        type: "reopen_closed_tab",
                        workspace_id: state.viewedWorkspaceId ?? null,
                        cols: target?.cols ?? 80,
                        rows: target?.rows ?? 25,
                        cell_w_px: target?.cell_w_px ?? 8,
                        cell_h_px: target?.cell_h_px ?? 16,
                    },
                });
                break;
            }
            case "move_tab_to_workspace": {
                if (!cmd.tabId || !cmd.targetWorkspaceId || cmd.connected === false) {
                    break;
                }
                const tab = state.tabsById.get(cmd.tabId);
                if (!tab || tab.workspace_id === cmd.targetWorkspaceId) {
                    break;
                }
                if (!state.workspaces.some((w) => w.id === cmd.targetWorkspaceId)) {
                    break;
                }
                effects.push({
                    type: "send_control",
                    msg: {
                        type: "move_tab_to_workspace",
                        tab_id: cmd.tabId,
                        target_workspace_id: cmd.targetWorkspaceId,
                    },
                });
                break;
            }
            case "create_workspace": {
                if (cmd.connected === false) {
                    break;
                }
                state.pendingNewWorkspacePrevIds = new Set(state.workspaces.map((w) => w.id));
                const target = cmd.target ?? null;
                const trimmed = typeof cmd.name === "string" ? cmd.name.trim() : "";
                const chosenIcon =
                    typeof cmd.iconId === "string" && cmd.iconId.trim()
                        ? resolveWorkspaceIcon(cmd.iconId).id
                        : pickRandomWorkspaceIconId(state.workspaces.map((w) => w.icon));
                effects.push({
                    type: "send_control",
                    msg: {
                        type: "create_workspace",
                        name: trimmed || null,
                        color: WORKSPACE_COLORS[0],
                        icon: chosenIcon,
                        cwd: null,
                        cols: target?.cols ?? 80,
                        rows: target?.rows ?? 25,
                        cell_w_px: target?.cell_w_px ?? 8,
                        cell_h_px: target?.cell_h_px ?? 16,
                    },
                });
                break;
            }
            case "rename_workspace": {
                const trimmed = typeof cmd.name === "string" ? cmd.name.trim() : "";
                const ws = state.workspaces.find((w) => w.id === cmd.workspaceId);
                if (ws) {
                    ws.name = trimmed || null;
                    ws.displayLabel = formatWorkspaceLabel(ws);
                }
                effects.push({
                    type: "send_control",
                    msg: {
                        type: "update_workspace",
                        workspace_id: cmd.workspaceId,
                        name: trimmed || null,
                    },
                });
                effects.push({ type: "render_all_chrome" });
                break;
            }
            case "update_workspace_icon": {
                const normalized = resolveWorkspaceIcon(cmd.iconId).id;
                const ws = state.workspaces.find((w) => w.id === cmd.workspaceId);
                if (ws) {
                    ws.icon = normalized;
                }
                state.iconPickerWsId = null;
                effects.push({
                    type: "send_control",
                    msg: {
                        type: "update_workspace",
                        workspace_id: cmd.workspaceId,
                        icon: normalized,
                    },
                });
                effects.push({ type: "render_workspace_button" });
                effects.push({ type: "render_workspace_popover" });
                break;
            }
            case "request_delete_workspace": {
                const ws = state.workspaces.find((w) => w.id === cmd.workspaceId);
                if (!ws) {
                    break;
                }
                const idx = typeof cmd.index === "number" ? cmd.index : state.workspaces.indexOf(ws);
                const decision = evaluateWorkspaceDelete(ws, idx);
                if (!decision.allowed) {
                    state.popoverOpen = false;
                    state.iconPickerWsId = null;
                    state.noticeModal = { title: decision.title, message: decision.message };
                    effects.push({ type: "open_notice_modal", title: decision.title, message: decision.message });
                } else {
                    state.popoverOpen = false;
                    state.iconPickerWsId = null;
                    state.confirmDeleteModalWsId = decision.workspaceId;
                    effects.push({
                        type: "open_confirm_delete_modal",
                        workspaceId: decision.workspaceId,
                        title: decision.title,
                        message: decision.message,
                    });
                }
                break;
            }
            case "confirm_delete_workspace": {
                const workspaceId = state.confirmDeleteModalWsId;
                state.confirmDeleteModalWsId = null;
                effects.push({ type: "close_delete_modal" });
                if (!workspaceId || cmd.connected === false) {
                    break;
                }
                const ws = state.workspaces.find((w) => w.id === workspaceId);
                if (ws && Array.isArray(ws.tab_ids) && ws.tab_ids.length > 0) {
                    const decision = evaluateWorkspaceDelete(ws, state.workspaces.indexOf(ws));
                    state.noticeModal = { title: decision.title, message: decision.message };
                    effects.push({ type: "open_notice_modal", title: decision.title, message: decision.message });
                    break;
                }
                effects.push({
                    type: "send_control",
                    msg: { type: "delete_workspace", workspace_id: workspaceId },
                });
                break;
            }
            case "begin_tab_rename": {
                if (!cmd.tabId || !state.tabsById.has(cmd.tabId) || cmd.connected === false) {
                    break;
                }
                if (state.contextMenu) {
                    state.contextMenu = null;
                    effects.push({ type: "hide_context_menu" });
                }
                const tab = state.tabsById.get(cmd.tabId);
                state.renamingTabId = cmd.tabId;
                state.renamingDraftValue = tab?.custom_title?.trim() || tab?.title?.trim() || "";
                effects.push({ type: "render_tab_strip" });
                break;
            }
            case "update_tab_rename_draft": {
                if (state.renamingTabId) {
                    state.renamingDraftValue = typeof cmd.value === "string" ? cmd.value : "";
                }
                break;
            }
            case "commit_tab_rename": {
                const customTitle = normalizeTabCustomTitle(cmd.rawTitle);
                const tab = state.tabsById.get(cmd.tabId);
                if (tab) {
                    tab.custom_title = customTitle;
                    const ws = getViewedWorkspace();
                    const idx = Array.isArray(ws?.tab_ids) ? Math.max(0, ws.tab_ids.indexOf(cmd.tabId)) : 0;
                    refreshTabDerived(tab, idx);
                }
                state.renamingTabId = null;
                state.renamingDraftValue = null;
                effects.push({
                    type: "send_control",
                    msg: { type: "rename_tab", tab_id: cmd.tabId, custom_title: customTitle },
                });
                effects.push({ type: "render_tab_strip" });
                break;
            }
            case "cancel_tab_rename": {
                if (!state.renamingTabId) {
                    state.renamingDraftValue = null;
                    break;
                }
                state.renamingTabId = null;
                state.renamingDraftValue = null;
                effects.push({ type: "render_tab_strip" });
                break;
            }
            case "teardown": {
                teardown(cmd.reason || "", effects);
                break;
            }
            case "auth_lost": {
                const msg =
                    cmd.code === 1008
                        ? t("remote.credentials_revoked")
                        : t("login.session_expired");
                teardown(msg, effects);
                break;
            }
            case "logout": {
                teardown("", effects);
                break;
            }
            case "connection_status": {
                effects.push({ type: "update_ws_status", status: cmd.status });
                if (cmd.status === "disconnected" || cmd.status === "reconnecting") {
                    state.connGen += 1;
                    cancelAttachmentBatches(() => true, "disconnected", effects);
                } else if (cmd.status === "connected") {
                    state.connGen += 1;
                }
                effects.push({ type: "render_tab_strip" });
                effects.push({ type: "render_reopen_tab_btn" });
                effects.push({ type: "render_workspace_popover" });
                if (state.settingsModalOpen) {
                    effects.push({ type: "render_settings" });
                }
                break;
            }
            case "bootstrap_token_captured": {
                const normalized =
                    typeof cmd.token === "string" && cmd.token.length > 0 ? cmd.token : null;
                state.bootstrapSessionToken = normalized;
                effects.push({ type: "sync_bootstrap_token", token: normalized });
                break;
            }
            case "bootstrap_endpoint_changed": {
                if (typeof cmd.apiBase === "string" && cmd.apiBase.trim()) {
                    state.bootstrapApiBase = cmd.apiBase.trim().replace(/\/+$/, "");
                }
                if (typeof cmd.sessionToken === "string" && cmd.sessionToken.length > 0) {
                    state.bootstrapSessionToken = cmd.sessionToken;
                }
                break;
            }
            case "bootstrap_credentials_cleared": {
                state.bootstrapSessionToken = null;
                effects.push({ type: "clear_bootstrap_credentials" });
                break;
            }
            case "apply_theme": {
                if (cmd.theme) {
                    applyTheme(cmd.theme, effects);
                }
                break;
            }
            case "set_font_size": {
                state.fontSize = clampFontSize(cmd.size);
                effects.push({ type: "set_terminal_font_size", fontSize: state.fontSize });
                if (state.settingsModalOpen) {
                    effects.push({ type: "render_settings" });
                }
                break;
            }
            case "adjust_font_size": {
                state.fontSize = clampFontSize(state.fontSize + (Number(cmd.delta) || 0));
                effects.push({ type: "set_terminal_font_size", fontSize: state.fontSize });
                if (state.settingsModalOpen) {
                    effects.push({ type: "render_settings" });
                }
                break;
            }
            case "reset_font_size": {
                state.fontSize = DEFAULT_WEB_FONT_SIZE;
                effects.push({ type: "set_terminal_font_size", fontSize: state.fontSize });
                if (state.settingsModalOpen) {
                    effects.push({ type: "render_settings" });
                }
                break;
            }
            case "open_context_menu": {
                if (!cmd.selectedText) {
                    break;
                }
                state.popoverOpen = false;
                state.iconPickerWsId = null;
                const pos = computeContextMenuPosition(
                    cmd.clientX,
                    cmd.clientY,
                    cmd.menuW ?? 176,
                    cmd.menuH ?? 76,
                    cmd.viewW ?? 360,
                    cmd.viewH ?? 360,
                );
                state.contextMenu = {
                    kind: "selection",
                    selectedText: cmd.selectedText,
                    left: pos.left,
                    top: pos.top,
                };
                effects.push({
                    type: "show_context_menu",
                    left: pos.left,
                    top: pos.top,
                    selectedText: cmd.selectedText,
                });
                break;
            }
            case "open_tab_context_menu": {
                if (!cmd.tabId || cmd.connected === false || cmd.isModalOpen) {
                    break;
                }
                const tab = state.tabsById.get(cmd.tabId);
                if (!tab) {
                    break;
                }
                state.popoverOpen = false;
                state.iconPickerWsId = null;
                const pos = computeContextMenuPosition(
                    cmd.clientX,
                    cmd.clientY,
                    cmd.menuW ?? 176,
                    cmd.menuH ?? 110,
                    cmd.viewW ?? 360,
                    cmd.viewH ?? 360,
                );
                state.contextMenu = {
                    kind: "tab",
                    tabId: cmd.tabId,
                    sourceWorkspaceId: tab.workspace_id,
                    submenuOpen: false,
                    left: pos.left,
                    top: pos.top,
                };
                effects.push({
                    type: "show_tab_context_menu",
                    left: pos.left,
                    top: pos.top,
                    tabId: cmd.tabId,
                    sourceWorkspaceId: tab.workspace_id,
                });
                break;
            }
            case "open_tab_workspace_submenu": {
                if (state.contextMenu?.kind !== "tab") {
                    break;
                }
                state.contextMenu.submenuOpen = true;
                const parentRect = cmd.parentRect ?? { left: 8, right: 184, top: 8 };
                const pos = computeSubmenuPosition(
                    parentRect,
                    cmd.anchorTop ?? parentRect.top,
                    cmd.subW ?? 176,
                    cmd.subH ?? 80,
                    cmd.viewW ?? 360,
                    cmd.viewH ?? 360,
                );
                effects.push({
                    type: "show_tab_submenu",
                    left: pos.left,
                    top: pos.top,
                    focusFirst: Boolean(cmd.focusFirst),
                    items: buildSubmenuItems(state.contextMenu.sourceWorkspaceId),
                });
                break;
            }
            case "close_tab_workspace_submenu": {
                if (state.contextMenu?.kind === "tab") {
                    state.contextMenu.submenuOpen = false;
                }
                effects.push({ type: "hide_tab_submenu" });
                break;
            }
            case "close_context_menu": {
                state.contextMenu = null;
                effects.push({ type: "hide_context_menu" });
                break;
            }
            case "open_search": {
                const url = buildSearchUrl(state.searchUrlTemplate, cmd.query);
                if (!url) {
                    const title = t("search.unavailable_title");
                    const message = t("search.unavailable_desc");
                    state.noticeModal = { title, message };
                    effects.push({ type: "open_notice_modal", title, message });
                } else {
                    effects.push({
                        type: "open_url",
                        url,
                        target: "_blank",
                        features: "noopener,noreferrer",
                    });
                    effects.push({ type: "focus_terminal" });
                }
                break;
            }
            case "extract_clipboard_images": {
                const files = extractClipboardImageFiles(cmd.clipboardData);
                if (files.length > 0) {
                    effects.push({ type: "upload_attachments", files });
                }
                break;
            }
            case "stage_attachments": {
                if (
                    !state.sessionActive ||
                    !state.viewedTabId ||
                    cmd.isModalOpen ||
                    cmd.connected === false ||
                    cmd.connGen !== state.connGen ||
                    cmd.targetTabId !== state.viewedTabId
                ) {
                    break;
                }
                const list = Array.isArray(cmd.files) ? cmd.files.slice(0, MAX_DROP_BATCH_FILES) : [];
                if (list.length === 0) {
                    break;
                }
                const maxBytes = Number(state.maxAttachmentBytes) || 0;
                if (maxBytes <= 0) {
                    effects.push({ type: "show_error_banner", message: t("attachment.server_unsupported") });
                    break;
                }
                const limitMb = Math.max(1, Math.round(maxBytes / (1024 * 1024)));
                const batchLimitMb = Math.max(1, Math.round(MAX_ATTACHMENT_BATCH_BYTES / (1024 * 1024)));
                const validItems = [];
                let batchBytes = 0;
                let firstValidationError = null;
                for (const item of list) {
                    if (!item) {
                        continue;
                    }
                    if (item.error) {
                        if (!firstValidationError) {
                            firstValidationError = t("attachment.upload_failed", { reason: item.error });
                        }
                        continue;
                    }
                    const bytes = item.bytes;
                    const size = typeof item.size === "number" ? item.size : bytes?.byteLength ?? 0;
                    if (size > maxBytes || (bytes && bytes.byteLength > maxBytes)) {
                        if (!firstValidationError) {
                            firstValidationError = t("attachment.too_large", { limit: limitMb });
                        }
                        continue;
                    }
                    if (!bytes || bytes.byteLength === 0) {
                        if (!firstValidationError) {
                            firstValidationError = t("attachment.unsupported_type");
                        }
                        continue;
                    }
                    const fmt = detectImageFormat(bytes);
                    if (!fmt) {
                        if (!firstValidationError) {
                            firstValidationError = t("attachment.unsupported_type");
                        }
                        continue;
                    }
                    if (batchBytes + bytes.byteLength > MAX_ATTACHMENT_BATCH_BYTES) {
                        if (!firstValidationError) {
                            firstValidationError = t("attachment.too_large", { limit: batchLimitMb });
                        }
                        continue;
                    }
                    const rawName = typeof item.name === "string" && item.name.trim() ? item.name.trim() : "";
                    batchBytes += bytes.byteLength;
                    validItems.push({ bytes, filenameHint: rawName || `clipboard.${fmt.ext}` });
                }
                if (firstValidationError) {
                    effects.push({ type: "show_error_banner", message: firstValidationError });
                }
                if (validItems.length === 0) {
                    break;
                }
                const { requestIds } = createAttachmentBatch(cmd.targetTabId, validItems.length);
                for (let i = 0; i < validItems.length; i += 1) {
                    effects.push({
                        type: "send_attachment_upload",
                        requestId: requestIds[i],
                        tabId: cmd.targetTabId,
                        filenameHint: validItems[i].filenameHint,
                        bytes: validItems[i].bytes,
                    });
                }
                break;
            }
            case "attachment_send_failed": {
                handleAttachmentFailed(
                    {
                        request_id: cmd.requestId,
                        tab_id: cmd.tabId,
                        code: "send_failed",
                        message: cmd.message || t("attachment.upload_cancelled"),
                    },
                    cmd,
                    effects,
                );
                break;
            }
            case "sync_terminal_attachment": {
                if (cmd.connected === false) {
                    break;
                }
                if (!state.viewedTabId) {
                    if (state.attachedTabId) {
                        state.attachedTabId = null;
                        effects.push({ type: "attach_terminal", tabId: null });
                    }
                    state.pendingReconnectAttach = false;
                    break;
                }
                const size = state.tabSizes.get(state.viewedTabId) ?? null;
                if (state.pendingReconnectAttach) {
                    state.pendingReconnectAttach = false;
                    state.attachedTabId = state.viewedTabId;
                    effects.push({
                        type: "attach_terminal",
                        tabId: state.viewedTabId,
                        isReconnect: true,
                        authoritativeSize: size,
                    });
                } else if (state.attachedTabId !== state.viewedTabId) {
                    state.attachedTabId = state.viewedTabId;
                    effects.push({
                        type: "attach_terminal",
                        tabId: state.viewedTabId,
                        isReconnect: false,
                        authoritativeSize: size,
                    });
                }
                break;
            }
            default:
                break;
        }
        return { state, effects };
    }

    return {
        getState: () => state,
        handleServerMessage,
        dispatch,
    };
}
