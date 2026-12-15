//! Ghostty-style procedural Sprite Font engine covering 7 terminal graphics blocks:
//! 1. FiraCode / Nerd Font Progress Bars & Spinners (`U+EE00..=U+EE0B`)
//! 2. Braille Patterns (`U+2800..=U+28FF`, ported from Ghostty `braille.zig`)
//! 3. Geometric Progress Blocks & Shapes (`U+25A0..=U+25FF` procedural subset, including
//!    Ghostty corner triangles `◢ ◣ ◤ ◥ ◸ ◹ ◺ ◿`, progress blocks `■ □ ▪ ▫ ▬ ▭ ▮ ▯ ▰ ▱`,
//!    and half/quarter/arc circles `◐ ◑ ◒ ◓ ◔ ◕ ◖ ◗ ◠ ◡`)
//! 4. Powerline (`U+E0A0..=U+E0A3`, `U+E0B0..=U+E0B3`)
//! 5. Powerline Extra (`U+E0B4..=U+E0BF`, `U+E0C0..=U+E0C8`, `U+E0CA`, `U+E0CC..=U+E0D2`,
//!    `U+E0D4`, `U+E0D6..=U+E0D7` — unassigned holes `E0A4..=E0AF`, `E0C9`, `E0CB`, `E0D3`,
//!    `E0D5` are deliberately excluded)
//! 6. Box Drawing (`U+2500..=U+257F`, integer-anchored seam-free lines, corners, tees,
//!    crosses, double/mixed weights, rounded corners, and diagonals)
//! 7. Block Elements (`U+2580..=U+259F`, fractional bars, shades, and all 10 quadrants)

use std::f32::consts::{FRAC_PI_2, PI, TAU};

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

/// Returns `true` if `ch` is a FiraCode / Nerd Font progress bar or spinner (`U+EE00..=U+EE0B`).
pub fn is_progress_bar_or_spinner(ch: char) -> bool {
    matches!(ch as u32, 0xEE00..=0xEE0B)
}

/// Returns `true` if `ch` is a Unicode Braille Pattern (`U+2800..=U+28FF`).
pub fn is_braille(ch: char) -> bool {
    matches!(ch as u32, 0x2800..=0x28FF)
}

/// Returns `true` if `ch` is a procedurally rendered Geometric Shape sprite in `U+25A0..=U+25FF`.
pub fn is_geometric_sprite(ch: char) -> bool {
    matches!(
        ch as u32,
        0x25A0..=0x25A1
            | 0x25AA..=0x25B1
            | 0x25D0..=0x25D7
            | 0x25E0..=0x25E5
            | 0x25F8..=0x25FA
            | 0x25FF
    )
}

/// Returns `true` if `ch` is an implemented Powerline or Powerline Extra symbol
/// (`U+E0A0..=U+E0A3`, `U+E0B0..=U+E0C8`, `U+E0CA`, `U+E0CC..=U+E0D2`, `U+E0D4`,
/// `U+E0D6..=U+E0D7`). Unassigned holes (`E0A4..=E0AF`, `E0C9`, `E0CB`, `E0D3`, `E0D5`)
/// return `false`.
pub fn is_powerline(ch: char) -> bool {
    matches!(
        ch as u32,
        0xE0A0..=0xE0A3
            | 0xE0B0..=0xE0C8
            | 0xE0CA
            | 0xE0CC..=0xE0D2
            | 0xE0D4
            | 0xE0D6..=0xE0D7
    )
}

/// Returns `true` if `ch` is rendered via `rasterize_procedural_mask`:
/// - FiraCode / Nerd Font Progress Bars & Spinners (`U+EE00..=U+EE0B`)
/// - Braille Patterns (`U+2800..=U+28FF`)
/// - Geometric progress blocks & sprites (`is_geometric_sprite`)
/// - Powerline & Powerline Extra (`is_powerline`, excluding unassigned holes)
/// - Box Drawing rounded corners (`U+256D..=U+2570`) and diagonals (`U+2571..=U+2573`)
pub fn is_procedural_mask_glyph(ch: char) -> bool {
    is_powerline(ch)
        || is_progress_bar_or_spinner(ch)
        || is_braille(ch)
        || is_geometric_sprite(ch)
        || matches!(ch as u32, 0x256D..=0x2573)
}

/// Returns `true` if `ch` is procedurally rendered (either via `box_drawing_rects`
/// or `rasterize_procedural_mask`).
pub fn is_procedural_glyph(ch: char) -> bool {
    is_box_drawing_or_block(ch) || is_procedural_mask_glyph(ch)
}

