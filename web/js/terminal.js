import { Terminal } from "../vendor/xterm.mjs";
import { FitAddon } from "../vendor/addon-fit.mjs";
import {
    MIN_COLS,
    MIN_ROWS,
    isMobileWebClient,
    computeTargetGridForClient,
    computeViewportTransformForClient,
} from "./scale.js";

const STORAGE_KEY_FONT_SIZE = "dorat_web_font_size";
const DEFAULT_FONT_SIZE = 14;
const MIN_FONT_SIZE = 10;
const MAX_FONT_SIZE = 32;
const FONT_FAMILY = '"JetBrains Mono", ui-monospace, "SF Mono", Menlo, Monaco, "Cascadia Mono", Consolas, monospace';

/**
 * Bounded client-side pending write queue high-water mark (8 MiB).
 * Prevents xterm.js's internal 50 MB write buffer cap from throwing uncaught errors.
 */
export const MAX_PENDING_WRITE_BYTES = 8 * 1024 * 1024;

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

const ANSI_THEME_KEYS = Object.freeze([
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "white",
    "brightBlack",
    "brightRed",
    "brightGreen",
    "brightYellow",
    "brightBlue",
    "brightMagenta",
    "brightCyan",
    "brightWhite",
]);

function normalizeThemeColor(value) {
    if (typeof value !== "string") {
        return null;
    }
    const trimmed = value.trim();
    if (/^#[0-9a-fA-F]{6}$/.test(trimmed)) {
        return trimmed.toLowerCase();
    }
    if (/^#[0-9a-fA-F]{3}$/.test(trimmed)) {
        const [, r, g, b] = trimmed;
        return `#${r}${r}${g}${g}${b}${b}`.toLowerCase();
    }
    if (/^rgba?\(\s*[\d.]+\s*,\s*[\d.]+\s*,\s*[\d.]+(\s*,\s*[\d.]+)?\s*\)$/i.test(trimmed)) {
        return trimmed;
    }
    return null;
}

function isDarkHexColor(hex) {
    if (typeof hex !== "string" || !/^#[0-9a-f]{6}$/i.test(hex)) {
        return true;
    }
    const r = parseInt(hex.slice(1, 3), 16);
    const g = parseInt(hex.slice(3, 5), 16);
    const b = parseInt(hex.slice(5, 7), 16);
    return 0.2126 * r + 0.7152 * g + 0.0722 * b < 128;
}

/**
 * Convert a server `WebThemePayload` into an xterm.js `ITheme` object.
 * Returns `null` if `themePayload` is not an object.
 */
