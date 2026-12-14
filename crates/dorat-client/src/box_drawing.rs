//! Procedural Box Drawing (`U+2500..=U+257F`), Block Elements (`U+2580..=U+259F`),
//! and Powerline (`U+E0B0..=U+E0BF`) geometry & mask generator.
//!
//! Ported from `3rd/tildaz/src/box_drawing.zig` and `3rd/tildaz/src/renderer/block_element.zig`,
//! extended to cover all 10 Unicode Quadrant Block Elements (`U+2596..=U+259F`) so the entire
//! `U+2500..=U+259F` block renders seamlessly across adjacent cells without font fallback gaps.

/// A cell-local rectangle in pixels relative to the cell's top-left corner `(0, 0)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Alpha / anti-aliasing coverage in `(0.0, 1.0]`.
    pub alpha: f32,
}

/// Maximum rectangles emitted for any single cell glyph (guards huge scaled cells).
pub const MAX_BOX_RECTS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Weight {
    None,
    Light,
    Heavy,
    Double,
}

#[derive(Debug, Clone, Copy)]
struct BoxDesc {
    up: Weight,
    down: Weight,
    left: Weight,
    right: Weight,
    dash: u8,
}

impl BoxDesc {
    const fn arms(up: Weight, down: Weight, left: Weight, right: Weight) -> Self {
        Self {
            up,
            down,
            left,
            right,
            dash: 0,
        }
    }

    const fn dashed(self, dash: u8) -> Self {
        Self { dash, ..self }
    }
}

/// Returns `true` if `ch` is in Unicode Box Drawing or Block Elements (`U+2500..=U+259F`).
pub fn is_box_drawing_or_block(ch: char) -> bool {
    matches!(ch as u32, 0x2500..=0x259F)
}

/// Returns `true` if `ch` is in the Powerline PUA range (`U+E0B0..=U+E0BF`).
pub fn is_powerline(ch: char) -> bool {
    matches!(ch as u32, 0xE0B0..=0xE0BF)
}

/// Returns `true` if `ch` is procedurally rendered (either via `box_drawing_rects`
/// or `rasterize_procedural_mask`).
pub fn is_procedural_glyph(ch: char) -> bool {
    is_box_drawing_or_block(ch) || is_powerline(ch)
}

/// Returns `true` if `ch` is rendered via `rasterize_procedural_mask`
/// (Powerline `U+E0B0..=U+E0BF`, rounded corners `U+256D..=U+2570`,
/// and diagonals `U+2571..=U+2573`).
pub fn is_procedural_mask_glyph(ch: char) -> bool {
    matches!(ch as u32, 0xE0B0..=0xE0BF | 0x256D..=0x2573)
}

/// Rasterizes an anti-aliased procedural coverage mask (`0..=255`, row-major
/// top-to-bottom) of length `(w_px as usize) * (h_px as usize)` for Powerline
/// (`U+E0B0..=U+E0BF`), rounded corners (`U+256D..=U+2570`), and diagonals
/// (`U+2571..=U+2573`).
///
/// Returns `None` if `!is_procedural_mask_glyph(ch)` or `w_px == 0 || h_px == 0`.
pub fn rasterize_procedural_mask(ch: char, w_px: u32, h_px: u32) -> Option<Vec<u8>> {
    if !is_procedural_mask_glyph(ch) || w_px == 0 || h_px == 0 {
        return None;
    }
    let w = w_px as usize;
    let h = h_px as usize;
    let len = w.checked_mul(h)?;
    let mut buf = vec![0u8; len];
    let cp = ch as u32;
    let cw = w_px as f32;
    let ch_f = h_px as f32;

    if (0xE0B0..=0xE0BF).contains(&cp) {
        rasterize_powerline(cp, w, cw, ch_f, &mut buf);
    } else if (0x2571..=0x2573).contains(&cp) {
        rasterize_diagonals(cp, w, cw, ch_f, &mut buf);
    } else {
        rasterize_rounded_corner(cp, w, cw, ch_f, &mut buf);
    }

    Some(buf)
}