/// Rasterizes an anti-aliased or pixel-aligned procedural coverage mask (`0..=255`,
/// row-major top-to-bottom) of length `(w_px as usize) * (h_px as usize)`.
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

    if is_progress_bar_or_spinner(ch) {
        rasterize_progress_glyph(cp, w, h, cw, ch_f, &mut buf);
    } else if is_braille(ch) {
        rasterize_braille(cp, w, h, &mut buf);
    } else if is_geometric_sprite(ch) {
        rasterize_geometric_sprite(cp, w, h, cw, ch_f, &mut buf);
    } else if is_powerline(ch) {
        rasterize_powerline(cp, w, h, cw, ch_f, &mut buf);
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

    // Dashed horizontal / vertical lines aligned to the exact same integer rows/cols.
    if d.dash >= 2 {
        let t = if d.right == Weight::Heavy || d.down == Weight::Heavy {
            ht
        } else {
            lt
        };
        let horiz = d.left != Weight::None || d.right != Weight::None;
        let segs = f32::from(d.dash);
        if horiz {
            let y = axis_start(cell_h, t);
            let seg_len = cell_w / segs;
            let gap = (seg_len / 3.0).round();
            for i in 0..d.dash {
                let fi = f32::from(i);
                let x0 = (fi * seg_len + gap * 0.5).round().clamp(0.0, cell_w);
                let x1 = ((fi + 1.0) * seg_len - gap * 0.5).round().clamp(x0, cell_w);
                push_clamped(&mut out, x0, y, x1 - x0, t, 1.0, cell_w, cell_h);
            }
        } else {
            let x = axis_start(cell_w, t);
            let seg_len = cell_h / segs;
            let gap = (seg_len / 3.0).round();
            for i in 0..d.dash {
                let fi = f32::from(i);
                let y0 = (fi * seg_len + gap * 0.5).round().clamp(0.0, cell_h);
                let y1 = ((fi + 1.0) * seg_len - gap * 0.5).round().clamp(y0, cell_h);
                push_clamped(&mut out, x, y0, t, y1 - y0, 1.0, cell_w, cell_h);
            }
        }
        return Some(out);
    }

    // Unified Ghostty-style integer centering: `axis_start(dim, span) = floor((dim - span) / 2)`.
    let v_light_x0 = axis_start(cell_w, lt);
    let v_light_x1 = (v_light_x0 + lt).min(cell_w);
    let v_heavy_x0 = axis_start(cell_w, ht);
    let v_double_x0 = axis_start(cell_w, 3.0 * lt);
    let v_double_x1 = (v_double_x0 + 3.0 * lt).min(cell_w);

    let h_light_y0 = axis_start(cell_h, lt);
    let h_light_y1 = (h_light_y0 + lt).min(cell_h);
    let h_heavy_y0 = axis_start(cell_h, ht);
    let h_double_y0 = axis_start(cell_h, 3.0 * lt);
    let h_double_y1 = (h_double_y0 + 3.0 * lt).min(cell_h);

    // Pure uniform straight lines emit full-span rects directly (zero internal split).
    if d.up == Weight::None && d.down == Weight::None && d.left == d.right && d.left != Weight::None
    {
        match d.left {
            Weight::Light => {
                push_clamped(&mut out, 0.0, h_light_y0, cell_w, lt, 1.0, cell_w, cell_h)
            }
            Weight::Heavy => {
                push_clamped(&mut out, 0.0, h_heavy_y0, cell_w, ht, 1.0, cell_w, cell_h)
            }
            Weight::Double => {
                push_clamped(&mut out, 0.0, h_double_y0, cell_w, lt, 1.0, cell_w, cell_h);
                push_clamped(
                    &mut out,
                    0.0,
                    (h_double_y1 - lt).max(0.0),
                    cell_w,
                    lt,
                    1.0,
                    cell_w,
                    cell_h,
                );
            }
            Weight::None => {}
        }
        return Some(out);
    }
    if d.left == Weight::None && d.right == Weight::None && d.up == d.down && d.up != Weight::None {
        match d.up {
            Weight::Light => {
                push_clamped(&mut out, v_light_x0, 0.0, lt, cell_h, 1.0, cell_w, cell_h)
            }
            Weight::Heavy => {
                push_clamped(&mut out, v_heavy_x0, 0.0, ht, cell_h, 1.0, cell_w, cell_h)
            }
            Weight::Double => {
                push_clamped(&mut out, v_double_x0, 0.0, lt, cell_h, 1.0, cell_w, cell_h);
                push_clamped(
                    &mut out,
                    (v_double_x1 - lt).max(0.0),
                    0.0,
                    lt,
                    cell_h,
                    1.0,
                    cell_w,
                    cell_h,
                );
            }
            Weight::None => {}
        }
        return Some(out);
    }

    // Exact junction bounding intervals:
    // Horizontal arms start/end at `[v_x0, v_x0 + v_span]`, vertical arms at `[h_y0, h_y0 + h_span]`.
    // When no perpendicular arm exists (half-stubs / mixed straight lines), fall back to the
    // light stem interval `[v_light_x0, v_light_x1]` / `[h_light_y0, h_light_y1]` (matching Ghostty).
    let v_span = span_of(d.up, lt, ht).max(span_of(d.down, lt, ht));
    let h_span = span_of(d.left, lt, ht).max(span_of(d.right, lt, ht));

    let (v_x0, v_x1) = if v_span > 0.0 {
        let x0 = axis_start(cell_w, v_span);
        (x0, (x0 + v_span).min(cell_w))
    } else {
        (v_light_x0, v_light_x1)
    };
    let (h_y0, h_y1) = if h_span > 0.0 {
        let y0 = axis_start(cell_h, h_span);
        (y0, (y0 + h_span).min(cell_h))
    } else {
        (h_light_y0, h_light_y1)
    };

    // Right arm
    match d.right {
        Weight::None => {}
        Weight::Light => {
            let x0 = if d.up == Weight::Double && d.down == Weight::Double && d.left == Weight::None
            {
                v_light_x1
            } else {
                v_x0
            };
            push_clamped(
                &mut out,
                x0,
                h_light_y0,
                cell_w - x0,
                lt,
                1.0,
                cell_w,
                cell_h,
            );
        }
        Weight::Heavy => {
            push_clamped(
                &mut out,
                v_x0,
                h_heavy_y0,
                cell_w - v_x0,
                ht,
                1.0,
                cell_w,
                cell_h,
            );
        }
        Weight::Double => {
            let top_x0 = if d.up == Weight::Double {
                v_light_x1
            } else {
                v_x0
            };
            let bot_x0 = if d.down == Weight::Double {
                v_light_x1
            } else {
                v_x0
            };
            push_clamped(
                &mut out,
                top_x0,
                h_double_y0,
                cell_w - top_x0,
                lt,
                1.0,
                cell_w,
                cell_h,
            );
            push_clamped(
                &mut out,
                bot_x0,
                (h_double_y1 - lt).max(0.0),
                cell_w - bot_x0,
                lt,
                1.0,
                cell_w,
                cell_h,
            );
        }
    }

    // Left arm
    match d.left {
        Weight::None => {}
        Weight::Light => {
            let x1 =
                if d.up == Weight::Double && d.down == Weight::Double && d.right == Weight::None {
                    v_light_x0
                } else {
                    v_x1
                };
            push_clamped(&mut out, 0.0, h_light_y0, x1, lt, 1.0, cell_w, cell_h);
        }
        Weight::Heavy => {
            push_clamped(&mut out, 0.0, h_heavy_y0, v_x1, ht, 1.0, cell_w, cell_h);
        }
        Weight::Double => {
            let top_x1 = if d.up == Weight::Double {
                v_light_x0
            } else {
                v_x1
            };
            let bot_x1 = if d.down == Weight::Double {
                v_light_x0
            } else {
                v_x1
            };
            push_clamped(&mut out, 0.0, h_double_y0, top_x1, lt, 1.0, cell_w, cell_h);
            push_clamped(
                &mut out,
                0.0,
                (h_double_y1 - lt).max(0.0),
                bot_x1,
                lt,
                1.0,
                cell_w,
                cell_h,
            );
        }
    }

    // Down arm
    match d.down {
        Weight::None => {}
        Weight::Light => {
            let y0 =
                if d.left == Weight::Double && d.right == Weight::Double && d.up == Weight::None {
                    h_light_y1
                } else {
                    h_y0
                };
            push_clamped(
                &mut out,
                v_light_x0,
                y0,
                lt,
                cell_h - y0,
                1.0,
                cell_w,
                cell_h,
            );
        }
        Weight::Heavy => {
            push_clamped(
                &mut out,
                v_heavy_x0,
                h_y0,
                ht,
                cell_h - h_y0,
                1.0,
                cell_w,
                cell_h,
            );
        }
        Weight::Double => {
            let left_y0 = if d.left == Weight::Double {
                h_light_y1
            } else {
                h_y0
            };
            let right_y0 = if d.right == Weight::Double {
                h_light_y1
            } else {
                h_y0
            };
            push_clamped(
                &mut out,
                v_double_x0,
                left_y0,
                lt,
                cell_h - left_y0,
                1.0,
                cell_w,
                cell_h,
            );
            push_clamped(
                &mut out,
                (v_double_x1 - lt).max(0.0),
                right_y0,
                lt,
                cell_h - right_y0,
                1.0,
                cell_w,
                cell_h,
            );
        }
    }

    // Up arm
    match d.up {
        Weight::None => {}
        Weight::Light => {
            let y1 = if d.left == Weight::Double
                && d.right == Weight::Double
                && d.down == Weight::None
            {
                h_light_y0
            } else {
                h_y1
            };
            push_clamped(&mut out, v_light_x0, 0.0, lt, y1, 1.0, cell_w, cell_h);
        }
        Weight::Heavy => {
            push_clamped(&mut out, v_heavy_x0, 0.0, ht, h_y1, 1.0, cell_w, cell_h);
        }
        Weight::Double => {
            let left_y1 = if d.left == Weight::Double {
                h_light_y0
            } else {
                h_y1
            };
            let right_y1 = if d.right == Weight::Double {
                h_light_y0
            } else {
                h_y1
            };
            push_clamped(&mut out, v_double_x0, 0.0, lt, left_y1, 1.0, cell_w, cell_h);
            push_clamped(
                &mut out,
                (v_double_x1 - lt).max(0.0),
                0.0,
                lt,
                right_y1,
                1.0,
                cell_w,
                cell_h,
            );
        }
    }

    Some(out)
}

#[inline]
fn light_px(w: f32) -> f32 {
    (w / 6.0).round().max(1.0)
}

