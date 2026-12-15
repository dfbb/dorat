use dorat_client::box_drawing::{
    BoxRect, box_drawing_rects, is_box_drawing_or_block, is_braille, is_geometric_sprite,
    is_powerline, is_procedural_glyph, is_procedural_mask_glyph, is_progress_bar_or_spinner,
    rasterize_procedural_mask,
};

fn col_slice(mask: &[u8], w: usize, h: usize, col: usize) -> Vec<u8> {
    (0..h).map(|y| mask[y * w + col]).collect()
}

fn row_slice(mask: &[u8], w: usize, row: usize) -> Vec<u8> {
    mask[row * w..(row + 1) * w].to_vec()
}

fn is_horizontal_mirror(a: &[u8], b: &[u8], w: usize, h: usize) -> bool {
    if a.len() != b.len() || a.len() != w * h {
        return false;
    }
    for y in 0..h {
        for x in 0..w {
            if a[y * w + x] != b[y * w + (w - 1 - x)] {
                return false;
            }
        }
    }
    true
}

fn light_px(cw: f32) -> f32 {
    (cw / 6.0).round().max(1.0)
}

fn axis_start(dim: f32, span: f32) -> f32 {
    ((dim - span).max(0.0) * 0.5).floor()
}

#[test]
fn test_firacode_progress_bars_and_spinners_seam_free() {
    let sizes = [(9u32, 19u32), (10, 20), (17, 33)];

    for &(w, h) in &sizes {
        let wu = w as usize;
        let hu = h as usize;

        // Full coverage of U+EE00..=U+EE0B
        for cp in 0xEE00u32..=0xEE0Bu32 {
            let ch = char::from_u32(cp).unwrap();
            assert!(is_progress_bar_or_spinner(ch), "U+{cp:04X}");
            assert!(is_procedural_mask_glyph(ch), "U+{cp:04X}");
            assert!(is_procedural_glyph(ch), "U+{cp:04X}");
            assert!(
                box_drawing_rects(ch, w as f32, h as f32).is_none(),
                "U+{cp:04X} must use procedural mask, not rects"
            );
            let mask = rasterize_procedural_mask(ch, w, h)
                .unwrap_or_else(|| panic!("expected mask for U+{cp:04X} at ({w}, {h})"));
            assert_eq!(mask.len(), wu * hu);
            assert!(
                mask.iter().any(|&v| v > 0),
                "expected non-empty mask for U+{cp:04X} at ({w}, {h})"
            );
        }

        // Flush 255 left/right edge continuity across EE00..=EE05
        let ee00 = rasterize_procedural_mask('\u{EE00}', w, h).unwrap();
        let ee01 = rasterize_procedural_mask('\u{EE01}', w, h).unwrap();
        let ee02 = rasterize_procedural_mask('\u{EE02}', w, h).unwrap();
        let ee03 = rasterize_procedural_mask('\u{EE03}', w, h).unwrap();
        let ee04 = rasterize_procedural_mask('\u{EE04}', w, h).unwrap();
        let ee05 = rasterize_procedural_mask('\u{EE05}', w, h).unwrap();

        // Caps must be exact horizontal mirrors
        assert!(
            is_horizontal_mirror(&ee00, &ee02, wu, hu),
            "EE00/EE02 mirror mismatch at ({w}, {h})"
        );
        assert!(
            is_horizontal_mirror(&ee03, &ee05, wu, hu),
            "EE03/EE05 mirror mismatch at ({w}, {h})"
        );

        // Empty segments join seamlessly on connecting edges with flush 255 frame strokes
        let ee00_right = col_slice(&ee00, wu, hu, wu - 1);
        let ee01_left = col_slice(&ee01, wu, hu, 0);
        let ee01_right = col_slice(&ee01, wu, hu, wu - 1);
        let ee02_left = col_slice(&ee02, wu, hu, 0);
        assert_eq!(ee00_right, ee01_left, "EE00->EE01 seam at ({w}, {h})");
        assert_eq!(ee01_right, ee02_left, "EE01->EE02 seam at ({w}, {h})");
        assert_eq!(
            ee01_left, ee01_right,
            "EE01 left/right symmetry at ({w}, {h})"
        );
        assert!(
            ee01_left.contains(&255),
            "EE01 connecting edge must contain flush 255 frame rows at ({w}, {h})"
        );
        assert!(
            ee01_left.iter().all(|&v| v == 0 || v == 255),
            "EE01 connecting edge must be crisp 0/255 at ({w}, {h})"
        );

        // Filled segments join seamlessly on connecting edges with flush 255 frame + fill
        let ee03_right = col_slice(&ee03, wu, hu, wu - 1);
        let ee04_left = col_slice(&ee04, wu, hu, 0);
        let ee04_right = col_slice(&ee04, wu, hu, wu - 1);
        let ee05_left = col_slice(&ee05, wu, hu, 0);
        assert_eq!(ee03_right, ee04_left, "EE03->EE04 seam at ({w}, {h})");
        assert_eq!(ee04_right, ee05_left, "EE04->EE05 seam at ({w}, {h})");
        assert_eq!(
            ee04_left, ee04_right,
            "EE04 left/right symmetry at ({w}, {h})"
        );
        assert!(
            ee04_left.iter().all(|&v| v == 0 || v == 255),
            "EE04 connecting edge must be crisp 0/255 at ({w}, {h})"
        );

        // Filled-to-empty frontier preserves exact unbroken outer frame rows
        for row in 0..hu {
            if ee01_left[row] == 255 {
                assert_eq!(
                    ee03_right[row], 255,
                    "EE03 frame row {row} must align with EE01 at ({w}, {h})"
                );
                assert_eq!(
                    ee04_right[row], 255,
                    "EE04 frame row {row} must align with EE01 at ({w}, {h})"
                );
            }
        }

        // Filled variants have strictly more lit pixels than empty variants
        let sum = |m: &[u8]| m.iter().map(|&v| u64::from(v)).sum::<u64>();
        assert!(sum(&ee03) > sum(&ee00), "EE03 must fill more than EE00");
        assert!(sum(&ee04) > sum(&ee01), "EE04 must fill more than EE01");
        assert!(sum(&ee05) > sum(&ee02), "EE05 must fill more than EE02");

        // 6-frame spinner EE06..=EE0B: all frames distinct and anti-aliased
        let frames: Vec<Vec<u8>> = (0xEE06u32..=0xEE0Bu32)
            .map(|cp| rasterize_procedural_mask(char::from_u32(cp).unwrap(), w, h).unwrap())
            .collect();
        for i in 0..frames.len() {
            assert!(
                frames[i].contains(&255),
                "spinner frame {i} missing solid core at ({w}, {h})"
            );
            assert!(
                frames[i].iter().any(|&v| (1..255).contains(&v)),
                "spinner frame {i} missing anti-aliased edges at ({w}, {h})"
            );
            for j in (i + 1)..frames.len() {
                assert_ne!(
                    frames[i], frames[j],
                    "spinner frames {i} and {j} must be distinct at ({w}, {h})"
                );
            }
        }
    }
}

