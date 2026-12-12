use serde::{Deserialize, Serialize};

/// Global minimum logical PTY columns (Decision 3).
pub const MIN_COLS: u16 = 80;

/// Global minimum logical PTY rows (Decision 3).
pub const MIN_ROWS: u16 = 25;

/// Target logical terminal grid dimensions and associated display scale factor.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TargetGrid {
    pub cols: u16,
    pub rows: u16,
    pub scale: f32,
}

/// Viewport rendering transform mapping a `(cols, rows)` logical grid into a viewport.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ViewportTransform {
    pub offset_x: f32,
    pub offset_y: f32,
    pub scale: f32,
    pub scaled_w: f32,
    pub scaled_h: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub cols: u16,
    pub rows: u16,
}

impl ViewportTransform {
    /// Strict unscaled `1:1` top-left viewport transform for desktop clients.
    ///
    /// Keeps `scale = 1.0`, `offset_x = 0.0`, and `offset_y = 0.0` so desktop
    /// terminals never shrink the font even when the viewport is smaller than `80×25`.
    pub fn unscaled(pty_cols: u16, pty_rows: u16, cell_w: f32, cell_h: f32) -> Self {
        let safe_cell_w = if cell_w.is_finite() && cell_w > 0.0 {
            cell_w
        } else {
            0.0
        };
        let safe_cell_h = if cell_h.is_finite() && cell_h > 0.0 {
            cell_h
        } else {
            0.0
        };
        let (scaled_w, scaled_h) = if pty_cols == 0
            || pty_rows == 0
            || safe_cell_w == 0.0
            || safe_cell_h == 0.0
        {
            (0.0, 0.0)
        } else {
            (
                (pty_cols as f64 * safe_cell_w as f64) as f32,
                (pty_rows as f64 * safe_cell_h as f64) as f32,
            )
        };
        Self {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 1.0,
            scaled_w,
            scaled_h,
            cell_w: safe_cell_w,
            cell_h: safe_cell_h,
            cols: pty_cols,
            rows: pty_rows,
        }
    }
}

fn clamp_u16_dim(val: f64, min_val: u16) -> u16 {
    if !val.is_finite() || val <= min_val as f64 {
        return min_val;
    }
    if val >= u16::MAX as f64 {
        return u16::MAX;
    }
    (val.floor() as u16).max(min_val)
}

/// Computes the target logical PTY grid (`cols >= 80`, `rows >= 25`) for a viewport
/// of `(view_w, view_h)` pixels with unscaled base cell dimensions `(cell_w, cell_h)`.
///
/// When either axis fits fewer cells than the minimum (`80×25`), computes the aspect-fit
/// scale `s` for the clamped grid and expands the non-limiting axis to fill the viewport.
pub fn compute_target_grid(view_w: f32, view_h: f32, cell_w: f32, cell_h: f32) -> TargetGrid {
    if !view_w.is_finite()
        || !view_h.is_finite()
        || !cell_w.is_finite()
        || !cell_h.is_finite()
        || view_w <= 0.0
        || view_h <= 0.0
        || cell_w <= 0.0
        || cell_h <= 0.0
    {
        return TargetGrid {
            cols: MIN_COLS,
            rows: MIN_ROWS,
            scale: 1.0,
        };
    }

    let vw = view_w as f64;
    let vh = view_h as f64;
    let cw = cell_w as f64;
    let ch = cell_h as f64;

    let fit_cols = (vw / cw).floor();
    let fit_rows = (vh / ch).floor();

    let min_cols_f = MIN_COLS as f64;
    let min_rows_f = MIN_ROWS as f64;

    if fit_cols >= min_cols_f && fit_rows >= min_rows_f {
        return TargetGrid {
            cols: clamp_u16_dim(fit_cols, MIN_COLS),
            rows: clamp_u16_dim(fit_rows, MIN_ROWS),
            scale: 1.0,
        };
    }

    let base_cols = fit_cols.max(min_cols_f);
    let base_rows = fit_rows.max(min_rows_f);
    let sx = vw / (base_cols * cw);
    let sy = vh / (base_rows * ch);
    let s = sx.min(sy);

    if !s.is_finite() || s <= 0.0 {
        return TargetGrid {
            cols: MIN_COLS,
            rows: MIN_ROWS,
            scale: 1.0,
        };
    }

    let target_cols = clamp_u16_dim(vw / (cw * s), MIN_COLS);
    let target_rows = clamp_u16_dim(vh / (ch * s), MIN_ROWS);

    TargetGrid {
        cols: target_cols,
        rows: target_rows,
        scale: s as f32,
    }
}