/// Ghostty-style integer centering start coordinate: `floor((dim - span) / 2)`.
#[inline]
fn axis_start(dim: f32, span: f32) -> f32 {
    ((dim - span).max(0.0) * 0.5).floor()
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
        0x2580 => Some((0.0, 0.0, 1.0, 0.5, 1.0)), // ▀ Upper half
        0x2581 => Some((0.0, 7.0 / 8.0, 1.0, 1.0, 1.0)), // ▁ Lower 1/8
        0x2582 => Some((0.0, 6.0 / 8.0, 1.0, 1.0, 1.0)), // ▂ Lower 2/8
        0x2583 => Some((0.0, 5.0 / 8.0, 1.0, 1.0, 1.0)), // ▃ Lower 3/8
        0x2584 => Some((0.0, 4.0 / 8.0, 1.0, 1.0, 1.0)), // ▄ Lower half
        0x2585 => Some((0.0, 3.0 / 8.0, 1.0, 1.0, 1.0)), // ▅ Lower 5/8
        0x2586 => Some((0.0, 2.0 / 8.0, 1.0, 1.0, 1.0)), // ▆ Lower 6/8
        0x2587 => Some((0.0, 1.0 / 8.0, 1.0, 1.0, 1.0)), // ▇ Lower 7/8
        0x2588 => Some((0.0, 0.0, 1.0, 1.0, 1.0)), // █ Full block
        0x2589 => Some((0.0, 0.0, 7.0 / 8.0, 1.0, 1.0)), // ▉ Left 7/8
        0x258A => Some((0.0, 0.0, 6.0 / 8.0, 1.0, 1.0)), // ▊ Left 6/8
        0x258B => Some((0.0, 0.0, 5.0 / 8.0, 1.0, 1.0)), // ▋ Left 5/8
        0x258C => Some((0.0, 0.0, 4.0 / 8.0, 1.0, 1.0)), // ▌ Left half
        0x258D => Some((0.0, 0.0, 3.0 / 8.0, 1.0, 1.0)), // ▍ Left 3/8
        0x258E => Some((0.0, 0.0, 2.0 / 8.0, 1.0, 1.0)), // ▎ Left 2/8
        0x258F => Some((0.0, 0.0, 1.0 / 8.0, 1.0, 1.0)), // ▏ Left 1/8
        0x2590 => Some((0.5, 0.0, 1.0, 1.0, 1.0)), // ▐ Right half
        0x2591 => Some((0.0, 0.0, 1.0, 1.0, 0.25)), // ░ Light shade
        0x2592 => Some((0.0, 0.0, 1.0, 1.0, 0.50)), // ▒ Medium shade
        0x2593 => Some((0.0, 0.0, 1.0, 1.0, 0.75)), // ▓ Dark shade
        0x2594 => Some((0.0, 0.0, 1.0, 1.0 / 8.0, 1.0)), // ▔ Upper 1/8
        0x2595 => Some((7.0 / 8.0, 0.0, 1.0, 1.0, 1.0)), // ▕ Right 1/8
        _ => None,
    };

    if let Some((fx0, fy0, fx1, fy1, alpha)) = single {
        let x1 = if fx1 >= 1.0 { cw } else { (fx1 * cw).round() };
        let y1 = if fy1 >= 1.0 { ch } else { (fy1 * ch).round() };
        let x0 = if fx0 <= 0.0 {
            0.0
        } else {
            (fx0 * cw).round().min((x1 - 1.0).max(0.0))
        };
        let y0 = if fy0 <= 0.0 {
            0.0
        } else {
            (fy0 * ch).round().min((y1 - 1.0).max(0.0))
        };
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

// ---------------------------------------------------------------------------
// Rasterizer primitives
// ---------------------------------------------------------------------------

#[inline]
fn cov_to_u8(cov: f32) -> u8 {
    (cov.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[allow(clippy::too_many_arguments)]
fn fill_rect_u8(buf: &mut [u8], w: usize, h: usize, x0: i32, y0: i32, x1: i32, y1: i32, val: u8) {
    let rx0 = x0.clamp(0, w as i32) as usize;
    let ry0 = y0.clamp(0, h as i32) as usize;
    let rx1 = x1.clamp(0, w as i32) as usize;
    let ry1 = y1.clamp(0, h as i32) as usize;
    if rx0 >= rx1 || ry0 >= ry1 {
        return;
    }
    for py in ry0..ry1 {
        let row = &mut buf[py * w..(py + 1) * w];
        row[rx0..rx1].fill(val);
    }
}

fn flip_horizontal(buf: &mut [u8], w: usize) {
    for row in buf.chunks_exact_mut(w) {
        row.reverse();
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

fn polyline_cov(qx: f32, qy: f32, pts: &[(f32, f32)], hw: f32) -> f32 {
    let mut cov = 0.0_f32;
    for pair in pts.windows(2) {
        cov = cov.max(seg_cov(
            qx, qy, pair[0].0, pair[0].1, pair[1].0, pair[1].1, hw,
        ));
    }
    cov
}

/// 4x vertical sub-row analytic horizontal span rasterizer (single span per sub-row).
fn rasterize_spans<F>(w: usize, cw: f32, buf: &mut [u8], span_at_y: F)
where
    F: Fn(f32) -> (f32, f32),
{
    const SUB: usize = 4;
    let sub_f = SUB as f32;
    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let py = py_u as f32;
        let mut spans = [(0.0_f32, 0.0_f32); SUB];
        for (s, span) in spans.iter_mut().enumerate() {
            let (sl_raw, sr_raw) = span_at_y(py + (s as f32 + 0.5) / sub_f);
            let sl = sl_raw.clamp(0.0, cw);
            let sr = sr_raw.clamp(sl, cw);
            *span = (sl, sr);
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

/// 4x4 supersampled coverage rasterizer for smooth anti-aliased arbitrary shapes.
fn rasterize_supersampled<F>(w: usize, buf: &mut [u8], inside: F)
where
    F: Fn(f32, f32) -> bool,
{
    const SUB: usize = 4;
    const INV_TOTAL: f32 = 1.0 / ((SUB * SUB) as f32);
    let sub_f = SUB as f32;
    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let py = py_u as f32;
        for (px_u, dst) in row.iter_mut().enumerate() {
            let px = px_u as f32;
            let mut hits = 0u32;
            for sy in 0..SUB {
                let qy = py + (sy as f32 + 0.5) / sub_f;
                for sx in 0..SUB {
                    let qx = px + (sx as f32 + 0.5) / sub_f;
                    if inside(qx, qy) {
                        hits += 1;
                    }
                }
            }
            *dst = cov_to_u8(hits as f32 * INV_TOTAL);
        }
    }
}

// ---------------------------------------------------------------------------
// Block 1: FiraCode / Nerd Font Progress Bars & Spinners (U+EE00..=U+EE0B)
// ---------------------------------------------------------------------------

fn rasterize_progress_glyph(cp: u32, w: usize, h: usize, cw: f32, ch: f32, buf: &mut [u8]) {
    if cp <= 0xEE05 {
        rasterize_progress_bar(cp, w, h, cw, ch, buf);
    } else {
        rasterize_progress_spinner(cp - 0xEE06, w, cw, ch, buf);
    }
}

fn rasterize_progress_bar(cp: u32, w: usize, h: usize, cw: f32, ch: f32, buf: &mut [u8]) {
    let t = (light_px(cw) as usize).clamp(1, (h / 2).max(1));
    let bar_h = ((ch * 0.58).round() as usize).max(t * 2 + 1).min(h);
    let y_top = (h - bar_h) / 2;
    let y_bot = y_top + bar_h;

    let top_y1 = (y_top + t).min(y_bot);
    let bot_y0 = y_bot.saturating_sub(t).max(y_top);

    let inner_y0 = top_y1;
    let inner_y1 = bot_y0;
    let gap_y = if inner_y1 > inner_y0 + 2 {
        (t / 2).max(1).min((inner_y1 - inner_y0 - 1) / 2)
    } else {
        0
    };
    let (fill_y0, fill_y1) = if inner_y1 > inner_y0 + 2 * gap_y {
        (inner_y0 + gap_y, inner_y1 - gap_y)
    } else {
        (y_top, y_bot)
    };

    let x_pad = if w >= 6 {
        (t / 2).max(1).min(w.saturating_sub(t + 2))
    } else {
        0
    };
    let cap_w = t.min(w.saturating_sub(x_pad).max(1));
    let inner_x_avail = w.saturating_sub(x_pad + cap_w);
    let gap_x = if inner_x_avail >= 3 {
        (t / 2).max(1).min(inner_x_avail - 1)
    } else {
        0
    };

    let wi = w as i32;
    let y_top_i = y_top as i32;
    let y_bot_i = y_bot as i32;
    let top_y1_i = top_y1 as i32;
    let bot_y0_i = bot_y0 as i32;
    let fill_y0_i = fill_y0 as i32;
    let fill_y1_i = fill_y1 as i32;
    let x_pad_i = x_pad as i32;
    let cap_end_i = (x_pad + cap_w) as i32;
    let fill_x0_i = (x_pad + cap_w + gap_x).min(w.saturating_sub(1)) as i32;

    match cp {
        0xEE00 | 0xEE03 => {
            // Left cap (empty / filled): flush 255 on right edge `col w - 1`.
            fill_rect_u8(buf, w, h, x_pad_i, y_top_i, cap_end_i, y_bot_i, 255);
            fill_rect_u8(buf, w, h, x_pad_i, y_top_i, wi, top_y1_i, 255);
            fill_rect_u8(buf, w, h, x_pad_i, bot_y0_i, wi, y_bot_i, 255);
            if cp == 0xEE03 {
                fill_rect_u8(buf, w, h, fill_x0_i, fill_y0_i, wi, fill_y1_i, 255);
            }
        }
        0xEE01 | 0xEE04 => {
            // Middle segment (empty / filled): flush 255 on BOTH `col 0` and `col w - 1`.
            fill_rect_u8(buf, w, h, 0, y_top_i, wi, top_y1_i, 255);
            fill_rect_u8(buf, w, h, 0, bot_y0_i, wi, y_bot_i, 255);
            if cp == 0xEE04 {
                fill_rect_u8(buf, w, h, 0, fill_y0_i, wi, fill_y1_i, 255);
            }
        }
        0xEE02 | 0xEE05 => {
            // Right cap (empty / filled): exact horizontal mirror of EE00 / EE03, flush on `col 0`.
            let left_cp = if cp == 0xEE02 { 0xEE00 } else { 0xEE03 };
            rasterize_progress_bar(left_cp, w, h, cw, ch, buf);
            flip_horizontal(buf, w);
        }
        _ => {}
    }
}

fn rasterize_progress_spinner(frame: u32, w: usize, cw: f32, ch: f32, buf: &mut [u8]) {
    let cx = cw * 0.5;
    let cy = ch * 0.5;
    let r_out = (cw.min(ch) * 0.44).max(1.5);
    let stroke = (light_px(cw) * 1.15).min(r_out * 0.55).max(1.0);
    let r_mid = (r_out - stroke * 0.5).max(0.5);
    let hw = stroke * 0.5;

    // 6 frames rotating clockwise in 60° increments, each spanning a 120° rounded-cap arc.
    let a0 = -FRAC_PI_2 + (frame as f32) * (PI / 3.0);
    let sweep = 2.0 * PI / 3.0;
    let a1 = a0 + sweep;
    let p0x = cx + r_mid * a0.cos();
    let p0y = cy + r_mid * a0.sin();
    let p1x = cx + r_mid * a1.cos();
    let p1y = cy + r_mid * a1.sin();

    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let qy = py_u as f32 + 0.5;
        let vy = qy - cy;
        for (px_u, dst) in row.iter_mut().enumerate() {
            let qx = px_u as f32 + 0.5;
            let vx = qx - cx;
            let dist_c = vx.hypot(vy);
            let rel = (vy.atan2(vx) - a0).rem_euclid(TAU);
            let dist = if rel <= sweep {
                (dist_c - r_mid).abs()
            } else {
                (qx - p0x).hypot(qy - p0y).min((qx - p1x).hypot(qy - p1y))
            };
            *dst = cov_to_u8(hw + 0.5 - dist);
        }
    }
}

// ---------------------------------------------------------------------------
// Block 2: Braille Patterns (U+2800..=U+28FF) — Ported from Ghostty braille.zig
// ---------------------------------------------------------------------------

fn rasterize_braille(cp: u32, w_px: usize, h_px: usize, buf: &mut [u8]) {
    let bits = (cp - 0x2800) as u8;
    if bits == 0 {
        return;
    }

    let width = w_px as i32;
    let height = h_px as i32;

    let mut dot_w: i32 = (width / 4).min(height / 8);
    let mut x_spacing: i32 = width / 4;
    let mut y_spacing: i32 = height / 8;
    let mut x_margin: i32 = x_spacing.div_euclid(2);
    let mut y_margin: i32 = y_spacing.div_euclid(2);

    let mut x_px_left: i32 = width - 2 * x_margin - x_spacing - 2 * dot_w;
    let mut y_px_left: i32 = height - 2 * y_margin - 3 * y_spacing - 4 * dot_w;

    // 1. Ensure dot width is non-zero whenever possible.
    if x_px_left >= 2 && y_px_left >= 4 && dot_w == 0 {
        dot_w += 1;
        x_px_left -= 2;
        y_px_left -= 4;
    }

    // 2. Prefer a non-zero margin.
    if x_px_left >= 2 && x_margin == 0 {
        x_margin = 1;
        x_px_left -= 2;
    }
    if y_px_left >= 2 && y_margin == 0 {
        y_margin = 1;
        y_px_left -= 2;
    }

    // 3. Increase spacing.
    if x_px_left >= 1 {
        x_spacing += 1;
        x_px_left -= 1;
    }
    if y_px_left >= 3 {
        y_spacing += 1;
        y_px_left -= 3;
    }

    // 4. Increase side margins.
    if x_px_left >= 2 {
        x_margin += 1;
        x_px_left -= 2;
    }
    if y_px_left >= 2 {
        y_margin += 1;
        y_px_left -= 2;
    }

    // 5. Increase dot width if room remains.
    if x_px_left >= 2 && y_px_left >= 4 {
        dot_w += 1;
    }

    if dot_w <= 0 {
        dot_w = 1;
    }

    let xs = [x_margin, x_margin + dot_w + x_spacing];
    let ys = [
        y_margin,
        y_margin + dot_w + y_spacing,
        y_margin + 2 * (dot_w + y_spacing),
        y_margin + 3 * (dot_w + y_spacing),
    ];

    const DOTS: [(u8, usize, usize); 8] = [
        (0x01, 0, 0), // dot 1: top-left
        (0x02, 0, 1), // dot 2: upper-left
        (0x04, 0, 2), // dot 3: lower-left
        (0x08, 1, 0), // dot 4: top-right
        (0x10, 1, 1), // dot 5: upper-right
        (0x20, 1, 2), // dot 6: lower-right
        (0x40, 0, 3), // dot 7: bottom-left
        (0x80, 1, 3), // dot 8: bottom-right
    ];

    for &(mask, col, row) in &DOTS {
        if (bits & mask) != 0 {
            fill_rect_u8(
                buf,
                w_px,
                h_px,
                xs[col],
                ys[row],
                xs[col] + dot_w,
                ys[row] + dot_w,
                255,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Block 3: Geometric Progress Blocks & Shapes (U+25A0..=U+25FF subset)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn fill_hollow_rect_u8(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    tx: i32,
    ty: i32,
) {
    fill_rect_u8(buf, w, h, x0, y0, x1, y1, 255);
    let ix0 = x0 + tx;
    let ix1 = x1 - tx;
    let iy0 = y0 + ty;
    let iy1 = y1 - ty;
    if ix0 < ix1 && iy0 < iy1 {
        fill_rect_u8(buf, w, h, ix0, iy0, ix1, iy1, 0);
    }
}

fn rasterize_geometric_sprite(cp: u32, w: usize, h: usize, cw: f32, ch: f32, buf: &mut [u8]) {
    let lt = light_px(cw);
    let t_i = (lt as i32).max(1);

    match cp {
        // ■ / □ Medium centered squares
        0x25A0 | 0x25A1 => {
            let side = ((cw - 2.0).max(1.0))
                .min((ch * 0.65).round().max(3.0))
                .min(cw.min(ch));
            let side_i = (side as i32).max(1);
            let x0 = axis_start(cw, side_i as f32) as i32;
            let y0 = axis_start(ch, side_i as f32) as i32;
            if cp == 0x25A0 {
                fill_rect_u8(buf, w, h, x0, y0, x0 + side_i, y0 + side_i, 255);
            } else {
                let st = t_i.min(((side_i - 1) / 2).max(1));
                fill_hollow_rect_u8(buf, w, h, x0, y0, x0 + side_i, y0 + side_i, st, st);
            }
        }
        // ▪ / ▫ Small centered squares
        0x25AA | 0x25AB => {
            let side = ((cw * 0.56).round())
                .min((ch * 0.40).round())
                .max(3.0)
                .min(cw.min(ch));
            let side_i = (side as i32).max(1);
            let x0 = axis_start(cw, side_i as f32) as i32;
            let y0 = axis_start(ch, side_i as f32) as i32;
            if cp == 0x25AA {
                fill_rect_u8(buf, w, h, x0, y0, x0 + side_i, y0 + side_i, 255);
            } else {
                let st = t_i.min(((side_i - 1) / 2).max(1));
                fill_hollow_rect_u8(buf, w, h, x0, y0, x0 + side_i, y0 + side_i, st, st);
            }
        }
        // ▬ / ▭ Flush full-width horizontal connecting progress bars
        0x25AC | 0x25AD => {
            let bar_h = ((ch * 0.36).round()).max(lt * 2.0 + 1.0).min(ch);
            let bar_h_i = (bar_h as i32).max(1);
            let y0 = axis_start(ch, bar_h_i as f32) as i32;
            let y1 = y0 + bar_h_i;
            if cp == 0x25AC {
                fill_rect_u8(buf, w, h, 0, y0, w as i32, y1, 255);
            } else {
                let ty = t_i.min(((bar_h_i - 1) / 2).max(1));
                let tx = (t_i / 2).max(1).min(((w as i32 - 1) / 2).max(1));
                fill_hollow_rect_u8(buf, w, h, 0, y0, w as i32, y1, tx, ty);
            }
        }
        // ▮ / ▯ Centered vertical rectangles
        0x25AE | 0x25AF => {
            let rw = ((cw * 0.60).round()).max(3.0).min(cw) as i32;
            let rh = ((ch * 0.78).round()).max(5.0).min(ch) as i32;
            let x0 = axis_start(cw, rw as f32) as i32;
            let y0 = axis_start(ch, rh as f32) as i32;
            if cp == 0x25AE {
                fill_rect_u8(buf, w, h, x0, y0, x0 + rw, y0 + rh, 255);
            } else {
                let tx = t_i.min(((rw - 1) / 2).max(1));
                let ty = t_i.min(((rh - 1) / 2).max(1));
                fill_hollow_rect_u8(buf, w, h, x0, y0, x0 + rw, y0 + rh, tx, ty);
            }
        }
        // ▰ / ▱ Slanted progress bar parallelograms (filled / hollow)
        0x25B0 | 0x25B1 => {
            rasterize_parallelogram(cp == 0x25B0, w, cw, ch, lt, buf);
        }
        // ◐ ◑ ◒ ◓ ◔ ◕ ◖ ◗ ◠ ◡ Half / quarter / arc circles
        0x25D0..=0x25D7 | 0x25E0..=0x25E1 => {
            rasterize_circle_variants(cp, w, cw, ch, lt, buf);
        }
        // ◢ ◣ ◤ ◥ Ghostty filled corner triangles (flush cell edges)
        0x25E2..=0x25E5 => {
            rasterize_spans(w, cw, buf, |y| match cp {
                0x25E2 => (cw * (1.0 - y / ch), cw),  // ◢ BR
                0x25E3 => (0.0, cw * (y / ch)),       // ◣ BL
                0x25E4 => (0.0, cw * (1.0 - y / ch)), // ◤ TL
                0x25E5 => (cw * (y / ch), cw),        // ◥ TR
                _ => (0.0, 0.0),
            });
        }
        // ◸ ◹ ◺ ◿ Ghostty inner-stroked corner triangles
        0x25F8..=0x25FA | 0x25FF => {
            let diag = cw.hypot(ch).max(0.0001);
            let stroke = lt;
            rasterize_supersampled(w, buf, |qx, qy| {
                let (d1, d2, d3) = match cp {
                    0x25F8 => (qx, qy, (cw * ch - qx * ch - qy * cw) / diag), // ◸ TL
                    0x25F9 => (cw - qx, qy, (qx * ch - qy * cw) / diag),      // ◹ TR
                    0x25FA => (qx, ch - qy, (qy * cw - qx * ch) / diag),      // ◺ BL
                    0x25FF => (cw - qx, ch - qy, (qx * ch + qy * cw - cw * ch) / diag), // ◿ BR
                    _ => (-1.0, -1.0, -1.0),
                };
                let min_d = d1.min(d2).min(d3);
                min_d >= 0.0 && min_d <= stroke
            });
        }
        _ => {}
    }
}

fn rasterize_parallelogram(filled: bool, w: usize, cw: f32, ch: f32, lt: f32, buf: &mut [u8]) {
    let bar_h = (ch * 0.44).round().max(4.0).min((ch - 2.0).max(2.0));
    let y0 = axis_start(ch, bar_h);
    let y1 = y0 + bar_h;
    let skew = (bar_h * 0.35).min(cw * 0.26);
    let margin = (cw * 0.06).max(0.5).min(cw * 0.15);
    let pw = (cw - 2.0 * margin - skew).max(1.0);

    if filled {
        rasterize_spans(w, cw, buf, |y| {
            if y < y0 || y > y1 {
                return (0.0, 0.0);
            }
            let v = (y - y0) / (y1 - y0).max(0.001);
            let xl = margin + skew * (1.0 - v);
            let xr = xl + pw;
            (xl, xr)
        });
    } else {
        let th = (lt * 0.85).max(1.0).min((bar_h - 1.5) * 0.5).max(0.75);
        let slant_factor = (1.0 + (skew / bar_h.max(0.001)).powi(2)).sqrt();
        let dx_in = (th * slant_factor).min((pw - 1.5) * 0.5).max(0.75);
        rasterize_supersampled(w, buf, |qx, qy| {
            if qy < y0 || qy > y1 {
                return false;
            }
            let v = (qy - y0) / (y1 - y0).max(0.001);
            let xl = margin + skew * (1.0 - v);
            let xr = xl + pw;
            if qx < xl || qx > xr {
                return false;
            }
            qy <= y0 + th || qy >= y1 - th || qx <= xl + dx_in || qx >= xr - dx_in
        });
    }
}

fn rasterize_circle_variants(cp: u32, w: usize, cw: f32, ch: f32, lt: f32, buf: &mut [u8]) {
    let cx = cw * 0.5;
    let cy = ch * 0.5;
    let r = (cw.min(ch) * 0.44).max(2.0);
    let t = lt.min(r * 0.45).max(1.0);
    let r_in = (r - t).max(0.0);
    let r2 = r * r;
    let r_in2 = r_in * r_in;

    rasterize_supersampled(w, buf, |qx, qy| {
        let dx = qx - cx;
        let dy = qy - cy;
        let d2 = dx * dx + dy * dy;
        if d2 > r2 {
            return false;
        }
        let on_ring = d2 >= r_in2;
        match cp {
            0x25D0 => on_ring || dx <= 0.0,                // ◐ left half black
            0x25D1 => on_ring || dx >= 0.0,                // ◑ right half black
            0x25D2 => on_ring || dy >= 0.0,                // ◒ lower half black
            0x25D3 => on_ring || dy <= 0.0,                // ◓ upper half black
            0x25D4 => on_ring || (dx >= 0.0 && dy <= 0.0), // ◔ upper-right quadrant black
            0x25D5 => on_ring || !(dx < 0.0 && dy < 0.0),  // ◕ all but upper-left quadrant black
            0x25D6 => dx <= 0.0,                           // ◖ left half black circle
            0x25D7 => dx >= 0.0,                           // ◗ right half black circle
            0x25E0 => on_ring && dy <= 0.0,                // ◠ upper half circle arc
            0x25E1 => on_ring && dy >= 0.0,                // ◡ lower half circle arc
            _ => false,
        }
    });
}

// ---------------------------------------------------------------------------
// Block 6 (Mask): Box Drawing Diagonals (2571..2573) & Rounded Corners (256D..2570)
// ---------------------------------------------------------------------------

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
    // Align centerlines strictly to `axis_start(dim, lt) + lt/2` so rounded corners
    // join `─` and `│` on the exact same integer pixel rows & columns at every cell size.
    let xc = axis_start(cw, lt) + hw;
    let yc = axis_start(ch, lt) + hw;
    // Clamp radius so the outermost boundary pixel centers (0.5 / dim-0.5) are guaranteed
    // to sit on the straight horizontal/vertical tangents for flush seam-free joins.
    let max_rx = (xc - 0.5).min(cw - 0.5 - xc).max(0.0);
    let max_ry = (yc - 0.5).min(ch - 0.5 - yc).max(0.0);
    let r = (lt * 4.0).min(max_rx).min(max_ry).max(0.0);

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
            let d_a = if r > 0.0 && arc_y_ok && dx_a * hx <= 0.0 {
                ((dx_a * dx_a + dy_a2).sqrt() - r).abs()
            } else {
                1e9
            };

            let dist = d_v.min(d_h).min(d_a);
            *dst = cov_to_u8(hw + 0.5 - dist);
        }
    }
}

// ---------------------------------------------------------------------------
// Blocks 4 & 5: Powerline (E0A0..E0A3, E0B0..E0BF) & Powerline Extra (E0C0..E0D7)
// ---------------------------------------------------------------------------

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

fn flame_right_x(t: f32, cw: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let base = (cw * 0.24).max(1.25).min(cw);
    let upper = (-(t - 0.17).powi(2) / 0.012).exp() * 0.62;
    let middle = (-(t - 0.50).powi(2) / 0.018).exp() * 0.76;
    let lower = (-(t - 0.83).powi(2) / 0.013).exp() * 0.64;
    let flick = 0.06 * (t * TAU * 3.0).sin().max(0.0);
    (base + cw * (upper.max(middle).max(lower) + flick)).clamp(base, cw)
}

fn waveform_right_x(t: f32, cw: f32) -> f32 {
    const KNOTS: [(f32, f32); 10] = [
        (0.00, 0.28),
        (0.12, 0.88),
        (0.24, 0.30),
        (0.36, 0.66),
        (0.45, 0.32),
        (0.55, 1.00),
        (0.67, 0.28),
        (0.79, 0.84),
        (0.90, 0.30),
        (1.00, 0.56),
    ];
    let t = t.clamp(0.0, 1.0);
    let mut frac = KNOTS[0].1;
    for pair in KNOTS.windows(2) {
        let (t0, f0) = pair[0];
        let (t1, f1) = pair[1];
        if t >= t0 && t <= t1 {
            let u = (t - t0) / (t1 - t0).max(0.0001);
            frac = f0 + (f1 - f0) * u;
            break;
        }
    }
    let min_x = 1.25_f32.min(cw);
    (frac * cw).clamp(min_x, cw)
}

fn hex_profile_frac(u: f32) -> f32 {
    let u = u.rem_euclid(1.0);
    if u < 0.25 {
        0.46 + (0.96 - 0.46) * (u / 0.25)
    } else if u <= 0.75 {
        0.96
    } else {
        0.96 - (0.96 - 0.46) * ((u - 0.75) / 0.25)
    }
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
        0xE0C0 => (0.0, flame_right_x(y / ch, cw)),
        0xE0C8 => (0.0, waveform_right_x(y / ch, cw)),
        // Ghostty twin trapezoids (3rd/ghostty/src/font/sprite/draw/powerline.zig::drawE0D2)
        0xE0D2 => {
            let half_t = (t * 0.5).min(hy * 0.5);
            let leg_h = (hy - half_t).max(0.001);
            if y <= hy - half_t {
                let frac = (y / leg_h).clamp(0.0, 1.0);
                (0.0, cw * (1.0 - 0.5 * frac))
            } else if y >= hy + half_t {
                let frac = ((ch - y) / leg_h).clamp(0.0, 1.0);
                (0.0, cw * (1.0 - 0.5 * frac))
            } else {
                (0.0, 0.0)
            }
        }
        // Inverted half-round left-anchored (concave cutout on right, solid spine flush at col 0)
        0xE0D6 => {
            let spine = (cw * 0.15).max(1.25).min(cw * 0.35);
            let bite = ellipse_half_w(y, (cw - spine).max(0.0), hy);
            (0.0, cw - bite)
        }
        _ => (0.0, 0.0),
    }
}

fn rasterize_powerline(cp: u32, w: usize, h: usize, cw: f32, ch: f32, buf: &mut [u8]) {
    let t = light_px(cw);

    // Powerline symbols (U+E0A0..=U+E0A3)
    match cp {
        0xE0A0 => {
            rasterize_e0a0_git_branch(w, cw, ch, t, buf);
            return;
        }
        0xE0A1 => {
            rasterize_e0a1_ln(w, cw, ch, t, buf);
            return;
        }
        0xE0A2 => {
            rasterize_e0a2_padlock(w, cw, ch, t, buf);
            return;
        }
        0xE0A3 => {
            rasterize_e0a3_cn(w, cw, ch, t, buf);
            return;
        }
        _ => {}
    }

    // Core line-stroked Powerline separators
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

    // Powerline Extra specialized glyphs
    match cp {
        // Flames: thin outline + mirrored pairs
        0xE0C1 => {
            rasterize_flame_outline(w, cw, ch, t, buf);
            return;
        }
        0xE0C2 => {
            rasterize_spans(w, cw, buf, |y| powerline_span(0xE0C0, y, cw, ch, t));
            flip_horizontal(buf, w);
            return;
        }
        0xE0C3 => {
            rasterize_flame_outline(w, cw, ch, t, buf);
            flip_horizontal(buf, w);
            return;
        }
        // Pixelated square fades (small & big)
        0xE0C4 | 0xE0C5 => {
            const SMALL_FADE: [u8; 8] = [
                0b0111, 0b0011, 0b1011, 0b0101, 0b0111, 0b1011, 0b0011, 0b0101,
            ];
            rasterize_pixel_fade(&SMALL_FADE, 4, w, h, buf);
            if cp == 0xE0C5 {
                flip_horizontal(buf, w);
            }
            return;
        }
        0xE0C6 | 0xE0C7 => {
            const BIG_FADE: [u8; 6] = [0b011, 0b101, 0b011, 0b001, 0b111, 0b011];
            rasterize_pixel_fade(&BIG_FADE, 3, w, h, buf);
            if cp == 0xE0C7 {
                flip_horizontal(buf, w);
            }
            return;
        }
        // Waveform mirrored
        0xE0CA => {
            rasterize_spans(w, cw, buf, |y| powerline_span(0xE0C8, y, cw, ch, t));
            flip_horizontal(buf, w);
            return;
        }
        // Honeycomb filled / outline
        0xE0CC => {
            rasterize_honeycomb_filled(w, cw, ch, t, buf);
            return;
        }
        0xE0CD => {
            rasterize_honeycomb_outline(w, cw, ch, t, buf);
            return;
        }
        // Lego family (E0CE..=E0D1)
        0xE0CE => {
            rasterize_lego_separator(w, h, cw, ch, buf);
            return;
        }
        0xE0CF => {
            rasterize_lego_separator_thin(w, cw, ch, t, buf);
            return;
        }
        0xE0D0 => {
            rasterize_lego_block_facing(w, cw, ch, t, buf);
            return;
        }
        0xE0D1 => {
            rasterize_lego_block_side(w, h, buf);
            return;
        }
        // Ghostty twin trapezoids mirrored (drawE0D4) & inverted half-round mirrored (E0D7)
        0xE0D4 => {
            rasterize_spans(w, cw, buf, |y| powerline_span(0xE0D2, y, cw, ch, t));
            flip_horizontal(buf, w);
            return;
        }
        0xE0D7 => {
            rasterize_spans(w, cw, buf, |y| powerline_span(0xE0D6, y, cw, ch, t));
            flip_horizontal(buf, w);
            return;
        }
        _ => {}
    }

    // Span-based Powerline glyphs: E0B0, E0B2, E0B4..E0B8, E0BA, E0BC, E0BE, E0C0, E0C8, E0D2, E0D6
    rasterize_spans(w, cw, buf, |y| powerline_span(cp, y, cw, ch, t));
}

fn rasterize_e0a0_git_branch(w: usize, cw: f32, ch: f32, t: f32, buf: &mut [u8]) {
    let lx = cw * 0.28;
    let rx = cw * 0.72;
    let ty = ch * 0.24;
    let by = ch * 0.76;
    let ry = ch * 0.30;
    let jy = ch * 0.62;
    let nr = (cw * 0.16).min(ch * 0.09).max(1.2);
    let hw = (t * 0.45).max(0.55);

    // Precompute smooth quadratic curve from right branch node down into left stem.
    let mut curve = [(0.0_f32, 0.0_f32); 11];
    let p0 = (rx, ry + nr * 0.85);
    let pc = (rx, jy);
    let p2 = (lx, jy);
    for (i, pt) in curve.iter_mut().enumerate() {
        let u = i as f32 / 10.0;
        let inv = 1.0 - u;
        pt.0 = inv * inv * p0.0 + 2.0 * inv * u * pc.0 + u * u * p2.0;
        pt.1 = inv * inv * p0.1 + 2.0 * inv * u * pc.1 + u * u * p2.1;
    }

    let nodes = [(lx, ty), (lx, by), (rx, ry)];
    let ring_hw = (hw * 0.85).max(0.5);

    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let qy = py_u as f32 + 0.5;
        for (px_u, dst) in row.iter_mut().enumerate() {
            let qx = px_u as f32 + 0.5;
            let mut cov = seg_cov(qx, qy, lx, ty + nr * 0.85, lx, by - nr * 0.85, hw);
            cov = cov.max(polyline_cov(qx, qy, &curve, hw));
            for &(nx, ny) in &nodes {
                let d = (qx - nx).hypot(qy - ny);
                let node_cov = if nr >= 1.8 {
                    (ring_hw + 0.5 - (d - nr).abs()).clamp(0.0, 1.0)
                } else {
                    (nr + 0.5 - d).clamp(0.0, 1.0)
                };
                cov = cov.max(node_cov);
            }
            *dst = cov_to_u8(cov);
        }
    }
}

fn rasterize_e0a1_ln(w: usize, cw: f32, ch: f32, t: f32, buf: &mut [u8]) {
    let hw = (t * 0.42).max(0.5);
    let y0 = ch * 0.30;
    let y1 = ch * 0.70;
    let l_pts = [(cw * 0.14, y0), (cw * 0.14, y1), (cw * 0.42, y1)];
    let n_pts = [
        (cw * 0.54, y1),
        (cw * 0.54, y0),
        (cw * 0.86, y1),
        (cw * 0.86, y0),
    ];
    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let qy = py_u as f32 + 0.5;
        for (px_u, dst) in row.iter_mut().enumerate() {
            let qx = px_u as f32 + 0.5;
            let cov = polyline_cov(qx, qy, &l_pts, hw).max(polyline_cov(qx, qy, &n_pts, hw));
            *dst = cov_to_u8(cov);
        }
    }
}

fn rasterize_e0a2_padlock(w: usize, cw: f32, ch: f32, t: f32, buf: &mut [u8]) {
    let cx = cw * 0.5;
    let bx0 = cw * 0.16;
    let bx1 = cw * 0.84;
    let by0 = ch * 0.47;
    let by1 = ch * 0.80;

    let sh_cy = ch * 0.38;
    let sh_rx = (cw * 0.22).max(1.2);
    let sh_ry = (ch * 0.14).max(1.5);
    let sh_t = (t * 0.85).max(1.0).min(sh_rx * 0.65);

    let key_cy = ch * 0.60;
    let key_r = (cw * 0.09).max(0.75);
    let show_keyhole = cw >= 8.0 && ch >= 14.0;

    rasterize_supersampled(w, buf, |qx, qy| {
        // Lock body with optional keyhole cutout
        if qx >= bx0 && qx <= bx1 && qy >= by0 && qy <= by1 {
            if show_keyhole {
                let in_hole = (qx - cx).hypot(qy - key_cy) <= key_r;
                let in_slot = (qx - cx).abs() <= key_r * 0.48 && qy >= key_cy && qy <= ch * 0.72;
                if in_hole || in_slot {
                    return false;
                }
            }
            return true;
        }
        // Upper shackle arch and vertical shackle legs
        if qy <= by0 {
            if qy >= sh_cy {
                let lx = cx - sh_rx;
                let rx = cx + sh_rx;
                return (qx >= lx && qx <= lx + sh_t) || (qx >= rx - sh_t && qx <= rx);
            }
            let ex = (qx - cx) / sh_rx;
            let ey = (qy - sh_cy) / sh_ry;
            let outer = ex * ex + ey * ey;
            if outer <= 1.0 {
                let irx = (sh_rx - sh_t).max(0.1);
                let iry = (sh_ry - sh_t).max(0.1);
                let iex = (qx - cx) / irx;
                let iey = (qy - sh_cy) / iry;
                return iex * iex + iey * iey >= 1.0;
            }
        }
        false
    });
}

fn rasterize_e0a3_cn(w: usize, cw: f32, ch: f32, t: f32, buf: &mut [u8]) {
    let hw = (t * 0.42).max(0.5);
    let y0 = ch * 0.30;
    let y1 = ch * 0.70;
    let ym = ch * 0.50;
    let c_pts = [
        (cw * 0.42, y0 + ch * 0.04),
        (cw * 0.24, y0),
        (cw * 0.14, ym),
        (cw * 0.24, y1),
        (cw * 0.42, y1 - ch * 0.04),
    ];
    let n_pts = [
        (cw * 0.54, y1),
        (cw * 0.54, y0),
        (cw * 0.86, y1),
        (cw * 0.86, y0),
    ];
    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let qy = py_u as f32 + 0.5;
        for (px_u, dst) in row.iter_mut().enumerate() {
            let qx = px_u as f32 + 0.5;
            let cov = polyline_cov(qx, qy, &c_pts, hw).max(polyline_cov(qx, qy, &n_pts, hw));
            *dst = cov_to_u8(cov);
        }
    }
}

fn rasterize_flame_outline(w: usize, cw: f32, ch: f32, t: f32, buf: &mut [u8]) {
    const N: usize = 24;
    let mut pts = [(0.0_f32, 0.0_f32); N + 1];
    for (i, pt) in pts.iter_mut().enumerate() {
        let u = i as f32 / (N as f32);
        pt.0 = flame_right_x(u, cw);
        pt.1 = u * ch;
    }
    let hw = t * 0.5;
    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let qy = py_u as f32 + 0.5;
        for (px_u, dst) in row.iter_mut().enumerate() {
            let qx = px_u as f32 + 0.5;
            *dst = cov_to_u8(polyline_cov(qx, qy, &pts, hw));
        }
    }
}

fn rasterize_pixel_fade(rows: &[u8], cols: usize, w: usize, h: usize, buf: &mut [u8]) {
    let row_count = rows.len();
    for (gy, &mask) in rows.iter().enumerate() {
        let y0 = (gy * h) / row_count;
        let y1 = (((gy + 1) * h) / row_count).max(y0 + 1).min(h);
        for gx in 0..cols {
            if (mask & (1u8 << gx)) != 0 {
                let x0 = (gx * w) / cols;
                let x1 = (((gx + 1) * w) / cols).max(x0 + 1).min(w);
                fill_rect_u8(buf, w, h, x0 as i32, y0 as i32, x1 as i32, y1 as i32, 255);
            }
        }
    }
}

fn rasterize_honeycomb_filled(w: usize, cw: f32, ch: f32, t: f32, buf: &mut [u8]) {
    let spine = 1.25_f32.min(cw);
    let groove = (t * 0.45).max(0.45);
    let cell_h = ch / 3.0;
    rasterize_supersampled(w, buf, |qx, qy| {
        let u = (qy / cell_h).rem_euclid(1.0);
        let right = (hex_profile_frac(u) * cw).clamp(spine, cw);
        if qx > right {
            return false;
        }
        // Keep left anchor edge strictly solid (col 0 = 255 across all rows).
        if qx <= spine {
            return true;
        }
        // Carve crisp thin hexagonal cell dividers between the 3 stacked cells.
        let dist_seam = u.min(1.0 - u) * cell_h;
        !(dist_seam < groove && qx > cw * 0.25)
    });
}

fn rasterize_honeycomb_outline(w: usize, cw: f32, ch: f32, t: f32, buf: &mut [u8]) {
    let hw = (t * 0.45).max(0.5);
    let cell_h = ch / 3.0;
    let x_in = cw * 0.46;
    let x_out = cw * 0.94;
    let mut pts = [(0.0_f32, 0.0_f32); 13];
    for i in 0..3 {
        let y0 = i as f32 * cell_h;
        pts[i * 4] = (x_in, y0);
        pts[i * 4 + 1] = (x_out, y0 + 0.25 * cell_h);
        pts[i * 4 + 2] = (x_out, y0 + 0.75 * cell_h);
        pts[i * 4 + 3] = (x_in, y0 + cell_h);
    }
    pts[12] = (x_in, ch);

    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let qy = py_u as f32 + 0.5;
        for (px_u, dst) in row.iter_mut().enumerate() {
            let qx = px_u as f32 + 0.5;
            let mut cov = polyline_cov(qx, qy, &pts, hw);
            // Horizontal inner hex dividers
            for i in 1..3 {
                let y = i as f32 * cell_h;
                cov = cov.max(seg_cov(qx, qy, 0.0, y, x_in, y, hw));
            }
            *dst = cov_to_u8(cov);
        }
    }
}