/// Generates cell-local procedural rectangles for straight Box Drawing
/// (`U+2500..=U+256C`, `U+2574..=U+257F`) and Block Elements (`U+2580..=U+259F`).
///
/// Returns `None` for procedural mask glyphs (`is_procedural_mask_glyph(ch)`)
/// and for characters that should go through the normal font glyph pipeline.
pub fn box_drawing_rects(ch: char, cell_w: f32, cell_h: f32) -> Option<Vec<BoxRect>> {
    if !is_procedural_glyph(ch) || is_procedural_mask_glyph(ch) {
        return None;
    }
    if !cell_w.is_finite() || !cell_h.is_finite() || cell_w <= 0.0 || cell_h <= 0.0 {
        return Some(Vec::new());
    }

    let cp = ch as u32;
    let mut out = Vec::with_capacity(16);

    if (0x2580..=0x259F).contains(&cp) {
        emit_block_element(cp, cell_w, cell_h, &mut out);
        return Some(out);
    }

    let lt = light_px(cell_w);
    let ht = lt * 2.0;

    let d = desc_for(cp)?;

    let cx = (cell_w * 0.5).round();
    let cy = (cell_h * 0.5).round();

    // Dashed horizontal / vertical lines.
    if d.dash >= 2 {
        let t = if d.right == Weight::Heavy || d.down == Weight::Heavy {
            ht
        } else {
            lt
        };
        let horiz = d.left != Weight::None || d.right != Weight::None;
        let segs = f32::from(d.dash);
        if horiz {
            let y = (cy - t * 0.5).round().clamp(0.0, (cell_h - t).max(0.0));
            let seg_len = cell_w / segs;
            let gap = (seg_len / 3.0).round();
            for i in 0..d.dash {
                let fi = f32::from(i);
                let x0 = (fi * seg_len + gap * 0.5).round().clamp(0.0, cell_w);
                let x1 = ((fi + 1.0) * seg_len - gap * 0.5)
                    .round()
                    .clamp(x0, cell_w);
                push_clamped(&mut out, x0, y, x1 - x0, t, 1.0, cell_w, cell_h);
            }
        } else {
            let x = (cx - t * 0.5).round().clamp(0.0, (cell_w - t).max(0.0));
            let seg_len = cell_h / segs;
            let gap = (seg_len / 3.0).round();
            for i in 0..d.dash {
                let fi = f32::from(i);
                let y0 = (fi * seg_len + gap * 0.5).round().clamp(0.0, cell_h);
                let y1 = ((fi + 1.0) * seg_len - gap * 0.5)
                    .round()
                    .clamp(y0, cell_h);
                push_clamped(&mut out, x, y0, t, y1 - y0, 1.0, cell_w, cell_h);
            }
        }
        return Some(out);
    }

    // Straight / corner / tee / cross / double / mixed-weight arms.
    let v_span = span_of(d.up, lt, ht).max(span_of(d.down, lt, ht));
    let h_span = span_of(d.left, lt, ht).max(span_of(d.right, lt, ht));
    let cross_h = v_span * 0.5;
    let cross_v = h_span * 0.5;

    if d.right != Weight::None {
        let th = if d.right == Weight::Heavy { ht } else { lt };
        let offs: &[f32] = if d.right == Weight::Double {
            &[-lt, lt]
        } else {
            &[0.0]
        };
        let x0 = (cx - cross_h).round().clamp(0.0, cell_w);
        for &oy in offs {
            let y0 = (cy + oy - th * 0.5).round();
            push_clamped(&mut out, x0, y0, cell_w - x0, th, 1.0, cell_w, cell_h);
        }
    }
    if d.left != Weight::None {
        let th = if d.left == Weight::Heavy { ht } else { lt };
        let offs: &[f32] = if d.left == Weight::Double {
            &[-lt, lt]
        } else {
            &[0.0]
        };
        let w = (cx + cross_h).round().clamp(0.0, cell_w);
        for &oy in offs {
            let y0 = (cy + oy - th * 0.5).round();
            push_clamped(&mut out, 0.0, y0, w, th, 1.0, cell_w, cell_h);
        }
    }
    if d.down != Weight::None {
        let th = if d.down == Weight::Heavy { ht } else { lt };
        let offs: &[f32] = if d.down == Weight::Double {
            &[-lt, lt]
        } else {
            &[0.0]
        };
        let y0 = (cy - cross_v).round().clamp(0.0, cell_h);
        for &ox in offs {
            let x0 = (cx + ox - th * 0.5).round();
            push_clamped(&mut out, x0, y0, th, cell_h - y0, 1.0, cell_w, cell_h);
        }
    }
    if d.up != Weight::None {
        let th = if d.up == Weight::Heavy { ht } else { lt };
        let offs: &[f32] = if d.up == Weight::Double {
            &[-lt, lt]
        } else {
            &[0.0]
        };
        let h = (cy + cross_v).round().clamp(0.0, cell_h);
        for &ox in offs {
            let x0 = (cx + ox - th * 0.5).round();
            push_clamped(&mut out, x0, 0.0, th, h, 1.0, cell_w, cell_h);
        }
    }

    Some(out)
}

fn light_px(w: f32) -> f32 {
    (w / 6.0).round().max(1.0)
}