/// Computes the target logical PTY grid (`cols >= 80`, `rows >= 25`) for desktop clients.
///
/// Desktop stops shrinking the logical grid at `80×25` and NEVER scales the font
/// (`scale` is always `1.0`).
pub fn compute_desktop_target_grid(
    view_w: f32,
    view_h: f32,
    cell_w: f32,
    cell_h: f32,
) -> TargetGrid {
    if !view_w.is_finite()
        || !view_h.is_finite()
        || !cell_w.is_finite()
        || !cell_h.is_finite()
        || view_w <= 0.0
        || view_h <= 0.0
        || cell_w <= 0.0
        || cell_h <= 0.0
    {
        return TargetGrid {
            cols: MIN_COLS,
            rows: MIN_ROWS,
            scale: 1.0,
        };
    }

    let fit_cols = (view_w as f64 / cell_w as f64).floor();
    let fit_rows = (view_h as f64 / cell_h as f64).floor();

    TargetGrid {
        cols: clamp_u16_dim(fit_cols, MIN_COLS),
        rows: clamp_u16_dim(fit_rows, MIN_ROWS),
        scale: 1.0,
    }
}

/// Computes the render placement and uniform scale factor for displaying an authoritative
/// `(pty_cols, pty_rows)` grid inside a `(view_w, view_h)` viewport.
///
/// - If `grid_px <= view_px` on both axes: strict 1:1 top-left alignment (`scale = 1.0`, no upscaling).
/// - Otherwise: centered aspect-fit scaled by `min(view_w / grid_w, view_h / grid_h)`.
pub fn compute_viewport_transform(
    pty_cols: u16,
    pty_rows: u16,
    view_w: f32,
    view_h: f32,
    cell_w: f32,
    cell_h: f32,
) -> ViewportTransform {
    if pty_cols == 0
        || pty_rows == 0
        || !view_w.is_finite()
        || !view_h.is_finite()
        || !cell_w.is_finite()
        || !cell_h.is_finite()
        || view_w <= 0.0
        || view_h <= 0.0
        || cell_w <= 0.0
        || cell_h <= 0.0
    {
        return ViewportTransform {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 1.0,
            scaled_w: 0.0,
            scaled_h: 0.0,
            cell_w: if cell_w.is_finite() && cell_w > 0.0 {
                cell_w
            } else {
                0.0
            },
            cell_h: if cell_h.is_finite() && cell_h > 0.0 {
                cell_h
            } else {
                0.0
            },
            cols: pty_cols,
            rows: pty_rows,
        };
    }

    let vw = view_w as f64;
    let vh = view_h as f64;
    let grid_w = pty_cols as f64 * cell_w as f64;
    let grid_h = pty_rows as f64 * cell_h as f64;

    if grid_w <= vw && grid_h <= vh {
        return ViewportTransform {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 1.0,
            scaled_w: grid_w as f32,
            scaled_h: grid_h as f32,
            cell_w,
            cell_h,
            cols: pty_cols,
            rows: pty_rows,
        };
    }

    let scale = (vw / grid_w).min(vh / grid_h);
    let scaled_w = grid_w * scale;
    let scaled_h = grid_h * scale;
    let offset_x = ((vw - scaled_w) * 0.5).max(0.0);
    let offset_y = ((vh - scaled_h) * 0.5).max(0.0);

    ViewportTransform {
        offset_x: offset_x as f32,
        offset_y: offset_y as f32,
        scale: scale as f32,
        scaled_w: scaled_w as f32,
        scaled_h: scaled_h as f32,
        cell_w,
        cell_h,
        cols: pty_cols,
        rows: pty_rows,
    }
}

/// Inverse-maps viewport pixel coordinates `(x, y)` back to 0-indexed terminal cell `(col, row)`.
///
/// Returns `None` if `(x, y)` falls outside the rendered terminal rectangle (e.g., letterbox margins).
pub fn inverse_map_point(x: f32, y: f32, tf: &ViewportTransform) -> Option<(u16, u16)> {
    if !x.is_finite()
        || !y.is_finite()
        || tf.cols == 0
        || tf.rows == 0
        || !tf.scale.is_finite()
        || tf.scale <= 0.0
        || !tf.cell_w.is_finite()
        || !tf.cell_h.is_finite()
        || tf.cell_w <= 0.0
        || tf.cell_h <= 0.0
        || !tf.scaled_w.is_finite()
        || !tf.scaled_h.is_finite()
        || tf.scaled_w <= 0.0
        || tf.scaled_h <= 0.0
        || !tf.offset_x.is_finite()
        || !tf.offset_y.is_finite()
    {
        return None;
    }

    let lx = x as f64 - tf.offset_x as f64;
    let ly = y as f64 - tf.offset_y as f64;
    if lx < 0.0 || ly < 0.0 || lx >= tf.scaled_w as f64 || ly >= tf.scaled_h as f64 {
        return None;
    }

    let scaled_cell_w = tf.cell_w as f64 * tf.scale as f64;
    let scaled_cell_h = tf.cell_h as f64 * tf.scale as f64;
    if scaled_cell_w <= 0.0 || scaled_cell_h <= 0.0 {
        return None;
    }

    let col = ((lx / scaled_cell_w).floor() as u64).min((tf.cols - 1) as u64) as u16;
    let row = ((ly / scaled_cell_h).floor() as u64).min((tf.rows - 1) as u64) as u16;
    Some((col, row))
}