fn rasterize_lego_separator(w: usize, h: usize, cw: f32, ch: f32, buf: &mut [u8]) {
    let base_w = (cw * 0.56).round().max(1.0).min(cw) as i32;
    let stud_x1 = (cw * 0.92).round().max((base_w + 1) as f32).min(cw) as i32;
    // Full-height base brick flush at col 0 across all rows.
    fill_rect_u8(buf, w, h, 0, 0, base_w, h as i32, 255);
    // Two crisp protruding Lego studs.
    let s1_y0 = (ch * 0.14).round() as i32;
    let s1_y1 = (ch * 0.38).round().max((s1_y0 + 1) as f32) as i32;
    let s2_y0 = (ch * 0.62).round() as i32;
    let s2_y1 = (ch * 0.86).round().max((s2_y0 + 1) as f32) as i32;
    fill_rect_u8(buf, w, h, base_w, s1_y0, stud_x1, s1_y1, 255);
    fill_rect_u8(buf, w, h, base_w, s2_y0, stud_x1, s2_y1, 255);
}

fn rasterize_lego_separator_thin(w: usize, cw: f32, ch: f32, t: f32, buf: &mut [u8]) {
    let hw = t * 0.5;
    let bx = (cw * 0.54).clamp(0.0, cw);
    let sx = (cw * 0.90).max(bx).min(cw);
    let s1_y0 = ch * 0.14;
    let s1_y1 = ch * 0.38;
    let s2_y0 = ch * 0.62;
    let s2_y1 = ch * 0.86;
    let pts = [
        (bx, 0.0),
        (bx, s1_y0),
        (sx, s1_y0),
        (sx, s1_y1),
        (bx, s1_y1),
        (bx, s2_y0),
        (sx, s2_y0),
        (sx, s2_y1),
        (bx, s2_y1),
        (bx, ch),
    ];
    for (py_u, row) in buf.chunks_exact_mut(w).enumerate() {
        let qy = py_u as f32 + 0.5;
        for (px_u, dst) in row.iter_mut().enumerate() {
            let qx = px_u as f32 + 0.5;
            *dst = cov_to_u8(polyline_cov(qx, qy, &pts, hw));
        }
    }
}