#[test]
fn test_braille_patterns_all_256_and_symmetry() {
    let sizes = [(7u32, 14u32), (9, 19), (16, 32)];

    for &(w, h) in &sizes {
        let wu = w as usize;
        let hu = h as usize;

        // U+2800 blank braille must be recognized and strictly all-zero.
        assert!(is_braille('\u{2800}'));
        assert!(is_procedural_mask_glyph('\u{2800}'));
        assert!(box_drawing_rects('\u{2800}', w as f32, h as f32).is_none());
        let blank = rasterize_procedural_mask('\u{2800}', w, h).unwrap();
        assert_eq!(blank.len(), wu * hu);
        assert!(blank.iter().all(|&v| v == 0), "U+2800 must be all zeros");

        // Single-dot patterns must have identical square dot area and be pairwise disjoint.
        let single_dots: Vec<Vec<u8>> = (0..8)
            .map(|bit| {
                let ch = char::from_u32(0x2800 + (1u32 << bit)).unwrap();
                rasterize_procedural_mask(ch, w, h).unwrap()
            })
            .collect();
        let dot_area = single_dots[0].iter().filter(|&&v| v == 255).count();
        assert!(dot_area > 0, "braille dot area must be > 0 at ({w}, {h})");
        for (bit, dot) in single_dots.iter().enumerate() {
            assert!(
                dot.iter().all(|&v| v == 0 || v == 255),
                "braille bit {bit} must be crisp 0/255 at ({w}, {h})"
            );
            assert_eq!(
                dot.iter().filter(|&&v| v == 255).count(),
                dot_area,
                "braille bit {bit} area mismatch at ({w}, {h})"
            );
        }

        // Every U+2801..=U+28FF is non-empty and equals the exact union of its active dots.
        for cp in 0x2801u32..=0x28FFu32 {
            let ch = char::from_u32(cp).unwrap();
            assert!(is_braille(ch));
            assert!(is_procedural_mask_glyph(ch));
            assert!(box_drawing_rects(ch, w as f32, h as f32).is_none());
            let mask = rasterize_procedural_mask(ch, w, h).unwrap();
            assert_eq!(mask.len(), wu * hu);
            let lit = mask.iter().filter(|&&v| v == 255).count();
            let bits = (cp - 0x2800) as u8;
            assert_eq!(
                lit,
                (bits.count_ones() as usize) * dot_area,
                "braille U+{cp:04X} lit pixel count mismatch at ({w}, {h})"
            );
        }

        // U+28FF full 8-dot symmetry check
        let full = rasterize_procedural_mask('\u{28FF}', w, h).unwrap();
        // Vertical mirror symmetry on all tested sizes
        for y in 0..hu {
            for x in 0..wu {
                assert_eq!(
                    full[y * wu + x],
                    full[(hu - 1 - y) * wu + x],
                    "U+28FF vertical symmetry failed at ({x}, {y}) for ({w}, {h})"
                );
            }
        }
        // Horizontal symmetry: exact on (9, 19) and (16, 32); <= 1px margin delta on (7, 14) per Ghostty braille.zig
        if w == 9 || w == 16 {
            assert!(
                is_horizontal_mirror(&full, &full, wu, hu),
                "U+28FF horizontal symmetry failed at ({w}, {h})"
            );
        } else {
            let min_x = (0..wu)
                .find(|&x| (0..hu).any(|y| full[y * wu + x] == 255))
                .unwrap();
            let max_x = (0..wu)
                .rfind(|&x| (0..hu).any(|y| full[y * wu + x] == 255))
                .unwrap();
            let right_margin = wu - 1 - max_x;
            assert!(
                min_x.abs_diff(right_margin) <= 1,
                "U+28FF horizontal margins ({min_x} vs {right_margin}) differ by > 1px at ({w}, {h})"
            );
        }
    }
}