fn span_of(w: Weight, lt: f32, ht: f32) -> f32 {
    match w {
        Weight::None => 0.0,
        Weight::Light => lt,
        Weight::Heavy => ht,
        Weight::Double => 3.0 * lt,
    }
}

#[allow(clippy::too_many_arguments)]
fn push_clamped(
    out: &mut Vec<BoxRect>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    alpha: f32,
    cw: f32,
    ch: f32,
) {
    if out.len() >= MAX_BOX_RECTS || alpha <= 0.02 {
        return;
    }
    let x0 = x.clamp(0.0, cw);
    let y0 = y.clamp(0.0, ch);
    let x1 = (x + w).clamp(x0, cw);
    let y1 = (y + h).clamp(y0, ch);
    let rw = x1 - x0;
    let rh = y1 - y0;
    if rw > 0.0 && rh > 0.0 {
        out.push(BoxRect {
            x: x0,
            y: y0,
            w: rw,
            h: rh,
            alpha: alpha.clamp(0.0, 1.0),
        });
    }
}

fn emit_block_element(cp: u32, cw: f32, ch: f32, out: &mut Vec<BoxRect>) {
    // Fractional solid blocks & shades (U+2580..=U+2595)
    let single: Option<(f32, f32, f32, f32, f32)> = match cp {
        0x2580 => Some((0.0, 0.0, 1.0, 0.5, 1.0)),         // ▀ Upper half
        0x2581 => Some((0.0, 7.0 / 8.0, 1.0, 1.0, 1.0)),   // ▁ Lower 1/8
        0x2582 => Some((0.0, 6.0 / 8.0, 1.0, 1.0, 1.0)),   // ▂ Lower 2/8
        0x2583 => Some((0.0, 5.0 / 8.0, 1.0, 1.0, 1.0)),   // ▃ Lower 3/8
        0x2584 => Some((0.0, 4.0 / 8.0, 1.0, 1.0, 1.0)),   // ▄ Lower half
        0x2585 => Some((0.0, 3.0 / 8.0, 1.0, 1.0, 1.0)),   // ▅ Lower 5/8
        0x2586 => Some((0.0, 2.0 / 8.0, 1.0, 1.0, 1.0)),   // ▆ Lower 6/8
        0x2587 => Some((0.0, 1.0 / 8.0, 1.0, 1.0, 1.0)),   // ▇ Lower 7/8
        0x2588 => Some((0.0, 0.0, 1.0, 1.0, 1.0)),         // █ Full block
        0x2589 => Some((0.0, 0.0, 7.0 / 8.0, 1.0, 1.0)),   // ▉ Left 7/8
        0x258A => Some((0.0, 0.0, 6.0 / 8.0, 1.0, 1.0)),   // ▊ Left 6/8
        0x258B => Some((0.0, 0.0, 5.0 / 8.0, 1.0, 1.0)),   // ▋ Left 5/8
        0x258C => Some((0.0, 0.0, 4.0 / 8.0, 1.0, 1.0)),   // ▌ Left half
        0x258D => Some((0.0, 0.0, 3.0 / 8.0, 1.0, 1.0)),   // ▍ Left 3/8
        0x258E => Some((0.0, 0.0, 2.0 / 8.0, 1.0, 1.0)),   // ▎ Left 2/8
        0x258F => Some((0.0, 0.0, 1.0 / 8.0, 1.0, 1.0)),   // ▏ Left 1/8
        0x2590 => Some((0.5, 0.0, 1.0, 1.0, 1.0)),         // ▐ Right half
        0x2591 => Some((0.0, 0.0, 1.0, 1.0, 0.25)),        // ░ Light shade
        0x2592 => Some((0.0, 0.0, 1.0, 1.0, 0.50)),        // ▒ Medium shade
        0x2593 => Some((0.0, 0.0, 1.0, 1.0, 0.75)),        // ▓ Dark shade
        0x2594 => Some((0.0, 0.0, 1.0, 1.0 / 8.0, 1.0)),   // ▔ Upper 1/8
        0x2595 => Some((7.0 / 8.0, 0.0, 1.0, 1.0, 1.0)),   // ▕ Right 1/8
        _ => None,
    };

    if let Some((fx0, fy0, fx1, fy1, alpha)) = single {
        let x1 = (fx1 * cw).round();
        let y1 = (fy1 * ch).round();
        let x0 = (fx0 * cw).round().min((x1 - 1.0).max(0.0));
        let y0 = (fy0 * ch).round().min((y1 - 1.0).max(0.0));
        push_clamped(
            out,
            x0,
            y0,
            (x1 - x0).max(1.0),
            (y1 - y0).max(1.0),
            alpha,
            cw,
            ch,
        );
        return;
    }

    // Quadrants (U+2596..=U+259F): bitmask [UL=1, UR=2, LL=4, LR=8]
    let mask: u8 = match cp {
        0x2596 => 0b0100, // ▖ LL
        0x2597 => 0b1000, // ▗ LR
        0x2598 => 0b0001, // ▘ UL
        0x2599 => 0b1101, // ▙ UL + LL + LR
        0x259A => 0b1001, // ▚ UL + LR
        0x259B => 0b0111, // ▛ UL + UR + LL
        0x259C => 0b1011, // ▜ UL + UR + LR
        0x259D => 0b0010, // ▝ UR
        0x259E => 0b0110, // ▞ UR + LL
        0x259F => 0b1110, // ▟ UR + LL + LR
        _ => 0,
    };

    let mx = (cw * 0.5).round();
    let my = (ch * 0.5).round();
    let quads = [
        (0b0001, 0.0, 0.0, mx, my),
        (0b0010, mx, 0.0, cw - mx, my),
        (0b0100, 0.0, my, mx, ch - my),
        (0b1000, mx, my, cw - mx, ch - my),
    ];
    for (bit, x, y, w, h) in quads {
        if (mask & bit) != 0 {
            push_clamped(out, x, y, w, h, 1.0, cw, ch);
        }
    }
}

