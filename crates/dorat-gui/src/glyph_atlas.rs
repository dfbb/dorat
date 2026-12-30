//! Platform-independent glyph atlas packing policy and UI text-shaping helpers.

pub const MAX_ATLAS_SIZE: u32 = 4096;
pub const UI_LINE_CACHE_CAPACITY: usize = 512;
pub const UI_TRUNCATION_TRIGGER_EPSILON: f32 = 0.25;
pub const UI_CLUSTER_BUDGET_EPSILON: f32 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasPolicy {
    pub initial_size: u32,
    pub initial_color_size: u32,
    pub max_size: u32,
    pub padding: u32,
    pub max_glyph_dim: u32,
}

impl AtlasPolicy {
    pub const MACOS: Self = Self {
        initial_size: 1024,
        initial_color_size: 1024,
        max_size: MAX_ATLAS_SIZE,
        padding: 2,
        max_glyph_dim: 512,
    };

    pub const WINDOWS: Self = Self {
        initial_size: 1024,
        initial_color_size: 512,
        max_size: MAX_ATLAS_SIZE,
        padding: 1,
        max_glyph_dim: 256,
    };

    pub const fn fits_glyph_dim(self, w: u32, h: u32) -> bool {
        w > 0 && h > 0 && w <= self.max_glyph_dim && h <= self.max_glyph_dim
    }

    pub const fn fits_procedural_dim(self, w: u32, h: u32) -> bool {
        let pad2 = self.padding.saturating_mul(2);
        w > 0
            && h > 0
            && w.saturating_add(pad2) <= self.max_size
            && h.saturating_add(pad2) <= self.max_size
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shelf {
    y: u32,
    height: u32,
    cursor_x: u32,
}

/// Opaque rollback token capturing multi-shelf packer state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackerCheckpoint {
    shelves: Vec<Shelf>,
    next_y: u32,
}

/// Multi-shelf best-fit 2D rectangle packer with doubling growth and checkpoint rollback.
#[derive(Debug, Clone)]
pub struct ShelfPacker {
    size: u32,
    max_size: u32,
    padding: u32,
    shelves: Vec<Shelf>,
    next_y: u32,
}

impl ShelfPacker {
    pub fn new(initial_size: u32, max_size: u32, padding: u32) -> Self {
        Self {
            size: initial_size,
            max_size,
            padding,
            shelves: Vec::new(),
            next_y: padding,
        }
    }

    pub fn for_text(policy: AtlasPolicy) -> Self {
        Self::new(policy.initial_size, policy.max_size, policy.padding)
    }

