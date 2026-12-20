//! CoreText monospace font metrics, grapheme shaping (ASCII, CJK, multi-codepoint ZWJ Emoji),
//! CGBitmapContext rasterization, and expandable 2D shelf atlas packing (`1024 -> 2048 -> 4096`).

use std::collections::{BTreeSet, HashMap};
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;

use objc2_core_foundation::{
    CFArray, CFAttributedString, CFData, CFDictionary, CFIndex, CFNumber, CFRange, CFRetained,
    CFString, CFType, CGAffineTransform, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGGlyph, CGImageAlphaInfo, CGImageByteOrderInfo,
    CGTextDrawingMode,
};
use objc2_core_text::{
    CTFont, CTFontCollection, CTFontDescriptor, CTFontManagerCreateFontDescriptorsFromData,
    CTFontOrientation, CTFontSymbolicTraits, CTLine, CTLineBoundsOptions, CTLineTruncationType,
    CTRun, kCTFontAttributeName, kCTFontFamilyNameAttribute, kCTFontSymbolicTrait,
    kCTFontTraitsAttribute,
};
use dorat_client::{UiFontMetrics, rasterize_procedural_mask};
use dorat_core::is_nerd_font_symbol;
use smallvec::SmallVec;

use crate::GuiError;
use crate::bundled_fonts::{
    BundledFontVariant, JETBRAINS_MONO_BOLD_TTF, JETBRAINS_MONO_REGULAR_TTF, match_bundled_font,
};

pub const INITIAL_ATLAS_SIZE: u32 = 1024;
pub const MAX_ATLAS_SIZE: u32 = 4096;
/// Padding around every packed glyph in texels so bilinear filtering (`< 80x25` scaled mode)
/// never bleeds adjacent glyph edges.
const ATLAS_PADDING: u32 = 2;
const MAX_GLYPH_BITMAP_DIM: u32 = 512;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontMetrics {
    pub cell_w_px: u32,
    pub cell_h_px: u32,
    pub ascent_px: f32,
    pub descent_px: f32,
    pub leading_px: f32,
    pub scale_factor: f32,
    pub font_size_pt: f32,
}

impl FontMetrics {
    #[inline]
    pub fn cell_w_pt(self) -> f32 {
        (self.cell_w_px as f32 / self.scale_factor).max(1.0)
    }

