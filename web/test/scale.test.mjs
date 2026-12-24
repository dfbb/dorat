import test from "node:test";
import assert from "node:assert/strict";

import {
    MIN_COLS,
    MIN_ROWS,
    isMobileWebClient,
    computeTargetGrid,
    computeTargetGridForClient,
    computeViewportTransform,
    computeViewportTransformForClient,
    inverseMapPoint,
} from "../js/scale.js";

test("global minimum grid constants are 80x25", () => {
    assert.equal(MIN_COLS, 80);
    assert.equal(MIN_ROWS, 25);
});

test("computeTargetGrid portrait phone 390x700 at 8x16 yields exact 80x71 and scale 390/640", () => {
    const grid = computeTargetGrid(390, 700, 8, 16);
    assert.equal(grid.cols, 80);
    assert.equal(grid.rows, 71);
    assert.ok(Math.abs(grid.scale - 390 / 640) < 1e-12, `expected scale ${390 / 640}, got ${grid.scale}`);
});

test("computeTargetGrid desktop 1200x800 at 8x16 yields 150x50 with scale 1", () => {
    const grid = computeTargetGrid(1200, 800, 8, 16);
    assert.deepEqual(grid, { cols: 150, rows: 50, scale: 1 });
});

test("computeTargetGrid exact 80x25 boundary yields 80x25 with scale 1", () => {
    const grid = computeTargetGrid(640, 400, 8, 16);
    assert.deepEqual(grid, { cols: 80, rows: 25, scale: 1 });
});

test("computeTargetGrid short wide viewport expands cols to fill width", () => {
    // 1200x300 at 8x16: fitCols=150 >= 80, fitRows=18 < 25
    // baseCols=150, baseRows=25 => sx=1, sy=300/400=0.75 => s=0.75
    // targetCols = floor(1200 / (8 * 0.75)) = 200, targetRows = 25
    const grid = computeTargetGrid(1200, 300, 8, 16);
    assert.equal(grid.cols, 200);
    assert.equal(grid.rows, 25);
    assert.ok(Math.abs(grid.scale - 0.75) < 1e-12);
});

test("computeTargetGrid tiny viewport with both axes below minimum still respects >= 80x25", () => {
    // 320x200 at 8x16 => sx = 320/640 = 0.5, sy = 200/400 = 0.5 => 80x25 @ 0.5
    const grid = computeTargetGrid(320, 200, 8, 16);
    assert.equal(grid.cols, 80);
    assert.equal(grid.rows, 25);
    assert.ok(Math.abs(grid.scale - 0.5) < 1e-12);
});

test("computeTargetGrid guards non-positive and non-finite inputs", () => {
    assert.deepEqual(computeTargetGrid(0, 700, 8, 16), { cols: 80, rows: 25, scale: 1 });
    assert.deepEqual(computeTargetGrid(390, -10, 8, 16), { cols: 80, rows: 25, scale: 1 });
    assert.deepEqual(computeTargetGrid(NaN, 700, 8, 16), { cols: 80, rows: 25, scale: 1 });
    assert.deepEqual(computeTargetGrid(390, 700, 0, 16), { cols: 80, rows: 25, scale: 1 });
});

test("computeViewportTransform uses 1:1 top-left alignment when gridPx <= viewPx (no upscaling)", () => {
    const tf = computeViewportTransform(80, 25, 1200, 800, 8, 16);
    assert.equal(tf.scale, 1);
    assert.equal(tf.offsetX, 0);
    assert.equal(tf.offsetY, 0);
    assert.equal(tf.scaledW, 640);
    assert.equal(tf.scaledH, 400);
    assert.equal(tf.cols, 80);
    assert.equal(tf.rows, 25);
});

test("computeViewportTransform centers and aspect-fits when gridPx > viewPx", () => {
    // 160x45 at 8x16 => grid 1280x720 inside 800x600
    // scale = min(800/1280, 600/720) = 0.625
    // scaled = 800x450 => offsetX = 0, offsetY = 75
    const tf = computeViewportTransform(160, 45, 800, 600, 8, 16);
    assert.ok(Math.abs(tf.scale - 0.625) < 1e-12);
    assert.equal(tf.offsetX, 0);
    assert.ok(Math.abs(tf.offsetY - 75) < 1e-12);
    assert.ok(Math.abs(tf.scaledW - 800) < 1e-12);
    assert.ok(Math.abs(tf.scaledH - 450) < 1e-12);

    // Inverse hit-testing: letterbox above/below returns null; inside maps accurately
    assert.equal(inverseMapPoint(100, 10, tf), null);
    assert.equal(inverseMapPoint(100, 550, tf), null);
    assert.deepEqual(inverseMapPoint(0, 75, tf), { col: 0, row: 0 });
    // Each scaled cell is 5x10 px
    assert.deepEqual(inverseMapPoint(50, 125, tf), { col: 10, row: 5 });
    assert.deepEqual(inverseMapPoint(799.9, 524.9, tf), { col: 159, row: 44 });
});

