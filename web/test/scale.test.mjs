import test from "node:test";
import assert from "node:assert/strict";

import {
    MIN_COLS,
    MIN_ROWS,
    computeTargetGrid,
    computeViewportTransform,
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