    #[inline]
    pub fn cell_h_pt(self) -> f32 {
        (self.cell_h_px as f32 / self.scale_factor).max(1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtlasKind {
    Gray,
    Color,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AtlasEntry {
    pub atlas_x: u32,
    pub atlas_y: u32,
    pub width_px: u32,
    pub height_px: u32,
    /// Offset from glyph origin to bitmap left edge in physical pixels.
    pub bearing_x_px: f32,
    /// Offset from baseline UP to bitmap bottom edge in physical pixels (CG coordinates).
    pub bearing_y_px: f32,
    /// Typographic advance in physical pixels.
    pub advance_px: f32,
    /// Font ascent in physical pixels at this glyph's rasterized point size.
    /// Equals `metrics.ascent_px` for normal glyphs and the scaled font's exact ascent for
    /// height-targeted glyphs (`get_or_insert_at_height`).
    pub ascent_px: f32,
    /// Font descent in physical pixels at this glyph's rasterized point size.
    pub descent_px: f32,
    pub is_color: bool,
    pub is_mask: bool,
    pub fallback_per_cell: bool,
}

impl AtlasEntry {
    pub fn is_empty(&self) -> bool {
        self.width_px == 0 || self.height_px == 0
    }
}

#[derive(Debug, Clone)]
pub struct RasterizedGlyph {
    pub width_px: u32,
    pub height_px: u32,
    pub bearing_x_px: f32,
    pub bearing_y_px: f32,
    pub advance_px: f32,
    pub is_color: bool,
    /// For `is_color == true`: BGRA8 premultiplied (`width * height * 4` bytes).
    /// For `is_color == false`: single-channel coverage (`width * height` bytes).
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct AtlasUpload {
    pub kind: AtlasKind,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GlyphKey {
    grapheme: SmallVec<[char; 4]>,
    bold: bool,
    italic: bool,
    ligature: bool,
    /// `0` for normal cell-size glyphs; `target_height_px.max(1)` for height-targeted glyphs.
    height_px: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ShapedUiLineKey {
    text: String,
    bold: bool,
    size_q: u32,
    trunc_w_q: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UiGlyphKey {
    face_id: u32,
    glyph_id: CGGlyph,
    synth_bold: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ShapedUiGlyph {
    pub face_id: u32,
    pub glyph_id: CGGlyph,
    pub synth_bold: bool,
    pub pos_x_pt: f32,
    pub pos_y_pt: f32,
    pub advance_pt: f32,
    pub is_color: bool,
}

#[derive(Debug, Clone)]
pub struct ShapedUiLine {
    pub effective_pt: f32,
    pub ascent_px: f32,
    pub descent_px: f32,
    pub width_pt: f32,
    pub glyphs: Vec<ShapedUiGlyph>,
}

#[derive(Debug, Clone)]
struct Shelf {
    y: u32,
    height: u32,
    cursor_x: u32,
}

#[derive(Debug, Clone)]
struct ShelfPacker {
    size: u32,
    shelves: Vec<Shelf>,
    next_y: u32,
}

impl ShelfPacker {
    fn new(size: u32) -> Self {
        Self {
            size,
            shelves: Vec::new(),
            next_y: ATLAS_PADDING,
        }
    }

    fn rewind(&mut self) {
        self.shelves.clear();
        self.next_y = ATLAS_PADDING;
    }

    fn try_pack(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w == 0 || h == 0 {
            return Some((0, 0));
        }
        let need_w = w.checked_add(ATLAS_PADDING)?;
        let need_h = h.checked_add(ATLAS_PADDING)?;
        if need_w > self.size || need_h > self.size {
            return None;
        }

        // Fit into an existing shelf with close height to minimize wasted area.
        let mut best_idx: Option<usize> = None;
        let mut best_waste = u32::MAX;
        for (i, shelf) in self.shelves.iter().enumerate() {
            if h <= shelf.height
                && shelf.cursor_x.saturating_add(need_w) <= self.size
            {
                let waste = shelf.height - h;
                if waste <= shelf.height / 2 + 8 && waste < best_waste {
                    best_waste = waste;
                    best_idx = Some(i);
                }
            }
        }
        if let Some(idx) = best_idx {
            let shelf = &mut self.shelves[idx];
            let x = shelf.cursor_x;
            let y = shelf.y;
            shelf.cursor_x += need_w;
            return Some((x, y));
        }

        // Open a new shelf below existing shelves.
        if self.next_y.saturating_add(need_h) <= self.size {
            let y = self.next_y;
            let x = ATLAS_PADDING;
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

    /// Doubles atlas dimension up to `MAX_ATLAS_SIZE`, preserving all existing `(x, y)` placements.
    fn grow(&mut self) -> Option<u32> {
        let next = self.size.checked_mul(2)?;
        if next > MAX_ATLAS_SIZE {
            return None;
        }
        self.size = next;
        Some(next)
    }
}

struct StyledFace {
    font: CFRetained<CTFont>,
    synthetic_bold: bool,
}

pub struct CoreTextFontAtlas {
    family: String,
    regular: StyledFace,
    bold: StyledFace,
    italic: StyledFace,
    bold_italic: StyledFace,
    symbols_font: Option<CFRetained<CTFont>>,
    metrics: FontMetrics,
    ui_font_metrics: UiFontMetrics,
    cache: HashMap<GlyphKey, AtlasEntry>,
    procedural_cache: HashMap<(char, u32, u32), AtlasEntry>,
    ui_scaled_faces: HashMap<(bool, u32), (StyledFace, f32, f32)>,
    ui_face_pool: Vec<(CFRetained<CTFont>, f32)>,
    ui_face_map: HashMap<(String, u32), u32>,
    ui_glyph_cache: HashMap<UiGlyphKey, AtlasEntry>,
    ui_line_cache: HashMap<ShapedUiLineKey, Arc<ShapedUiLine>>,
    gray_packer: ShelfPacker,
    color_packer: ShelfPacker,
    pending_uploads: Vec<AtlasUpload>,
    gray_grows: u32,
    color_grows: u32,
    gray_generation: u64,
    color_generation: u64,
    atlas_generation: u64,
}

impl CoreTextFontAtlas {
    pub fn new(family: &str, font_size_pt: f32, scale_factor: f32) -> Result<Self, GuiError> {
        let font_size_pt = if font_size_pt.is_finite() {
            font_size_pt.clamp(6.0, 96.0)
        } else {
            13.0
        };
        let scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor.clamp(1.0, 4.0)
        } else {
            1.0
        };

        let (resolved_name, regular, bold, italic, bold_italic) =
            if let Some(variant) = match_bundled_font(family) {
                resolve_bundled_ct_faces(variant, font_size_pt)?
            } else {
                let (resolved_name, regular_font) = resolve_primary_font(family, font_size_pt)?;
                let bold = make_styled_face(&regular_font, font_size_pt, true, false);
                let italic = make_styled_face(&regular_font, font_size_pt, false, true);
                let bold_italic = make_styled_face(&regular_font, font_size_pt, true, true);
                (
                    resolved_name,
                    StyledFace {
                        font: regular_font,
                        synthetic_bold: false,
                    },
                    bold,
                    italic,
                    bold_italic,
                )
            };
        let symbols_font = resolve_symbols_font(font_size_pt);
        let metrics = measure_metrics(&regular.font, font_size_pt, scale_factor);
        let ui_font_metrics = measure_ui_font_metrics(&regular, &bold, metrics);

        Ok(Self {
            family: resolved_name,
            regular,
            bold,
            italic,
            bold_italic,
            symbols_font,
            metrics,
            ui_font_metrics,
            cache: HashMap::with_capacity(512),
            procedural_cache: HashMap::new(),
            ui_scaled_faces: HashMap::new(),
            ui_face_pool: Vec::new(),
            ui_face_map: HashMap::new(),
            ui_glyph_cache: HashMap::with_capacity(256),
            ui_line_cache: HashMap::with_capacity(128),
            gray_packer: ShelfPacker::new(INITIAL_ATLAS_SIZE),
            color_packer: ShelfPacker::new(INITIAL_ATLAS_SIZE),
            pending_uploads: Vec::new(),
            gray_grows: 0,
            color_grows: 0,
            gray_generation: 1,
            color_generation: 1,
            atlas_generation: 1,
        })
    }

    pub fn family(&self) -> &str {
        &self.family
    }

    pub fn metrics(&self) -> FontMetrics {
        self.metrics
    }

    /// Returns the measured per-character logical advance table for this font at `scale = 1.0`.
    pub fn ui_font_metrics(&self) -> &UiFontMetrics {
        &self.ui_font_metrics
    }

    pub fn gray_atlas_size(&self) -> u32 {
        self.gray_packer.size
    }

    pub fn color_atlas_size(&self) -> u32 {
        self.color_packer.size
    }

    pub fn gray_grows(&self) -> u32 {
        self.gray_grows
    }

    pub fn color_grows(&self) -> u32 {
        self.color_grows
    }

    pub fn gray_generation(&self) -> u64 {
        self.gray_generation
    }

    pub fn color_generation(&self) -> u64 {
        self.color_generation
    }

    pub fn atlas_generation(&self) -> u64 {
        self.atlas_generation
    }

    pub fn pending_uploads(&self) -> &[AtlasUpload] {
        &self.pending_uploads
    }

    pub fn clear_pending_uploads(&mut self) {
        self.pending_uploads.clear();
    }

    pub fn take_pending_uploads(&mut self) -> Vec<AtlasUpload> {
        std::mem::take(&mut self.pending_uploads)
    }

    fn face_for(&self, bold: bool, italic: bool) -> &StyledFace {
        match (bold, italic) {
            (false, false) => &self.regular,
            (true, false) => &self.bold,
            (false, true) => &self.italic,
            (true, true) => &self.bold_italic,
        }
    }

    /// Directly shapes and rasterizes an arbitrary grapheme cluster (`&[char]`), returning its
    /// pixel buffer and metrics without mutating atlas packing state. Useful for unit testing
    /// and diagnostics as well as internal atlas insertion.
    pub fn rasterize_grapheme(
        &self,
        grapheme: &[char],
        bold: bool,
        italic: bool,
    ) -> Option<RasterizedGlyph> {
        if grapheme.is_empty() {
            return None;
        }
        let face = self.face_for(bold, italic);
        let (font_to_use, synth_bold, allow_fallback): (&CTFont, bool, bool) = if grapheme.len()
            == 1
            && is_nerd_font_symbol(grapheme[0])
            && !font_has_char(&face.font, grapheme[0])
            && let Some(sym) = self.symbols_font.as_deref()
            && font_has_char(sym, grapheme[0])
        {
            (sym, false, false)
        } else {
            (&face.font, face.synthetic_bold, true)
        };
        rasterize_grapheme_with_face(
            font_to_use,
            synth_bold,
            grapheme,
            self.metrics.font_size_pt,
            self.metrics.scale_factor,
            allow_fallback,
        )
    }

    /// Looks up or rasterizes and packs `grapheme` into the grayscale or color atlas.
    /// Automatically expands the atlas (`1024 -> 2048 -> 4096`) when full to prevent dropped glyphs.
    pub fn get_or_insert(
        &mut self,
        grapheme: &[char],
        bold: bool,
        italic: bool,
    ) -> Option<AtlasEntry> {
        if grapheme.is_empty() {
            return None;
        }
        let key = GlyphKey {
            grapheme: SmallVec::from_slice(grapheme),
            bold,
            italic,
            ligature: false,
            height_px: 0,
        };
        if let Some(&entry) = self.cache.get(&key) {
            return Some(entry);
        }

        let raster = self.rasterize_grapheme(grapheme, bold, italic)?;
        if raster.width_px == 0 || raster.height_px == 0 {
            let empty = AtlasEntry {
                atlas_x: 0,
                atlas_y: 0,
                width_px: 0,
                height_px: 0,
                bearing_x_px: raster.bearing_x_px,
                bearing_y_px: raster.bearing_y_px,
                advance_px: raster.advance_px,
                ascent_px: self.metrics.ascent_px,
                descent_px: self.metrics.descent_px,
                is_color: raster.is_color,
                is_mask: false,
                fallback_per_cell: false,
            };
            self.cache.insert(key, empty);
            return Some(empty);
        }

        let kind = if raster.is_color {
            AtlasKind::Color
        } else {
            AtlasKind::Gray
        };

        let (atlas_x, atlas_y) = self.pack_with_grow(kind, raster.width_px, raster.height_px)?;
        self.pending_uploads.push(AtlasUpload {
            kind,
            x: atlas_x,
            y: atlas_y,
            w: raster.width_px,
            h: raster.height_px,
            bytes: raster.pixels,
        });

        let entry = AtlasEntry {
            atlas_x,
            atlas_y,
            width_px: raster.width_px,
            height_px: raster.height_px,
            bearing_x_px: raster.bearing_x_px,
            bearing_y_px: raster.bearing_y_px,
            advance_px: raster.advance_px,
            ascent_px: self.metrics.ascent_px,
            descent_px: self.metrics.descent_px,
            is_color: raster.is_color,
            is_mask: false,
            fallback_per_cell: false,
        };
        self.cache.insert(key, entry);
        Some(entry)
    }

    /// Looks up or rasterizes and packs `grapheme` at an explicit physical pixel line height
    /// `target_height_px` (used for full-height chrome banners such as the far-right workspace
    /// title). Computes the effective em size from the base font's actual `(ascent_px + descent_px)`
    /// ratio so the rasterized vector glyph fills `target_height_px` crisply with exact baseline
    /// metrics (`ascent_px`, `descent_px`, `advance_px`) and zero top/bottom clipping.
    pub fn get_or_insert_at_height(
        &mut self,
        grapheme: &[char],
        bold: bool,
        italic: bool,
        target_height_px: u32,
    ) -> Option<AtlasEntry> {
        if grapheme.is_empty() {
            return None;
        }
        let target_height_px = target_height_px.max(1);
        let key = GlyphKey {
            grapheme: SmallVec::from_slice(grapheme),
            bold,
            italic,
            ligature: false,
            height_px: target_height_px,
        };
        if let Some(&entry) = self.cache.get(&key) {
            return Some(entry);
        }

        let base_line_px = (self.metrics.ascent_px + self.metrics.descent_px).max(1.0);
        let effective_pt = (self.metrics.font_size_pt * (target_height_px as f32 / base_line_px))
            .clamp(4.0, 128.0);
        let scale_factor = self.metrics.scale_factor;

        let face = self.face_for(bold, italic);
        let (scaled_font, synth_bold, allow_fallback): (CFRetained<CTFont>, bool, bool) =
            if grapheme.len() == 1
                && is_nerd_font_symbol(grapheme[0])
                && !font_has_char(&face.font, grapheme[0])
                && let Some(sym) = self.symbols_font.as_deref()
                && font_has_char(sym, grapheme[0])
            {
                let scaled =
                    unsafe { sym.copy_with_attributes(f64::from(effective_pt), ptr::null(), None) };
                (scaled, false, false)
            } else {
                let scaled = unsafe {
                    face.font
                        .copy_with_attributes(f64::from(effective_pt), ptr::null(), None)
                };
                (scaled, face.synthetic_bold, true)
            };

        let scaled_ascent_px = (unsafe { scaled_font.ascent() } as f32).max(1.0) * scale_factor;
        let scaled_descent_px = (unsafe { scaled_font.descent() } as f32).max(0.0) * scale_factor;

        let raster = rasterize_grapheme_with_face(
            &scaled_font,
            synth_bold,
            grapheme,
            effective_pt,
            scale_factor,
            allow_fallback,
        )?;
        if raster.width_px == 0 || raster.height_px == 0 {
            let empty = AtlasEntry {
                atlas_x: 0,
                atlas_y: 0,
                width_px: 0,
                height_px: 0,
                bearing_x_px: raster.bearing_x_px,
                bearing_y_px: raster.bearing_y_px,
                advance_px: raster.advance_px,
                ascent_px: scaled_ascent_px,
                descent_px: scaled_descent_px,
                is_color: raster.is_color,
                is_mask: false,
                fallback_per_cell: false,
            };
            self.cache.insert(key, empty);
            return Some(empty);
        }

        let kind = if raster.is_color {
            AtlasKind::Color
        } else {
            AtlasKind::Gray
        };

        let (atlas_x, atlas_y) = self.pack_with_grow(kind, raster.width_px, raster.height_px)?;
        self.pending_uploads.push(AtlasUpload {
            kind,
            x: atlas_x,
            y: atlas_y,
            w: raster.width_px,
            h: raster.height_px,
            bytes: raster.pixels,
        });

        let entry = AtlasEntry {
            atlas_x,
            atlas_y,
            width_px: raster.width_px,
            height_px: raster.height_px,
            bearing_x_px: raster.bearing_x_px,
            bearing_y_px: raster.bearing_y_px,
            advance_px: raster.advance_px,
            ascent_px: scaled_ascent_px,
            descent_px: scaled_descent_px,
            is_color: raster.is_color,
            is_mask: false,
            fallback_per_cell: false,
        };
        self.cache.insert(key, entry);
        Some(entry)
    }

    /// Looks up or rasterizes an anti-aliased procedural coverage mask (Powerline, rounded box
    /// corners, diagonals) at exact physical dimensions `(w_px, h_px)` and packs it into the
    /// grayscale atlas.
    pub fn get_or_insert_procedural_mask(
        &mut self,
        ch: char,
        w_px: u32,
        h_px: u32,
    ) -> Option<AtlasEntry> {
        if w_px == 0
            || h_px == 0
            || w_px.saturating_add(ATLAS_PADDING * 2) > MAX_ATLAS_SIZE
            || h_px.saturating_add(ATLAS_PADDING * 2) > MAX_ATLAS_SIZE
        {
            return None;
        }
        let key = (ch, w_px, h_px);
        if let Some(&entry) = self.procedural_cache.get(&key) {
            return Some(entry);
        }

        let pixels = rasterize_procedural_mask(ch, w_px, h_px)?;
        let (atlas_x, atlas_y) = self.pack_with_grow(AtlasKind::Gray, w_px, h_px)?;
        self.pending_uploads.push(AtlasUpload {
            kind: AtlasKind::Gray,
            x: atlas_x,
            y: atlas_y,
            w: w_px,
            h: h_px,
            bytes: pixels,
        });

        let entry = AtlasEntry {
            atlas_x,
            atlas_y,
            width_px: w_px,
            height_px: h_px,
            bearing_x_px: 0.0,
            bearing_y_px: 0.0,
            advance_px: w_px as f32,
            ascent_px: 0.0,
            descent_px: 0.0,
            is_color: false,
            is_mask: true,
            fallback_per_cell: false,
        };
        self.procedural_cache.insert(key, entry);
        Some(entry)
    }

    /// Looks up or shapes a programming ligature run on the primary styled face without font
    /// fallback. When no substitution occurs, a `CTRun` deviates from the primary face, or the
    /// rasterized bitmap is empty/oversized, caches and returns a negative sentinel with
    /// `fallback_per_cell: true` so the renderer draws each character individually.
    pub fn get_or_insert_ligature(
        &mut self,
        grapheme: &[char],
        bold: bool,
        italic: bool,
    ) -> Option<AtlasEntry> {
        if grapheme.is_empty() {
            return None;
        }
        let key = GlyphKey {
            grapheme: SmallVec::from_slice(grapheme),
            bold,
            italic,
            ligature: true,
            height_px: 0,
        };
        if let Some(&entry) = self.cache.get(&key) {
            return Some(entry);
        }

        let negative = AtlasEntry {
            atlas_x: 0,
            atlas_y: 0,
            width_px: 0,
            height_px: 0,
            bearing_x_px: 0.0,
            bearing_y_px: 0.0,
            advance_px: 0.0,
            ascent_px: 0.0,
            descent_px: 0.0,
            is_color: false,
            is_mask: false,
            fallback_per_cell: true,
        };

        let face = self.face_for(bold, italic);
        let Some(raster) = rasterize_ligature_with_face(
            &face.font,
            face.synthetic_bold,
            grapheme,
            self.metrics.font_size_pt,
            self.metrics.scale_factor,
        ) else {
            self.cache.insert(key, negative);
            return Some(negative);
        };

        if raster.width_px == 0 || raster.height_px == 0 || raster.is_color {
            self.cache.insert(key, negative);
            return Some(negative);
        }

        let Some((atlas_x, atlas_y)) =
            self.pack_with_grow(AtlasKind::Gray, raster.width_px, raster.height_px)
        else {
            self.cache.insert(key, negative);
            return Some(negative);
        };

        self.pending_uploads.push(AtlasUpload {
            kind: AtlasKind::Gray,
            x: atlas_x,
            y: atlas_y,
            w: raster.width_px,
            h: raster.height_px,
            bytes: raster.pixels,
        });

        let entry = AtlasEntry {
            atlas_x,
            atlas_y,
            width_px: raster.width_px,
            height_px: raster.height_px,
            bearing_x_px: raster.bearing_x_px,
            bearing_y_px: raster.bearing_y_px,
            advance_px: raster.advance_px,
            ascent_px: self.metrics.ascent_px,
            descent_px: self.metrics.descent_px,
            is_color: false,
            is_mask: false,
            fallback_per_cell: false,
        };
        self.cache.insert(key, entry);
        Some(entry)
    }

    fn pack_with_grow(&mut self, kind: AtlasKind, w: u32, h: u32) -> Option<(u32, u32)> {
        loop {
            let packer = match kind {
                AtlasKind::Gray => &mut self.gray_packer,
                AtlasKind::Color => &mut self.color_packer,
            };
            if let Some(pos) = packer.try_pack(w, h) {
                return Some(pos);
            }
            if packer.grow().is_some() {
                match kind {
                    AtlasKind::Gray => self.gray_grows += 1,
                    AtlasKind::Color => self.color_grows += 1,
                }
                continue;
            }
            // Reached MAX_ATLAS_SIZE (4096x4096): rewind only the saturated surface cleanly.
            let is_color = kind == AtlasKind::Color;
            self.cache.retain(|_, v| v.is_color != is_color);
            self.ui_glyph_cache.retain(|_, v| v.is_color != is_color);
            if kind == AtlasKind::Gray {
                self.procedural_cache.clear();
            }
            self.pending_uploads.retain(|u| u.kind != kind);
            self.atlas_generation = self.atlas_generation.wrapping_add(1);
            match kind {
                AtlasKind::Gray => {
                    self.gray_packer.rewind();
                    self.gray_generation = self.gray_generation.wrapping_add(1);
                    return self.gray_packer.try_pack(w, h);
                }
                AtlasKind::Color => {
                    self.color_packer.rewind();
                    self.color_generation = self.color_generation.wrapping_add(1);
                    return self.color_packer.try_pack(w, h);
                }
            }
        }
    }
    /// Looks up or creates a scaled primary `CTFont` for `(bold, size_q)` where `size_q` is
    /// quarter-points (`(effective_pt * 4.0).round()`), returning `(font, synthetic_bold, ascent_px, descent_px)`.
    fn ensure_scaled_ui_face(&mut self, bold: bool, size_q: u32) -> (CFRetained<CTFont>, bool, f32, f32) {
        if let Some((face, asc, desc)) = self.ui_scaled_faces.get(&(bold, size_q)) {
            return (face.font.clone(), face.synthetic_bold, *asc, *desc);
        }
        let effective_pt = (size_q as f32 / 4.0).clamp(4.0, 128.0);
        let base = self.face_for(bold, false);
        let scaled = unsafe {
            base.font
                .copy_with_attributes(f64::from(effective_pt), ptr::null(), None)
        };
        let scale_factor = self.metrics.scale_factor;
        let ascent_px = (unsafe { scaled.ascent() } as f32).max(1.0) * scale_factor;
        let descent_px = (unsafe { scaled.descent() } as f32).max(0.0) * scale_factor;
        let synth = base.synthetic_bold;
        self.ui_scaled_faces.insert(
            (bold, size_q),
            (
                StyledFace {
                    font: scaled.clone(),
                    synthetic_bold: synth,
                },
                ascent_px,
                descent_px,
            ),
        );
        (scaled, synth, ascent_px, descent_px)
    }

    fn intern_ui_face(&mut self, font: CFRetained<CTFont>) -> u32 {
        let ps = unsafe { font.post_script_name() }.to_string();
        let pt = (unsafe { font.size() } as f32).max(1.0);
        let pt_q = (pt * 4.0).round() as u32;
        let key = (ps, pt_q);
        if let Some(&id) = self.ui_face_map.get(&key) {
            return id;
        }
        let id = self.ui_face_pool.len() as u32;
        self.ui_face_pool.push((font, pt));
        self.ui_face_map.insert(key, id);
        id
    }

    /// Shapes a complete UI text string with CoreText `CTLine` at exact `font_size_pt * scale`
    /// (preserving authentic monospace pitch, proportional widths, GPOS kerning, combining
    /// marks, CJK/Emoji fallback, and optional `"…"` end truncation), cached by `(text, bold, size, max_w)`.
    pub fn shape_ui_text_run(
        &mut self,
        text: &str,
        bold: bool,
        scale: f32,
        max_w: f32,
        ellipsis: bool,
    ) -> Arc<ShapedUiLine> {
        let s = if scale.is_finite() && scale > 0.05 {
            scale
        } else {
            1.0
        };
        let effective_pt = ((self.metrics.font_size_pt * s) * 4.0)
            .round()
            .clamp(16.0, 512.0)
            / 4.0;
        let size_q = (effective_pt * 4.0).round() as u32;
        let trunc_w_q = if ellipsis && max_w.is_finite() && max_w > 0.0 {
            (max_w * 4.0).round().max(1.0) as u32
        } else {
            0
        };

        let cache_key = ShapedUiLineKey {
            text: text.to_string(),
            bold,
            size_q,
            trunc_w_q,
        };
        if let Some(cached) = self.ui_line_cache.get(&cache_key) {
            return Arc::clone(cached);
        }

        let (scaled_font, primary_synth_bold, ascent_px, descent_px) =
            self.ensure_scaled_ui_face(bold, size_q);
        if text.is_empty() {
            let empty = Arc::new(ShapedUiLine {
                effective_pt,
                ascent_px,
                descent_px,
                width_pt: 0.0,
                glyphs: Vec::new(),
            });
            return empty;
        }

        let cf_str = CFString::from_str(text);
        let font_key: &CFString = unsafe { kCTFontAttributeName };
        let font_val: &CFType = scaled_font.as_ref();
        let attrs: CFRetained<CFDictionary<CFString, CFType>> =
            CFDictionary::from_slices(&[font_key], &[font_val]);
        let Some(attr_str) =
            (unsafe { CFAttributedString::new(None, Some(&cf_str), Some(attrs.as_opaque())) })
        else {
            return Arc::new(ShapedUiLine {
                effective_pt,
                ascent_px,
                descent_px,
                width_pt: 0.0,
                glyphs: Vec::new(),
            });
        };

        let mut line = unsafe { CTLine::with_attributed_string(&attr_str) };
        let mut line_w_pt = unsafe {
            line.typographic_bounds(ptr::null_mut(), ptr::null_mut(), ptr::null_mut())
        } as f32;

        if trunc_w_q != 0 && line_w_pt > max_w + 0.25 {
            let ell_cf = CFString::from_str("\u{2026}");
            let ell_line = unsafe {
                CFAttributedString::new(None, Some(&ell_cf), Some(attrs.as_opaque()))
                    .map(|a| CTLine::with_attributed_string(&a))
            };
            if let Some(ell) = ell_line {
                let ell_w = unsafe {
                    ell.typographic_bounds(ptr::null_mut(), ptr::null_mut(), ptr::null_mut())
                } as f32;
                if max_w < ell_w {
                    let empty = Arc::new(ShapedUiLine {
                        effective_pt,
                        ascent_px,
                        descent_px,
                        width_pt: 0.0,
                        glyphs: Vec::new(),
                    });
                    if self.ui_line_cache.len() >= 512 {
                        self.ui_line_cache.clear();
                    }
                    self.ui_line_cache.insert(cache_key, Arc::clone(&empty));
                    return empty;
                }
                if let Some(trunc) = unsafe {
                    line.truncated_line(f64::from(max_w), CTLineTruncationType::End, Some(&ell))
                } {
                    line = trunc;
                    line_w_pt = unsafe {
                        line.typographic_bounds(ptr::null_mut(), ptr::null_mut(), ptr::null_mut())
                    } as f32;
                }
            }
        }

        let utf16_buf: Vec<u16> = text.encode_utf16().collect();
        let runs_array: CFRetained<CFArray> = unsafe { line.glyph_runs() };
        let run_count = runs_array.count();
        let mut out_glyphs: Vec<ShapedUiGlyph> = Vec::with_capacity(text.chars().count());

        for i in 0..run_count {
            let raw_ptr = unsafe { runs_array.value_at_index(i) };
            if raw_ptr.is_null() {
                continue;
            }
            let run: &CTRun = unsafe { &*(raw_ptr.cast::<CTRun>()) };
            let gcount = unsafe { run.glyph_count() };
            if gcount <= 0 {
                continue;
            }
            let count = gcount as usize;
            let range = CFRange {
                location: 0,
                length: gcount,
            };

            let mut glyphs = vec![0 as CGGlyph; count];
            let mut positions = vec![CGPoint::ZERO; count];
            let mut advances = vec![CGSize::ZERO; count];
            unsafe {
                run.glyphs(range, NonNull::new_unchecked(glyphs.as_mut_ptr()));
                run.positions(range, NonNull::new_unchecked(positions.as_mut_ptr()));
                run.advances(range, NonNull::new_unchecked(advances.as_mut_ptr()));
            }

            let run_font: CFRetained<CTFont> = unsafe {
                let run_attrs = run.attributes();
                let raw_font = run_attrs.value(ptr::from_ref(font_key).cast::<c_void>());
                if !raw_font.is_null() {
                    let cf_ty: &CFType = &*(raw_font.cast::<CFType>());
                    cf_ty
                        .downcast_ref::<CTFont>()
                        .map(CFRetained::from)
                        .unwrap_or_else(|| scaled_font.clone())
                } else {
                    scaled_font.clone()
                }
            };

            let traits = unsafe { run_font.symbolic_traits() };
            let is_color = traits.contains(CTFontSymbolicTraits::TraitColorGlyphs);
            let run_synth_bold = primary_synth_bold && !is_color;
            let face_id = self.intern_ui_face(run_font.clone());

            let has_notdef = glyphs.contains(&0);
            let mut string_indices = if has_notdef {
                let mut idx = vec![0 as CFIndex; count];
                unsafe {
                    run.string_indices(range, NonNull::new_unchecked(idx.as_mut_ptr()));
                }
                idx
            } else {
                Vec::new()
            };

            for j in 0..count {
                let mut gid = glyphs[j];
                let mut g_face_id = face_id;
                let mut g_color = is_color;
                let mut g_synth = run_synth_bold;

                if gid == 0
                    && let Some(&str_idx) = string_indices.get(j)
                    && str_idx >= 0
                    && (str_idx as usize) < utf16_buf.len()
                {
                    let u_idx = str_idx as usize;
                    let ch_opt = decode_utf16_at(&utf16_buf, u_idx);
                    if let Some(ch) = ch_opt {
                        if is_nerd_font_symbol(ch)
                            && let Some(sym) = self.symbols_font.as_deref()
                        {
                            let sym_scaled = unsafe {
                                sym.copy_with_attributes(f64::from(effective_pt), ptr::null(), None)
                            };
                            if let Some(sym_gid) = font_glyph_for_char(&sym_scaled, ch) {
                                gid = sym_gid;
                                g_face_id = self.intern_ui_face(sym_scaled);
                                g_color = false;
                                g_synth = false;
                            }
                        }
                        if gid == 0 {
                            let mut buf = [0u8; 4];
                            let s_ch = ch.encode_utf8(&mut buf);
                            let cf_ch = CFString::from_str(s_ch);
                            let fb = unsafe {
                                scaled_font.for_string(
                                    &cf_ch,
                                    CFRange {
                                        location: 0,
                                        length: ch.len_utf16() as CFIndex,
                                    },
                                )
                            };
                            if let Some(fb_gid) = font_glyph_for_char(&fb, ch) {
                                let fb_traits = unsafe { fb.symbolic_traits() };
                                g_color =
                                    fb_traits.contains(CTFontSymbolicTraits::TraitColorGlyphs);
                                g_synth = primary_synth_bold && !g_color;
                                gid = fb_gid;
                                g_face_id = self.intern_ui_face(fb);
                            }
                        }
                    }
                }
                let _ = &mut string_indices;

                out_glyphs.push(ShapedUiGlyph {
                    face_id: g_face_id,
                    glyph_id: gid,
                    synth_bold: g_synth,
                    pos_x_pt: positions[j].x as f32,
                    pos_y_pt: positions[j].y as f32,
                    advance_pt: advances[j].width as f32,
                    is_color: g_color,
                });
            }
        }

        let shaped = Arc::new(ShapedUiLine {
            effective_pt,
            ascent_px,
            descent_px,
            width_pt: line_w_pt.max(0.0),
            glyphs: out_glyphs,
        });
        if self.ui_line_cache.len() >= 512 {
            self.ui_line_cache.clear();
        }
        self.ui_line_cache
            .insert(cache_key, Arc::clone(&shaped));
        shaped
    }

    /// Looks up or rasterizes an individual shaped UI glyph `(face_id, glyph_id, synth_bold)`
    /// at exact 1:1 physical pixels into the UI grayscale or color atlas.
    pub fn get_or_insert_ui_glyph(
        &mut self,
        face_id: u32,
        glyph_id: CGGlyph,
        is_color: bool,
        synth_bold: bool,
    ) -> Option<AtlasEntry> {
        let key = UiGlyphKey {
            face_id,
            glyph_id,
            synth_bold,
        };
        if let Some(&entry) = self.ui_glyph_cache.get(&key) {
            return Some(entry);
        }
        let (font, pt) = self.ui_face_pool.get(face_id as usize)?.clone();
        let raster = rasterize_single_ct_glyph(
            &font,
            glyph_id,
            is_color,
            synth_bold,
            pt,
            self.metrics.scale_factor,
        )?;
        let asc = (unsafe { font.ascent() } as f32).max(1.0) * self.metrics.scale_factor;
        let desc = (unsafe { font.descent() } as f32).max(0.0) * self.metrics.scale_factor;
        if raster.width_px == 0 || raster.height_px == 0 {
            let empty = AtlasEntry {
                atlas_x: 0,
                atlas_y: 0,
                width_px: 0,
                height_px: 0,
                bearing_x_px: raster.bearing_x_px,
                bearing_y_px: raster.bearing_y_px,
                advance_px: raster.advance_px,
                ascent_px: asc,
                descent_px: desc,
                is_color: raster.is_color,
                is_mask: false,
                fallback_per_cell: false,
            };
            self.ui_glyph_cache.insert(key, empty);
            return Some(empty);
        }

        let kind = if raster.is_color {
            AtlasKind::Color
        } else {
            AtlasKind::Gray
        };
        let (atlas_x, atlas_y) = self.pack_with_grow(kind, raster.width_px, raster.height_px)?;
        self.pending_uploads.push(AtlasUpload {
            kind,
            x: atlas_x,
            y: atlas_y,
            w: raster.width_px,
            h: raster.height_px,
            bytes: raster.pixels,
        });
        let entry = AtlasEntry {
            atlas_x,
            atlas_y,
            width_px: raster.width_px,
            height_px: raster.height_px,
            bearing_x_px: raster.bearing_x_px,
            bearing_y_px: raster.bearing_y_px,
            advance_px: raster.advance_px,
            ascent_px: asc,
            descent_px: desc,
            is_color: raster.is_color,
            is_mask: false,
            fallback_per_cell: false,
        };
        self.ui_glyph_cache.insert(key, entry);
        Some(entry)
    }
}

/// Enumerates installed monospace font family names on macOS using CoreText
/// (`CTFontCollectionCreateFromAvailableFonts` + `CTFontDescriptor` + `TraitMonoSpace`),
/// deduplicated and sorted alphabetically.
///
/// Hidden Apple internal font families (prefixed with `.`) are excluded, while standard system
/// monospace families (`"Menlo"`, `"SF Mono"`, `"Monaco"`, `"Courier New"`) are probed and
/// included when available (with `"Menlo"` always present as a fallback).
pub fn enumerate_monospace_fonts() -> Vec<String> {
    let mut families: BTreeSet<String> = BTreeSet::new();

    let collection = unsafe { CTFontCollection::from_available_fonts(None) };
    if let Some(descriptors) = unsafe { collection.matching_font_descriptors() } {
        let traits_key: &CFString = unsafe { kCTFontTraitsAttribute };
        let family_key: &CFString = unsafe { kCTFontFamilyNameAttribute };
        let sym_key: &CFString = unsafe { kCTFontSymbolicTrait };

        let count = descriptors.count();
        for i in 0..count {
            let raw_ptr = unsafe { descriptors.value_at_index(i) };
            if raw_ptr.is_null() {
                continue;
            }
            let cf_ty: &CFType = unsafe { &*(raw_ptr.cast::<CFType>()) };
            let Some(desc) = cf_ty.downcast_ref::<CTFontDescriptor>() else {
                continue;
            };
            let Some(traits_val) = (unsafe { desc.attribute(traits_key) }) else {
                continue;
            };
            let Some(traits_dict) = traits_val.downcast_ref::<CFDictionary>() else {
                continue;
            };
            let raw_sym = unsafe { traits_dict.value(ptr::from_ref(sym_key).cast::<c_void>()) };
            if raw_sym.is_null() {
                continue;
            }
            let sym_ty: &CFType = unsafe { &*(raw_sym.cast::<CFType>()) };
            let Some(sym_num) = sym_ty.downcast_ref::<CFNumber>() else {
                continue;
            };
            let Some(bits) = sym_num.as_i64() else {
                continue;
            };
            let sym_traits = CTFontSymbolicTraits(bits as u32);
            if !sym_traits.contains(CTFontSymbolicTraits::TraitMonoSpace) {
                continue;
            }
            let Some(family_val) = (unsafe { desc.attribute(family_key) }) else {
                continue;
            };
            if let Some(cf_family) = family_val.downcast_ref::<CFString>() {
                let name = cf_family.to_string();
                let trimmed = name.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('.') {
                    families.insert(trimmed.to_string());
                }
            }
        }
    }

    // Ensure standard macOS system monospace families are visible when installed.
    for fb in ["Menlo", "SF Mono", "Monaco", "Courier New"] {
        let cf_name = CFString::from_str(fb);
        let font = unsafe { CTFont::with_name(&cf_name, 13.0, ptr::null()) };
        if font_matches_request(&font, fb) {
            let actual = unsafe { font.family_name() }.to_string();
            let trimmed = actual.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('.') {
                families.insert(trimmed.to_string());
            }
        }
    }
    if !families.iter().any(|f| f.eq_ignore_ascii_case("Menlo")) {
        families.insert("Menlo".to_string());
    }

    families.into_iter().collect()
}

/// Enumerates ALL installed non-hidden font family names on macOS using CoreText
/// (`CTFontCollectionCreateFromAvailableFonts` + `kCTFontFamilyNameAttribute`) without the
/// `TraitMonoSpace` filter, deduplicated and sorted alphabetically.
///
/// Includes proportional UI and CJK families (e.g. `"SF Pro"`, `"Helvetica Neue"`,
/// `"PingFang SC"`) alongside monospace families (`"Menlo"`, `"SF Mono"`, etc.), while
/// excluding internal `.`-prefixed system families.
pub fn enumerate_all_fonts() -> Vec<String> {
    let mut families: BTreeSet<String> = BTreeSet::new();

    let collection = unsafe { CTFontCollection::from_available_fonts(None) };
    if let Some(descriptors) = unsafe { collection.matching_font_descriptors() } {
        let family_key: &CFString = unsafe { kCTFontFamilyNameAttribute };

        let count = descriptors.count();
        for i in 0..count {
            let raw_ptr = unsafe { descriptors.value_at_index(i) };
            if raw_ptr.is_null() {
                continue;
            }
            let cf_ty: &CFType = unsafe { &*(raw_ptr.cast::<CFType>()) };
            let Some(desc) = cf_ty.downcast_ref::<CTFontDescriptor>() else {
                continue;
            };
            let Some(family_val) = (unsafe { desc.attribute(family_key) }) else {
                continue;
            };
            if let Some(cf_family) = family_val.downcast_ref::<CFString>() {
                let name = cf_family.to_string();
                let trimmed = name.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('.') {
                    families.insert(trimmed.to_string());
                }
            }
        }
    }

    // Ensure standard macOS system UI and monospace families are visible when installed.
    for fb in [
        "SF Pro",
        "SF Pro Display",
        "SF Pro Text",
        "Helvetica Neue",
        "PingFang SC",
        "Menlo",
        "SF Mono",
    ] {
        if let Some(font) = try_create_font_by_name_or_family(fb, 13.0) {
            let actual = unsafe { font.family_name() }.to_string();
            let trimmed = actual.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('.') {
                families.insert(trimmed.to_string());
            }
        }
    }
    if !families.iter().any(|f| f.eq_ignore_ascii_case("Menlo")) {
        families.insert("Menlo".to_string());
    }

    families.into_iter().collect()
}

fn try_create_font_by_name_or_family(name: &str, size_pt: f32) -> Option<CFRetained<CTFont>> {
    let cf_name = CFString::from_str(name);
    let font = unsafe { CTFont::with_name(&cf_name, f64::from(size_pt), ptr::null()) };
    if font_matches_request(&font, name) {
        return Some(font);
    }
    let family_key: &CFString = unsafe { kCTFontFamilyNameAttribute };
    let family_val: &CFType = cf_name.as_ref();
    let attrs: CFRetained<CFDictionary<CFString, CFType>> =
        CFDictionary::from_slices(&[family_key], &[family_val]);
    let desc = unsafe { CTFontDescriptor::with_attributes(attrs.as_opaque()) };
    let desc_font = unsafe { CTFont::with_font_descriptor(&desc, f64::from(size_pt), ptr::null()) };
    if font_matches_request(&desc_font, name) {
        return Some(desc_font);
    }
    None
}

fn normalize_family_name(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn font_matches_request(font: &CTFont, requested: &str) -> bool {
    let want = normalize_family_name(requested);
    if want.is_empty() {
        return false;
    }
    let family = unsafe { font.family_name() }.to_string();
    if normalize_family_name(&family) == want {
        return true;
    }
    let ps = unsafe { font.post_script_name() }.to_string();
    normalize_family_name(&ps) == want
}

fn resolve_symbols_font(size_pt: f32) -> Option<CFRetained<CTFont>> {
    for name in ["Symbols Nerd Font Mono", "Symbols Nerd Font"] {
        let cf_name = CFString::from_str(name);
        let font = unsafe { CTFont::with_name(&cf_name, f64::from(size_pt), ptr::null()) };
        if font_matches_request(&font, name) {
            return Some(font);
        }
    }
    None
}

/// Safe UTF-16 glyph probe supporting both BMP and astral-plane surrogate pairs (e.g. Nerd Font
/// PUA `U+F0000..=U+FFFFD`) without risking stack buffer overflows.
fn font_glyph_for_char(font: &CTFont, ch: char) -> Option<CGGlyph> {
    let mut utf16 = [0u16; 2];
    let encoded = ch.encode_utf16(&mut utf16);
    let mut glyphs = [0 as CGGlyph; 2];
    let found = unsafe {
        font.glyphs_for_characters(
            NonNull::new_unchecked(encoded.as_mut_ptr()),
            NonNull::new_unchecked(glyphs.as_mut_ptr()),
            encoded.len() as CFIndex,
        )
    };
    (found && glyphs[0] != 0).then_some(glyphs[0])
}

fn font_has_char(font: &CTFont, ch: char) -> bool {
    font_glyph_for_char(font, ch).is_some()
}

fn ct_fonts_same_face(a: &CTFont, b: &CTFont) -> bool {
    if ptr::eq(a, b) {
        return true;
    }
    let a_ps = unsafe { a.post_script_name() }.to_string();
    let b_ps = unsafe { b.post_script_name() }.to_string();
    if a_ps != b_ps {
        return false;
    }
    let a_family = unsafe { a.family_name() }.to_string();
    let b_family = unsafe { b.family_name() }.to_string();
    a_family == b_family
}

fn load_ct_font_from_ttf(bytes: &[u8], size_pt: f32) -> Option<CFRetained<CTFont>> {
    let cf_data = CFData::from_bytes(bytes);
    let descs: CFRetained<CFArray> = unsafe { CTFontManagerCreateFontDescriptorsFromData(&cf_data) };
    if descs.count() <= 0 {
        return None;
    }
    let raw_ptr = unsafe { descs.value_at_index(0) };
    if raw_ptr.is_null() {
        return None;
    }
    let cf_ty: &CFType = unsafe { &*(raw_ptr.cast::<CFType>()) };
    let desc = cf_ty.downcast_ref::<CTFontDescriptor>()?;
    Some(unsafe { CTFont::with_font_descriptor(desc, f64::from(size_pt), ptr::null()) })
}

fn oblique_ct_font(base: &CTFont) -> CFRetained<CTFont> {
    let shear = CGAffineTransform {
        a: 1.0,
        b: 0.0,
        c: 0.2,
        d: 1.0,
        tx: 0.0,
        ty: 0.0,
    };
    unsafe { base.copy_with_attributes(0.0, &shear, None) }
}

fn resolve_bundled_ct_faces(
    variant: BundledFontVariant,
    size_pt: f32,
) -> Result<(String, StyledFace, StyledFace, StyledFace, StyledFace), GuiError> {
    let regular_ct = load_ct_font_from_ttf(JETBRAINS_MONO_REGULAR_TTF, size_pt);
    let bold_ct = load_ct_font_from_ttf(JETBRAINS_MONO_BOLD_TTF, size_pt);

    match (variant, regular_ct, bold_ct) {
        (BundledFontVariant::Regular, Some(reg), Some(bld)) => {
            let italic_ct = oblique_ct_font(&reg);
            let bold_italic_ct = oblique_ct_font(&bld);
            Ok((
                variant.canonical_name().to_string(),
                StyledFace {
                    font: reg,
                    synthetic_bold: false,
                },
                StyledFace {
                    font: bld,
                    synthetic_bold: false,
                },
                StyledFace {
                    font: italic_ct,
                    synthetic_bold: false,
                },
                StyledFace {
                    font: bold_italic_ct,
                    synthetic_bold: false,
                },
            ))
        }
        (BundledFontVariant::Bold, _, Some(bld)) => {
            let italic_ct = oblique_ct_font(&bld);
            let bold_italic_ct = oblique_ct_font(&bld);
            Ok((
                variant.canonical_name().to_string(),
                StyledFace {
                    font: bld.clone(),
                    synthetic_bold: false,
                },
                StyledFace {
                    font: bld,
                    synthetic_bold: true,
                },
                StyledFace {
                    font: italic_ct,
                    synthetic_bold: false,
                },
                StyledFace {
                    font: bold_italic_ct,
                    synthetic_bold: true,
                },
            ))
        }
        _ => {
            let (resolved_name, regular_font) = resolve_primary_font("Menlo", size_pt)?;
            let bold = make_styled_face(&regular_font, size_pt, true, false);
            let italic = make_styled_face(&regular_font, size_pt, false, true);
            let bold_italic = make_styled_face(&regular_font, size_pt, true, true);
            Ok((
                resolved_name,
                StyledFace {
                    font: regular_font,
                    synthetic_bold: false,
                },
                bold,
                italic,
                bold_italic,
            ))
        }
    }
}

fn resolve_primary_font(
    requested: &str,
    size_pt: f32,
) -> Result<(String, CFRetained<CTFont>), GuiError> {
    let mut candidates: Vec<&str> = Vec::with_capacity(6);
    let trimmed = requested.trim();
    if !trimmed.is_empty() {
        candidates.push(trimmed);
    }
    for fb in ["Menlo", "SF Mono", ".SFNSMono-Regular", "Monaco", "Courier New"] {
        if !candidates.iter().any(|c| c.eq_ignore_ascii_case(fb)) {
            candidates.push(fb);
        }
    }

    for &name in &candidates {
        if let Some(font) = try_create_font_by_name_or_family(name, size_pt) {
            let actual = unsafe { font.family_name() }.to_string();
            return Ok((actual, font));
        }
    }

    // Ultimate fallback: whatever CoreText returns for Menlo.
    let cf_menlo = CFString::from_str("Menlo");
    let font = unsafe { CTFont::with_name(&cf_menlo, f64::from(size_pt), ptr::null()) };
    let actual = unsafe { font.family_name() }.to_string();
    Ok((actual, font))
}

fn make_styled_face(base: &CTFont, size_pt: f32, bold: bool, italic: bool) -> StyledFace {
    let mut traits = CTFontSymbolicTraits(0);
    if bold {
        traits |= CTFontSymbolicTraits::TraitBold;
    }
    if italic {
        traits |= CTFontSymbolicTraits::TraitItalic;
    }
    let mask = CTFontSymbolicTraits::TraitBold | CTFontSymbolicTraits::TraitItalic;
    if let Some(exact) = unsafe {
        base.copy_with_symbolic_traits(f64::from(size_pt), ptr::null(), traits, mask)
    } {
        return StyledFace {
            font: exact,
            synthetic_bold: false,
        };
    }

    let mut synth_bold = bold;
    let mut synth_italic = italic;
    let mut font = if bold && italic {
        if let Some(b) = unsafe {
            base.copy_with_symbolic_traits(
                f64::from(size_pt),
                ptr::null(),
                CTFontSymbolicTraits::TraitBold,
                mask,
            )
        } {
            synth_bold = false;
            b
        } else if let Some(it) = unsafe {
            base.copy_with_symbolic_traits(
                f64::from(size_pt),
                ptr::null(),
                CTFontSymbolicTraits::TraitItalic,
                mask,
            )
        } {
            synth_italic = false;
            it
        } else {
            CFRetained::from(base)
        }
    } else {
        CFRetained::from(base)
    };

    if synth_italic {
        let shear = CGAffineTransform {
            a: 1.0,
            b: 0.0,
            c: 0.2,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        let slanted = unsafe { font.copy_with_attributes(0.0, &shear, None) };
        font = slanted;
    }

    StyledFace {
        font,
        synthetic_bold: synth_bold,
    }
}

fn measure_metrics(font: &CTFont, font_size_pt: f32, scale_factor: f32) -> FontMetrics {
    let ascent_pt = (unsafe { font.ascent() } as f32).max(1.0);
    let descent_pt = (unsafe { font.descent() } as f32).max(0.0);
    let leading_pt = (unsafe { font.leading() } as f32).max(0.0);

    let probe: [u16; 1] = [b'M' as u16];
    let mut glyph: [CGGlyph; 1] = [0];
    let mut advance: [CGSize; 1] = [CGSize::ZERO];
    let has_m = unsafe {
        font.glyphs_for_characters(
            NonNull::new_unchecked(probe.as_ptr() as *mut u16),
            NonNull::new_unchecked(glyph.as_mut_ptr()),
            1,
        )
    };
    let advance_pt = if has_m && glyph[0] != 0 {
        unsafe {
            font.advances_for_glyphs(
                CTFontOrientation::Horizontal,
                NonNull::new_unchecked(glyph.as_ptr() as *mut CGGlyph),
                advance.as_mut_ptr(),
                1,
            );
        }
        (advance[0].width as f32).max(font_size_pt * 0.5)
    } else {
        font_size_pt * 0.6
    };

    let cell_w_px = (advance_pt * scale_factor).ceil().max(1.0) as u32;
    let line_h_pt = (ascent_pt + descent_pt + leading_pt).max(font_size_pt);
    let cell_h_px = (line_h_pt * scale_factor).ceil().max(1.0) as u32;

    FontMetrics {
        cell_w_px,
        cell_h_px,
        ascent_px: ascent_pt * scale_factor,
        descent_px: descent_pt * scale_factor,
        leading_px: leading_pt * scale_factor,
        scale_factor,
        font_size_pt,
    }
}

fn decode_utf16_at(utf16: &[u16], idx: usize) -> Option<char> {
    let first = *utf16.get(idx)?;
    if (0xD800..=0xDBFF).contains(&first)
        && let Some(&second) = utf16.get(idx + 1)
        && (0xDC00..=0xDFFF).contains(&second)
    {
        let cp = 0x10000 + (((u32::from(first) - 0xD800) << 10) | (u32::from(second) - 0xDC00));
        return char::from_u32(cp);
    }
    char::from_u32(u32::from(first))
}

fn measure_str_advance_pt(base_font: &CTFont, text: &str) -> f32 {
    let utf16_len = text.encode_utf16().count() as CFIndex;
    if utf16_len <= 0 {
        return 0.0;
    }
    let cf_str = CFString::from_str(text);
    let fb_font = unsafe {
        base_font.for_string(
            &cf_str,
            CFRange {
                location: 0,
                length: utf16_len,
            },
        )
    };
    let font_key: &CFString = unsafe { kCTFontAttributeName };
    let font_val: &CFType = fb_font.as_ref();
    let attrs: CFRetained<CFDictionary<CFString, CFType>> =
        CFDictionary::from_slices(&[font_key], &[font_val]);
    let Some(attr_str) =
        (unsafe { CFAttributedString::new(None, Some(&cf_str), Some(attrs.as_opaque())) })
    else {
        return 0.0;
    };
    let line = unsafe { CTLine::with_attributed_string(&attr_str) };
    (unsafe { line.typographic_bounds(ptr::null_mut(), ptr::null_mut(), ptr::null_mut()) } as f32)
        .max(0.0)
}

fn measure_ascii_advances(font: &CTFont, fallback_w: f32) -> [f32; 95] {
    let mut chars_u16 = [0u16; 95];
    for (i, slot) in chars_u16.iter_mut().enumerate() {
        *slot = (0x20 + i) as u16;
    }
    let mut glyphs = [0 as CGGlyph; 95];
    let mut advances = [CGSize::ZERO; 95];
    unsafe {
        font.glyphs_for_characters(
            NonNull::new_unchecked(chars_u16.as_mut_ptr()),
            NonNull::new_unchecked(glyphs.as_mut_ptr()),
            95,
        );
        font.advances_for_glyphs(
            CTFontOrientation::Horizontal,
            NonNull::new_unchecked(glyphs.as_mut_ptr()),
            advances.as_mut_ptr(),
            95,
        );
    }
    let mut out = [fallback_w; 95];
    for i in 0..95 {
        let w = advances[i].width as f32;
        if glyphs[i] != 0 && w.is_finite() && w > 0.0 {
            out[i] = w;
        } else {
            let ch = (0x20 + i as u8) as char;
            let mut buf = [0u8; 4];
            let measured = measure_str_advance_pt(font, ch.encode_utf8(&mut buf));
            if measured.is_finite() && measured > 0.0 {
                out[i] = measured;
            }
        }
    }
    out
}

fn measure_ui_font_metrics(
    regular: &StyledFace,
    bold: &StyledFace,
    metrics: FontMetrics,
) -> UiFontMetrics {
    let fallback_w = metrics.cell_w_pt();
    let ascii_regular = measure_ascii_advances(&regular.font, fallback_w);
    let ascii_bold = measure_ascii_advances(&bold.font, fallback_w);
    let m_adv = ascii_regular[(b'M' - 0x20) as usize];
    let i_adv = ascii_regular[(b'i' - 0x20) as usize];
    let zero_adv = ascii_regular[(b'0' - 0x20) as usize];
    let is_monospace = (m_adv - i_adv).abs() <= 0.05;
    let cell_w = if zero_adv.is_finite() && zero_adv > 0.0 {
        zero_adv
    } else {
        fallback_w
    };
    let cell_h = metrics.cell_h_pt();
    let wide_advance = measure_str_advance_pt(&regular.font, "中").max(cell_w);
    let bullet_advance = measure_str_advance_pt(&regular.font, "\u{2022}").max(cell_w * 0.4);
    let ellipsis_advance = measure_str_advance_pt(&regular.font, "\u{2026}").max(cell_w * 0.4);

    UiFontMetrics {
        cell_w,
        cell_h,
        is_monospace,
        ascii_regular,
        ascii_bold,
        wide_advance,
        bullet_advance,
        ellipsis_advance,
    }
}

fn rasterize_single_ct_glyph(
    font: &CTFont,
    glyph_id: CGGlyph,
    is_color: bool,
    synthetic_bold: bool,
    font_size_pt: f32,
    scale_factor: f32,
) -> Option<RasterizedGlyph> {
    let mut advance = [CGSize::ZERO; 1];
    let mut rect = [CGRect::ZERO; 1];
    let g_arr = [glyph_id];
    unsafe {
        font.advances_for_glyphs(
            CTFontOrientation::Horizontal,
            NonNull::new_unchecked(g_arr.as_ptr() as *mut CGGlyph),
            advance.as_mut_ptr(),
            1,
        );
        font.bounding_rects_for_glyphs(
            CTFontOrientation::Default,
            NonNull::new_unchecked(g_arr.as_ptr() as *mut CGGlyph),
            rect.as_mut_ptr(),
            1,
        );
    }
    let advance_px = (advance[0].width as f32).max(0.0) * scale_factor;
    if rect[0].size.width <= 0.0 || rect[0].size.height <= 0.0 {
        return Some(RasterizedGlyph {
            width_px: 0,
            height_px: 0,
            bearing_x_px: 0.0,
            bearing_y_px: 0.0,
            advance_px,
            is_color,
            pixels: Vec::new(),
        });
    }

    let stroke_pt = if synthetic_bold && !is_color {
        f64::from(font_size_pt) * 0.02
    } else {
        0.0
    };
    let rx0 = rect[0].origin.x - stroke_pt * 0.5;
    let ry0 = rect[0].origin.y - stroke_pt * 0.5;
    let rx1 = rx0 + rect[0].size.width + stroke_pt;
    let ry1 = ry0 + rect[0].size.height + stroke_pt;

    let s = f64::from(scale_factor);
    let x0 = (rx0 * s).floor();
    let y0 = (ry0 * s).floor();
    let x1 = (rx1 * s).ceil();
    let y1 = (ry1 * s).ceil();
    let gw = (x1 - x0).max(0.0) as u32;
    let gh = (y1 - y0).max(0.0) as u32;
    if gw == 0 || gh == 0 || gw > MAX_GLYPH_BITMAP_DIM || gh > MAX_GLYPH_BITMAP_DIM {
        return Some(RasterizedGlyph {
            width_px: 0,
            height_px: 0,
            bearing_x_px: x0 as f32,
            bearing_y_px: y0 as f32,
            advance_px,
            is_color,
            pixels: Vec::new(),
        });
    }

    let bytes_per_row = (gw as usize) * 4;
    let mut bgra = vec![0u8; bytes_per_row * (gh as usize)];
    let colorspace = CGColorSpace::new_device_rgb()?;
    let bitmap_info =
        CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;

    let ctx = unsafe {
        CGBitmapContextCreate(
            bgra.as_mut_ptr().cast::<c_void>(),
            gw as usize,
            gh as usize,
            8,
            bytes_per_row,
            Some(&colorspace),
            bitmap_info,
        )
    }?;

    CGContext::set_allows_antialiasing(Some(&ctx), true);
    CGContext::set_should_antialias(Some(&ctx), true);
    CGContext::set_allows_font_smoothing(Some(&ctx), true);
    CGContext::set_should_smooth_fonts(Some(&ctx), false);
    CGContext::set_rgb_fill_color(Some(&ctx), 1.0, 1.0, 1.0, 1.0);
    if stroke_pt > 0.0 {
        CGContext::set_rgb_stroke_color(Some(&ctx), 1.0, 1.0, 1.0, 1.0);
        CGContext::set_text_drawing_mode(Some(&ctx), CGTextDrawingMode::FillStroke);
        CGContext::set_line_width(Some(&ctx), stroke_pt);
    }
    CGContext::scale_ctm(Some(&ctx), s, s);

    let pos = [CGPoint {
        x: -x0 / s,
        y: -y0 / s,
    }];
    unsafe {
        font.draw_glyphs(
            NonNull::new_unchecked(g_arr.as_ptr() as *mut CGGlyph),
            NonNull::new_unchecked(pos.as_ptr() as *mut CGPoint),
            1,
            &ctx,
        );
    }
    drop(ctx);

    let pixels = if is_color {
        bgra
    } else {
        let mut gray = Vec::with_capacity((gw as usize) * (gh as usize));
        for px in bgra.as_chunks::<4>().0 {
            gray.push(px[3]);
        }
        gray
    };

    Some(RasterizedGlyph {
        width_px: gw,
        height_px: gh,
        bearing_x_px: x0 as f32,
        bearing_y_px: y0 as f32,
        advance_px,
        is_color,
        pixels,
    })
}

struct ShapedRun {
    font: CFRetained<CTFont>,
    glyphs: Vec<CGGlyph>,
    positions: Vec<CGPoint>,
}

fn rasterize_grapheme_with_face(
    base_font: &CTFont,
    synthetic_bold: bool,
    grapheme: &[char],
    font_size_pt: f32,
    scale_factor: f32,
    allow_fallback: bool,
) -> Option<RasterizedGlyph> {
    let text: String = grapheme.iter().copied().collect();
    if text.is_empty() {
        return None;
    }
    let utf16_len = text.encode_utf16().count() as CFIndex;
    if utf16_len <= 0 {
        return None;
    }

    let cf_str = CFString::from_str(&text);
    // Automatic font fallback via CTFontCreateForString (handles ASCII, CJK, and multi-codepoint Emoji).
    let initial_font = if allow_fallback {
        unsafe {
            base_font.for_string(
                &cf_str,
                CFRange {
                    location: 0,
                    length: utf16_len,
                },
            )
        }
    } else {
        CFRetained::from(base_font)
    };

    // Build CFAttributedString + CTLine so CoreText performs full GSUB/GPOS shaping (including ZWJ Emoji ligatures).
    let font_key: &CFString = unsafe { kCTFontAttributeName };
    let font_val: &CFType = initial_font.as_ref();
    let attrs: CFRetained<CFDictionary<CFString, CFType>> =
        CFDictionary::from_slices(&[font_key], &[font_val]);
    let attr_str = unsafe {
        CFAttributedString::new(None, Some(&cf_str), Some(attrs.as_opaque()))
    }?;
    let line = unsafe { CTLine::with_attributed_string(&attr_str) };

    let runs_array: CFRetained<CFArray> = unsafe { line.glyph_runs() };
    let run_count = runs_array.count();
    let mut shaped_runs: Vec<ShapedRun> = Vec::with_capacity(run_count.max(0) as usize);
    let mut any_color = false;

    for i in 0..run_count {
        let raw_ptr = unsafe { runs_array.value_at_index(i) };
        if raw_ptr.is_null() {
            continue;
        }
        let run: &CTRun = unsafe { &*(raw_ptr.cast::<CTRun>()) };
        let gcount = unsafe { run.glyph_count() };
        if gcount <= 0 {
            continue;
        }
        let count = gcount as usize;
        let range = CFRange {
            location: 0,
            length: gcount,
        };

        let mut glyphs = vec![0 as CGGlyph; count];
        let mut positions = vec![CGPoint::ZERO; count];
        unsafe {
            run.glyphs(range, NonNull::new_unchecked(glyphs.as_mut_ptr()));
            run.positions(range, NonNull::new_unchecked(positions.as_mut_ptr()));
        }

        // Extract the exact per-run font chosen by CoreText (a multi-codepoint cluster may split runs).
        let run_font: CFRetained<CTFont> = unsafe {
            let run_attrs = run.attributes();
            let raw_font = run_attrs.value(ptr::from_ref(font_key).cast::<c_void>());
            if !raw_font.is_null() {
                let cf_ty: &CFType = &*(raw_font.cast::<CFType>());
                cf_ty
                    .downcast_ref::<CTFont>()
                    .map(CFRetained::from)
                    .unwrap_or_else(|| initial_font.clone())
            } else {
                initial_font.clone()
            }
        };

        let traits = unsafe { run_font.symbolic_traits() };
        let is_color = traits.contains(CTFontSymbolicTraits::TraitColorGlyphs);
        if is_color {
            any_color = true;
        }

        shaped_runs.push(ShapedRun {
            font: run_font,
            glyphs,
            positions,
        });
    }

    if shaped_runs.is_empty() {
        return None;
    }

    rasterize_shaped_runs(
        &line,
        &shaped_runs,
        any_color,
        synthetic_bold,
        font_size_pt,
        scale_factor,
    )
}

fn rasterize_ligature_with_face(
    base_font: &CTFont,
    synthetic_bold: bool,
    grapheme: &[char],
    font_size_pt: f32,
    scale_factor: f32,
) -> Option<RasterizedGlyph> {
    if grapheme.len() < 2 {
        return None;
    }

    let mut single_gids: SmallVec<[CGGlyph; 4]> = SmallVec::with_capacity(grapheme.len());
    for &ch in grapheme {
        single_gids.push(font_glyph_for_char(base_font, ch)?);
    }

    let text: String = grapheme.iter().copied().collect();
    if text.is_empty() {
        return None;
    }
    let cf_str = CFString::from_str(&text);
    let primary_font: CFRetained<CTFont> = CFRetained::from(base_font);

    // Shape directly on the primary style face WITHOUT `CTFont::for_string` fallback.
    let font_key: &CFString = unsafe { kCTFontAttributeName };
    let font_val: &CFType = primary_font.as_ref();
    let attrs: CFRetained<CFDictionary<CFString, CFType>> =
        CFDictionary::from_slices(&[font_key], &[font_val]);
    let attr_str = unsafe {
        CFAttributedString::new(None, Some(&cf_str), Some(attrs.as_opaque()))
    }?;
    let line = unsafe { CTLine::with_attributed_string(&attr_str) };

    let runs_array: CFRetained<CFArray> = unsafe { line.glyph_runs() };
    let run_count = runs_array.count();
    let mut shaped_runs: Vec<ShapedRun> = Vec::with_capacity(run_count.max(0) as usize);
    let mut shaped_gids: Vec<CGGlyph> = Vec::with_capacity(grapheme.len());

    for i in 0..run_count {
        let raw_ptr = unsafe { runs_array.value_at_index(i) };
        if raw_ptr.is_null() {
            continue;
        }
        let run: &CTRun = unsafe { &*(raw_ptr.cast::<CTRun>()) };
        let gcount = unsafe { run.glyph_count() };
        if gcount <= 0 {
            continue;
        }

        // Verify CoreText kept every run on the primary style face (reject any font fallback).
        let run_font: CFRetained<CTFont> = unsafe {
            let run_attrs = run.attributes();
            let raw_font = run_attrs.value(ptr::from_ref(font_key).cast::<c_void>());
            if raw_font.is_null() {
                return None;
            }
            let cf_ty: &CFType = &*(raw_font.cast::<CFType>());
            cf_ty.downcast_ref::<CTFont>().map(CFRetained::from)?
        };
        if !ct_fonts_same_face(&run_font, base_font) {
            return None;
        }
        let traits = unsafe { run_font.symbolic_traits() };
        if traits.contains(CTFontSymbolicTraits::TraitColorGlyphs) {
            return None;
        }

        let count = gcount as usize;
        let range = CFRange {
            location: 0,
            length: gcount,
        };
        let mut glyphs = vec![0 as CGGlyph; count];
        let mut positions = vec![CGPoint::ZERO; count];
        unsafe {
            run.glyphs(range, NonNull::new_unchecked(glyphs.as_mut_ptr()));
            run.positions(range, NonNull::new_unchecked(positions.as_mut_ptr()));
        }
        shaped_gids.extend_from_slice(&glyphs);
        shaped_runs.push(ShapedRun {
            font: run_font,
            glyphs,
            positions,
        });
    }

    if shaped_runs.is_empty() || shaped_gids.is_empty() || shaped_gids.contains(&0) {
        return None;
    }

    let substituted = shaped_gids.len() != grapheme.len()
        || shaped_gids.as_slice() != single_gids.as_slice();
    if !substituted {
        return None;
    }

    let raster = rasterize_shaped_runs(
        &line,
        &shaped_runs,
        false,
        synthetic_bold,
        font_size_pt,
        scale_factor,
    )?;
    if raster.width_px == 0 || raster.height_px == 0 || raster.is_color {
        return None;
    }
    Some(raster)
}

fn rasterize_shaped_runs(
    line: &CTLine,
    shaped_runs: &[ShapedRun],
    any_color: bool,
    synthetic_bold: bool,
    font_size_pt: f32,
    scale_factor: f32,
) -> Option<RasterizedGlyph> {
    let line_advance_pt = unsafe {
        line.typographic_bounds(ptr::null_mut(), ptr::null_mut(), ptr::null_mut())
    } as f32;
    let advance_px = line_advance_pt.max(0.0) * scale_factor;

    // Compute union bounding rect of all shaped glyphs across all runs.
    let stroke_pt = if synthetic_bold && !any_color {
        f64::from(font_size_pt) * 0.02
    } else {
        0.0
    };

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    for run in shaped_runs {
        let n = run.glyphs.len();
        let mut rects = vec![CGRect::ZERO; n];
        unsafe {
            run.font.bounding_rects_for_glyphs(
                CTFontOrientation::Default,
                NonNull::new_unchecked(run.glyphs.as_ptr() as *mut CGGlyph),
                rects.as_mut_ptr(),
                n as CFIndex,
            );
        }
        for (rect, pos) in rects.iter().zip(run.positions.iter()) {
            if rect.size.width <= 0.0 && rect.size.height <= 0.0 {
                continue;
            }
            let rx0 = rect.origin.x + pos.x - stroke_pt * 0.5;
            let ry0 = rect.origin.y + pos.y - stroke_pt * 0.5;
            let rx1 = rx0 + rect.size.width + stroke_pt;
            let ry1 = ry0 + rect.size.height + stroke_pt;
            min_x = min_x.min(rx0);
            min_y = min_y.min(ry0);
            max_x = max_x.max(rx1);
            max_y = max_y.max(ry1);
        }
    }

    // Fallback to CTLine bounds if bounding_rects_for_glyphs returned empty for a visible glyph.
    if !min_x.is_finite() || max_x <= min_x || max_y <= min_y {
        let lb = unsafe { line.bounds_with_options(CTLineBoundsOptions::UseOpticalBounds) };
        if lb.size.width > 0.0 && lb.size.height > 0.0 {
            min_x = lb.origin.x;
            min_y = lb.origin.y;
            max_x = lb.origin.x + lb.size.width;
            max_y = lb.origin.y + lb.size.height;
        } else {
            return Some(RasterizedGlyph {
                width_px: 0,
                height_px: 0,
                bearing_x_px: 0.0,
                bearing_y_px: 0.0,
                advance_px,
                is_color: any_color,
                pixels: Vec::new(),
            });
        }
    }

    let s = f64::from(scale_factor);
    let x0 = (min_x * s).floor();
    let y0 = (min_y * s).floor();
    let x1 = (max_x * s).ceil();
    let y1 = (max_y * s).ceil();
    let gw = (x1 - x0).max(0.0) as u32;
    let gh = (y1 - y0).max(0.0) as u32;

    if gw == 0 || gh == 0 || gw > MAX_GLYPH_BITMAP_DIM || gh > MAX_GLYPH_BITMAP_DIM {
        return Some(RasterizedGlyph {
            width_px: 0,
            height_px: 0,
            bearing_x_px: x0 as f32,
            bearing_y_px: y0 as f32,
            advance_px,
            is_color: any_color,
            pixels: Vec::new(),
        });
    }

    let bytes_per_row = (gw as usize) * 4;
    let mut bgra = vec![0u8; bytes_per_row * (gh as usize)];
    let colorspace = CGColorSpace::new_device_rgb()?;
    let bitmap_info =
        CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;

    let ctx = unsafe {
        CGBitmapContextCreate(
            bgra.as_mut_ptr().cast::<c_void>(),
            gw as usize,
            gh as usize,
            8,
            bytes_per_row,
            Some(&colorspace),
            bitmap_info,
        )
    }?;

    CGContext::set_allows_antialiasing(Some(&ctx), true);
    CGContext::set_should_antialias(Some(&ctx), true);
    CGContext::set_allows_font_smoothing(Some(&ctx), true);
    CGContext::set_should_smooth_fonts(Some(&ctx), false);
    CGContext::set_rgb_fill_color(Some(&ctx), 1.0, 1.0, 1.0, 1.0);
    if stroke_pt > 0.0 {
        CGContext::set_rgb_stroke_color(Some(&ctx), 1.0, 1.0, 1.0, 1.0);
        CGContext::set_text_drawing_mode(Some(&ctx), CGTextDrawingMode::FillStroke);
        CGContext::set_line_width(Some(&ctx), stroke_pt);
    }
    CGContext::scale_ctm(Some(&ctx), s, s);

    let origin_x_pt = -x0 / s;
    let origin_y_pt = -y0 / s;
    for run in shaped_runs {
        let draw_positions: Vec<CGPoint> = run
            .positions
            .iter()
            .map(|p| CGPoint {
                x: origin_x_pt + p.x,
                y: origin_y_pt + p.y,
            })
            .collect();
        unsafe {
            run.font.draw_glyphs(
                NonNull::new_unchecked(run.glyphs.as_ptr() as *mut CGGlyph),
                NonNull::new_unchecked(draw_positions.as_ptr() as *mut CGPoint),
                run.glyphs.len(),
                &ctx,
            );
        }
    }
    drop(ctx);

    let pixels = if any_color {
        bgra
    } else {
        // White-filled antialiased bitmap has coverage in alpha channel (byte index 3 in BGRA).
        let mut gray = Vec::with_capacity((gw as usize) * (gh as usize));
        for px in bgra.as_chunks::<4>().0 {
            gray.push(px[3]);
        }
        gray
    };

    Some(RasterizedGlyph {
        width_px: gw,
        height_px: gh,
        bearing_x_px: x0 as f32,
        bearing_y_px: y0 as f32,
        advance_px,
        is_color: any_color,
        pixels,
    })
}