fn line_cov(qx: f32, qy: f32, ax: f32, ay: f32, bx: f32, by: f32, hw: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 0.0001 {
        return 0.0;
    }
    let dist = ((qx - ax) * dy - (qy - ay) * dx).abs() / len;
    (hw + 0.5 - dist).clamp(0.0, 1.0)
}

fn seg_cov(qx: f32, qy: f32, ax: f32, ay: f32, bx: f32, by: f32, hw: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    if len2 < 0.0001 {
        return 0.0;
    }
    let t = (((qx - ax) * dx + (qy - ay) * dy) / len2).clamp(0.0, 1.0);
    let nx = qx - (ax + t * dx);
    let ny = qy - (ay + t * dy);
    (hw + 0.5 - (nx * nx + ny * ny).sqrt()).clamp(0.0, 1.0)
}

#[inline]
fn cov_to_u8(cov: f32) -> u8 {
    (cov.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn rasterize_diagonals(cp: u32, w: usize, cw: f32, ch: f32, buf: &mut [u8]) {
    let hw = light_px(cw) * 0.5;
    let bs = cp == 0x2572 || cp == 0x2573; // ╲: (0,0)->(cw,ch)
    let sl = cp == 0x2571 || cp == 0x2573; // ╱: (0,ch)->(cw,0)

    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let qy = py_u as f32 + 0.5;
        for (px_u, dst) in row.iter_mut().enumerate() {
            let qx = px_u as f32 + 0.5;
            let mut cov = 0.0_f32;
            if bs {
                cov = cov.max(line_cov(qx, qy, 0.0, 0.0, cw, ch, hw));
            }
            if sl {
                cov = cov.max(line_cov(qx, qy, 0.0, ch, cw, 0.0, hw));
            }
            *dst = cov_to_u8(cov);
        }
    }
}

fn rasterize_rounded_corner(cp: u32, w: usize, cw: f32, ch: f32, buf: &mut [u8]) {
    let (hx, vy): (f32, f32) = match cp {
        0x256D => (1.0, 1.0),   // ╭ down and right
        0x256E => (-1.0, 1.0),  // ╮ down and left
        0x256F => (-1.0, -1.0), // ╯ up and left
        0x2570 => (1.0, -1.0),  // ╰ up and right
        _ => return,
    };

    let lt = light_px(cw);
    let hw = lt * 0.5;
    let cx = (cw * 0.5).round();
    let cy = (ch * 0.5).round();
    let r = (lt * 5.0).min(cw.min(ch) * 0.5).max(1.0);

    let xc = (cx - lt * 0.5).round() + lt * 0.5;
    let yc = (cy - lt * 0.5).round() + lt * 0.5;
    let acx = xc + hx * r;
    let acy = yc + vy * r;

    let (v_lo, v_hi) = if vy > 0.0 {
        (yc + r, ch)
    } else {
        (0.0, yc - r)
    };
    let (h_lo, h_hi) = if hx > 0.0 {
        (xc + r, cw)
    } else {
        (0.0, xc - r)
    };
    let v_min = v_lo.min(v_hi);
    let v_max = v_lo.max(v_hi);
    let h_min = h_lo.min(h_hi);
    let h_max = h_lo.max(h_hi);

    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let qy = py_u as f32 + 0.5;
        let vyc = qy.clamp(v_min, v_max);
        let dy_v = qy - vyc;
        let dy_h = qy - yc;
        let dy_a = qy - acy;
        let dy_v2 = dy_v * dy_v;
        let dy_h2 = dy_h * dy_h;
        let dy_a2 = dy_a * dy_a;
        let arc_y_ok = dy_a * vy <= 0.0;

        for (px_u, dst) in row.iter_mut().enumerate() {
            let qx = px_u as f32 + 0.5;

            let dx_v = qx - xc;
            let d_v = (dx_v * dx_v + dy_v2).sqrt();

            let hxc = qx.clamp(h_min, h_max);
            let dx_h = qx - hxc;
            let d_h = (dx_h * dx_h + dy_h2).sqrt();

            let dx_a = qx - acx;
            let d_a = if arc_y_ok && dx_a * hx <= 0.0 {
                ((dx_a * dx_a + dy_a2).sqrt() - r).abs()
            } else {
                1e9
            };

            let dist = d_v.min(d_h).min(d_a);
            *dst = cov_to_u8(hw + 0.5 - dist);
        }
    }
}