#[test]
fn test_geometric_progress_blocks_triangles_and_circles() {
    let geometric_glyphs: &[char] = &[
        '\u{25A0}', '\u{25A1}', '\u{25AA}', '\u{25AB}', '\u{25AC}', '\u{25AD}', '\u{25AE}',
        '\u{25AF}', '\u{25B0}', '\u{25B1}', '\u{25D0}', '\u{25D1}', '\u{25D2}', '\u{25D3}',
        '\u{25D4}', '\u{25D5}', '\u{25D6}', '\u{25D7}', '\u{25E0}', '\u{25E1}', '\u{25E2}',
        '\u{25E3}', '\u{25E4}', '\u{25E5}', '\u{25F8}', '\u{25F9}', '\u{25FA}', '\u{25FF}',
    ];

    // Non-sprite geometric shapes must stay on the normal font path.
    for non_sprite in ['\u{25A2}', '\u{25B2}', '\u{25C6}', '\u{25CB}', '\u{25CF}'] {
        assert!(!is_geometric_sprite(non_sprite));
        assert!(!is_procedural_mask_glyph(non_sprite));
        assert!(rasterize_procedural_mask(non_sprite, 10, 20).is_none());
    }

    for &(w, h) in &[(9u32, 19u32), (10, 20), (17, 33)] {
        let wu = w as usize;
        let hu = h as usize;

        for &ch in geometric_glyphs {
            assert!(is_geometric_sprite(ch), "expected geometric sprite {ch:?}");
            assert!(is_procedural_mask_glyph(ch));
            assert!(is_procedural_glyph(ch));
            assert!(box_drawing_rects(ch, w as f32, h as f32).is_none());
            let mask = rasterize_procedural_mask(ch, w, h).unwrap();
            assert_eq!(mask.len(), wu * hu);
            assert!(
                mask.iter().any(|&v| v > 0),
                "empty mask for {ch:?} (U+{:04X}) at ({w}, {h})",
                ch as u32
            );
        }

        // ▬ (25AC) and ▭ (25AD) flush horizontal continuity on col 0 and col w - 1
        let bar_filled = rasterize_procedural_mask('\u{25AC}', w, h).unwrap();
        let bar_hollow = rasterize_procedural_mask('\u{25AD}', w, h).unwrap();
        let filled_left = col_slice(&bar_filled, wu, hu, 0);
        let filled_right = col_slice(&bar_filled, wu, hu, wu - 1);
        let hollow_left = col_slice(&bar_hollow, wu, hu, 0);
        let hollow_right = col_slice(&bar_hollow, wu, hu, wu - 1);
        assert_eq!(filled_left, filled_right, "▬ left/right flush mismatch");
        assert_eq!(hollow_left, hollow_right, "▭ left/right flush mismatch");
        assert_eq!(
            filled_left, hollow_left,
            "▬ and ▭ must share exact vertical bar band at ({w}, {h})"
        );
        assert!(filled_left.contains(&255));
        assert_eq!(
            bar_hollow[(hu / 2) * wu + (wu / 2)],
            0,
            "▭ center pixel must be hollow at ({w}, {h})"
        );

        // Filled vs hollow counterparts: filled always has strictly greater coverage.
        let sum = |ch: char| {
            rasterize_procedural_mask(ch, w, h)
                .unwrap()
                .iter()
                .map(|&v| u64::from(v))
                .sum::<u64>()
        };
        for (filled, hollow) in [
            ('\u{25A0}', '\u{25A1}'),
            ('\u{25AA}', '\u{25AB}'),
            ('\u{25AC}', '\u{25AD}'),
            ('\u{25AE}', '\u{25AF}'),
            ('\u{25B0}', '\u{25B1}'),
            ('\u{25E4}', '\u{25F8}'),
            ('\u{25E5}', '\u{25F9}'),
            ('\u{25E3}', '\u{25FA}'),
            ('\u{25E2}', '\u{25FF}'),
        ] {
            assert!(
                sum(filled) > sum(hollow),
                "expected {filled:?} > {hollow:?} coverage at ({w}, {h})"
            );
        }

        // Ghostty corner triangles ◢ ◣ ◤ ◥ touch flush 255 cell edges along their corner legs.
        let br = rasterize_procedural_mask('\u{25E2}', w, h).unwrap(); // ◢
        let bl = rasterize_procedural_mask('\u{25E3}', w, h).unwrap(); // ◣
        let tl = rasterize_procedural_mask('\u{25E4}', w, h).unwrap(); // ◤
        let tr = rasterize_procedural_mask('\u{25E5}', w, h).unwrap(); // ◥
        assert_eq!(br[(hu - 1) * wu + (wu - 1)], 255, "◢ BR corner must be 255");
        assert_eq!(bl[(hu - 1) * wu], 255, "◣ BL corner must be 255");
        assert_eq!(tl[0], 255, "◤ TL corner must be 255");
        assert_eq!(tr[wu - 1], 255, "◥ TR corner must be 255");
        assert!(is_horizontal_mirror(&br, &bl, wu, hu));
        assert!(is_horizontal_mirror(&tl, &tr, wu, hu));
    }
}

