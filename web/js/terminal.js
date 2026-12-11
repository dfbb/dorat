import { Terminal } from "../vendor/xterm.mjs";
import { FitAddon } from "../vendor/addon-fit.mjs";
import { MIN_COLS, MIN_ROWS, computeTargetGrid, computeViewportTransform } from "./scale.js";

const STORAGE_KEY_FONT_SIZE = "dorat_web_font_size";
const DEFAULT_FONT_SIZE = 14;
const MIN_FONT_SIZE = 10;
const MAX_FONT_SIZE = 24;
const FONT_FAMILY = 'ui-monospace, "SF Mono", Menlo, Monaco, "Cascadia Mono", Consolas, monospace';

/**
 * Private DECSET modes suppressed on Web xterm.js so the authoritative server
 * handles focus aggregation (?1004), in-band resize (?2048), and never activates win32-input (?9001).
 */
export const BLOCKED_DECSET_MODES = Object.freeze(new Set([1004, 2048, 9001]));

/**
 * XTWINOPS query parameters (CSI Ps t) suppressed on Web xterm.js to prevent duplicate replies.
 */
export const XTWINOPS_QUERY_PARAMS = Object.freeze(new Set([14, 16, 18, 19]));

const DARK_TERM_THEME = {
    background: "#0d1117",
    foreground: "#e6edf3",
    cursor: "#58a6ff",
    cursorAccent: "#0d1117",
    selectionBackground: "rgba(88, 166, 255, 0.30)",
    black: "#484f58",
    red: "#ff7b72",
    green: "#3fb950",
    yellow: "#d29922",
    blue: "#58a6ff",
    magenta: "#bc8cff",
    cyan: "#39c5cf",
    white: "#b1bac4",
    brightBlack: "#6e7681",
    brightRed: "#ffa198",
    brightGreen: "#56d364",
    brightYellow: "#e3b341",
    brightBlue: "#79c0ff",
    brightMagenta: "#d2a8ff",
    brightCyan: "#56d4dd",
    brightWhite: "#f0f6fc",
};

const LIGHT_TERM_THEME = {
    background: "#ffffff",
    foreground: "#1f2328",
    cursor: "#0969da",
    cursorAccent: "#ffffff",
    selectionBackground: "rgba(9, 105, 218, 0.22)",
    black: "#24292f",
    red: "#cf222e",
    green: "#116329",
    yellow: "#4d2d00",
    blue: "#0969da",
    magenta: "#8250df",
    cyan: "#1b7c83",
    white: "#6e7781",
    brightBlack: "#57606a",
    brightRed: "#a40e26",
    brightGreen: "#1a7f37",
    brightYellow: "#633c01",
    brightBlue: "#218bff",
    brightMagenta: "#a475f9",
    brightCyan: "#3192aa",
    brightWhite: "#8c959f",
};

function normalizeCsiParam(p) {
    return Array.isArray(p) ? p[0] : p;
}

/**
 * Return true if an OSC 4/10/11/12 payload contains a color query ("?" or ";?").
 * Normal color-set payloads (e.g. "rgb:ff/00/00", "#1e1e2e", "1;rgb:...") return false.
 */
export function isOscColorQuery(data) {
    if (typeof data !== "string") {
        return false;
    }
    const trimmed = data.trim();
    if (trimmed === "?" || trimmed.includes(";?")) {
        return true;
    }
    return trimmed.split(";").some((part) => part.trim() === "?");
}

/**
 * Install parser-level auto-reply suppressors on an xterm.js Terminal instance.
 *
 * Uses xterm.js's native term.parser.registerCsiHandler / registerOscHandler / registerDcsHandler
 * so duplicate terminal query replies are swallowed at parse time without ever filtering onData
 * (preserving 100% of user keystrokes including Ctrl+F3 `\x1b[1;5R`).
 */