export function buildXtermThemeFromPayload(themePayload) {
    if (!themePayload || typeof themePayload !== "object") {
        return null;
    }
    const bg = normalizeThemeColor(themePayload.background);
    const isDark =
        typeof themePayload.is_dark === "boolean"
            ? themePayload.is_dark
            : bg
              ? isDarkHexColor(bg)
              : true;
    const base = isDark ? DARK_TERM_THEME : LIGHT_TERM_THEME;
    const theme = {
        ...base,
        background: bg || base.background,
        foreground: normalizeThemeColor(themePayload.foreground) || base.foreground,
        cursor: normalizeThemeColor(themePayload.cursor) || base.cursor,
        cursorAccent:
            normalizeThemeColor(themePayload.cursor_text) ||
            normalizeThemeColor(themePayload.cursorAccent) ||
            bg ||
            base.cursorAccent,
        selectionBackground:
            normalizeThemeColor(themePayload.selection_bg) ||
            normalizeThemeColor(themePayload.selectionBackground) ||
            base.selectionBackground,
    };
    const selFg =
        normalizeThemeColor(themePayload.selection_fg) ||
        normalizeThemeColor(themePayload.selectionForeground);
    if (selFg) {
        theme.selectionForeground = selFg;
    }
    if (Array.isArray(themePayload.palette)) {
        for (let i = 0; i < ANSI_THEME_KEYS.length; i += 1) {
            const c = normalizeThemeColor(themePayload.palette[i]);
            if (c) {
                theme[ANSI_THEME_KEYS[i]] = c;
            }
        }
    }
    return theme;
}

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

    // DECSTR (CSI ! p): xterm.js softReset() clears bracketedPasteMode and synchronizedOutput
    // (DEC 2026), unlike libghostty-vt. Preserve both across soft reset to match server state.
    const handleDecstr = (params) => {
        const coreService = term._core?.coreService;
        const inputHandler = term._core?._inputHandler;
        if (!coreService?.decPrivateModes || typeof inputHandler?.softReset !== "function") {
            return false;
        }
        const savedBracketedPaste = coreService.decPrivateModes.bracketedPasteMode;
        const savedSyncOutput = coreService.decPrivateModes.synchronizedOutput;
        inputHandler.softReset(params);
        coreService.decPrivateModes.bracketedPasteMode = savedBracketedPaste;
        coreService.decPrivateModes.synchronizedOutput = savedSyncOutput;
        return true;
    };
    if (typeof term._core?.registerCsiHandler === "function") {
        const d = term._core.registerCsiHandler({ intermediates: "!", final: "p" }, handleDecstr);
        if (d && typeof d.dispose === "function") {
            disposables.push(d);
        }
    } else {
        registerCsi({ intermediates: "!", final: "p" }, handleDecstr);
    }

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

function mergeChunks(chunks, totalBytes) {
    if (chunks.length === 1) {
        return chunks[0];
    }
    const merged = new Uint8Array(totalBytes);
    let offset = 0;
    for (let i = 0; i < chunks.length; i++) {
        merged.set(chunks[i], offset);
        offset += chunks[i].byteLength;
    }
    return merged;
}

/**
 * Create the Web xterm.js terminal pane controller with:
 * - Parser-level auto-reply suppression (zero onData filtering -> Ctrl+F3 passes verbatim)
 * - Strict generation-tagged bounded FIFO async queue serializing write/resize/reset
 * - Full xterm Terminal disposal & recreation on tab switch and formatter_sync
 * - Mobile-only aspect-fit scaling below 80x25 (desktop stays crisp 1:1 with scrollable stage)
 * - Non-hijacking auto-reconnect + explicit manual Fit button
 * - Server restart, seq-gap, and empty-tab_id ResyncRequired detection
 * - Control-plane focus/blur reporting via SetFocus
 */