fn rasterize_lego_block_facing(w: usize, cw: f32, ch: f32, t: f32, buf: &mut [u8]) {
    let cx = cw * 0.5;
    let c1_y = ch * 0.28;
    let c2_y = ch * 0.72;
    let r = (cw * 0.26).min(ch * 0.15).max(1.2);
    let ring_hw = (t * 0.35).max(0.45);
    rasterize_supersampled(w, buf, |qx, qy| {
        // Keep left/right connecting edges flush 255.
        if qx <= 1.0 || qx >= cw - 1.0 {
            return true;
        }
        let d1 = ((qx - cx).hypot(qy - c1_y) - r).abs();
        let d2 = ((qx - cx).hypot(qy - c2_y) - r).abs();
        d1 > ring_hw && d2 > ring_hw
    });
}

fn rasterize_lego_block_side(w: usize, h: usize, buf: &mut [u8]) {
    // Solid full-cell brick with recessed horizontal middle seam (flush left & right edges).
    fill_rect_u8(buf, w, h, 0, 0, w as i32, h as i32, 255);
    if w >= 4 && h >= 6 {
        let my = (h / 2) as i32;
        fill_rect_u8(buf, w, h, 1, my, (w - 1) as i32, my + 1, 0);
    }
}

// ---------------------------------------------------------------------------
// Box Drawing lookup table (U+2500..=U+256C, U+2574..=U+257F)
// ---------------------------------------------------------------------------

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
            assert!(
                is_procedural_glyph(ch),
                "expected procedural for U+{cp:04X}"
            );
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