export function installAutoReplySuppressors(term) {
    const parser = term?.parser;
    if (!parser || typeof parser.registerCsiHandler !== "function" || typeof parser.registerOscHandler !== "function") {
        throw new TypeError("installAutoReplySuppressors requires a terminal with parser.registerCsiHandler and registerOscHandler");
    }

    const disposables = [];
    const registerCsi = (id, fn) => {
        const d = parser.registerCsiHandler(id, fn);
        if (d && typeof d.dispose === "function") {
            disposables.push(d);
        }
    };
    const registerOsc = (oscId, fn) => {
        const d = parser.registerOscHandler(oscId, fn);
        if (d && typeof d.dispose === "function") {
            disposables.push(d);
        }
    };

    // DA1: CSI c / CSI 0 c (no prefix)
    registerCsi({ final: "c" }, () => true);
    // DA2: CSI > c / CSI > 0 c
    registerCsi({ prefix: ">", final: "c" }, () => true);
    // DA3: CSI = c / CSI = 0 c
    registerCsi({ prefix: "=", final: "c" }, () => true);

    // DSR / CPR: CSI 5 n, CSI 6 n
    registerCsi({ final: "n" }, () => true);
    // Private DSR / DECXCPR / Color-scheme query: CSI ? 6 n, CSI ? 996 n
    registerCsi({ prefix: "?", final: "n" }, () => true);

    // DECRQM (ANSI & DEC private): CSI Ps $ p, CSI ? Ps $ p
    registerCsi({ intermediates: "$", final: "p" }, () => true);
    registerCsi({ prefix: "?", intermediates: "$", final: "p" }, () => true);

    // XTVERSION: CSI > q
    registerCsi({ prefix: ">", final: "q" }, () => true);

    // XTWINOPS queries only (14/16/18/19); allow title stack ops (22/23) and other non-queries
    registerCsi({ final: "t" }, (params) => {
        if (!Array.isArray(params) || params.length === 0) {
            return false;
        }
        const first = normalizeCsiParam(params[0]);
        return XTWINOPS_QUERY_PARAMS.has(first);
    });

    // DECSET private modes: suppress ?1004h (focus), ?2048h (in-band resize), ?9001h (win32-input)
    // while allowing all other private modes (e.g. ?2004h bracketed paste, ?1049h alt screen)
    // synchronously in-place so compound sequences like `\x1b[?1049;1004hX\x1b[?1049l` never reorder.
    const handleDecsetParams = (rawParams) => {
        if (rawParams && typeof rawParams.toArray === "function") {
            if (rawParams.length === 0) {
                return false;
            }
            const flat = rawParams.toArray().map(normalizeCsiParam);
            if (!flat.some((mode) => BLOCKED_DECSET_MODES.has(mode))) {
                return false;
            }
            const allowed = flat.filter(
                (mode) => !BLOCKED_DECSET_MODES.has(mode) && Number.isInteger(mode) && mode > 0,
            );
            if (allowed.length === 0) {
                return true;
            }
            if (typeof rawParams.reset === "function" && typeof rawParams.addParam === "function") {
                rawParams.reset();
                for (const mode of allowed) {
                    rawParams.addParam(mode);
                }
                return false;
            }
            if (typeof term._core?._inputHandler?.setModePrivate === "function") {
                term._core._inputHandler.setModePrivate({
                    length: allowed.length,
                    params: allowed,
                });
                return true;
            }
            return true;
        }
        if (!Array.isArray(rawParams) || rawParams.length === 0) {
            return false;
        }
        const flat = rawParams.map(normalizeCsiParam);
        const hasBlocked = flat.some((mode) => BLOCKED_DECSET_MODES.has(mode));
        if (!hasBlocked) {
            return false;
        }
        const allowed = flat.filter(
            (mode) => !BLOCKED_DECSET_MODES.has(mode) && Number.isInteger(mode) && mode > 0,
        );
        if (allowed.length > 0) {
            if (typeof term._core?._inputHandler?.setModePrivate === "function") {
                term._core._inputHandler.setModePrivate({
                    length: allowed.length,
                    params: allowed,
                });
            } else if (typeof term.write === "function") {
                term.write(`\x1b[?${allowed.join(";")}h`);
            }
        }
        return true;
    };

    if (typeof term._core?.registerCsiHandler === "function") {
        const d = term._core.registerCsiHandler({ prefix: "?", final: "h" }, handleDecsetParams);
        if (d && typeof d.dispose === "function") {
            disposables.push(d);
        }
    } else {
        registerCsi({ prefix: "?", final: "h" }, handleDecsetParams);
    }

    // DECRQSS (DCS $ q ... ST): suppress status-string replies
    if (typeof parser.registerDcsHandler === "function") {
        const d = parser.registerDcsHandler({ intermediates: "$", final: "q" }, () => true);
        if (d && typeof d.dispose === "function") {
            disposables.push(d);
        }
    }

    // OSC 4, 10, 11, 12: swallow color queries ("?" or ";?"), preserve normal color updates
    for (const oscId of [4, 10, 11, 12]) {
        registerOsc(oscId, (data) => isOscColorQuery(data));
    }

    return {
        dispose() {
            while (disposables.length > 0) {
                disposables.pop().dispose();
            }
        },
    };
}

