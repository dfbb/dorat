/**
 * Global minimum logical PTY grid dimensions and aspect-fit viewport transform math (Decision 3).
 * Exact JS mirror of crates/dorat-core/src/grid.rs.
 */

export const MIN_COLS = 80;
export const MIN_ROWS = 25;

const U16_MAX = 0xffff;
const MOBILE_UA_RE = /Android|iPhone|iPad|iPod|Mobile|IEMobile|Opera Mini|BlackBerry|webOS/i;
const NARROW_TOUCH_SCREEN_MAX_PX = 900;

function clampDim(val, minVal) {
    if (!Number.isFinite(val) || val <= minVal) {
        return minVal;
    }
    if (val >= U16_MAX) {
        return U16_MAX;
    }
    return Math.max(minVal, Math.floor(val));
}

/**
 * Detect whether the current Web client is a mobile/touch device where
 * font/canvas downscaling below 80x25 should be allowed.
 *
 * Desktop browsers (including touchscreen laptops with a fine primary pointer
 * and desktop-width screen) return false so text always stays crisp at 1:1.
 */
export function isMobileWebClient(env = globalThis) {
    if (!env || typeof env !== "object") {
        return false;
    }

    if (typeof env.matchMedia === "function") {
        try {
            if (env.matchMedia("(pointer: coarse)")?.matches) {
                return true;
            }
        } catch {
            // Ignore malformed matchMedia implementations.
        }
    }

    const nav = env.navigator;
    if (nav?.userAgentData?.mobile === true) {
        return true;
    }

    const ua = typeof nav?.userAgent === "string" ? nav.userAgent : (typeof env.userAgent === "string" ? env.userAgent : "");
    if (ua && MOBILE_UA_RE.test(ua)) {
        return true;
    }

    const maxTouchPoints = Number(nav?.maxTouchPoints ?? env.maxTouchPoints ?? 0);
    if (Number.isFinite(maxTouchPoints) && maxTouchPoints > 0) {
        const screenW = Number(env.screen?.width);
        const width =
            Number.isFinite(screenW) && screenW > 0
                ? screenW
                : Number(env.innerWidth);
        if (Number.isFinite(width) && width > 0 && width <= NARROW_TOUCH_SCREEN_MAX_PX) {
            return true;
        }
    }

    return false;
}

/**
 * Compute the target logical PTY grid (cols >= 80, rows >= 25) and display scale factor
 * for a viewport of (viewW, viewH) CSS/device pixels with unscaled base cell size (cellW, cellH).
 *
 * When either axis fits fewer cells than 80x25, computes the limiting scale factor s and expands
 * the non-limiting axis to fill the viewport (e.g. portrait 390x700 @ 8x16 -> 80x71, scale 390/640).
 */
export function computeTargetGrid(viewW, viewH, cellW, cellH) {
    if (
        !Number.isFinite(viewW) ||
        !Number.isFinite(viewH) ||
        !Number.isFinite(cellW) ||
        !Number.isFinite(cellH) ||
        viewW <= 0 ||
        viewH <= 0 ||
        cellW <= 0 ||
        cellH <= 0
    ) {
        return { cols: MIN_COLS, rows: MIN_ROWS, scale: 1 };
    }

    const fitCols = Math.floor(viewW / cellW);
    const fitRows = Math.floor(viewH / cellH);

    if (fitCols >= MIN_COLS && fitRows >= MIN_ROWS) {
        return {
            cols: clampDim(fitCols, MIN_COLS),
            rows: clampDim(fitRows, MIN_ROWS),
            scale: 1,
        };
    }

    const baseCols = Math.max(fitCols, MIN_COLS);
    const baseRows = Math.max(fitRows, MIN_ROWS);
    const sx = viewW / (baseCols * cellW);
    const sy = viewH / (baseRows * cellH);
    const scale = Math.min(sx, sy);

    if (!Number.isFinite(scale) || scale <= 0) {
        return { cols: MIN_COLS, rows: MIN_ROWS, scale: 1 };
    }

    const cols = clampDim(viewW / (cellW * scale), MIN_COLS);
    const rows = clampDim(viewH / (cellH * scale), MIN_ROWS);

    return { cols, rows, scale };
}

/**
 * Client-aware target grid calculation:
 * - Mobile web (`allowScale: true`): preserves full aspect-fit scaling below 80x25.
 * - Desktop web (`allowScale: false`): clamps grid to >= 80x25 with `scale: 1` always.
 */