fn is_powerline_line(cp: u32) -> bool {
    matches!(cp, 0xE0B1 | 0xE0B3 | 0xE0B9 | 0xE0BB | 0xE0BD | 0xE0BF)
}

fn powerline_line_cov(cp: u32, qx: f32, qy: f32, cw: f32, ch: f32, hw: f32) -> f32 {
    let hy = ch * 0.5;
    match cp {
        0xE0B1 => seg_cov(qx, qy, 0.0, 0.0, cw, hy, hw).max(seg_cov(qx, qy, cw, hy, 0.0, ch, hw)),
        0xE0B3 => seg_cov(qx, qy, cw, 0.0, 0.0, hy, hw).max(seg_cov(qx, qy, 0.0, hy, cw, ch, hw)),
        0xE0B9 | 0xE0BF => line_cov(qx, qy, 0.0, 0.0, cw, ch, hw),
        0xE0BB | 0xE0BD => line_cov(qx, qy, cw, 0.0, 0.0, ch, hw),
        _ => 0.0,
    }
}

fn ellipse_half_w(y: f32, a: f32, b: f32) -> f32 {
    if a <= 0.0 || b <= 0.0 {
        return 0.0;
    }
    let dy = (y - b) / b;
    let q = 1.0 - dy * dy;
    if q <= 0.0 { 0.0 } else { a * q.sqrt() }
}

fn powerline_span(cp: u32, y: f32, cw: f32, ch: f32, t: f32) -> (f32, f32) {
    let hy = ch * 0.5;
    let wedge = cw * (1.0 - (y - hy).abs() / hy);
    let outer = ellipse_half_w(y, cw, hy);
    let inner = ellipse_half_w(y, cw - t, hy - t);
    match cp {
        0xE0B0 => (0.0, wedge),
        0xE0B2 => (cw - wedge, cw),
        0xE0B4 => (0.0, outer),
        0xE0B6 => (cw - outer, cw),
        0xE0B5 => (inner, outer),
        0xE0B7 => (cw - outer, cw - inner),
        0xE0B8 => (0.0, cw * (y / ch)),
        0xE0BA => (cw * (1.0 - y / ch), cw),
        0xE0BC => (0.0, cw * (1.0 - y / ch)),
        0xE0BE => (cw * (y / ch), cw),
        _ => (0.0, 0.0),
    }
}

fn rasterize_powerline(cp: u32, w: usize, cw: f32, ch: f32, buf: &mut [u8]) {
    let t = light_px(cw);
    if is_powerline_line(cp) {
        let hw = t * 0.5;
        for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
            let qy = py_u as f32 + 0.5;
            for (px_u, dst) in row.iter_mut().enumerate() {
                let qx = px_u as f32 + 0.5;
                *dst = cov_to_u8(powerline_line_cov(cp, qx, qy, cw, ch, hw));
            }
        }
        return;
    }

    const SUB: usize = 4;
    let sub_f = SUB as f32;
    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let py = py_u as f32;
        let mut spans = [(0.0_f32, 0.0_f32); SUB];
        for (s, span) in spans.iter_mut().enumerate() {
            let (sl_raw, sr_raw) = powerline_span(cp, py + (s as f32 + 0.5) / sub_f, cw, ch, t);
            *span = (sl_raw.clamp(0.0, cw), sr_raw.clamp(0.0, cw));
        }
        for (px_u, dst) in row.iter_mut().enumerate() {
            let px = px_u as f32;
            let mut acc = 0.0_f32;
            for &(l, r) in &spans {
                acc += ((px + 1.0).min(r) - px.max(l)).max(0.0);
            }
            *dst = cov_to_u8(acc / sub_f);
        }
    }
}