function clampFontSize(px) {
    const n = Math.round(Number(px));
    if (!Number.isFinite(n)) {
        return DEFAULT_FONT_SIZE;
    }
    return Math.min(MAX_FONT_SIZE, Math.max(MIN_FONT_SIZE, n));
}

function readStoredFontSize() {
    try {
        const raw = globalThis.localStorage?.getItem(STORAGE_KEY_FONT_SIZE);
        return raw != null ? clampFontSize(raw) : DEFAULT_FONT_SIZE;
    } catch {
        return DEFAULT_FONT_SIZE;
    }
}

function writeStoredFontSize(px) {
    try {
        globalThis.localStorage?.setItem(STORAGE_KEY_FONT_SIZE, String(px));
    } catch {
        // Ignore storage errors in private browsing.
    }
}

/**
 * Create the Web xterm.js terminal pane controller with:
 * - Parser-level auto-reply suppression (zero onData filtering -> Ctrl+F3 passes verbatim)
 * - Decision 3 >= 80x25 target calculation & CSS transform aspect-fit scaling
 * - Non-hijacking auto-reconnect + explicit manual Fit button
 * - Control-plane focus/blur reporting via SetFocus
 */
export function createTerminalPane({
    stageEl,
    mountEl,
    wsClient,
    isDark = true,
    onInputTransform,
    onTransformChange,
    TerminalImpl = Terminal,
    FitAddonImpl = FitAddon,
} = {}) {
    if (!stageEl || !mountEl) {
        throw new Error("createTerminalPane requires stageEl and mountEl");
    }

    let fontSize = readStoredFontSize();
    let darkMode = Boolean(isDark);
    let terminal = null;
    let fitAddon = null;
    let suppressorHandle = null;
    let resizeObserver = null;
    let measureEl = null;
    let disposed = false;

    let currentTabId = null;
    let authoritativeCols = MIN_COLS;
    let authoritativeRows = MIN_ROWS;
    let windowFocused = typeof document !== "undefined" ? document.hasFocus() && document.visibilityState !== "hidden" : true;
    let bypassingInputTransform = false;
    const lastSeqByTab = new Map();

    function getDpr() {
        const dpr = Number(globalThis.devicePixelRatio);
        return Number.isFinite(dpr) && dpr > 0 ? dpr : 1;
    }

    function measureCellSize() {
        const dims = terminal?._core?._renderService?.dimensions?.css?.cell;
        if (dims && dims.width > 0 && dims.height > 0) {
            return { cellW: dims.width, cellH: dims.height };
        }
        if (typeof document !== "undefined") {
            if (!measureEl) {
                measureEl = document.createElement("span");
                measureEl.setAttribute("aria-hidden", "true");
                measureEl.style.position = "fixed";
                measureEl.style.top = "-9999px";
                measureEl.style.left = "-9999px";
                measureEl.style.visibility = "hidden";
                measureEl.style.whiteSpace = "pre";
                measureEl.style.lineHeight = "1.2";
                measureEl.textContent = "MMMMMMMMMM";
                document.body.appendChild(measureEl);
            }
            measureEl.style.fontFamily = FONT_FAMILY;
            measureEl.style.fontSize = `${fontSize}px`;
            const rect = measureEl.getBoundingClientRect();
            if (rect.width > 0 && rect.height > 0) {
                return { cellW: rect.width / 10, cellH: rect.height };
            }
        }
        return { cellW: fontSize * 0.6, cellH: Math.ceil(fontSize * 1.25) };
    }

    function measureStageSize() {
        const rect = stageEl.getBoundingClientRect();
        return {
            viewW: Math.max(0, rect.width || stageEl.clientWidth || 0),
            viewH: Math.max(0, rect.height || stageEl.clientHeight || 0),
        };
    }

    function computeLocalTarget() {
        const { viewW, viewH } = measureStageSize();
        const { cellW, cellH } = measureCellSize();
        const dpr = getDpr();
        const grid = computeTargetGrid(viewW, viewH, cellW, cellH);
        return {
            cols: grid.cols,
            rows: grid.rows,
            scale: grid.scale,
            cell_w_px: Math.max(1, Math.round(cellW * dpr)),
            cell_h_px: Math.max(1, Math.round(cellH * dpr)),
        };
    }

    function applyViewportTransform() {
        if (!terminal || disposed) {
            return null;
        }
        const { viewW, viewH } = measureStageSize();
        const { cellW, cellH } = measureCellSize();
        const tf = computeViewportTransform(
            authoritativeCols,
            authoritativeRows,
            viewW,
            viewH,
            cellW,
            cellH,
        );

        mountEl.style.width = `${Math.ceil(tf.gridW)}px`;
        mountEl.style.height = `${Math.ceil(tf.gridH)}px`;
        mountEl.style.transformOrigin = "0 0";
        if (tf.scale < 1) {
            mountEl.style.transform = `translate(${tf.offsetX.toFixed(2)}px, ${tf.offsetY.toFixed(2)}px) scale(${tf.scale})`;
        } else {
            mountEl.style.transform = "translate(0px, 0px)";
        }

        onTransformChange?.(tf);
        return tf;
    }

    function applyAuthoritativeSize(cols, rows) {
        const safeCols = Math.max(1, Math.floor(Number(cols) || MIN_COLS));
        const safeRows = Math.max(1, Math.floor(Number(rows) || MIN_ROWS));
        authoritativeCols = safeCols;
        authoritativeRows = safeRows;
        if (terminal && (terminal.cols !== safeCols || terminal.rows !== safeRows)) {
            terminal.resize(safeCols, safeRows);
        }
        applyViewportTransform();
    }

    function sendFocusState() {
        if (!wsClient?.isConnected?.()) {
            return;
        }
        wsClient.setFocus(currentTabId, Boolean(currentTabId && windowFocused));
    }

    function setWindowFocused(nextFocused) {
        const normalized = Boolean(nextFocused);
        if (normalized === windowFocused) {
            return;
        }
        windowFocused = normalized;
        sendFocusState();
    }

    function onWindowFocus() {
        const visible = typeof document === "undefined" || document.visibilityState !== "hidden";
        setWindowFocused(visible);
    }

    function onWindowBlur() {
        setWindowFocused(false);
    }

    function onVisibilityChange() {
        const visible = typeof document === "undefined" || document.visibilityState !== "hidden";
        const focused = typeof document === "undefined" ? true : document.hasFocus();
        setWindowFocused(visible && focused);
    }

    function ensureTerminal() {
        if (terminal) {
            return;
        }
        terminal = new TerminalImpl({
            cols: authoritativeCols,
            rows: authoritativeRows,
            fontSize,
            fontFamily: FONT_FAMILY,
            lineHeight: 1.2,
            scrollback: 5000,
            cursorBlink: true,
            allowProposedApi: false,
            theme: darkMode ? DARK_TERM_THEME : LIGHT_TERM_THEME,
        });
        fitAddon = new FitAddonImpl();
        terminal.loadAddon(fitAddon);
        terminal.open(mountEl);
        suppressorHandle = installAutoReplySuppressors(terminal);

        // Pass 100% of user input verbatim (NO escape-sequence regex filtering -> Ctrl+F3 preserved!)
        terminal.onData((data) => {
            sendInput(data);
        });
        terminal.onBinary((binaryStr) => {
            if (!currentTabId || !binaryStr) {
                return;
            }
            const bytes = new Uint8Array(binaryStr.length);
            for (let i = 0; i < binaryStr.length; i++) {
                bytes[i] = binaryStr.charCodeAt(i) & 0xff;
            }
            wsClient?.sendPtyInput(currentTabId, bytes);
        });

        if (typeof globalThis.ResizeObserver === "function") {
            resizeObserver = new ResizeObserver(() => {
                applyViewportTransform();
            });
            resizeObserver.observe(stageEl);
        }

        if (typeof globalThis.addEventListener === "function") {
            globalThis.addEventListener("focus", onWindowFocus);
            globalThis.addEventListener("blur", onWindowBlur);
        }
        if (typeof document !== "undefined") {
            document.addEventListener("visibilitychange", onVisibilityChange);
        }

        applyViewportTransform();
    }

    function sendInput(str) {
        if (!currentTabId || typeof str !== "string" || str.length === 0) {
            return;
        }
        const transformed =
            !bypassingInputTransform && typeof onInputTransform === "function"
                ? onInputTransform(str)
                : str;
        if (!transformed) {
            return;
        }
        wsClient?.sendPtyInput(currentTabId, transformed);
    }

    /**
     * Paste text through xterm.js (`terminal.paste`) so DEC mode `?2004h` bracketed paste
     * and newline normalization are respected, `\x1b[201~` end-marker injection is stripped,
     * and virtual keypad sticky `Ctrl`/`Alt` modifiers are bypassed.
     */
    function paste(text) {
        if (!currentTabId || typeof text !== "string" || text.length === 0) {
            return;
        }
        let sanitized = text;
        while (sanitized.includes("\x1b[201~")) {
            sanitized = sanitized.replaceAll("\x1b[201~", "");
        }
        if (sanitized.length === 0) {
            return;
        }
        ensureTerminal();
        if (terminal && typeof terminal.paste === "function") {
            const core = terminal._core;
            const addedTempTextarea = Boolean(core && !core.textarea);
            if (addedTempTextarea) {
                core.textarea = { value: "" };
            }
            bypassingInputTransform = true;
            try {
                terminal.paste(sanitized);
            } finally {
                bypassingInputTransform = false;
                if (addedTempTextarea) {
                    core.textarea = undefined;
                }
            }
            return;
        }
        const normalized = sanitized.replace(/\r?\n/g, "\r");
        wsClient?.sendPtyInput(currentTabId, normalized);
    }

    /**
     * Attach the pane to `tabId`.
     * - Initial manual attach (`isReconnect === false`): sends AttachTab + ResizeTab(..., "web_initial_attach").
     * - Auto-reconnect (`isReconnect === true`): sends AttachTab with lastSeq and NEVER resizes PTY.
     */
    function attachTab(tabId, { isReconnect = false, authoritativeSize = null } = {}) {
        if (disposed) {
            return;
        }
        const prevTabId = currentTabId;

        if (!tabId) {
            if (prevTabId && wsClient?.isConnected?.()) {
                wsClient.detachTab(prevTabId);
            }
            currentTabId = null;
            terminal?.reset();
            sendFocusState();
            return;
        }

        ensureTerminal();

        const switchedTab = prevTabId !== tabId;
        if (switchedTab && prevTabId && wsClient?.isConnected?.()) {
            wsClient.detachTab(prevTabId);
        }
        currentTabId = tabId;

        if (authoritativeSize && authoritativeSize.cols > 0 && authoritativeSize.rows > 0) {
            applyAuthoritativeSize(authoritativeSize.cols, authoritativeSize.rows);
        } else {
            applyViewportTransform();
        }

        if (switchedTab || !isReconnect) {
            lastSeqByTab.delete(tabId);
            terminal.reset();
        }

        const knownLastSeq = isReconnect ? (lastSeqByTab.get(tabId) ?? null) : null;
        wsClient?.attachTab(tabId, { lastSeq: knownLastSeq, preferSnapshot: false });

        // First manual attach requests initial grid sizing; auto-reconnect NEVER hijacks desktop size.
        if (!isReconnect) {
            const target = computeLocalTarget();
            wsClient?.resizeTab(tabId, {
                cols: target.cols,
                rows: target.rows,
                cell_w_px: target.cell_w_px,
                cell_h_px: target.cell_h_px,
                reason: "web_initial_attach",
            });
        }

        sendFocusState();
    }

    /**
     * Explicit user-triggered Fit action: resizes authoritative server PTY to fit current viewport.
     */
    function fitNow() {
        if (!currentTabId || !wsClient?.isConnected?.()) {
            return null;
        }
        ensureTerminal();
        const target = computeLocalTarget();
        wsClient.resizeTab(currentTabId, {
            cols: target.cols,
            rows: target.rows,
            cell_w_px: target.cell_w_px,
            cell_h_px: target.cell_h_px,
            reason: "manual_fit",
        });
        return target;
    }

    function handleWireFrame(frame) {
        if (!frame || !currentTabId || frame.tab_id !== currentTabId) {
            return;
        }
        ensureTerminal();

        if (frame.kind === "formatter_sync") {
            terminal.reset();
            applyAuthoritativeSize(frame.cols, frame.rows);
            if (frame.data && frame.data.byteLength > 0) {
                terminal.write(frame.data);
            }
            lastSeqByTab.set(frame.tab_id, frame.seq);
            return;
        }

        if (frame.kind === "pty_output") {
            const prevSeq = lastSeqByTab.get(frame.tab_id);
            if (prevSeq != null && frame.seq <= prevSeq) {
                return;
            }
            lastSeqByTab.set(frame.tab_id, frame.seq);
            if (frame.data && frame.data.byteLength > 0) {
                terminal.write(frame.data);
            }
            return;
        }

        if (frame.kind === "pty_resize") {
            const prevSeq = lastSeqByTab.get(frame.tab_id);
            if (prevSeq == null || frame.seq > prevSeq) {
                lastSeqByTab.set(frame.tab_id, frame.seq);
            }
            applyAuthoritativeSize(frame.cols, frame.rows);
        }
    }

    function handleTabResized(msg) {
        if (!msg || msg.tab_id !== currentTabId) {
            return;
        }
        // Control-plane TabResized broadcasts must never advance lastSeqByTab:
        // only ordered data-plane frames (formatter_sync, pty_output, pty_resize) advance it.
        applyAuthoritativeSize(msg.cols, msg.rows);
    }

    function handleResyncRequired(msg) {
        if (!msg || msg.tab_id !== currentTabId) {
            return;
        }
        lastSeqByTab.delete(msg.tab_id);
        wsClient?.attachTab(msg.tab_id, { lastSeq: null, preferSnapshot: false });
    }

    function setFontSize(px) {
        fontSize = clampFontSize(px);
        writeStoredFontSize(fontSize);
        if (terminal) {
            terminal.options.fontSize = fontSize;
            applyViewportTransform();
        }
        return fontSize;
    }

    function setDarkMode(nextDark) {
        darkMode = Boolean(nextDark);
        if (terminal) {
            terminal.options.theme = darkMode ? DARK_TERM_THEME : LIGHT_TERM_THEME;
        }
    }

    function focus() {
        terminal?.focus();
    }

    function dispose() {
        if (disposed) {
            return;
        }
        disposed = true;
        resizeObserver?.disconnect();
        resizeObserver = null;
        if (typeof globalThis.removeEventListener === "function") {
            globalThis.removeEventListener("focus", onWindowFocus);
            globalThis.removeEventListener("blur", onWindowBlur);
        }
        if (typeof document !== "undefined") {
            document.removeEventListener("visibilitychange", onVisibilityChange);
        }
        suppressorHandle?.dispose();
        suppressorHandle = null;
        terminal?.dispose();
        terminal = null;
        fitAddon = null;
        if (measureEl && measureEl.parentNode) {
            measureEl.parentNode.removeChild(measureEl);
            measureEl = null;
        }
        currentTabId = null;
        lastSeqByTab.clear();
    }

    return {
        attachTab,
        fitNow,
        computeLocalTarget,
        applyAuthoritativeSize,
        applyViewportTransform,
        handleWireFrame,
        handleTabResized,
        handleResyncRequired,
        sendInput,
        paste,
        setFontSize,
        getFontSize: () => fontSize,
        setDarkMode,
        getCurrentTabId: () => currentTabId,
        getAuthoritativeSize: () => ({ cols: authoritativeCols, rows: authoritativeRows }),
        focus,
        dispose,
    };
}