export function computeTargetGridForClient(viewW, viewH, cellW, cellH, { allowScale = true } = {}) {
    if (allowScale) {
        return computeTargetGrid(viewW, viewH, cellW, cellH);
    }
    if (
        !Number.isFinite(viewW) ||
        !Number.isFinite(viewH) ||
        !Number.isFinite(cellW) ||
        !Number.isFinite(cellH) ||
        viewW <= 0 ||
        viewH <= 0 ||
        cellW <= 0 ||
        cellH <= 0
    ) {
        return { cols: MIN_COLS, rows: MIN_ROWS, scale: 1 };
    }
    const fitCols = Math.floor(viewW / cellW);
    const fitRows = Math.floor(viewH / cellH);
    return {
        cols: clampDim(fitCols, MIN_COLS),
        rows: clampDim(fitRows, MIN_ROWS),
        scale: 1,
    };
}

/**
 * Compute the placement and uniform scale factor for rendering an authoritative
 * (ptyCols, ptyRows) grid inside a (viewW, viewH) viewport.
 *
 * - If gridPx <= viewPx on both axes: strict 1:1 top-left alignment (scale = 1, offsetX = 0, offsetY = 0).
 * - Otherwise: centered aspect-fit scaled by min(viewW / gridW, viewH / gridH).
 */
export function computeViewportTransform(ptyCols, ptyRows, viewW, viewH, cellW, cellH) {
    const validCellW = Number.isFinite(cellW) && cellW > 0 ? cellW : 0;
    const validCellH = Number.isFinite(cellH) && cellH > 0 ? cellH : 0;

    if (
        !Number.isFinite(ptyCols) ||
        !Number.isFinite(ptyRows) ||
        ptyCols <= 0 ||
        ptyRows <= 0 ||
        !Number.isFinite(viewW) ||
        !Number.isFinite(viewH) ||
        viewW <= 0 ||
        viewH <= 0 ||
        validCellW <= 0 ||
        validCellH <= 0
    ) {
        return {
            offsetX: 0,
            offsetY: 0,
            scale: 1,
            scaledW: 0,
            scaledH: 0,
            gridW: 0,
            gridH: 0,
            cellW: validCellW,
            cellH: validCellH,
            cols: ptyCols > 0 ? Math.floor(ptyCols) : 0,
            rows: ptyRows > 0 ? Math.floor(ptyRows) : 0,
        };
    }

    const cols = Math.floor(ptyCols);
    const rows = Math.floor(ptyRows);
    const gridW = cols * validCellW;
    const gridH = rows * validCellH;

    if (gridW <= viewW && gridH <= viewH) {
        return {
            offsetX: 0,
            offsetY: 0,
            scale: 1,
            scaledW: gridW,
            scaledH: gridH,
            gridW,
            gridH,
            cellW: validCellW,
            cellH: validCellH,
            cols,
            rows,
        };
    }

    const scale = Math.min(viewW / gridW, viewH / gridH);
    const scaledW = gridW * scale;
    const scaledH = gridH * scale;
    const offsetX = Math.max(0, (viewW - scaledW) * 0.5);
    const offsetY = Math.max(0, (viewH - scaledH) * 0.5);

    return {
        offsetX,
        offsetY,
        scale,
        scaledW,
        scaledH,
        gridW,
        gridH,
        cellW: validCellW,
        cellH: validCellH,
        cols,
        rows,
    };
}

/**
 * Client-aware viewport transform:
 * - When `allowScale === false` (desktop web): NEVER shrinks/scales (`scale` is always 1,
 *   `offsetX = 0`, `offsetY = 0`, `scaledW = gridW`, `scaledH = gridH`).
 * - When `allowScale === true` (mobile web): computes the aspect-fit scale against the
 *   baseline font cell size (`cellW / zoomFactor`, `cellH / zoomFactor`) so user font zoom
 *   (`A+`/`A-`) scales rendered characters linearly instead of being cancelled out by auto-fit.
 */