test("computeViewportTransform centers horizontally when height is the limiting axis", () => {
    // 80x50 at 8x16 => grid 640x800 inside 800x400
    // scale = min(800/640, 400/800) = 0.5 => scaled 320x400 => offsetX = 240, offsetY = 0
    const tf = computeViewportTransform(80, 50, 800, 400, 8, 16);
    assert.ok(Math.abs(tf.scale - 0.5) < 1e-12);
    assert.ok(Math.abs(tf.offsetX - 240) < 1e-12);
    assert.equal(tf.offsetY, 0);
    assert.equal(inverseMapPoint(239, 100, tf), null);
    assert.deepEqual(inverseMapPoint(240, 0, tf), { col: 0, row: 0 });
});

test("computeViewportTransform matches portrait 80x71 inside 390x700 cleanly", () => {
    const grid = computeTargetGrid(390, 700, 8, 16);
    const tf = computeViewportTransform(grid.cols, grid.rows, 390, 700, 8, 16);
    assert.ok(Math.abs(tf.scale - 390 / 640) < 1e-12);
    assert.equal(tf.offsetX, 0);
    assert.ok(tf.scaledH <= 700 + 1e-9);
    assert.ok(tf.offsetY >= 0);
});

test("isMobileWebClient detects coarse pointer, mobile UA, and narrow touch screens while keeping desktop false", () => {
    // Coarse primary pointer -> mobile
    assert.equal(
        isMobileWebClient({
            matchMedia: (q) => ({ matches: q === "(pointer: coarse)" }),
            navigator: { userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", maxTouchPoints: 0 },
        }),
        true,
    );

    // Mobile User-Agent -> mobile
    assert.equal(
        isMobileWebClient({
            matchMedia: () => ({ matches: false }),
            navigator: { userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) Mobile/15E148" },
        }),
        true,
    );
    assert.equal(
        isMobileWebClient({
            navigator: { userAgent: "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36" },
        }),
        true,
    );
    assert.equal(
        isMobileWebClient({
            navigator: { userAgentData: { mobile: true }, userAgent: "Chrome" },
        }),
        true,
    );

    // maxTouchPoints > 0 && narrow screen -> mobile
    assert.equal(
        isMobileWebClient({
            matchMedia: () => ({ matches: false }),
            navigator: { userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", maxTouchPoints: 5 },
            screen: { width: 768, height: 1024 },
            innerWidth: 768,
        }),
        true,
    );
    assert.equal(
        isMobileWebClient({
            navigator: { maxTouchPoints: 5 },
            innerWidth: 390,
        }),
        true,
    );

    // Desktop browser (even with narrow resized window < 80x25!) -> false
    assert.equal(
        isMobileWebClient({
            matchMedia: () => ({ matches: false }),
            navigator: {
                userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/126.0.0.0",
                maxTouchPoints: 0,
            },
            screen: { width: 1728, height: 1117 },
            innerWidth: 420,
        }),
        false,
    );

    // Touchscreen desktop/laptop with fine primary pointer and wide screen resized narrow -> false
    assert.equal(
        isMobileWebClient({
            matchMedia: () => ({ matches: false }),
            navigator: {
                userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/126.0.0.0",
                maxTouchPoints: 10,
            },
            screen: { width: 1920, height: 1080 },
            innerWidth: 480,
        }),
        false,
    );

    // Empty / non-browser environment -> false
    assert.equal(isMobileWebClient({}), false);
    assert.equal(isMobileWebClient(null), false);
});

test("computeViewportTransformForClient keeps desktop (allowScale: false) at scale 1 even below 80x25", () => {
    // 80x25 grid (640x400 px) inside a narrow 480x300 desktop browser window
    const desktopNarrow = computeViewportTransformForClient(80, 25, 480, 300, 8, 16, { allowScale: false });
    assert.equal(desktopNarrow.scale, 1);
    assert.equal(desktopNarrow.offsetX, 0);
    assert.equal(desktopNarrow.offsetY, 0);
    assert.equal(desktopNarrow.scaledW, 640);
    assert.equal(desktopNarrow.scaledH, 400);
    assert.equal(desktopNarrow.gridW, 640);
    assert.equal(desktopNarrow.gridH, 400);

    // 160x45 remote desktop tab (1280x720 px) inside 800x600 desktop browser window
    const desktopLargeTab = computeViewportTransformForClient(160, 45, 800, 600, 8, 16, { allowScale: false });
    assert.equal(desktopLargeTab.scale, 1);
    assert.equal(desktopLargeTab.offsetX, 0);
    assert.equal(desktopLargeTab.offsetY, 0);
    assert.equal(desktopLargeTab.scaledW, 1280);
    assert.equal(desktopLargeTab.scaledH, 720);

    // Mobile (allowScale: true) scales and centers properly below 80x25
    const mobileNarrow = computeViewportTransformForClient(80, 25, 320, 400, 8, 16, { allowScale: true });
    assert.ok(Math.abs(mobileNarrow.scale - 0.5) < 1e-12);
    assert.equal(mobileNarrow.offsetX, 0);
    assert.ok(Math.abs(mobileNarrow.offsetY - 100) < 1e-12);
    assert.ok(Math.abs(mobileNarrow.scaledW - 320) < 1e-12);
    assert.ok(Math.abs(mobileNarrow.scaledH - 200) < 1e-12);
});

test("computeTargetGridForClient clamps desktop to >= 80x25 with scale 1 and scales mobile below 80x25", () => {
    const desktopSmall = computeTargetGridForClient(390, 700, 8, 16, { allowScale: false });
    assert.deepEqual(desktopSmall, { cols: 80, rows: 43, scale: 1 });

    const desktopTiny = computeTargetGridForClient(320, 200, 8, 16, { allowScale: false });
    assert.deepEqual(desktopTiny, { cols: 80, rows: 25, scale: 1 });

    const mobileSmall = computeTargetGridForClient(390, 700, 8, 16, { allowScale: true });
    assert.equal(mobileSmall.cols, 80);
    assert.equal(mobileSmall.rows, 71);
    assert.ok(Math.abs(mobileSmall.scale - 390 / 640) < 1e-12);
});

test("computeViewportTransformForClient preserves mobile font zoom factor instead of cancelling A+/A-", () => {
    // Baseline 14px (cell 8x16) on portrait phone 390x700 with 80x25 grid
    const base = computeViewportTransformForClient(80, 25, 390, 700, 8, 16, {
        allowScale: true,
        zoomFactor: 1,
    });
    const baseVisualCellW = base.cellW * base.scale;
    const baseVisualCellH = base.cellH * base.scale;
    assert.ok(Math.abs(base.scaledW - 390) < 1e-9);

    // Zoomed in to 21px (1.5x -> cell 12x24): rendered cell size must grow by 1.5x
    const zoomedIn = computeViewportTransformForClient(80, 25, 390, 700, 12, 24, {
        allowScale: true,
        zoomFactor: 1.5,
    });
    assert.ok(Math.abs(zoomedIn.scale - base.scale) < 1e-12);
    assert.ok(Math.abs(zoomedIn.cellW * zoomedIn.scale - baseVisualCellW * 1.5) < 1e-9);
    assert.ok(Math.abs(zoomedIn.cellH * zoomedIn.scale - baseVisualCellH * 1.5) < 1e-9);
    assert.ok(zoomedIn.scaledW > 390, "zoomed mobile grid should exceed viewport width so it can scroll");
    assert.equal(zoomedIn.offsetX, 0, "overflowing horizontal axis must start at left edge");

    // Zoomed out to 10.5px (0.75x -> cell 6x12): rendered cell size shrinks by 0.75x
    const zoomedOut = computeViewportTransformForClient(80, 25, 390, 700, 6, 12, {
        allowScale: true,
        zoomFactor: 0.75,
    });
    assert.ok(Math.abs(zoomedOut.scale - base.scale) < 1e-12);
    assert.ok(Math.abs(zoomedOut.cellW * zoomedOut.scale - baseVisualCellW * 0.75) < 1e-9);
    assert.ok(zoomedOut.offsetX > 0 && zoomedOut.offsetY > 0);

    // Tablet 800x600 where 14px 80x25 (640x400) already fits 1:1 -> zoomed 22px stays crisp scale=1
    const tabletZoomed = computeViewportTransformForClient(80, 25, 800, 600, 12.6, 25.2, {
        allowScale: true,
        zoomFactor: 22 / 14,
    });
    assert.equal(tabletZoomed.scale, 1);
    assert.equal(tabletZoomed.offsetX, 0);
    assert.equal(tabletZoomed.offsetY, 0);
    assert.ok(tabletZoomed.scaledW > 800);
});