    pub fn for_color(policy: AtlasPolicy) -> Self {
        Self::new(policy.initial_color_size, policy.max_size, policy.padding)
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    pub fn max_size(&self) -> u32 {
        self.max_size
    }

    pub fn padding(&self) -> u32 {
        self.padding
    }

    fn checked_padded_dims(&self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w == 0 || h == 0 {
            return None;
        }
        let pad2 = self.padding.checked_mul(2)?;
        if w.checked_add(pad2)? > self.size || h.checked_add(pad2)? > self.size {
            return None;
        }
        Some((w.checked_add(self.padding)?, h.checked_add(self.padding)?))
    }

    fn find_best_shelf(&self, need_w: u32, h: u32) -> Option<usize> {
        let mut best_idx: Option<usize> = None;
        let mut best_waste = u32::MAX;
        for (i, shelf) in self.shelves.iter().enumerate() {
            if h <= shelf.height && shelf.cursor_x.saturating_add(need_w) <= self.size {
                let waste = shelf.height - h;
                if waste <= shelf.height / 2 + 8 && waste < best_waste {
                    best_waste = waste;
                    best_idx = Some(i);
                }
            }
        }
        best_idx
    }

    pub fn can_alloc(&self, w: u32, h: u32) -> bool {
        let Some((need_w, need_h)) = self.checked_padded_dims(w, h) else {
            return false;
        };
        self.find_best_shelf(need_w, h).is_some() || self.next_y.saturating_add(need_h) <= self.size
    }

    pub fn try_pack(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        let (need_w, need_h) = self.checked_padded_dims(w, h)?;
        if let Some(idx) = self.find_best_shelf(need_w, h) {
            let shelf = &mut self.shelves[idx];
            let pos = (shelf.cursor_x, shelf.y);
            shelf.cursor_x += need_w;
            return Some(pos);
        }
        if self.next_y.saturating_add(need_h) <= self.size {
            let y = self.next_y;
            let x = self.padding;
            self.shelves.push(Shelf {
                y,
                height: h,
                cursor_x: x + need_w,
            });
            self.next_y += need_h;
            return Some((x, y));
        }
        None
    }

    pub fn checkpoint(&self) -> PackerCheckpoint {
        PackerCheckpoint {
            shelves: self.shelves.clone(),
            next_y: self.next_y,
        }
    }

    pub fn restore(&mut self, cp: PackerCheckpoint) {
        self.shelves = cp.shelves;
        self.next_y = cp.next_y;
    }

    pub fn rewind(&mut self) {
        self.shelves.clear();
        self.next_y = self.padding;
    }

    pub fn next_grow_size(&self) -> Option<u32> {
        if self.size < self.max_size {
            Some(self.size.saturating_mul(2).min(self.max_size))
        } else {
            None
        }
    }

    pub fn grow(&mut self) -> Option<u32> {
        let next = self.next_grow_size()?;
        self.size = next;
        Some(next)
    }

    pub fn set_grown_size(&mut self, new_size: u32) {
        debug_assert!(new_size > self.size && new_size <= self.max_size);
        self.size = new_size;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ShapedUiLineKey {
    pub text: String,
    pub bold: bool,
    pub size_q: u32,
    pub trunc_w_q: u32,
}

/// Quantizes `(base_size, scale, max_w, ellipsis)` into `(ShapedUiLineKey, effective_size)`.
pub fn quantize_ui_line_key(
    base_size: f32,
    text: &str,
    bold: bool,
    scale: f32,
    max_w: f32,
    ellipsis: bool,
) -> (ShapedUiLineKey, f32) {
    let s = if scale.is_finite() && scale > 0.05 {
        scale
    } else {
        1.0
    };
    let effective_size = ((base_size * s) * 4.0).round().clamp(16.0, 512.0) / 4.0;
    let size_q = (effective_size * 4.0).round() as u32;
    let trunc_w_q = if ellipsis && max_w.is_finite() && max_w > 0.0 {
        (max_w * 4.0).round().max(1.0) as u32
    } else {
        0
    };
    (
        ShapedUiLineKey {
            text: text.to_string(),
            bold,
            size_q,
            trunc_w_q,
        },
        effective_size,
    )
}

/// Returns `true` when truncation is enabled and measured width exceeds `max_w + 0.25`.
pub fn needs_ui_line_truncation(trunc_w_q: u32, total_w: f32, max_w: f32) -> bool {
    trunc_w_q != 0 && total_w > max_w + UI_TRUNCATION_TRIGGER_EPSILON
}

/// Zero-allocation cluster-prefix truncation math for DirectWrite UI lines.
/// Returns `None` when `max_w < ell_w`, or `Some((keep_glyphs, prefix_w))` keeping whole
/// clusters whose cumulative advance fits within `(max_w - ell_w).max(0.0) + 0.05`.
pub fn truncate_clusters_prefix<T>(
    glyphs: &[T],
    clusters: &[usize],
    max_w: f32,
    ell_w: f32,
    advance_of: impl Fn(&T) -> f32,
) -> Option<(usize, f32)> {
    if max_w < ell_w {
        return None;
    }
    let budget = (max_w - ell_w).max(0.0);
    let mut keep = 0usize;
    let mut prefix_w = 0.0f32;
    let mut i = 0usize;
    while i < glyphs.len() {
        let cl = clusters[i];
        let mut j = i + 1;
        while j < glyphs.len() && clusters[j] == cl {
            j += 1;
        }
        let cluster_w: f32 = glyphs[i..j].iter().map(&advance_of).sum();
        if prefix_w + cluster_w <= budget + UI_CLUSTER_BUDGET_EPSILON {
            prefix_w += cluster_w;
            keep = j;
            i = j;
        } else {
            break;
        }
    }
    Some((keep, prefix_w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlas_policy_constants_and_dim_guards_match_platform_contracts() {
        assert_eq!(MAX_ATLAS_SIZE, 4096);
        assert_eq!(UI_LINE_CACHE_CAPACITY, 512);
        assert_eq!(UI_TRUNCATION_TRIGGER_EPSILON, 0.25);
        assert_eq!(UI_CLUSTER_BUDGET_EPSILON, 0.05);

        assert_eq!(
            AtlasPolicy::MACOS,
            AtlasPolicy {
                initial_size: 1024,
                initial_color_size: 1024,
                max_size: 4096,
                padding: 2,
                max_glyph_dim: 512,
            }
        );
        assert_eq!(
            AtlasPolicy::WINDOWS,
            AtlasPolicy {
                initial_size: 1024,
                initial_color_size: 512,
                max_size: 4096,
                padding: 1,
                max_glyph_dim: 256,
            }
        );

        assert!(!AtlasPolicy::MACOS.fits_glyph_dim(0, 10));
        assert!(AtlasPolicy::MACOS.fits_glyph_dim(512, 512));
        assert!(!AtlasPolicy::MACOS.fits_glyph_dim(513, 10));
        assert!(AtlasPolicy::MACOS.fits_procedural_dim(4092, 4092));
        assert!(!AtlasPolicy::MACOS.fits_procedural_dim(4093, 10));

        assert!(!AtlasPolicy::WINDOWS.fits_glyph_dim(10, 0));
        assert!(AtlasPolicy::WINDOWS.fits_glyph_dim(256, 256));
        assert!(!AtlasPolicy::WINDOWS.fits_glyph_dim(257, 10));
        assert!(AtlasPolicy::WINDOWS.fits_procedural_dim(4094, 4094));
        assert!(!AtlasPolicy::WINDOWS.fits_procedural_dim(4095, 10));
    }

    #[test]
    fn shelf_packer_best_fit_selection_vs_new_shelf_threshold() {
        let mut p = ShelfPacker::new(200, 400, 2);
        assert_eq!(p.try_pack(20, 40), Some((2, 2)));
        assert_eq!(p.try_pack(20, 12), Some((24, 2)));
        assert_eq!(p.try_pack(20, 11), Some((2, 44)));
        assert_eq!(p.try_pack(20, 10), Some((24, 44)));
    }

    #[test]
    fn shelf_packer_padding_and_new_shelf_left_right_guard() {
        let mut p1 = ShelfPacker::new(16, 16, 1);
        assert!(!p1.can_alloc(0, 4));
        assert_eq!(p1.try_pack(0, 4), None);
        assert!(!p1.can_alloc(4, 0));
        assert_eq!(p1.try_pack(4, 0), None);
        assert!(p1.can_alloc(14, 4));
        assert!(!p1.can_alloc(15, 4));
        assert_eq!(p1.try_pack(15, 4), None);

        let mut p2 = ShelfPacker::new(16, 16, 2);
        assert!(p2.can_alloc(12, 4));
        assert!(!p2.can_alloc(13, 4));
        assert_eq!(p2.try_pack(13, 4), None);
        assert_eq!(p2.try_pack(12, 4), Some((2, 2)));
        assert!(!p2.can_alloc(13, 4));
        assert_eq!(p2.try_pack(13, 4), None);
        assert_eq!(p2.try_pack(12, 4), Some((2, 8)));
    }

    #[test]
    fn shelf_packer_can_alloc_agrees_with_try_pack_without_mutating() {
        let mut p = ShelfPacker::new(32, 32, 2);
        let before = p.checkpoint();
        assert!(p.can_alloc(28, 28));
        assert_eq!(p.checkpoint(), before);
        assert!(!p.can_alloc(29, 28));
        assert_eq!(p.checkpoint(), before);
        assert_eq!(p.try_pack(28, 28), Some((2, 2)));
        assert!(!p.can_alloc(1, 1));
        assert_eq!(p.try_pack(1, 1), None);
    }

    #[test]
    fn shelf_packer_checkpoint_restore_reclaims_existing_and_new_shelf_slots() {
        let mut p = ShelfPacker::new(64, 64, 2);
        assert_eq!(p.try_pack(20, 10), Some((2, 2)));

        let cp_existing = p.checkpoint();
        assert_eq!(p.try_pack(10, 10), Some((24, 2)));
        p.restore(cp_existing);
        assert_eq!(p.try_pack(10, 10), Some((24, 2)));

        let cp_new = p.checkpoint();
        assert_eq!(p.try_pack(20, 30), Some((2, 14)));
        p.restore(cp_new);
        assert_eq!(p.try_pack(20, 30), Some((2, 14)));
    }

    #[test]
    fn shelf_packer_grow_sequence_and_rewind_preserve_coordinates_and_size() {
        let mut color = ShelfPacker::for_color(AtlasPolicy::WINDOWS);
        assert_eq!(color.size(), 512);
        assert_eq!(color.padding(), 1);
        assert_eq!(color.max_size(), 4096);
        let first = color.try_pack(100, 100);
        assert_eq!(first, Some((1, 1)));
        assert_eq!(color.next_grow_size(), Some(1024));
        assert_eq!(color.grow(), Some(1024));
        assert_eq!(color.grow(), Some(2048));
        assert_eq!(color.grow(), Some(4096));
        assert_eq!(color.next_grow_size(), None);
        assert_eq!(color.grow(), None);
        color.rewind();
        assert_eq!(color.size(), 4096);
        assert_eq!(color.try_pack(100, 100), Some((1, 1)));

        let mut text = ShelfPacker::for_text(AtlasPolicy::MACOS);
        assert_eq!(text.size(), 1024);
        assert_eq!(text.padding(), 2);
        assert_eq!(text.grow(), Some(2048));
        text.set_grown_size(4096);
        assert_eq!(text.size(), 4096);
        assert_eq!(text.grow(), None);
    }

    #[test]
    fn quantize_ui_line_key_handles_scale_fallback_clamp_and_truncation() {
        let (k1, eff1) = quantize_ui_line_key(12.0, "Hello", true, f32::NAN, 80.1, true);
        assert_eq!(eff1, 12.0);
        assert_eq!(k1.size_q, 48);
        assert_eq!(k1.trunc_w_q, 320);
        assert!(k1.bold);
        assert_eq!(k1.text, "Hello");

        let (k2, eff2) = quantize_ui_line_key(12.0, "A", false, 0.05, 0.0, true);
        assert_eq!(eff2, 12.0);
        assert_eq!(k2.trunc_w_q, 0);

        let (k3, eff3) = quantize_ui_line_key(1.0, "min", false, 1.0, 0.01, true);
        assert_eq!(eff3, 4.0);
        assert_eq!(k3.size_q, 16);
        assert_eq!(k3.trunc_w_q, 1);

        let (k4, eff4) = quantize_ui_line_key(200.0, "max", false, 2.0, 50.0, false);
        assert_eq!(eff4, 128.0);
        assert_eq!(k4.size_q, 512);
        assert_eq!(k4.trunc_w_q, 0);
    }

    #[test]
    fn truncation_trigger_and_cluster_prefix_enforce_atomicity_and_epsilons() {
        assert!(!needs_ui_line_truncation(0, 100.0, 10.0));
        assert!(!needs_ui_line_truncation(40, 10.25, 10.0));
        assert!(needs_ui_line_truncation(40, 10.26, 10.0));

        assert_eq!(
            truncate_clusters_prefix(&[5.0f32, 5.0], &[0, 1], 3.0, 4.0, |&a| a),
            None
        );
        assert_eq!(
            truncate_clusters_prefix(&[5.0f32, 5.0], &[0, 1], 4.0, 4.0, |&a| a),
            Some((0, 0.0))
        );
        let advances = [4.0f32, 3.0, 2.5, 2.5, 1.0];
        let clusters = [0usize, 0, 2, 2, 4];
        assert_eq!(
            truncate_clusters_prefix(&advances, &clusters, 10.0, 3.0, |&a| a),
            Some((2, 7.0))
        );
        assert_eq!(
            truncate_clusters_prefix(&[4.0f32, 3.04], &[0, 0], 10.0, 3.0, |&a| a),
            Some((2, 7.04))
        );
        assert_eq!(
            truncate_clusters_prefix(&[4.0f32, 3.06], &[0, 0], 10.0, 3.0, |&a| a),
            Some((0, 0.0))
        );
    }
}