export function createTerminalPane({
    stageEl,
    mountEl,
    wsClient,
    isDark = true,
    allowScale,
    maxPendingWriteBytes = MAX_PENDING_WRITE_BYTES,
    onInputTransform,
    onTransformChange,
    onAutoCopySelection,
    TerminalImpl = Terminal,
    FitAddonImpl = FitAddon,
} = {}) {
    if (!stageEl || !mountEl) {
        throw new Error("createTerminalPane requires stageEl and mountEl");
    }

    const effectiveMaxPendingBytes =
        Number.isFinite(Number(maxPendingWriteBytes)) && Number(maxPendingWriteBytes) > 0
            ? Math.floor(Number(maxPendingWriteBytes))
            : MAX_PENDING_WRITE_BYTES;

    let fontSize = readStoredFontSize();
    let darkMode = Boolean(isDark);
    let activeServerTheme = null;
    let terminal = null;
    let fitAddon = null;
    let suppressorHandle = null;
    let resizeObserver = null;
    let measureEl = null;
    let paneListenersInstalled = false;
    let fontsReadyHooked = false;
    let fontRafId = null;
    let disposed = false;
    let leftDragActive = false;
    let selectionChangedDuringDrag = false;
    let selectionDisposable = null;

    let currentTabId = null;
    let authoritativeCols = MIN_COLS;
    let authoritativeRows = MIN_ROWS;
    let windowFocused = typeof document !== "undefined" ? document.hasFocus() && document.visibilityState !== "hidden" : true;
    let bypassingInputTransform = false;
    const lastSeqByTab = new Map();

    // Generation-tagged FIFO async operation queue
    let queueGen = 0;
    let opQueue = [];
    let queueBusy = false;
    let pendingWriteBytes = 0;
    let awaitingFullSyncTabId = null;

    // Server identity tracking for restart detection on Welcome
    let hasSeenWelcome = false;
    let lastServerInstanceId = null;
    let lastServerPid = null;

    function shouldAllowScale() {
        if (typeof allowScale === "function") {
            return Boolean(allowScale());
        }
        if (typeof allowScale === "boolean") {
            return allowScale;
        }
        return isMobileWebClient(globalThis);
    }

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
            viewW: Math.max(0, stageEl.clientWidth || rect.width || 0),
            viewH: Math.max(0, stageEl.clientHeight || rect.height || 0),
        };
    }

    function computeLocalTarget() {
        const { viewW, viewH } = measureStageSize();
        const { cellW, cellH } = measureCellSize();
        const dpr = getDpr();
        const grid = computeTargetGridForClient(viewW, viewH, cellW, cellH, {
            allowScale: shouldAllowScale(),
        });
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
        const scalingAllowed = shouldAllowScale();
        const zoomFactor = fontSize / DEFAULT_FONT_SIZE;
        const tf = computeViewportTransformForClient(
            authoritativeCols,
            authoritativeRows,
            viewW,
            viewH,
            cellW,
            cellH,
            { allowScale: scalingAllowed, zoomFactor },
        );

        const overflowsViewport =
            viewW > 0 &&
            viewH > 0 &&
            (tf.scaledW > viewW + 0.5 || tf.scaledH > viewH + 0.5);

        stageEl.classList?.toggle("is-mobile-scaled", scalingAllowed && !overflowsViewport);
        stageEl.classList?.toggle("is-desktop-scrollable", !scalingAllowed || overflowsViewport);

        mountEl.style.width = `${Math.ceil(tf.gridW)}px`;
        mountEl.style.height = `${Math.ceil(tf.gridH)}px`;
        mountEl.style.transformOrigin = "0 0";
        if (scalingAllowed && tf.scale < 1) {
            mountEl.style.transform = `translate(${tf.offsetX.toFixed(2)}px, ${tf.offsetY.toFixed(2)}px) scale(${tf.scale})`;
        } else {
            mountEl.style.transform = "translate(0px, 0px)";
        }

        onTransformChange?.(tf);
        return tf;
    }

    function resetQueue() {
        queueGen += 1;
        opQueue = [];
        queueBusy = false;
        pendingWriteBytes = 0;
    }

    function disposeTerminalInstance() {
        leftDragActive = false;
        selectionChangedDuringDrag = false;
        selectionDisposable?.dispose?.();
        selectionDisposable = null;
        suppressorHandle?.dispose();
        suppressorHandle = null;
        if (terminal) {
            terminal.dispose();
            terminal = null;
        }
        fitAddon = null;
        if (typeof mountEl.replaceChildren === "function") {
            mountEl.replaceChildren();
        }
    }

    function onStageMouseDown(ev) {
        if (disposed) {
            return;
        }
        if (ev && typeof ev.button === "number" && ev.button !== 0) {
            return;
        }
        leftDragActive = true;
        selectionChangedDuringDrag = false;
    }

    function onWindowMouseUp(ev) {
        if (!leftDragActive) {
            return;
        }
        if (ev && typeof ev.button === "number" && ev.button !== 0) {
            return;
        }
        const hadSelectionChange = selectionChangedDuringDrag;
        leftDragActive = false;
        selectionChangedDuringDrag = false;
        if (!hadSelectionChange || disposed || typeof onAutoCopySelection !== "function") {
            return;
        }
        const text = getSelectedText();
        if (text.length > 0) {
            onAutoCopySelection(text);
        }
    }

    function installPaneListeners() {
        if (paneListenersInstalled || disposed) {
            return;
        }
        paneListenersInstalled = true;

        if (typeof globalThis.ResizeObserver === "function") {
            resizeObserver = new ResizeObserver(() => {
                applyViewportTransform();
            });
            resizeObserver.observe(stageEl);
        }

        if (typeof stageEl.addEventListener === "function") {
            stageEl.addEventListener("mousedown", onStageMouseDown, true);
        }
        if (typeof globalThis.addEventListener === "function") {
            globalThis.addEventListener("focus", onWindowFocus);
            globalThis.addEventListener("blur", onWindowBlur);
            globalThis.addEventListener("mouseup", onWindowMouseUp);
        }
        if (typeof document !== "undefined") {
            document.addEventListener("visibilitychange", onVisibilityChange);
            if (!fontsReadyHooked && document.fonts?.ready && typeof document.fonts.ready.then === "function") {
                fontsReadyHooked = true;
                document.fonts.ready
                    .then(() => {
                        if (!disposed) {
                            terminal?._core?._charSizeService?.measure?.();
                            terminal?._core?._renderService?.clear?.();
                            applyViewportTransform();
                            if (terminal && typeof terminal.refresh === "function") {
                                terminal.refresh(0, Math.max(0, (terminal.rows || 1) - 1));
                            }
                        }
                    })
                    .catch(() => {});
            }
        }
    }

    function mountTerminalInstance() {
        if (disposed) {
            return;
        }
        installPaneListeners();

        const inst = new TerminalImpl({
            cols: authoritativeCols,
            rows: authoritativeRows,
            fontSize,
            fontFamily: FONT_FAMILY,
            lineHeight: 1.2,
            scrollback: 5000,
            cursorBlink: true,
            allowProposedApi: false,
            theme: activeServerTheme || (darkMode ? DARK_TERM_THEME : LIGHT_TERM_THEME),
        });
        terminal = inst;
        fitAddon = new FitAddonImpl();
        inst.loadAddon(fitAddon);
        inst.open(mountEl);
        suppressorHandle = installAutoReplySuppressors(inst);

        // Pass 100% of user input verbatim (NO escape-sequence regex filtering -> Ctrl+F3 preserved!)
        inst.onData((data) => {
            if (terminal !== inst || disposed) {
                return;
            }
            sendInput(data);
        });
        inst.onBinary((binaryStr) => {
            if (terminal !== inst || disposed || !currentTabId || !binaryStr) {
                return;
            }
            const bytes = new Uint8Array(binaryStr.length);
            for (let i = 0; i < binaryStr.length; i++) {
                bytes[i] = binaryStr.charCodeAt(i) & 0xff;
            }
            wsClient?.sendPtyInput(currentTabId, bytes);
        });
        if (typeof inst.onSelectionChange === "function") {
            selectionDisposable = inst.onSelectionChange(() => {
                if (terminal !== inst || disposed) {
                    return;
                }
                if (leftDragActive) {
                    selectionChangedDuringDrag = true;
                }
            });
        }

        applyViewportTransform();
    }

    function recreateTerminal() {
        if (disposed) {
            return;
        }
        const wasFocused = Boolean(
            terminal &&
                typeof document !== "undefined" &&
                typeof mountEl.contains === "function" &&
                document.activeElement &&
                mountEl.contains(document.activeElement),
        );
        resetQueue();
        disposeTerminalInstance();
        mountTerminalInstance();
        if (wasFocused) {
            terminal?.focus?.();
        }
    }

    function ensureTerminal() {
        if (!terminal && !disposed) {
            mountTerminalInstance();
        }
    }

    function requestFullResync(tabId) {
        if (!tabId || disposed) {
            return;
        }
        lastSeqByTab.delete(tabId);
        awaitingFullSyncTabId = tabId;
        if (tabId === currentTabId) {
            recreateTerminal();
        }
        wsClient?.attachTab(tabId, { lastSeq: null, preferSnapshot: false });
    }

    function pumpQueue() {
        if (queueBusy || disposed) {
            return;
        }

        while (opQueue.length > 0 && !disposed) {
            const op = opQueue.shift();
            if (!op || op.gen !== queueGen) {
                continue;
            }
            if (!terminal) {
                continue;
            }

            if (op.kind === "reset") {
                terminal.reset();
                continue;
            }

            if (op.kind === "resize") {
                authoritativeCols = op.cols;
                authoritativeRows = op.rows;
                if (terminal.cols !== op.cols || terminal.rows !== op.rows) {
                    terminal.resize(op.cols, op.rows);
                }
                applyViewportTransform();
                continue;
            }

            if (op.kind === "write") {
                const merged = mergeChunks(op.chunks, op.bytes);
                const opGen = op.gen;
                const opBytes = op.bytes;
                const opTabId = op.tabId;
                const targetTerminal = terminal;

                // Real xterm.js (`write(data, cb)`) and async mocks have write.length >= 2;
                // support legacy 1-arg synchronous test stubs `write(data)` cleanly too.
                const usesCallback =
                    typeof targetTerminal.write === "function" && targetTerminal.write.length >= 2;

                if (!usesCallback) {
                    try {
                        targetTerminal.write(merged);
                    } catch {
                        requestFullResync(opTabId);
                        return;
                    }
                    if (opGen === queueGen) {
                        pendingWriteBytes = Math.max(0, pendingWriteBytes - opBytes);
                    }
                    continue;
                }

                queueBusy = true;
                let settled = false;
                let inSyncCall = true;
                const onDone = () => {
                    if (settled) {
                        return;
                    }
                    settled = true;
                    if (opGen !== queueGen) {
                        return;
                    }
                    pendingWriteBytes = Math.max(0, pendingWriteBytes - opBytes);
                    queueBusy = false;
                    if (!inSyncCall) {
                        pumpQueue();
                    }
                };

                try {
                    targetTerminal.write(merged, onDone);
                } catch {
                    inSyncCall = false;
                    if (opGen === queueGen) {
                        queueBusy = false;
                    }
                    requestFullResync(opTabId);
                    return;
                }
                inSyncCall = false;

                if (!settled) {
                    // Async xterm write is in flight; strictly pause queue until callback fires.
                    return;
                }
            }
        }
    }

    function enqueueWrite(tabId, rawData, { seq, bypassHighWaterMark = false } = {}) {
        const bytes = rawData instanceof Uint8Array ? rawData : new Uint8Array(rawData ?? 0);
        if (bytes.byteLength === 0) {
            if (seq !== undefined) {
                lastSeqByTab.set(tabId, seq);
            }
            return true;
        }

        if (!bypassHighWaterMark && pendingWriteBytes + bytes.byteLength > effectiveMaxPendingBytes) {
            requestFullResync(tabId);
            return false;
        }

        const tail = opQueue.length > 0 ? opQueue[opQueue.length - 1] : null;
        if (tail && tail.kind === "write" && tail.gen === queueGen && tail.tabId === tabId) {
            tail.chunks.push(bytes);
            tail.bytes += bytes.byteLength;
        } else {
            opQueue.push({
                kind: "write",
                gen: queueGen,
                tabId,
                chunks: [bytes],
                bytes: bytes.byteLength,
            });
        }
        pendingWriteBytes += bytes.byteLength;
        if (seq !== undefined) {
            lastSeqByTab.set(tabId, seq);
        }
        pumpQueue();
        return true;
    }

    function enqueueResize(tabId, cols, rows) {
        const safeCols = Math.max(1, Math.floor(Number(cols) || MIN_COLS));
        const safeRows = Math.max(1, Math.floor(Number(rows) || MIN_ROWS));
        opQueue.push({
            kind: "resize",
            gen: queueGen,
            tabId,
            cols: safeCols,
            rows: safeRows,
        });
        pumpQueue();
    }

    function enqueueReset() {
        opQueue.push({
            kind: "reset",
            gen: queueGen,
        });
        pumpQueue();
    }

    function applyAuthoritativeSize(cols, rows) {
        if (disposed) {
            return;
        }
        const safeCols = Math.max(1, Math.floor(Number(cols) || MIN_COLS));
        const safeRows = Math.max(1, Math.floor(Number(rows) || MIN_ROWS));
        if (!terminal) {
            authoritativeCols = safeCols;
            authoritativeRows = safeRows;
            return;
        }
        enqueueResize(currentTabId, safeCols, safeRows);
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
        leftDragActive = false;
        selectionChangedDuringDrag = false;
        setWindowFocused(false);
    }

    function onVisibilityChange() {
        const visible = typeof document === "undefined" || document.visibilityState !== "hidden";
        const focused = typeof document === "undefined" ? true : document.hasFocus();
        setWindowFocused(visible && focused);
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
        terminal?.scrollToBottom?.();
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
        terminal?.scrollToBottom?.();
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
     * Inspect `Welcome.server_instance_id` and `Welcome.server_pid`.
     * If either changed from the previous connection (server restarted), wipe ALL
     * `lastSeqByTab`, recreate/reset the active terminal, and signal callers to force
     * a fresh `last_seq: null` attach.
     */
    function handleServerWelcome(msg) {
        const nextInstanceId =
            typeof msg?.server_instance_id === "string" && msg.server_instance_id.length > 0
                ? msg.server_instance_id
                : null;
        const nextPid =
            typeof msg?.server_pid === "number" && Number.isFinite(msg.server_pid)
                ? msg.server_pid
                : null;

        let serverChanged = false;
        if (hasSeenWelcome) {
            if (nextInstanceId !== lastServerInstanceId || nextPid !== lastServerPid) {
                serverChanged = true;
            }
        }

        hasSeenWelcome = true;
        lastServerInstanceId = nextInstanceId;
        lastServerPid = nextPid;

        if (serverChanged) {
            lastSeqByTab.clear();
            awaitingFullSyncTabId = null;
            if (terminal) {
                recreateTerminal();
            } else {
                resetQueue();
            }
        }

        return { serverChanged };
    }

    /**
     * Attach the pane to `tabId`.
     * - Tab switch / initial manual attach / fresh sync: disposes and recreates the xterm Terminal
     *   instance (incrementing queue generation and discarding any stale queued chunks).
     * - Initial manual attach (`isReconnect === false`): sends AttachTab + ResizeTab(..., "web_initial_attach").
     * - Auto-reconnect (`isReconnect === true`): sends AttachTab with lastSeq (or null if invalidated) and NEVER resizes PTY.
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
            awaitingFullSyncTabId = null;
            resetQueue();
            disposeTerminalInstance();
            sendFocusState();
            return;
        }

        const switchedTab = prevTabId !== tabId;
        if (switchedTab && prevTabId && wsClient?.isConnected?.()) {
            wsClient.detachTab(prevTabId);
        }
        currentTabId = tabId;
        awaitingFullSyncTabId = null;

        const knownLastSeq = isReconnect && !switchedTab ? (lastSeqByTab.get(tabId) ?? null) : null;
        const needsFreshTerminal = switchedTab || !isReconnect || knownLastSeq === null || !terminal;

        if (needsFreshTerminal) {
            lastSeqByTab.delete(tabId);
            if (authoritativeSize && authoritativeSize.cols > 0 && authoritativeSize.rows > 0) {
                authoritativeCols = Math.max(1, Math.floor(Number(authoritativeSize.cols) || MIN_COLS));
                authoritativeRows = Math.max(1, Math.floor(Number(authoritativeSize.rows) || MIN_ROWS));
            }
            recreateTerminal();
        } else {
            // Incremental resume on the same tab: keep current grid dimensions until ordered
            // PtyResizeEvent / FormatterSync frames arrive on the data plane.
            applyViewportTransform();
        }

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
        if (!frame || !currentTabId || frame.tab_id !== currentTabId || disposed) {
            return;
        }

        if (frame.kind === "formatter_sync") {
            awaitingFullSyncTabId = null;
            authoritativeCols = Math.max(1, Math.floor(Number(frame.cols) || MIN_COLS));
            authoritativeRows = Math.max(1, Math.floor(Number(frame.rows) || MIN_ROWS));
            // Recreate xterm Terminal instance so any queued writes or internal _writeBuffer
            // from before resync can never bleed into the fresh authoritative frame.
            recreateTerminal();
            if (frame.data && frame.data.byteLength > 0) {
                enqueueWrite(frame.tab_id, frame.data, {
                    seq: frame.seq,
                    bypassHighWaterMark: true,
                });
            } else {
                lastSeqByTab.set(frame.tab_id, frame.seq);
            }
            return;
        }

        if (awaitingFullSyncTabId === frame.tab_id) {
            // Drop stale in-flight data frames while waiting for requested FormatterSync.
            return;
        }

        ensureTerminal();

        if (frame.kind === "pty_output") {
            const prevSeq = lastSeqByTab.get(frame.tab_id);
            if (prevSeq !== undefined && frame.seq <= prevSeq) {
                return;
            }
            if (prevSeq !== undefined && frame.seq > prevSeq + 1) {
                requestFullResync(frame.tab_id);
                return;
            }
            enqueueWrite(frame.tab_id, frame.data ?? new Uint8Array(0), { seq: frame.seq });
            return;
        }

        if (frame.kind === "pty_resize") {
            const prevSeq = lastSeqByTab.get(frame.tab_id);
            if (prevSeq !== undefined && frame.seq <= prevSeq) {
                return;
            }
            if (prevSeq !== undefined && frame.seq > prevSeq + 1) {
                requestFullResync(frame.tab_id);
                return;
            }
            lastSeqByTab.set(frame.tab_id, frame.seq);
            enqueueResize(frame.tab_id, frame.cols, frame.rows);
        }
    }

    function handleTabResized(_msg) {
        // Control-plane TabResized updates state.tabSizes metadata in app.js ONLY.
        // While attached to a tab, NEVER advance lastSeqByTab and NEVER call terminal.resize()
        // out-of-band ahead of ordered data-plane PtyResizeEvent / FormatterSync frames.
    }

    function handleResyncRequired(msg) {
        if (!msg || disposed) {
            return;
        }
        const targetTabId = typeof msg.tab_id === "string" ? msg.tab_id.trim() : "";
        if (!targetTabId) {
            // Empty or null tab_id invalidates ALL tabs and re-attaches active tab with last_seq: null.
            lastSeqByTab.clear();
            if (currentTabId) {
                requestFullResync(currentTabId);
            } else {
                awaitingFullSyncTabId = null;
                if (terminal) {
                    recreateTerminal();
                } else {
                    resetQueue();
                }
            }
            return;
        }

        lastSeqByTab.delete(targetTabId);
        if (targetTabId === currentTabId) {
            requestFullResync(targetTabId);
        }
    }

    function setFontSize(px) {
        fontSize = clampFontSize(px);
        writeStoredFontSize(fontSize);
        if (terminal) {
            terminal.options.fontSize = fontSize;
            applyViewportTransform();
            if (typeof globalThis.requestAnimationFrame === "function") {
                if (fontRafId !== null && typeof globalThis.cancelAnimationFrame === "function") {
                    globalThis.cancelAnimationFrame(fontRafId);
                }
                fontRafId = globalThis.requestAnimationFrame(() => {
                    fontRafId = null;
                    if (!disposed) {
                        applyViewportTransform();
                    }
                });
            }
        }
        return fontSize;
    }

    function setDarkMode(nextDark) {
        darkMode = Boolean(nextDark);
        if (terminal && !activeServerTheme) {
            terminal.options.theme = darkMode ? DARK_TERM_THEME : LIGHT_TERM_THEME;
        }
    }

    function setServerTheme(themePayload) {
        const xtermTheme = buildXtermThemeFromPayload(themePayload);
        if (!xtermTheme) {
            return null;
        }
        activeServerTheme = xtermTheme;
        darkMode =
            typeof themePayload.is_dark === "boolean"
                ? themePayload.is_dark
                : isDarkHexColor(xtermTheme.background);
        if (terminal) {
            terminal.options.theme = xtermTheme;
            if (typeof terminal.refresh === "function") {
                terminal.refresh(0, Math.max(0, (terminal.rows || 1) - 1));
            }
        }
        return xtermTheme;
    }

    function resetSessionState() {
        hasSeenWelcome = false;
        lastServerInstanceId = null;
        lastServerPid = null;
        awaitingFullSyncTabId = null;
        lastSeqByTab.clear();
        attachTab(null);
    }

    function focus() {
        terminal?.focus();
    }

    function hasSelection() {
        return Boolean(terminal?.hasSelection?.());
    }

    function getSelectedText() {
        if (!terminal?.hasSelection?.()) {
            return "";
        }
        const text = terminal.getSelection?.();
        return typeof text === "string" ? text : "";
    }

    function clearSelection() {
        terminal?.clearSelection?.();
    }

    function isMouseTrackingEnabled() {
        const mode = terminal?.modes?.mouseTrackingMode;
        return typeof mode === "string" && mode !== "none";
    }

    function dispose() {
        if (disposed) {
            return;
        }
        disposed = true;
        if (fontRafId !== null && typeof globalThis.cancelAnimationFrame === "function") {
            globalThis.cancelAnimationFrame(fontRafId);
            fontRafId = null;
        }
        resizeObserver?.disconnect();
        resizeObserver = null;
        if (paneListenersInstalled) {
            paneListenersInstalled = false;
            if (typeof stageEl.removeEventListener === "function") {
                stageEl.removeEventListener("mousedown", onStageMouseDown, true);
            }
            if (typeof globalThis.removeEventListener === "function") {
                globalThis.removeEventListener("focus", onWindowFocus);
                globalThis.removeEventListener("blur", onWindowBlur);
                globalThis.removeEventListener("mouseup", onWindowMouseUp);
            }
            if (typeof document !== "undefined") {
                document.removeEventListener("visibilitychange", onVisibilityChange);
            }
        }
        resetQueue();
        disposeTerminalInstance();
        if (measureEl && measureEl.parentNode) {
            measureEl.parentNode.removeChild(measureEl);
            measureEl = null;
        }
        currentTabId = null;
        awaitingFullSyncTabId = null;
        hasSeenWelcome = false;
        lastServerInstanceId = null;
        lastServerPid = null;
        lastSeqByTab.clear();
    }

    return {
        attachTab,
        fitNow,
        computeLocalTarget,
        applyAuthoritativeSize,
        applyViewportTransform,
        enqueueReset,
        handleServerWelcome,
        handleWireFrame,
        handleTabResized,
        handleResyncRequired,
        resetSessionState,
        sendInput,
        paste,
        setFontSize,
        getFontSize: () => fontSize,
        setDarkMode,
        setServerTheme,
        getServerTheme: () => (activeServerTheme ? { ...activeServerTheme } : null),
        getFontFamily: () => FONT_FAMILY,
        getCurrentTabId: () => currentTabId,
        getAuthoritativeSize: () => ({ cols: authoritativeCols, rows: authoritativeRows }),
        getLastSeq: (tabId) => lastSeqByTab.get(tabId),
        getPendingWriteBytes: () => pendingWriteBytes,
        getQueueGeneration: () => queueGen,
        getTerminal: () => terminal,
        hasSelection,
        getSelectedText,
        clearSelection,
        isMouseTrackingEnabled,
        focus,
        dispose,
    };
}