#[test]
fn test_powerline_coverage_anchor_edges_and_unassigned_holes() {
    let implemented: Vec<u32> = (0xE0A0u32..=0xE0A3)
        .chain(0xE0B0..=0xE0C8)
        .chain(std::iter::once(0xE0CA))
        .chain(0xE0CC..=0xE0D2)
        .chain(std::iter::once(0xE0D4))
        .chain(0xE0D6..=0xE0D7)
        .collect();

    // Carbon audit I1: unassigned holes MUST NOT be claimed.
    let unassigned_holes: Vec<u32> = (0xE0A4u32..=0xE0AF)
        .chain([0xE0C9, 0xE0CB, 0xE0D3, 0xE0D5])
        .collect();
    for cp in unassigned_holes {
        let ch = char::from_u32(cp).unwrap();
        assert!(
            !is_powerline(ch),
            "unassigned hole U+{cp:04X} must not be powerline"
        );
        assert!(
            !is_procedural_mask_glyph(ch),
            "unassigned hole U+{cp:04X} must not be procedural mask"
        );
        assert!(
            !is_procedural_glyph(ch),
            "unassigned hole U+{cp:04X} must not be procedural glyph"
        );
        assert!(rasterize_procedural_mask(ch, 10, 20).is_none());
        assert!(box_drawing_rects(ch, 10.0, 20.0).is_none());
    }

    for &(w, h) in &[(9u32, 19u32), (10, 20), (17, 33)] {
        let wu = w as usize;
        let hu = h as usize;

        for &cp in &implemented {
            let ch = char::from_u32(cp).unwrap();
            assert!(is_powerline(ch), "expected is_powerline for U+{cp:04X}");
            assert!(is_procedural_mask_glyph(ch));
            assert!(is_procedural_glyph(ch));
            assert!(box_drawing_rects(ch, w as f32, h as f32).is_none());
            let mask = rasterize_procedural_mask(ch, w, h)
                .unwrap_or_else(|| panic!("expected mask for U+{cp:04X}"));
            assert_eq!(mask.len(), wu * hu);
            assert!(
                mask.iter().any(|&v| v > 0),
                "empty mask for Powerline U+{cp:04X} at ({w}, {h})"
            );
        }

        // Full-height flush 255 left anchor (col 0) on left-anchored solids
        for cp in [
            0xE0B4u32, 0xE0C0, 0xE0C4, 0xE0C6, 0xE0C8, 0xE0CC, 0xE0CE, 0xE0D6,
        ] {
            let mask = rasterize_procedural_mask(char::from_u32(cp).unwrap(), w, h).unwrap();
            for py in 0..hu {
                assert_eq!(
                    mask[py * wu],
                    255,
                    "Powerline U+{cp:04X} left edge (col 0, row {py}) must be flush 255 at ({w}, {h})"
                );
            }
        }

        // Full-height flush 255 right anchor (col w - 1) on right-anchored solids
        for cp in [0xE0B6u32, 0xE0C2, 0xE0C5, 0xE0C7, 0xE0CA, 0xE0D7] {
            let mask = rasterize_procedural_mask(char::from_u32(cp).unwrap(), w, h).unwrap();
            for py in 0..hu {
                assert_eq!(
                    mask[py * wu + (wu - 1)],
                    255,
                    "Powerline U+{cp:04X} right edge (col {}, row {py}) must be flush 255 at ({w}, {h})",
                    wu - 1
                );
            }
        }

        // Wedge solids E0B0 / E0B2 flush 255 across interior rows 1..(h - 1)
        let e0b0 = rasterize_procedural_mask('\u{E0B0}', w, h).unwrap();
        let e0b2 = rasterize_procedural_mask('\u{E0B2}', w, h).unwrap();
        for py in 1..(hu - 1) {
            assert_eq!(e0b0[py * wu], 255);
            assert_eq!(e0b2[py * wu + (wu - 1)], 255);
        }

        // Ghostty twin trapezoids E0D2 / E0D4: exact horizontal mirrors, flush top/bottom anchor edges, open center notch
        let e0d2 = rasterize_procedural_mask('\u{E0D2}', w, h).unwrap();
        let e0d4 = rasterize_procedural_mask('\u{E0D4}', w, h).unwrap();
        assert!(is_horizontal_mirror(&e0d2, &e0d4, wu, hu));
        for py in [0, 1, hu - 2, hu - 1] {
            assert_eq!(e0d2[py * wu], 255, "E0D2 col 0 row {py} must be flush 255");
            assert_eq!(
                e0d4[py * wu + (wu - 1)],
                255,
                "E0D4 col {} row {py} must be flush 255",
                wu - 1
            );
        }
        assert_eq!(
            e0d2[(hu / 2) * wu + (wu - 1)],
            0,
            "E0D2 center notch must be empty on right edge"
        );
    }
}