export function computeViewportTransformForClient(
    ptyCols,
    ptyRows,
    viewW,
    viewH,
    cellW,
    cellH,
    { allowScale = true, zoomFactor = 1 } = {},
) {
    const validCellW = Number.isFinite(cellW) && cellW > 0 ? cellW : 0;
    const validCellH = Number.isFinite(cellH) && cellH > 0 ? cellH : 0;

    if (!allowScale) {
        if (
            !Number.isFinite(ptyCols) ||
            !Number.isFinite(ptyRows) ||
            ptyCols <= 0 ||
            ptyRows <= 0 ||
            validCellW <= 0 ||
            validCellH <= 0
        ) {
            return {
                offsetX: 0,
                offsetY: 0,
                scale: 1,
                scaledW: 0,
                scaledH: 0,
                gridW: 0,
                gridH: 0,
                cellW: validCellW,
                cellH: validCellH,
                cols: ptyCols > 0 ? Math.floor(ptyCols) : 0,
                rows: ptyRows > 0 ? Math.floor(ptyRows) : 0,
            };
        }

        const cols = Math.floor(ptyCols);
        const rows = Math.floor(ptyRows);
        const gridW = cols * validCellW;
        const gridH = rows * validCellH;

        return {
            offsetX: 0,
            offsetY: 0,
            scale: 1,
            scaledW: gridW,
            scaledH: gridH,
            gridW,
            gridH,
            cellW: validCellW,
            cellH: validCellH,
            cols,
            rows,
        };
    }

    const safeZoom = Number.isFinite(zoomFactor) && zoomFactor > 0 ? zoomFactor : 1;
    if (safeZoom === 1) {
        return computeViewportTransform(ptyCols, ptyRows, viewW, viewH, cellW, cellH);
    }

    if (
        !Number.isFinite(ptyCols) ||
        !Number.isFinite(ptyRows) ||
        ptyCols <= 0 ||
        ptyRows <= 0 ||
        !Number.isFinite(viewW) ||
        !Number.isFinite(viewH) ||
        viewW <= 0 ||
        viewH <= 0 ||
        validCellW <= 0 ||
        validCellH <= 0
    ) {
        return {
            offsetX: 0,
            offsetY: 0,
            scale: 1,
            scaledW: 0,
            scaledH: 0,
            gridW: 0,
            gridH: 0,
            cellW: validCellW,
            cellH: validCellH,
            cols: ptyCols > 0 ? Math.floor(ptyCols) : 0,
            rows: ptyRows > 0 ? Math.floor(ptyRows) : 0,
        };
    }

    const cols = Math.floor(ptyCols);
    const rows = Math.floor(ptyRows);
    const gridW = cols * validCellW;
    const gridH = rows * validCellH;
    const baseGridW = gridW / safeZoom;
    const baseGridH = gridH / safeZoom;

    if (baseGridW <= viewW && baseGridH <= viewH) {
        return {
            offsetX: 0,
            offsetY: 0,
            scale: 1,
            scaledW: gridW,
            scaledH: gridH,
            gridW,
            gridH,
            cellW: validCellW,
            cellH: validCellH,
            cols,
            rows,
        };
    }

    const scale = Math.min(viewW / baseGridW, viewH / baseGridH);
    const scaledW = gridW * scale;
    const scaledH = gridH * scale;
    const offsetX = Math.max(0, (viewW - scaledW) * 0.5);
    const offsetY = Math.max(0, (viewH - scaledH) * 0.5);

    return {
        offsetX,
        offsetY,
        scale,
        scaledW,
        scaledH,
        gridW,
        gridH,
        cellW: validCellW,
        cellH: validCellH,
        cols,
        rows,
    };
}

/**
 * Inverse-map viewport pixel coordinates (x, y) back to 0-indexed terminal cell { col, row }.
 * Returns null if (x, y) falls outside the rendered terminal rectangle (letterbox margins).
 */
export function inverseMapPoint(x, y, tf) {
    if (
        !tf ||
        !Number.isFinite(x) ||
        !Number.isFinite(y) ||
        tf.cols <= 0 ||
        tf.rows <= 0 ||
        !Number.isFinite(tf.scale) ||
        tf.scale <= 0 ||
        !Number.isFinite(tf.cellW) ||
        !Number.isFinite(tf.cellH) ||
        tf.cellW <= 0 ||
        tf.cellH <= 0 ||
        !Number.isFinite(tf.scaledW) ||
        !Number.isFinite(tf.scaledH) ||
        tf.scaledW <= 0 ||
        tf.scaledH <= 0 ||
        !Number.isFinite(tf.offsetX) ||
        !Number.isFinite(tf.offsetY)
    ) {
        return null;
    }

    const lx = x - tf.offsetX;
    const ly = y - tf.offsetY;
    if (lx < 0 || ly < 0 || lx >= tf.scaledW || ly >= tf.scaledH) {
        return null;
    }

    const scaledCellW = tf.cellW * tf.scale;
    const scaledCellH = tf.cellH * tf.scale;
    if (scaledCellW <= 0 || scaledCellH <= 0) {
        return null;
    }

    const col = Math.min(tf.cols - 1, Math.floor(lx / scaledCellW));
    const row = Math.min(tf.rows - 1, Math.floor(ly / scaledCellH));
    return { col, row };
}