fn desc_for(cp: u32) -> Option<BoxDesc> {
    use Weight::{Double as D, Heavy as H, Light as L, None as N};
    let d = match cp {
        // Straight lines
        0x2500 => BoxDesc::arms(N, N, L, L),
        0x2501 => BoxDesc::arms(N, N, H, H),
        0x2502 => BoxDesc::arms(L, L, N, N),
        0x2503 => BoxDesc::arms(H, H, N, N),
        // 3-dash / 4-dash lines
        0x2504 => BoxDesc::arms(N, N, L, L).dashed(3),
        0x2505 => BoxDesc::arms(N, N, H, H).dashed(3),
        0x2506 => BoxDesc::arms(L, L, N, N).dashed(3),
        0x2507 => BoxDesc::arms(H, H, N, N).dashed(3),
        0x2508 => BoxDesc::arms(N, N, L, L).dashed(4),
        0x2509 => BoxDesc::arms(N, N, H, H).dashed(4),
        0x250A => BoxDesc::arms(L, L, N, N).dashed(4),
        0x250B => BoxDesc::arms(H, H, N, N).dashed(4),
        // Corners
        0x250C => BoxDesc::arms(N, L, N, L),
        0x250D => BoxDesc::arms(N, L, N, H),
        0x250E => BoxDesc::arms(N, H, N, L),
        0x250F => BoxDesc::arms(N, H, N, H),
        0x2510 => BoxDesc::arms(N, L, L, N),
        0x2511 => BoxDesc::arms(N, L, H, N),
        0x2512 => BoxDesc::arms(N, H, L, N),
        0x2513 => BoxDesc::arms(N, H, H, N),
        0x2514 => BoxDesc::arms(L, N, N, L),
        0x2515 => BoxDesc::arms(L, N, N, H),
        0x2516 => BoxDesc::arms(H, N, N, L),
        0x2517 => BoxDesc::arms(H, N, N, H),
        0x2518 => BoxDesc::arms(L, N, L, N),
        0x2519 => BoxDesc::arms(L, N, H, N),
        0x251A => BoxDesc::arms(H, N, L, N),
        0x251B => BoxDesc::arms(H, N, H, N),
        // Vertical + right T
        0x251C => BoxDesc::arms(L, L, N, L),
        0x251D => BoxDesc::arms(L, L, N, H),
        0x251E => BoxDesc::arms(H, L, N, L),
        0x251F => BoxDesc::arms(L, H, N, L),
        0x2520 => BoxDesc::arms(H, H, N, L),
        0x2521 => BoxDesc::arms(H, L, N, H),
        0x2522 => BoxDesc::arms(L, H, N, H),
        0x2523 => BoxDesc::arms(H, H, N, H),
        // Vertical + left T
        0x2524 => BoxDesc::arms(L, L, L, N),
        0x2525 => BoxDesc::arms(L, L, H, N),
        0x2526 => BoxDesc::arms(H, L, L, N),
        0x2527 => BoxDesc::arms(L, H, L, N),
        0x2528 => BoxDesc::arms(H, H, L, N),
        0x2529 => BoxDesc::arms(H, L, H, N),
        0x252A => BoxDesc::arms(L, H, H, N),
        0x252B => BoxDesc::arms(H, H, H, N),
        // Horizontal + down T
        0x252C => BoxDesc::arms(N, L, L, L),
        0x252D => BoxDesc::arms(N, L, H, L),
        0x252E => BoxDesc::arms(N, L, L, H),
        0x252F => BoxDesc::arms(N, L, H, H),
        0x2530 => BoxDesc::arms(N, H, L, L),
        0x2531 => BoxDesc::arms(N, H, H, L),
        0x2532 => BoxDesc::arms(N, H, L, H),
        0x2533 => BoxDesc::arms(N, H, H, H),
        // Horizontal + up T
        0x2534 => BoxDesc::arms(L, N, L, L),
        0x2535 => BoxDesc::arms(L, N, H, L),
        0x2536 => BoxDesc::arms(L, N, L, H),
        0x2537 => BoxDesc::arms(L, N, H, H),
        0x2538 => BoxDesc::arms(H, N, L, L),
        0x2539 => BoxDesc::arms(H, N, H, L),
        0x253A => BoxDesc::arms(H, N, L, H),
        0x253B => BoxDesc::arms(H, N, H, H),
        // Crosses
        0x253C => BoxDesc::arms(L, L, L, L),
        0x253D => BoxDesc::arms(L, L, H, L),
        0x253E => BoxDesc::arms(L, L, L, H),
        0x253F => BoxDesc::arms(L, L, H, H),
        0x2540 => BoxDesc::arms(H, L, L, L),
        0x2541 => BoxDesc::arms(L, H, L, L),
        0x2542 => BoxDesc::arms(H, H, L, L),
        0x2543 => BoxDesc::arms(H, L, H, L),
        0x2544 => BoxDesc::arms(H, L, L, H),
        0x2545 => BoxDesc::arms(L, H, H, L),
        0x2546 => BoxDesc::arms(L, H, L, H),
        0x2547 => BoxDesc::arms(H, L, H, H),
        0x2548 => BoxDesc::arms(L, H, H, H),
        0x2549 => BoxDesc::arms(H, H, H, L),
        0x254A => BoxDesc::arms(H, H, L, H),
        0x254B => BoxDesc::arms(H, H, H, H),
        // 2-dash lines
        0x254C => BoxDesc::arms(N, N, L, L).dashed(2),
        0x254D => BoxDesc::arms(N, N, H, H).dashed(2),
        0x254E => BoxDesc::arms(L, L, N, N).dashed(2),
        0x254F => BoxDesc::arms(H, H, N, N).dashed(2),
        // Double lines
        0x2550 => BoxDesc::arms(N, N, D, D),
        0x2551 => BoxDesc::arms(D, D, N, N),
        0x2552 => BoxDesc::arms(N, L, N, D),
        0x2553 => BoxDesc::arms(N, D, N, L),
        0x2554 => BoxDesc::arms(N, D, N, D),
        0x2555 => BoxDesc::arms(N, L, D, N),
        0x2556 => BoxDesc::arms(N, D, L, N),
        0x2557 => BoxDesc::arms(N, D, D, N),
        0x2558 => BoxDesc::arms(L, N, N, D),
        0x2559 => BoxDesc::arms(D, N, N, L),
        0x255A => BoxDesc::arms(D, N, N, D),
        0x255B => BoxDesc::arms(L, N, D, N),
        0x255C => BoxDesc::arms(D, N, L, N),
        0x255D => BoxDesc::arms(D, N, D, N),
        0x255E => BoxDesc::arms(L, L, N, D),
        0x255F => BoxDesc::arms(D, D, N, L),
        0x2560 => BoxDesc::arms(D, D, N, D),
        0x2561 => BoxDesc::arms(L, L, D, N),
        0x2562 => BoxDesc::arms(D, D, L, N),
        0x2563 => BoxDesc::arms(D, D, D, N),
        0x2564 => BoxDesc::arms(N, L, D, D),
        0x2565 => BoxDesc::arms(N, D, L, L),
        0x2566 => BoxDesc::arms(N, D, D, D),
        0x2567 => BoxDesc::arms(L, N, D, D),
        0x2568 => BoxDesc::arms(D, N, L, L),
        0x2569 => BoxDesc::arms(D, N, D, D),
        0x256A => BoxDesc::arms(L, L, D, D),
        0x256B => BoxDesc::arms(D, D, L, L),
        0x256C => BoxDesc::arms(D, D, D, D),
        // Rounded corners (U+256D..=U+2570) and diagonals (U+2571..=U+2573)
        // are handled by `rasterize_procedural_mask`.
        // Half-stubs
        0x2574 => BoxDesc::arms(N, N, L, N),
        0x2575 => BoxDesc::arms(L, N, N, N),
        0x2576 => BoxDesc::arms(N, N, N, L),
        0x2577 => BoxDesc::arms(N, L, N, N),
        0x2578 => BoxDesc::arms(N, N, H, N),
        0x2579 => BoxDesc::arms(H, N, N, N),
        0x257A => BoxDesc::arms(N, N, N, H),
        0x257B => BoxDesc::arms(N, H, N, N),
        // Mixed-weight straight lines
        0x257C => BoxDesc::arms(N, N, L, H),
        0x257D => BoxDesc::arms(L, H, N, N),
        0x257E => BoxDesc::arms(N, N, H, L),
        0x257F => BoxDesc::arms(H, L, N, N),
        _ => return None,
    };
    Some(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rasterize_procedural_mask_coverage_and_anchor_edges() {
        let w = 10u32;
        let h = 20u32;

        // Non-mask glyphs and zero dimensions return None.
        assert!(!is_procedural_mask_glyph('A'));
        assert!(!is_procedural_mask_glyph('\u{2500}'));
        assert!(rasterize_procedural_mask('A', w, h).is_none());
        assert!(rasterize_procedural_mask('\u{2500}', w, h).is_none());
        assert!(rasterize_procedural_mask('\u{E0B0}', 0, h).is_none());
        assert!(rasterize_procedural_mask('\u{E0B0}', w, 0).is_none());

        // Every Powerline, rounded corner, and diagonal glyph produces an exact
        // w*h non-empty mask and returns None from box_drawing_rects.
        for cp in (0xE0B0u32..=0xE0BF)
            .chain(0x256D..=0x2570)
            .chain(0x2571..=0x2573)
        {
            let ch = char::from_u32(cp).unwrap();
            assert!(is_procedural_mask_glyph(ch), "expected mask for U+{cp:04X}");
            assert!(is_procedural_glyph(ch), "expected procedural for U+{cp:04X}");
            assert!(
                box_drawing_rects(ch, w as f32, h as f32).is_none(),
                "expected box_drawing_rects to return None for U+{cp:04X}"
            );
            let mask = rasterize_procedural_mask(ch, w, h)
                .unwrap_or_else(|| panic!("expected mask for U+{cp:04X}"));
            assert_eq!(mask.len(), (w as usize) * (h as usize));
            assert!(
                mask.iter().any(|&v| v > 0),
                "expected non-empty mask for U+{cp:04X}"
            );
        }

        // Flush 255 coverage on U+E0B0 left edge (col 0) and U+E0B2 right edge (col w - 1),
        // plus smooth anti-aliased transition pixels along the slanted edges.
        let e0b0 = rasterize_procedural_mask('\u{E0B0}', w, h).unwrap();
        let e0b2 = rasterize_procedural_mask('\u{E0B2}', w, h).unwrap();
        let w_usize = w as usize;
        let h_usize = h as usize;
        for py in 1..(h_usize - 1) {
            assert_eq!(
                e0b0[py * w_usize],
                255,
                "U+E0B0 left edge (col 0, row {py}) must be flush 255"
            );
            assert_eq!(
                e0b2[py * w_usize + (w_usize - 1)],
                255,
                "U+E0B2 right edge (col {}, row {py}) must be flush 255",
                w_usize - 1
            );
        }
        assert!(e0b0.iter().any(|&v| (1..255).contains(&v)));
        assert!(e0b2.iter().any(|&v| (1..255).contains(&v)));
    }

    #[test]
    fn test_narrow_cell_fractional_blocks_and_straight_rects() {
        // Right 1/8 block at narrow cell width cw = 4.0 must clamp x0 to 3.0 (w = 1.0).
        let right_eighth = box_drawing_rects('\u{2595}', 4.0, 16.0).expect("U+2595 rects");
        assert_eq!(right_eighth.len(), 1);
        assert!((right_eighth[0].x - 3.0).abs() < f32::EPSILON);
        assert!(right_eighth[0].y.abs() < f32::EPSILON);
        assert!((right_eighth[0].w - 1.0).abs() < f32::EPSILON);
        assert!((right_eighth[0].h - 16.0).abs() < f32::EPSILON);

        // Lower 1/8 block at narrow cell height ch = 4.0 must clamp y0 to 3.0 (h = 1.0).
        let lower_eighth = box_drawing_rects('\u{2581}', 8.0, 4.0).expect("U+2581 rects");
        assert_eq!(lower_eighth.len(), 1);
        assert!(lower_eighth[0].x.abs() < f32::EPSILON);
        assert!((lower_eighth[0].y - 3.0).abs() < f32::EPSILON);
        assert!((lower_eighth[0].w - 8.0).abs() < f32::EPSILON);
        assert!((lower_eighth[0].h - 1.0).abs() < f32::EPSILON);

        // Full block (U+2588) and left half (U+258C) stay untouched at cw = 4.0.
        let full = box_drawing_rects('\u{2588}', 4.0, 16.0).expect("U+2588 rects");
        assert_eq!(full.len(), 1);
        assert!(full[0].x.abs() < f32::EPSILON);
        assert!((full[0].w - 4.0).abs() < f32::EPSILON);

        let left_half = box_drawing_rects('\u{258C}', 4.0, 16.0).expect("U+258C rects");
        assert_eq!(left_half.len(), 1);
        assert!(left_half[0].x.abs() < f32::EPSILON);
        assert!((left_half[0].w - 2.0).abs() < f32::EPSILON);

        // Straight box drawing and block elements remain exact rects.
        for cp in (0x2500u32..=0x256C)
            .chain(0x2574..=0x257F)
            .chain(0x2580..=0x259F)
        {
            let ch = char::from_u32(cp).unwrap();
            assert!(!is_procedural_mask_glyph(ch));
            assert!(rasterize_procedural_mask(ch, 10, 20).is_none());
            let rects = box_drawing_rects(ch, 10.0, 20.0)
                .unwrap_or_else(|| panic!("expected rects for U+{cp:04X}"));
            assert!(!rects.is_empty(), "empty rects for U+{cp:04X}");
            for r in &rects {
                assert!(r.x >= 0.0 && r.y >= 0.0);
                assert!(r.x + r.w <= 10.0 + 0.01 && r.y + r.h <= 20.0 + 0.01);
                assert!(r.alpha > 0.0 && r.alpha <= 1.0);
            }
        }
    }
}