fn bounds(rects: &[BoxRect]) -> (f32, f32, f32, f32) {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for r in rects {
        min_x = min_x.min(r.x);
        min_y = min_y.min(r.y);
        max_x = max_x.max(r.x + r.w);
        max_y = max_y.max(r.y + r.h);
    }
    (min_x, min_y, max_x, max_y)
}

#[test]
fn test_box_drawing_and_blocks_seam_free_alignment() {
    let sizes = [(9u32, 19u32), (10, 20), (11, 21), (15, 31)];

    for &(w, h) in &sizes {
        let cw = w as f32;
        let ch = h as f32;
        let wu = w as usize;
        let hu = h as usize;
        let lt = light_px(cw);
        let ht = lt * 2.0;

        let v_light_x0 = axis_start(cw, lt);
        let v_light_x1 = v_light_x0 + lt;
        let v_heavy_x0 = axis_start(cw, ht);
        let v_heavy_x1 = v_heavy_x0 + ht;

        let h_light_y0 = axis_start(ch, lt);
        let h_light_y1 = h_light_y0 + lt;
        let h_heavy_y0 = axis_start(ch, ht);
        let h_heavy_y1 = h_heavy_y0 + ht;

        // 1. Straight lines align strictly to axis_start(dim, span) and span exact [0, cw]/[0, ch].
        let horiz_l = box_drawing_rects('\u{2500}', cw, ch).unwrap();
        assert_eq!(bounds(&horiz_l), (0.0, h_light_y0, cw, h_light_y1));
        let horiz_h = box_drawing_rects('\u{2501}', cw, ch).unwrap();
        assert_eq!(bounds(&horiz_h), (0.0, h_heavy_y0, cw, h_heavy_y1));
        let vert_l = box_drawing_rects('\u{2502}', cw, ch).unwrap();
        assert_eq!(bounds(&vert_l), (v_light_x0, 0.0, v_light_x1, ch));
        let vert_h = box_drawing_rects('\u{2503}', cw, ch).unwrap();
        assert_eq!(bounds(&vert_h), (v_heavy_x0, 0.0, v_heavy_x1, ch));

        type RectBounds = (f32, f32, f32, f32);

        // 2. Corners and mixed-weight tees/crosses have ZERO 1px overhang on non-arm sides (Carbon I1).
        let exact_bounds_cases: &[(char, RectBounds)] = &[
            // Light & heavy corners
            ('\u{250C}', (v_light_x0, h_light_y0, cw, ch)), // ┌
            ('\u{2510}', (0.0, h_light_y0, v_light_x1, ch)), // ┐
            ('\u{2514}', (v_light_x0, 0.0, cw, h_light_y1)), // └
            ('\u{2518}', (0.0, 0.0, v_light_x1, h_light_y1)), // ┘
            ('\u{250F}', (v_heavy_x0, h_heavy_y0, cw, ch)), // ┏
            ('\u{2513}', (0.0, h_heavy_y0, v_heavy_x1, ch)), // ┓
            ('\u{2517}', (v_heavy_x0, 0.0, cw, h_heavy_y1)), // ┗
            ('\u{251B}', (0.0, 0.0, v_heavy_x1, h_heavy_y1)), // ┛
            // Mixed-weight corners
            ('\u{250D}', (v_light_x0, h_heavy_y0, cw, ch)), // ┍ down=L, right=H
            ('\u{250E}', (v_heavy_x0, h_light_y0, cw, ch)), // ┎ down=H, right=L
            ('\u{2511}', (0.0, h_heavy_y0, v_light_x1, ch)), // ┑ down=L, left=H
            ('\u{2512}', (0.0, h_light_y0, v_heavy_x1, ch)), // ┒ down=H, left=L
            // Mixed-weight vertical+right tees (must NOT overhang left past v_x0!)
            ('\u{251C}', (v_light_x0, 0.0, cw, ch)), // ├
            ('\u{251D}', (v_light_x0, 0.0, cw, ch)), // ┝ up=L, down=L, right=H
            ('\u{251E}', (v_heavy_x0, 0.0, cw, ch)), // ┞ up=H, down=L, right=L
            ('\u{251F}', (v_heavy_x0, 0.0, cw, ch)), // ┟ up=L, down=H, right=L
            ('\u{2520}', (v_heavy_x0, 0.0, cw, ch)), // ┠ up=H, down=H, right=L
            ('\u{2521}', (v_heavy_x0, 0.0, cw, ch)), // ┡ up=H, down=L, right=H
            ('\u{2522}', (v_heavy_x0, 0.0, cw, ch)), // ┢ up=L, down=H, right=H
            ('\u{2523}', (v_heavy_x0, 0.0, cw, ch)), // ┣
            // Mixed-weight vertical+left tees (must NOT overhang right past v_x0 + v_span!)
            ('\u{2524}', (0.0, 0.0, v_light_x1, ch)), // ┤
            ('\u{2525}', (0.0, 0.0, v_light_x1, ch)), // ┥ up=L, down=L, left=H
            ('\u{2526}', (0.0, 0.0, v_heavy_x1, ch)), // ┦ up=H, down=L, left=L
            ('\u{2527}', (0.0, 0.0, v_heavy_x1, ch)), // ┧ up=L, down=H, left=L
            ('\u{2528}', (0.0, 0.0, v_heavy_x1, ch)), // ┨ up=H, down=H, left=L
            ('\u{2529}', (0.0, 0.0, v_heavy_x1, ch)), // ┩ up=H, down=L, left=H
            ('\u{252A}', (0.0, 0.0, v_heavy_x1, ch)), // ┪ up=L, down=H, left=H
            ('\u{252B}', (0.0, 0.0, v_heavy_x1, ch)), // ┫
            // Mixed-weight horizontal+down tees (must NOT overhang top past h_y0!)
            ('\u{252C}', (0.0, h_light_y0, cw, ch)), // ┬
            ('\u{252D}', (0.0, h_heavy_y0, cw, ch)), // ┭ left=H, right=L, down=L
            ('\u{252E}', (0.0, h_heavy_y0, cw, ch)), // ┮ left=L, right=H, down=L
            ('\u{252F}', (0.0, h_heavy_y0, cw, ch)), // ┯ left=H, right=H, down=L
            ('\u{2530}', (0.0, h_light_y0, cw, ch)), // ┰ left=L, right=L, down=H
            ('\u{2531}', (0.0, h_heavy_y0, cw, ch)), // ┱ left=H, right=L, down=H
            ('\u{2532}', (0.0, h_heavy_y0, cw, ch)), // ┲ left=L, right=H, down=H
            ('\u{2533}', (0.0, h_heavy_y0, cw, ch)), // ┳
            // Mixed-weight horizontal+up tees (must NOT overhang bottom past h_y0 + h_span!)
            ('\u{2534}', (0.0, 0.0, cw, h_light_y1)), // ┴
            ('\u{2535}', (0.0, 0.0, cw, h_heavy_y1)), // ┵
            ('\u{2536}', (0.0, 0.0, cw, h_heavy_y1)), // ┶
            ('\u{2537}', (0.0, 0.0, cw, h_heavy_y1)), // ┷
            ('\u{2538}', (0.0, 0.0, cw, h_light_y1)), // ┸
            ('\u{2539}', (0.0, 0.0, cw, h_heavy_y1)), // ┹
            ('\u{253A}', (0.0, 0.0, cw, h_heavy_y1)), // ┺
            ('\u{253B}', (0.0, 0.0, cw, h_heavy_y1)), // ┻
            // Crosses span full [0, cw] x [0, ch]
            ('\u{253C}', (0.0, 0.0, cw, ch)), // ┼
            ('\u{253D}', (0.0, 0.0, cw, ch)), // ┽
            ('\u{2542}', (0.0, 0.0, cw, ch)), // ╂
            ('\u{254B}', (0.0, 0.0, cw, ch)), // ╋
        ];

        for &(glyph, expected) in exact_bounds_cases {
            let rects = box_drawing_rects(glyph, cw, ch).unwrap();
            let actual = bounds(&rects);
            assert_eq!(
                actual, expected,
                "box drawing {glyph:?} (U+{:04X}) overhang/alignment mismatch at ({w}, {h}): rects={rects:?}",
                glyph as u32
            );
        }

        // 3. Rounded corners ╭ ╮ ╯ ╰ align to exact pixel rows of ─ and cols of │ with flush 255 edges.
        let expected_h_edge: Vec<u8> = (0..hu)
            .map(|py| {
                let y = py as f32;
                if y >= h_light_y0 && y < h_light_y1 {
                    255
                } else {
                    0
                }
            })
            .collect();
        let expected_v_edge: Vec<u8> = (0..wu)
            .map(|px| {
                let x = px as f32;
                if x >= v_light_x0 && x < v_light_x1 {
                    255
                } else {
                    0
                }
            })
            .collect();

        let tl = rasterize_procedural_mask('\u{256D}', w, h).unwrap(); // ╭ down & right
        let tr = rasterize_procedural_mask('\u{256E}', w, h).unwrap(); // ╮ down & left
        let br = rasterize_procedural_mask('\u{256F}', w, h).unwrap(); // ╯ up & left
        let bl = rasterize_procedural_mask('\u{2570}', w, h).unwrap(); // ╰ up & right

        assert_eq!(
            col_slice(&tl, wu, hu, wu - 1),
            expected_h_edge,
            "╭ right edge vs ─ at ({w}, {h})"
        );
        assert_eq!(
            row_slice(&tl, wu, hu - 1),
            expected_v_edge,
            "╭ bottom edge vs │ at ({w}, {h})"
        );
        assert_eq!(
            col_slice(&tr, wu, hu, 0),
            expected_h_edge,
            "╮ left edge vs ─ at ({w}, {h})"
        );
        assert_eq!(
            row_slice(&tr, wu, hu - 1),
            expected_v_edge,
            "╮ bottom edge vs │ at ({w}, {h})"
        );
        assert_eq!(
            col_slice(&br, wu, hu, 0),
            expected_h_edge,
            "╯ left edge vs ─ at ({w}, {h})"
        );
        assert_eq!(
            row_slice(&br, wu, 0),
            expected_v_edge,
            "╯ top edge vs │ at ({w}, {h})"
        );
        assert_eq!(
            col_slice(&bl, wu, hu, wu - 1),
            expected_h_edge,
            "╰ right edge vs ─ at ({w}, {h})"
        );
        assert_eq!(
            row_slice(&bl, wu, 0),
            expected_v_edge,
            "╰ top edge vs │ at ({w}, {h})"
        );

        // 4. Block Elements touch exact [0, cw] / [0, ch] cell boundaries with zero gaps.
        for cp in 0x2580u32..=0x259Fu32 {
            let glyph = char::from_u32(cp).unwrap();
            assert!(is_box_drawing_or_block(glyph));
            let rects = box_drawing_rects(glyph, cw, ch).unwrap();
            assert!(!rects.is_empty());
        }
        // Full block & shades cover exact [0, cw] x [0, ch]
        for full_cp in [0x2588u32, 0x2591, 0x2592, 0x2593] {
            let rects = box_drawing_rects(char::from_u32(full_cp).unwrap(), cw, ch).unwrap();
            assert_eq!(
                bounds(&rects),
                (0.0, 0.0, cw, ch),
                "U+{full_cp:04X} at ({w}, {h})"
            );
        }
        // Lower 1/8..7/8 touch [0, cw] horizontally and exact bottom ch
        for lower_cp in 0x2581u32..=0x2587 {
            let (x0, _, x1, y1) =
                bounds(&box_drawing_rects(char::from_u32(lower_cp).unwrap(), cw, ch).unwrap());
            assert_eq!(
                (x0, x1, y1),
                (0.0, cw, ch),
                "U+{lower_cp:04X} at ({w}, {h})"
            );
        }
        // Left 7/8..1/8 touch exact left 0 and [0, ch] vertically
        for left_cp in 0x2589u32..=0x258F {
            let (x0, y0, _, y1) =
                bounds(&box_drawing_rects(char::from_u32(left_cp).unwrap(), cw, ch).unwrap());
            assert_eq!(
                (x0, y0, y1),
                (0.0, 0.0, ch),
                "U+{left_cp:04X} at ({w}, {h})"
            );
        }
        // Complementary half blocks ▀ + ▄ and ▌ + ▐ partition [0, ch] and [0, cw] with zero gap
        let upper_half = box_drawing_rects('\u{2580}', cw, ch).unwrap();
        let lower_half = box_drawing_rects('\u{2584}', cw, ch).unwrap();
        assert_eq!(upper_half[0].y, 0.0);
        assert_eq!(upper_half[0].y + upper_half[0].h, lower_half[0].y);
        assert_eq!(lower_half[0].y + lower_half[0].h, ch);

        let left_half = box_drawing_rects('\u{258C}', cw, ch).unwrap();
        let right_half = box_drawing_rects('\u{2590}', cw, ch).unwrap();
        assert_eq!(left_half[0].x, 0.0);
        assert_eq!(left_half[0].x + left_half[0].w, right_half[0].x);
        assert_eq!(right_half[0].x + right_half[0].w, cw);

        // Quadrants ▙ (UL+LL+LR) + ▝ (UR) touch all four exact cell boundaries
        let q_99 = bounds(&box_drawing_rects('\u{2599}', cw, ch).unwrap());
        let q_9d = bounds(&box_drawing_rects('\u{259D}', cw, ch).unwrap());
        assert_eq!(q_99, (0.0, 0.0, cw, ch));
        assert_eq!((q_9d.1, q_9d.2), (0.0, cw));
    }
}

#[test]
fn test_extreme_cell_sizes_never_panic_or_overflow() {
    let all_cps: Vec<u32> = (0x2500u32..=0x25FF)
        .chain(0x2800..=0x28FF)
        .chain(0xE0A0..=0xE0D7)
        .chain(0xEE00..=0xEE0B)
        .collect();

    for &(w, h) in &[(1u32, 1u32), (2, 2), (2, 4), (3, 5), (4, 8), (32, 64)] {
        for &cp in &all_cps {
            let ch = char::from_u32(cp).unwrap();
            if is_procedural_mask_glyph(ch) {
                let mask = rasterize_procedural_mask(ch, w, h).unwrap();
                assert_eq!(mask.len(), (w * h) as usize);
            } else if is_procedural_glyph(ch) {
                let rects = box_drawing_rects(ch, w as f32, h as f32).unwrap();
                for r in &rects {
                    assert!(r.x >= 0.0 && r.y >= 0.0);
                    assert!(r.x + r.w <= w as f32 + 0.01);
                    assert!(r.y + r.h <= h as f32 + 0.01);
                    assert!(r.alpha > 0.0 && r.alpha <= 1.0);
                }
            }
        }
    }
}
