//! DirectWrite font discovery, fallback chain, grapheme shaping, ClearType RGB subpixel
//! rasterization, and Direct2D color Emoji rendering into a unified auto-growing RGBA8 GPU atlas.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU32, Ordering};

use smallvec::SmallVec;
use windows::Win32::Foundation::{E_NOINTERFACE, RECT, S_OK};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_COLOR_BITMAP_GLYPH_SNAP_OPTION_DEFAULT,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1_UNIT_MODE_PIXELS, D2D1CreateFactory,
    ID2D1DeviceContext, ID2D1DeviceContext4, ID2D1Factory, ID2D1RenderTarget,
    ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_METRICS, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_GLYPH_IMAGE_FORMATS_CFF, DWRITE_GLYPH_IMAGE_FORMATS_COLR,
    DWRITE_GLYPH_IMAGE_FORMATS_JPEG, DWRITE_GLYPH_IMAGE_FORMATS_PNG,
    DWRITE_GLYPH_IMAGE_FORMATS_PREMULTIPLIED_B8G8R8A8, DWRITE_GLYPH_IMAGE_FORMATS_SVG,
    DWRITE_GLYPH_IMAGE_FORMATS_TIFF, DWRITE_GLYPH_IMAGE_FORMATS_TRUETYPE, DWRITE_GLYPH_METRICS,
    DWRITE_GLYPH_OFFSET, DWRITE_GLYPH_RUN, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PIXEL_GEOMETRY_RGB, DWRITE_READING_DIRECTION, DWRITE_READING_DIRECTION_LEFT_TO_RIGHT,
    DWRITE_RENDERING_MODE, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_SCRIPT_ANALYSIS,
    DWRITE_SHAPING_GLYPH_PROPERTIES, DWRITE_SHAPING_TEXT_PROPERTIES,
    DWRITE_TEXTURE_CLEARTYPE_3x1, DWriteCreateFactory, IDWriteFactory, IDWriteFactory2,
    IDWriteFactory4, IDWriteFont, IDWriteFont1, IDWriteFontCollection, IDWriteFontFace,
    IDWriteFontFallback, IDWriteFontFamily, IDWriteLocalizedStrings, IDWriteRenderingParams,
    IDWriteTextAnalysisSource, IDWriteTextAnalysisSource_Vtbl, IDWriteTextAnalyzer,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR};

use crate::GuiError;
use crate::win_chrome::compute_cleartype_gamma_ratios;

/// Initial RGBA8 glyph atlas dimension (`1024×1024`).
pub const INITIAL_ATLAS_SIZE: u32 = 1024;
/// Maximum RGBA8 glyph atlas dimension (`4096×4096`) when auto-growing on demand.
pub const MAX_ATLAS_SIZE: u32 = 4096;
/// Maximum single rasterized glyph / cluster bitmap dimension.
const MAX_GLYPH_DIM: u32 = 256;
/// Maximum glyphs per shaped grapheme cluster.
const MAX_CLUSTER_GLYPHS: usize = 16;
/// Padding pixels between packed glyphs to prevent linear-sampler bleed when `< 80×25` scaled.
const ATLAS_PADDING: u32 = 1;
/// Sentinel palette index indicating an uncolored COLR layer.
const DWRITE_NO_PALETTE_INDEX: u16 = 0xFFFF;

/// Fallback font families searched after the user-configured primary family.
const DEFAULT_FALLBACK_FAMILIES: &[&str] = &[
    "Cascadia Mono",
    "Cascadia Code",
    "Consolas",
    "Courier New",
    "Segoe UI Emoji",
    "Segoe UI Symbol",
    "Malgun Gothic",
    "Microsoft YaHei",
    "Yu Gothic UI",
    "Segoe UI",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FontStyleKey {
    pub bold: bool,
    pub italic: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct FontMetrics {
    pub em_size_dip: f32,
    pub dpi_scale: f32,
    pub cell_w_px: f32,
    pub cell_h_px: f32,
    pub cell_w_dip: f32,
    pub cell_h_dip: f32,
    pub ascent_px: f32,
    pub enhanced_contrast: f32,
    pub gamma_ratios: [f32; 4],
}

#[derive(Debug, Clone, Copy)]
pub struct AtlasEntry {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub bearing_x: i32,
    pub bearing_y: i32,
    pub is_color: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AtlasCacheKey {
    grapheme: SmallVec<[char; 4]>,
    bold: bool,
    italic: bool,
}

struct StyledChainFaces {
    regular: IDWriteFontFace,
    bold: IDWriteFontFace,
    italic: IDWriteFontFace,
    bold_italic: IDWriteFontFace,
}

impl StyledChainFaces {
    fn face(&self, style: FontStyleKey) -> &IDWriteFontFace {
        match (style.bold, style.italic) {
            (false, false) => &self.regular,
            (true, false) => &self.bold,
            (false, true) => &self.italic,
            (true, true) => &self.bold_italic,
        }
    }
}

struct ShapedRun {
    face: IDWriteFontFace,
    glyph_indices: SmallVec<[u16; 8]>,
    advances_dip: SmallVec<[f32; 8]>,
    offsets_dip: SmallVec<[DWRITE_GLYPH_OFFSET; 8]>,
    has_placements: bool,
}

/// Manual COM implementation of `IDWriteTextAnalysisSource` backed by an owned UTF-16 buffer for
/// `IDWriteFontFallback::MapCharacters` (avoids requiring a direct `windows-core` proc-macro dep).
#[repr(C)]
struct BufferTextAnalysisSource {
    vtbl: *const IDWriteTextAnalysisSource_Vtbl,
    ref_count: AtomicU32,
    utf16: Vec<u16>,
    locale_z: [u16; 1],
}

impl BufferTextAnalysisSource {
    fn into_interface(utf16: Vec<u16>) -> IDWriteTextAnalysisSource {
        static VTBL: IDWriteTextAnalysisSource_Vtbl = IDWriteTextAnalysisSource_Vtbl {
            base__: IUnknown_Vtbl {
                QueryInterface: BufferTextAnalysisSource::query_interface,
                AddRef: BufferTextAnalysisSource::add_ref,
                Release: BufferTextAnalysisSource::release,
            },
            GetTextAtPosition: BufferTextAnalysisSource::get_text_at_position,
            GetTextBeforePosition: BufferTextAnalysisSource::get_text_before_position,
            GetParagraphReadingDirection: BufferTextAnalysisSource::get_paragraph_reading_direction,
            GetLocaleName: BufferTextAnalysisSource::get_locale_name,
            GetNumberSubstitution: BufferTextAnalysisSource::get_number_substitution,
        };

        let boxed = Box::new(Self {
            vtbl: &VTBL,
            ref_count: AtomicU32::new(1),
            utf16,
            locale_z: [0],
        });
        unsafe { IDWriteTextAnalysisSource::from_raw(Box::into_raw(boxed) as *mut c_void) }
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        interface: *mut *mut c_void,
    ) -> HRESULT {
        if iid.is_null() || interface.is_null() {
            return E_NOINTERFACE;
        }
        let requested = unsafe { *iid };
        if requested == IUnknown::IID || requested == IDWriteTextAnalysisSource::IID {
            unsafe {
                Self::add_ref(this);
                *interface = this;
            }
            S_OK
        } else {
            unsafe {
                *interface = std::ptr::null_mut();
            }
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const Self) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const Self) };
        let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            unsafe {
                drop(Box::from_raw(this as *mut Self));
            }
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn get_text_at_position(
        this: *mut c_void,
        text_position: u32,
        text_string: *mut *mut u16,
        text_length: *mut u32,
    ) -> HRESULT {
        let obj = unsafe { &*(this as *const Self) };
        let pos = text_position as usize;
        unsafe {
            if pos >= obj.utf16.len() {
                *text_string = std::ptr::null_mut();
                *text_length = 0;
            } else {
                *text_string = obj.utf16.as_ptr().add(pos) as *mut u16;
                *text_length = (obj.utf16.len() - pos) as u32;
            }
        }
        S_OK
    }

    unsafe extern "system" fn get_text_before_position(
        this: *mut c_void,
        text_position: u32,
        text_string: *mut *mut u16,
        text_length: *mut u32,
    ) -> HRESULT {
        let obj = unsafe { &*(this as *const Self) };
        let pos = (text_position as usize).min(obj.utf16.len());
        unsafe {
            if pos == 0 {
                *text_string = std::ptr::null_mut();
                *text_length = 0;
            } else {
                *text_string = obj.utf16.as_ptr() as *mut u16;
                *text_length = pos as u32;
            }
        }
        S_OK
    }

    unsafe extern "system" fn get_paragraph_reading_direction(
        _this: *mut c_void,
    ) -> DWRITE_READING_DIRECTION {
        DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
    }

    unsafe extern "system" fn get_locale_name(
        this: *mut c_void,
        text_position: u32,
        text_length: *mut u32,
        locale_name: *mut *mut u16,
    ) -> HRESULT {
        let obj = unsafe { &*(this as *const Self) };
        let pos = (text_position as usize).min(obj.utf16.len());
        unsafe {
            *text_length = (obj.utf16.len() - pos) as u32;
            *locale_name = obj.locale_z.as_ptr() as *mut u16;
        }
        S_OK
    }

    unsafe extern "system" fn get_number_substitution(
        this: *mut c_void,
        text_position: u32,
        text_length: *mut u32,
        number_substitution: *mut *mut c_void,
    ) -> HRESULT {
        let obj = unsafe { &*(this as *const Self) };
        let pos = (text_position as usize).min(obj.utf16.len());
        unsafe {
            *text_length = (obj.utf16.len() - pos) as u32;
            *number_substitution = std::ptr::null_mut();
        }
        S_OK
    }
}

/// Converts `(x, y)` into `windows_numerics::Vector2` (which is `#[repr(C)] { X: f32, Y: f32 }`)
/// without requiring a direct `windows-numerics` crate dependency.
#[inline]
fn d2d_vec2<T>(x: f32, y: f32) -> T {
    const {
        assert!(std::mem::size_of::<T>() == std::mem::size_of::<[f32; 2]>());
        assert!(std::mem::align_of::<T>() == std::mem::align_of::<[f32; 2]>());
    }
    let pair = [x, y];
    unsafe { std::mem::transmute_copy(&pair) }
}

/// RAII wrapper ensuring `DWRITE_GLYPH_RUN::fontFace` (`ManuallyDrop<Option<IDWriteFontFace>>`)
/// always releases its COM reference on drop.
struct OwnedGlyphRun {
    raw: DWRITE_GLYPH_RUN,
}

impl OwnedGlyphRun {
    fn new(
        face: &IDWriteFontFace,
        em_size: f32,
        indices: &[u16],
        advances: &[f32],
        offsets: Option<&[DWRITE_GLYPH_OFFSET]>,
    ) -> Self {
        Self {
            raw: DWRITE_GLYPH_RUN {
                fontFace: ManuallyDrop::new(Some(face.clone())),
                fontEmSize: em_size,
                glyphCount: indices.len() as u32,
                glyphIndices: indices.as_ptr(),
                glyphAdvances: if advances.is_empty() {
                    std::ptr::null()
                } else {
                    advances.as_ptr()
                },
                glyphOffsets: offsets
                    .filter(|o| !o.is_empty())
                    .map_or(std::ptr::null(), |o| o.as_ptr()),
                isSideways: BOOL(0),
                bidiLevel: 0,
            },
        }
    }
}

impl Drop for OwnedGlyphRun {
    fn drop(&mut self) {
        unsafe {
            ManuallyDrop::drop(&mut self.raw.fontFace);
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn normalize_family_name(s: &str) -> String {
    s.chars()
        .filter(|&c| c != ' ' && c != '-' && c != '_')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn read_localized_string(strings: &IDWriteLocalizedStrings, index: u32) -> Option<String> {
    unsafe {
        let len = strings.GetStringLength(index).ok()?;
        if len == 0 || len > 512 {
            return None;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        strings.GetString(index, &mut buf).ok()?;
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

fn find_font_family(
    collection: &IDWriteFontCollection,
    requested: &str,
) -> Option<(IDWriteFontFamily, String)> {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Exact case-insensitive match via DirectWrite.
    let wide = to_wide_null(trimmed);
    let mut index: u32 = 0;
    let mut exists = BOOL(0);
    unsafe {
        if collection
            .FindFamilyName(PCWSTR(wide.as_ptr()), &mut index, &mut exists)
            .is_ok()
            && exists.as_bool()
            && let Ok(fam) = collection.GetFontFamily(index)
        {
            let canonical = family_canonical_name(&fam).unwrap_or_else(|| trimmed.to_string());
            return Some((fam, canonical));
        }
    }

    // 2. Normalized match (ignoring spaces, hyphens, underscores) so spellings like
    //    `CascadiaMono` or `Cascadia-Mono` match `Cascadia Mono`.
    let target_norm = normalize_family_name(trimmed);
    let count = unsafe { collection.GetFontFamilyCount() };
    for i in 0..count {
        let Ok(fam) = (unsafe { collection.GetFontFamily(i) }) else {
            continue;
        };
        let Ok(names) = (unsafe { fam.GetFamilyNames() }) else {
            continue;
        };
        let name_count = unsafe { names.GetCount() };
        for k in 0..name_count {
            if let Some(name) = read_localized_string(&names, k)
                && normalize_family_name(&name) == target_norm
            {
                return Some((fam, name));
            }
        }
    }

    None
}

fn family_canonical_name(family: &IDWriteFontFamily) -> Option<String> {
    let names = unsafe { family.GetFamilyNames().ok()? };
    let en_us = to_wide_null("en-us");
    let mut index: u32 = 0;
    let mut exists = BOOL(0);
    if unsafe { names.FindLocaleName(PCWSTR(en_us.as_ptr()), &mut index, &mut exists) }.is_ok()
        && exists.as_bool()
        && let Some(name) = read_localized_string(&names, index)
    {
        return Some(name);
    }
    read_localized_string(&names, 0)
}

/// Enumerates installed system monospace font families via DirectWrite
/// (`IDWriteFactory::GetSystemFontCollection` + `IDWriteFont1::IsMonospacedFont`),
/// deduplicated and sorted alphabetically, falling back to `["Consolas"]` if empty.
pub fn enumerate_monospace_fonts() -> Vec<String> {
    let mut fonts: Vec<String> = Vec::new();

    if let Ok(factory) = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) }
    {
        let mut collection_opt: Option<IDWriteFontCollection> = None;
        if unsafe { factory.GetSystemFontCollection(&mut collection_opt, false) }.is_ok()
            && let Some(collection) = collection_opt
        {
            let count = unsafe { collection.GetFontFamilyCount() };
            for i in 0..count {
                let Ok(fam) = (unsafe { collection.GetFontFamily(i) }) else {
                    continue;
                };
                if unsafe { fam.GetFontCount() } == 0 {
                    continue;
                }
                let Ok(font) = (unsafe { fam.GetFont(0) }) else {
                    continue;
                };
                let Ok(font1) = font.cast::<IDWriteFont1>() else {
                    continue;
                };
                if unsafe { font1.IsMonospacedFont().as_bool() }
                    && let Some(name) = family_canonical_name(&fam)
                {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        fonts.push(trimmed.to_string());
                    }
                }
            }
        }
    }

    fonts.sort();
    fonts.dedup();
    if fonts.is_empty() {
        fonts.push("Consolas".to_string());
    }
    fonts
}

fn load_styled_faces(family: &IDWriteFontFamily) -> Option<StyledChainFaces> {
    let load = |weight, style| -> Option<IDWriteFontFace> {
        unsafe {
            let font = family
                .GetFirstMatchingFont(weight, DWRITE_FONT_STRETCH_NORMAL, style)
                .ok()?;
            font.CreateFontFace().ok()
        }
    };
    let regular = load(DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL)?;
    let bold = load(DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_STYLE_NORMAL)
        .unwrap_or_else(|| regular.clone());
    let italic = load(DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_ITALIC)
        .unwrap_or_else(|| regular.clone());
    let bold_italic = load(DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_STYLE_ITALIC)
        .unwrap_or_else(|| bold.clone());
    Some(StyledChainFaces {
        regular,
        bold,
        italic,
        bold_italic,
    })
}

/// DirectWrite font discovery, fallback, and grapheme-cluster shaping context.
pub struct DWriteFontContext {
    factory: IDWriteFactory,
    factory2: Option<IDWriteFactory2>,
    factory4: Option<IDWriteFactory4>,
    font_collection: IDWriteFontCollection,
    font_fallback: Option<IDWriteFontFallback>,
    text_analyzer: Option<IDWriteTextAnalyzer>,
    chain: Vec<StyledChainFaces>,
    primary_family_w: Vec<u16>,
    rendering_params: IDWriteRenderingParams,
    rendering_mode: DWRITE_RENDERING_MODE,
    metrics: FontMetrics,
}

impl DWriteFontContext {
    pub fn new(primary_family: &str, font_size_pt: f32, dpi_scale: f32) -> Result<Self, GuiError> {
        let dpi_scale = if dpi_scale.is_finite() && dpi_scale > 0.1 {
            dpi_scale
        } else {
            1.0
        };
        let font_size_pt = if font_size_pt.is_finite() {
            font_size_pt.clamp(6.0, 96.0)
        } else {
            13.0
        };
        let em_size_dip = font_size_pt * (96.0 / 72.0);

        let factory: IDWriteFactory = unsafe {
            DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| GuiError::Platform(format!("DWriteCreateFactory failed: {e}")))?
        };
        let factory2 = factory.cast::<IDWriteFactory2>().ok();
        let factory4 = factory.cast::<IDWriteFactory4>().ok();
        let font_fallback = factory2
            .as_ref()
            .and_then(|f2| unsafe { f2.GetSystemFontFallback().ok() });
        let text_analyzer = unsafe { factory.CreateTextAnalyzer().ok() };

        let mut collection_opt: Option<IDWriteFontCollection> = None;
        unsafe {
            factory
                .GetSystemFontCollection(&mut collection_opt, false)
                .map_err(|e| GuiError::Platform(format!("GetSystemFontCollection failed: {e}")))?;
        }
        let font_collection = collection_opt.ok_or_else(|| {
            GuiError::Platform("GetSystemFontCollection returned null".to_string())
        })?;

        // Build primary + fallback chain without duplicates.
        let mut chain = Vec::new();
        let mut seen_norm = Vec::new();
        let mut primary_canonical = String::new();

        let mut try_push = |name: &str| {
            if let Some((fam, canonical)) = find_font_family(&font_collection, name) {
                let norm = normalize_family_name(&canonical);
                if !seen_norm.contains(&norm)
                    && let Some(styled) = load_styled_faces(&fam)
                {
                    if primary_canonical.is_empty() {
                        primary_canonical = canonical;
                    }
                    seen_norm.push(norm);
                    chain.push(styled);
                }
            }
        };

        try_push(primary_family);
        for &fallback in DEFAULT_FALLBACK_FAMILIES {
            try_push(fallback);
        }

        // Last resort: pick the first installed system font family.
        if chain.is_empty() {
            let count = unsafe { font_collection.GetFontFamilyCount() };
            for i in 0..count {
                if let Ok(fam) = unsafe { font_collection.GetFontFamily(i) }
                    && let Some(styled) = load_styled_faces(&fam)
                {
                    primary_canonical =
                        family_canonical_name(&fam).unwrap_or_else(|| "Consolas".to_string());
                    chain.push(styled);
                    break;
                }
            }
        }

        if chain.is_empty() {
            return Err(GuiError::Platform(
                "No usable DirectWrite system font found".to_string(),
            ));
        }

        // Query system ClearType rendering params, then create linear params for atlas rasterization
        // (gamma + enhanced contrast are applied in HLSL for accurate dual-source blending).
        let (sys_gamma, sys_contrast, sys_ct_level, sys_geom, sys_mode) =
            match unsafe { factory.CreateRenderingParams() } {
                Ok(rp) => unsafe {
                    (
                        rp.GetGamma(),
                        rp.GetEnhancedContrast(),
                        rp.GetClearTypeLevel(),
                        rp.GetPixelGeometry(),
                        rp.GetRenderingMode(),
                    )
                },
                Err(_) => (
                    1.8,
                    0.5,
                    1.0,
                    DWRITE_PIXEL_GEOMETRY_RGB,
                    DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                ),
            };

        let rendering_mode = if matches!(sys_mode.0, 3..=6) {
            sys_mode
        } else {
            DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC
        };

        let rendering_params = unsafe {
            factory
                .CreateCustomRenderingParams(
                    1.0,
                    0.0,
                    sys_ct_level.clamp(0.0, 1.0),
                    sys_geom,
                    rendering_mode,
                )
                .map_err(|e| {
                    GuiError::Platform(format!("CreateCustomRenderingParams failed: {e}"))
                })?
        };

        let metrics = compute_font_metrics(
            &chain[0].regular,
            em_size_dip,
            dpi_scale,
            sys_contrast.clamp(0.0, 2.0),
            compute_cleartype_gamma_ratios(sys_gamma),
        );

        Ok(Self {
            factory,
            factory2,
            factory4,
            font_collection,
            font_fallback,
            text_analyzer,
            chain,
            primary_family_w: to_wide_null(&primary_canonical),
            rendering_params,
            rendering_mode,
            metrics,
        })
    }

    pub fn metrics(&self) -> FontMetrics {
        self.metrics
    }

    pub fn factory(&self) -> &IDWriteFactory {
        &self.factory
    }

    pub fn factory2(&self) -> Option<&IDWriteFactory2> {
        self.factory2.as_ref()
    }

    pub fn factory4(&self) -> Option<&IDWriteFactory4> {
        self.factory4.as_ref()
    }

    pub fn rendering_params(&self) -> &IDWriteRenderingParams {
        &self.rendering_params
    }

    pub fn rendering_mode(&self) -> DWRITE_RENDERING_MODE {
        self.rendering_mode
    }

    /// Resolves and shapes a single codepoint or multi-codepoint grapheme cluster (CJK, combining
    /// marks, Emoji ZWJ sequences) using the configured chain and DirectWrite system fallback.
    fn shape_grapheme(&self, grapheme: &[char], style: FontStyleKey) -> Option<ShapedRun> {
        if grapheme.is_empty() {
            return None;
        }

        // Fast path: single non-emoji-selector codepoint.
        if grapheme.len() == 1 {
            let cp = grapheme[0] as u32;
            let prefer_emoji = is_default_emoji_presentation(cp);
            if !prefer_emoji {
                for entry in &self.chain {
                    let face = entry.face(style);
                    if let Some(glyph_idx) = lookup_single_glyph(face, cp) {
                        let mut indices = SmallVec::new();
                        indices.push(glyph_idx);
                        return Some(ShapedRun {
                            face: face.clone(),
                            glyph_indices: indices,
                            advances_dip: SmallVec::new(),
                            offsets_dip: SmallVec::new(),
                            has_placements: false,
                        });
                    }
                }
            }

            // System fallback via IDWriteFontFallback::MapCharacters (also handles emoji fonts).
            if let Some(face) = self.map_fallback_face(grapheme, style)
                && let Some(glyph_idx) = lookup_single_glyph(&face, cp)
            {
                let mut indices = SmallVec::new();
                indices.push(glyph_idx);
                return Some(ShapedRun {
                    face,
                    glyph_indices: indices,
                    advances_dip: SmallVec::new(),
                    offsets_dip: SmallVec::new(),
                    has_placements: false,
                });
            }

            // If emoji preference failed fallback, still try configured chain.
            if prefer_emoji {
                for entry in &self.chain {
                    let face = entry.face(style);
                    if let Some(glyph_idx) = lookup_single_glyph(face, cp) {
                        let mut indices = SmallVec::new();
                        indices.push(glyph_idx);
                        return Some(ShapedRun {
                            face: face.clone(),
                            glyph_indices: indices,
                            advances_dip: SmallVec::new(),
                            offsets_dip: SmallVec::new(),
                            has_placements: false,
                        });
                    }
                }
            }

            return None;
        }

        // Multi-codepoint grapheme cluster (combining marks, VS16/VS15, ZWJ Emoji):
        // Try system fallback first when VS16 or ZWJ/emoji is present, else try chain first.
        let has_emoji_hint = grapheme.iter().any(|&c| {
            let cp = c as u32;
            cp == 0xFE0F || cp == 0x200D || is_default_emoji_presentation(cp)
        });

        let mut utf16 = SmallVec::<[u16; 16]>::new();
        for &ch in grapheme {
            let mut tmp = [0u16; 2];
            utf16.extend_from_slice(ch.encode_utf16(&mut tmp));
        }

        if has_emoji_hint
            && let Some(face) = self.map_fallback_face(grapheme, style)
            && let Some(shaped) = self.shape_cluster_on_face(&face, &utf16)
        {
            return Some(shaped);
        }

        for entry in &self.chain {
            let face = entry.face(style);
            if let Some(shaped) = self.shape_cluster_on_face(face, &utf16) {
                return Some(shaped);
            }
        }

        if !has_emoji_hint
            && let Some(face) = self.map_fallback_face(grapheme, style)
            && let Some(shaped) = self.shape_cluster_on_face(&face, &utf16)
        {
            return Some(shaped);
        }

        // Graceful degradation: render base character if full cluster shaping fails.
        self.shape_grapheme(&grapheme[..1], style)
    }

    fn map_fallback_face(
        &self,
        grapheme: &[char],
        style: FontStyleKey,
    ) -> Option<IDWriteFontFace> {
        let fallback = self.font_fallback.as_ref()?;
        let mut utf16 = Vec::with_capacity(grapheme.len() * 2);
        for &ch in grapheme {
            let mut tmp = [0u16; 2];
            utf16.extend_from_slice(ch.encode_utf16(&mut tmp));
        }
        if utf16.is_empty() {
            return None;
        }

        let text_len = utf16.len() as u32;
        let source = BufferTextAnalysisSource::into_interface(utf16);

        let weight = if style.bold {
            DWRITE_FONT_WEIGHT_BOLD
        } else {
            DWRITE_FONT_WEIGHT_NORMAL
        };
        let dw_style = if style.italic {
            DWRITE_FONT_STYLE_ITALIC
        } else {
            DWRITE_FONT_STYLE_NORMAL
        };

        let mut mapped_len: u32 = 0;
        let mut mapped_font: Option<IDWriteFont> = None;
        let mut scale: f32 = 1.0;

        unsafe {
            fallback
                .MapCharacters(
                    &source,
                    0,
                    text_len,
                    &self.font_collection,
                    PCWSTR(self.primary_family_w.as_ptr()),
                    weight,
                    dw_style,
                    DWRITE_FONT_STRETCH_NORMAL,
                    &mut mapped_len,
                    &mut mapped_font,
                    &mut scale,
                )
                .ok()?;
            mapped_font?.CreateFontFace().ok()
        }
    }

    fn shape_cluster_on_face(&self, face: &IDWriteFontFace, utf16: &[u16]) -> Option<ShapedRun> {
        let analyzer = self.text_analyzer.as_ref()?;
        if utf16.is_empty() || utf16.len() > MAX_CLUSTER_GLYPHS * 2 {
            return None;
        }

        let mut text_z = Vec::with_capacity(utf16.len() + 1);
        text_z.extend_from_slice(utf16);
        text_z.push(0);

        let text_len = utf16.len() as u32;
        let max_glyphs = MAX_CLUSTER_GLYPHS as u32;
        let script = DWRITE_SCRIPT_ANALYSIS::default();
        let mut cluster_map = vec![0u16; utf16.len()];
        let mut text_props = vec![DWRITE_SHAPING_TEXT_PROPERTIES::default(); utf16.len()];
        let mut glyph_indices = vec![0u16; MAX_CLUSTER_GLYPHS];
        let mut glyph_props = vec![DWRITE_SHAPING_GLYPH_PROPERTIES::default(); MAX_CLUSTER_GLYPHS];
        let mut actual_glyph_count: u32 = 0;

        unsafe {
            analyzer
                .GetGlyphs(
                    PCWSTR(text_z.as_ptr()),
                    text_len,
                    face,
                    false,
                    false,
                    &script,
                    PCWSTR::null(),
                    None,
                    None,
                    None,
                    0,
                    max_glyphs,
                    cluster_map.as_mut_ptr(),
                    text_props.as_mut_ptr(),
                    glyph_indices.as_mut_ptr(),
                    glyph_props.as_mut_ptr(),
                    &mut actual_glyph_count,
                )
                .ok()?;
        }

        let count = actual_glyph_count as usize;
        if count == 0 || count > MAX_CLUSTER_GLYPHS {
            return None;
        }
        // Reject faces that produced `.notdef` (glyph index 0).
        if glyph_indices[..count].contains(&0) {
            return None;
        }

        let mut advances = vec![0.0f32; count];
        let mut offsets = vec![DWRITE_GLYPH_OFFSET::default(); count];
        let has_placements = unsafe {
            analyzer
                .GetGlyphPlacements(
                    PCWSTR(text_z.as_ptr()),
                    cluster_map.as_ptr(),
                    text_props.as_mut_ptr(),
                    text_len,
                    glyph_indices.as_ptr(),
                    glyph_props.as_ptr(),
                    actual_glyph_count,
                    face,
                    self.metrics.em_size_dip,
                    false,
                    false,
                    &script,
                    PCWSTR::null(),
                    None,
                    None,
                    0,
                    advances.as_mut_ptr(),
                    offsets.as_mut_ptr(),
                )
                .is_ok()
        };

        Some(ShapedRun {
            face: face.clone(),
            glyph_indices: SmallVec::from_slice(&glyph_indices[..count]),
            advances_dip: if has_placements {
                SmallVec::from_slice(&advances)
            } else {
                SmallVec::new()
            },
            offsets_dip: if has_placements {
                SmallVec::from_slice(&offsets)
            } else {
                SmallVec::new()
            },
            has_placements,
        })
    }
}

fn lookup_single_glyph(face: &IDWriteFontFace, codepoint: u32) -> Option<u16> {
    let mut glyph_index: u16 = 0;
    unsafe {
        face.GetGlyphIndices(&codepoint, 1, &mut glyph_index).ok()?;
    }
    if glyph_index == 0 {
        None
    } else {
        Some(glyph_index)
    }
}

fn compute_font_metrics(
    face: &IDWriteFontFace,
    em_size_dip: f32,
    dpi_scale: f32,
    enhanced_contrast: f32,
    gamma_ratios: [f32; 4],
) -> FontMetrics {
    let mut fm = DWRITE_FONT_METRICS::default();
    unsafe {
        face.GetMetrics(&mut fm);
    }
    let upem = f32::from(fm.designUnitsPerEm.max(1));
    let em_px = em_size_dip * dpi_scale;

    let ascent_px = (em_px * f32::from(fm.ascent) / upem).round().max(1.0);
    let descent_px = em_px * f32::from(fm.descent) / upem;
    let line_gap_px = em_px * f32::from(fm.lineGap.max(0)) / upem;
    let cell_h_px = (em_px * f32::from(fm.ascent) / upem + descent_px + line_gap_px)
        .ceil()
        .max(8.0);

    let mut cell_w_px = (em_px * 0.6).ceil().max(4.0);
    if let Some(zero_gid) = lookup_single_glyph(face, '0' as u32) {
        let mut gm = DWRITE_GLYPH_METRICS::default();
        if unsafe { face.GetDesignGlyphMetrics(&zero_gid, 1, &mut gm, false) }.is_ok()
            && gm.advanceWidth > 0
        {
            cell_w_px = (em_px * (gm.advanceWidth as f32) / upem).ceil().max(4.0);
        }
    }

    FontMetrics {
        em_size_dip,
        dpi_scale,
        cell_w_px,
        cell_h_px,
        cell_w_dip: cell_w_px / dpi_scale,
        cell_h_dip: cell_h_px / dpi_scale,
        ascent_px,
        enhanced_contrast,
        gamma_ratios,
    }
}

fn is_default_emoji_presentation(cp: u32) -> bool {
    matches!(
        cp,
        0x231A..=0x231B
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F1E6..=0x1F1FF
            | 0x1F201
            | 0x1F21A
            | 0x1F22F
            | 0x1F232..=0x1F236
            | 0x1F238..=0x1F23A
            | 0x1F250..=0x1F251
            | 0x1F300..=0x1FAFF
    )
}

/// Snapshot of `AtlasPacker` cursor state used to roll back a region allocation if Direct2D
/// color-glyph rasterization fails and falls back to ClearType.
#[derive(Clone, Copy)]
struct PackerCheckpoint {
    cursor_x: u32,
    cursor_y: u32,
    shelf_h: u32,
}

/// Simple shelf packer for the RGBA8 glyph atlas with dynamic doubling growth.
struct AtlasPacker {
    size: u32,
    cursor_x: u32,
    cursor_y: u32,
    shelf_h: u32,
}

impl AtlasPacker {
    fn new(size: u32) -> Self {
        Self {
            size,
            cursor_x: ATLAS_PADDING,
            cursor_y: ATLAS_PADDING,
            shelf_h: 0,
        }
    }

    fn checkpoint(&self) -> PackerCheckpoint {
        PackerCheckpoint {
            cursor_x: self.cursor_x,
            cursor_y: self.cursor_y,
            shelf_h: self.shelf_h,
        }
    }

    fn restore(&mut self, cp: PackerCheckpoint) {
        self.cursor_x = cp.cursor_x;
        self.cursor_y = cp.cursor_y;
        self.shelf_h = cp.shelf_h;
    }

    fn can_alloc(&self, w: u32, h: u32) -> bool {
        if w == 0 || h == 0 || w + ATLAS_PADDING * 2 > self.size || h + ATLAS_PADDING * 2 > self.size
        {
            return false;
        }
        let mut cx = self.cursor_x;
        let mut cy = self.cursor_y;
        if cx + w + ATLAS_PADDING > self.size {
            cx = ATLAS_PADDING;
            cy = cy.saturating_add(self.shelf_h).saturating_add(ATLAS_PADDING);
        }
        cx + w + ATLAS_PADDING <= self.size && cy + h + ATLAS_PADDING <= self.size
    }

    fn alloc(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w == 0 || h == 0 || w + ATLAS_PADDING * 2 > self.size || h + ATLAS_PADDING * 2 > self.size
        {
            return None;
        }
        if self.cursor_x + w + ATLAS_PADDING > self.size {
            self.cursor_x = ATLAS_PADDING;
            self.cursor_y = self
                .cursor_y
                .saturating_add(self.shelf_h)
                .saturating_add(ATLAS_PADDING);
            self.shelf_h = 0;
        }
        if self.cursor_y + h + ATLAS_PADDING > self.size {
            return None;
        }
        let pos = (self.cursor_x, self.cursor_y);
        self.cursor_x += w + ATLAS_PADDING;
        self.shelf_h = self.shelf_h.max(h);
        Some(pos)
    }

    fn grow(&mut self, new_size: u32) {
        debug_assert!(new_size > self.size);
        self.size = new_size;
    }

    fn reset(&mut self) {
        self.cursor_x = ATLAS_PADDING;
        self.cursor_y = ATLAS_PADDING;
        self.shelf_h = 0;
    }
}

struct AtlasGpuResources {
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    d2d_rt: Option<ID2D1RenderTarget>,
    d2d_dc: Option<ID2D1DeviceContext>,
    d2d_dc4: Option<ID2D1DeviceContext4>,
    d2d_brush: Option<ID2D1SolidColorBrush>,
}

/// Unified GPU RGBA8 glyph atlas holding both DirectWrite ClearType RGB subpixel masks and
/// Direct2D premultiplied RGBA color Emoji bitmaps (`1024×1024` -> auto-grow up to `4096×4096`).
pub struct GlyphAtlas {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    d2d_factory: Option<ID2D1Factory>,
    gpu: AtlasGpuResources,
    packer: AtlasPacker,
    cache: HashMap<AtlasCacheKey, AtlasEntry>,
    ct_buf: Vec<u8>,
    rgba_buf: Vec<u8>,
    generation: u64,
}

impl GlyphAtlas {
    pub fn new(
        device: ID3D11Device,
        ctx: ID3D11DeviceContext,
        font: &DWriteFontContext,
    ) -> Result<Self, GuiError> {
        let d2d_factory: Option<ID2D1Factory> =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok() };
        let gpu = create_atlas_gpu(
            &device,
            INITIAL_ATLAS_SIZE,
            d2d_factory.as_ref(),
            font.rendering_params(),
            font.metrics().dpi_scale,
        )?;

        Ok(Self {
            device,
            ctx,
            d2d_factory,
            gpu,
            packer: AtlasPacker::new(INITIAL_ATLAS_SIZE),
            cache: HashMap::with_capacity(512),
            ct_buf: vec![0u8; (MAX_GLYPH_DIM * MAX_GLYPH_DIM * 3) as usize],
            rgba_buf: vec![0u8; (MAX_GLYPH_DIM * MAX_GLYPH_DIM * 4) as usize],
            generation: 0,
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn size(&self) -> u32 {
        self.packer.size
    }

    pub fn srv(&self) -> &ID3D11ShaderResourceView {
        &self.gpu.srv
    }

    pub fn clear(&mut self, font: &DWriteFontContext) -> Result<(), GuiError> {
        let gpu = create_atlas_gpu(
            &self.device,
            self.packer.size,
            self.d2d_factory.as_ref(),
            font.rendering_params(),
            font.metrics().dpi_scale,
        )?;
        self.gpu = gpu;
        self.cache.clear();
        self.packer.reset();
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    /// Read-only lookup of an already-rasterized glyph entry (never invokes Direct2D or mutates
    /// GPU resources, so it is safe to call while D3D11 render targets are bound).
    pub fn get_cached(
        &self,
        grapheme: &[char],
        bold: bool,
        italic: bool,
    ) -> Option<AtlasEntry> {
        if grapheme.is_empty() {
            return None;
        }
        let key = AtlasCacheKey {
            grapheme: SmallVec::from_slice(grapheme),
            bold,
            italic,
        };
        self.cache.get(&key).copied()
    }

    pub fn get_or_rasterize(
        &mut self,
        font: &DWriteFontContext,
        grapheme: &[char],
        bold: bool,
        italic: bool,
    ) -> Option<AtlasEntry> {
        if grapheme.is_empty() {
            return None;
        }
        let key = AtlasCacheKey {
            grapheme: SmallVec::from_slice(grapheme),
            bold,
            italic,
        };
        if let Some(&entry) = self.cache.get(&key) {
            return Some(entry);
        }

        let style = FontStyleKey { bold, italic };
        let shaped = font.shape_grapheme(grapheme, style)?;

        let entry = self
            .rasterize_color(font, &shaped)
            .or_else(|| self.rasterize_cleartype(font, &shaped))?;

        self.cache.insert(key, entry);
        Some(entry)
    }

    fn prepare_allocation_space(&mut self, w: u32, h: u32, font: &DWriteFontContext) -> bool {
        if self.packer.can_alloc(w, h) {
            return true;
        }

        // Grow texture up to MAX_ATLAS_SIZE (1024 -> 2048 -> 4096), preserving existing glyphs.
        while self.packer.size < MAX_ATLAS_SIZE {
            let old_size = self.packer.size;
            let new_size = (old_size * 2).min(MAX_ATLAS_SIZE);
            if !self.grow_texture(old_size, new_size, font) {
                break;
            }
            if self.packer.can_alloc(w, h) {
                return true;
            }
        }

        // Atlas reached 4096×4096 and filled up: bump generation and allocate a fresh texture so
        // callers rebuild the current frame's glyph UV instances cleanly.
        if let Err(err) = self.clear(font) {
            tracing::warn!(error = %err, "failed to recreate full D3D11 glyph atlas");
            return false;
        }
        self.packer.can_alloc(w, h)
    }

    fn allocate_region(&mut self, w: u32, h: u32, font: &DWriteFontContext) -> Option<(u32, u32)> {
        if !self.prepare_allocation_space(w, h, font) {
            return None;
        }
        self.packer.alloc(w, h)
    }

    fn grow_texture(&mut self, old_size: u32, new_size: u32, font: &DWriteFontContext) -> bool {
        let Ok(new_gpu) = create_atlas_gpu(
            &self.device,
            new_size,
            self.d2d_factory.as_ref(),
            font.rendering_params(),
            font.metrics().dpi_scale,
        ) else {
            return false;
        };

        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: old_size,
            bottom: old_size,
            back: 1,
        };
        unsafe {
            self.ctx.CopySubresourceRegion(
                &new_gpu.texture,
                0,
                0,
                0,
                0,
                &self.gpu.texture,
                0,
                Some(&src_box),
            );
        }
        self.gpu = new_gpu;
        self.packer.grow(new_size);
        tracing::debug!(old_size, new_size, "grew Windows D3D11 glyph atlas");
        true
    }

    /// Rasterizes a monochrome / ClearType glyph or multi-glyph cluster via
    /// `IDWriteGlyphRunAnalysis` (`DWRITE_TEXTURE_CLEARTYPE_3x1`) and uploads to the RGBA8 atlas.
    fn rasterize_cleartype(
        &mut self,
        font: &DWriteFontContext,
        shaped: &ShapedRun,
    ) -> Option<AtlasEntry> {
        let metrics = font.metrics();
        let zero_advances = vec![0.0f32; shaped.glyph_indices.len()];
        let advances_slice: &[f32] = if shaped.has_placements {
            &shaped.advances_dip
        } else {
            &zero_advances
        };
        let offsets_opt = if shaped.has_placements {
            Some(shaped.offsets_dip.as_slice())
        } else {
            None
        };

        let run = OwnedGlyphRun::new(
            &shaped.face,
            metrics.em_size_dip,
            &shaped.glyph_indices,
            advances_slice,
            offsets_opt,
        );

        let analysis = unsafe {
            font.factory()
                .CreateGlyphRunAnalysis(
                    &run.raw,
                    metrics.dpi_scale,
                    None,
                    font.rendering_mode(),
                    DWRITE_MEASURING_MODE_NATURAL,
                    0.0,
                    0.0,
                )
                .ok()?
        };

        let bounds: RECT = unsafe {
            analysis
                .GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1)
                .ok()?
        };
        let gw = bounds.right - bounds.left;
        let gh = bounds.bottom - bounds.top;
        if gw <= 0 || gh <= 0 {
            return Some(AtlasEntry {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
                bearing_x: bounds.left,
                bearing_y: bounds.top,
                is_color: false,
            });
        }

        let w = gw as u32;
        let h = gh as u32;
        if w > MAX_GLYPH_DIM || h > MAX_GLYPH_DIM {
            return None;
        }

        let ct_len = (w * h * 3) as usize;
        unsafe {
            analysis
                .CreateAlphaTexture(
                    DWRITE_TEXTURE_CLEARTYPE_3x1,
                    &bounds,
                    &mut self.ct_buf[..ct_len],
                )
                .ok()?;
        }

        let rgba_pitch = w * 4;
        for row in 0..h as usize {
            for col in 0..w as usize {
                let src = (row * w as usize + col) * 3;
                let dst = row * rgba_pitch as usize + col * 4;
                self.rgba_buf[dst] = self.ct_buf[src];
                self.rgba_buf[dst + 1] = self.ct_buf[src + 1];
                self.rgba_buf[dst + 2] = self.ct_buf[src + 2];
                self.rgba_buf[dst + 3] = 0xFF;
            }
        }

        let (ax, ay) = self.allocate_region(w, h, font)?;
        let dst_box = D3D11_BOX {
            left: ax,
            top: ay,
            front: 0,
            right: ax + w,
            bottom: ay + h,
            back: 1,
        };
        unsafe {
            self.ctx.UpdateSubresource(
                &self.gpu.texture,
                0,
                Some(&dst_box),
                self.rgba_buf.as_ptr() as *const c_void,
                rgba_pitch,
                0,
            );
        }

        Some(AtlasEntry {
            x: ax,
            y: ay,
            w,
            h,
            bearing_x: bounds.left,
            bearing_y: bounds.top,
            is_color: false,
        })
    }

    /// Rasterizes a color Emoji glyph run (COLR/CPAL, SVG, PNG/JPEG/TIFF) directly into the
    /// RGBA8 atlas texture via Direct2D (`ID2D1RenderTarget` + `ID2D1DeviceContext4`).
    fn rasterize_color(
        &mut self,
        font: &DWriteFontContext,
        shaped: &ShapedRun,
    ) -> Option<AtlasEntry> {
        let factory4 = font.factory4()?;
        if self.gpu.d2d_rt.is_none() || self.gpu.d2d_dc.is_none() || self.gpu.d2d_brush.is_none() {
            return None;
        }

        let metrics = font.metrics();
        let em_px = metrics.em_size_dip * metrics.dpi_scale;
        let advances_px: SmallVec<[f32; 8]> = if shaped.has_placements {
            shaped
                .advances_dip
                .iter()
                .map(|&a| a * metrics.dpi_scale)
                .collect()
        } else {
            smallvec::smallvec![0.0; shaped.glyph_indices.len()]
        };
        let offsets_px: SmallVec<[DWRITE_GLYPH_OFFSET; 8]> = if shaped.has_placements {
            shaped
                .offsets_dip
                .iter()
                .map(|o| DWRITE_GLYPH_OFFSET {
                    advanceOffset: o.advanceOffset * metrics.dpi_scale,
                    ascenderOffset: o.ascenderOffset * metrics.dpi_scale,
                })
                .collect()
        } else {
            SmallVec::new()
        };

        let run = OwnedGlyphRun::new(
            &shaped.face,
            em_px,
            &shaped.glyph_indices,
            &advances_px,
            if shaped.has_placements {
                Some(&offsets_px)
            } else {
                None
            },
        );

        let all_formats = DWRITE_GLYPH_IMAGE_FORMATS_TRUETYPE
            | DWRITE_GLYPH_IMAGE_FORMATS_CFF
            | DWRITE_GLYPH_IMAGE_FORMATS_COLR
            | DWRITE_GLYPH_IMAGE_FORMATS_SVG
            | DWRITE_GLYPH_IMAGE_FORMATS_PNG
            | DWRITE_GLYPH_IMAGE_FORMATS_JPEG
            | DWRITE_GLYPH_IMAGE_FORMATS_TIFF
            | DWRITE_GLYPH_IMAGE_FORMATS_PREMULTIPLIED_B8G8R8A8;

        // Pass 1: union layer world bounds (also returns Err(DWRITE_E_NOCOLOR) for non-color glyphs).
        let mut fbounds = D2D_RECT_F {
            left: f32::MAX,
            top: f32::MAX,
            right: f32::MIN,
            bottom: f32::MIN,
        };
        {
            let dc = self.gpu.d2d_dc.as_ref()?;
            let enum1 = unsafe {
                factory4
                    .TranslateColorGlyphRun(
                        d2d_vec2(0.0, 0.0),
                        &run.raw,
                        None,
                        all_formats,
                        DWRITE_MEASURING_MODE_NATURAL,
                        None,
                        0,
                    )
                    .ok()?
            };
            loop {
                let has_run = unsafe { enum1.MoveNext().ok()? };
                if !has_run.as_bool() {
                    break;
                }
                let Ok(cr_ptr) = (unsafe { enum1.GetCurrentRun() }) else {
                    continue;
                };
                if cr_ptr.is_null() {
                    continue;
                }
                let cr = unsafe { &*cr_ptr };
                let base = &cr.Base;
                let origin = d2d_vec2(base.baselineOriginX, base.baselineOriginY);
                if let Ok(lb) = unsafe {
                    dc.GetGlyphRunWorldBounds(origin, &base.glyphRun, cr.measuringMode)
                } && lb.right > lb.left
                    && lb.bottom > lb.top
                {
                    fbounds.left = fbounds.left.min(lb.left);
                    fbounds.top = fbounds.top.min(lb.top);
                    fbounds.right = fbounds.right.max(lb.right);
                    fbounds.bottom = fbounds.bottom.max(lb.bottom);
                }
            }
        }

        if fbounds.right <= fbounds.left || fbounds.bottom <= fbounds.top {
            return None;
        }

        let left = fbounds.left.floor() as i32;
        let top = fbounds.top.floor() as i32;
        let right = fbounds.right.ceil() as i32;
        let bottom = fbounds.bottom.ceil() as i32;
        let gw = right - left;
        let gh = bottom - top;
        if gw <= 0 || gh <= 0 {
            return None;
        }
        let w = gw as u32;
        let h = gh as u32;
        if w > MAX_GLYPH_DIM || h > MAX_GLYPH_DIM {
            return None;
        }

        // Acquire the second color-glyph enumerator BEFORE touching the atlas so any failure
        // falls back to ClearType without wasting an atlas slot or triggering atlas growth.
        let draw_enum = unsafe {
            factory4
                .TranslateColorGlyphRun(
                    d2d_vec2(0.0, 0.0),
                    &run.raw,
                    None,
                    all_formats,
                    DWRITE_MEASURING_MODE_NATURAL,
                    None,
                    0,
                )
                .ok()?
        };

        if !self.prepare_allocation_space(w, h, font) {
            return None;
        }

        // Verify D2D objects are still available after any texture grow/recreate BEFORE consuming
        // space in the shelf packer.
        if self.gpu.d2d_rt.is_none() || self.gpu.d2d_brush.is_none() {
            return None;
        }

        let checkpoint = self.packer.checkpoint();
        let (ax, ay) = self.packer.alloc(w, h)?;

        let rt = self.gpu.d2d_rt.as_ref()?;
        let brush = self.gpu.d2d_brush.as_ref()?;
        let dc4 = self.gpu.d2d_dc4.as_ref();

        let clip = D2D_RECT_F {
            left: ax as f32,
            top: ay as f32,
            right: (ax + w) as f32,
            bottom: (ay + h) as f32,
        };
        let transparent = D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        };

        let base_x = ax as f32 - left as f32;
        let base_y = ay as f32 - top as f32;
        let mut drew_any = false;

        let end_res = unsafe {
            rt.BeginDraw();
            rt.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
            rt.Clear(Some(&transparent));

            let bitmap_mask = DWRITE_GLYPH_IMAGE_FORMATS_PNG
                | DWRITE_GLYPH_IMAGE_FORMATS_JPEG
                | DWRITE_GLYPH_IMAGE_FORMATS_TIFF
                | DWRITE_GLYPH_IMAGE_FORMATS_PREMULTIPLIED_B8G8R8A8;

            while draw_enum.MoveNext().map(|b| b.as_bool()).unwrap_or(false) {
                let Ok(cr_ptr) = draw_enum.GetCurrentRun() else {
                    continue;
                };
                if cr_ptr.is_null() {
                    continue;
                }
                let cr = &*cr_ptr;
                let base = &cr.Base;
                let layer_origin =
                    d2d_vec2(base_x + base.baselineOriginX, base_y + base.baselineOriginY);

                let is_bitmap = (cr.glyphImageFormat.0 & bitmap_mask.0) != 0;
                if is_bitmap && let Some(dc4) = dc4 {
                    dc4.DrawColorBitmapGlyphRun(
                        cr.glyphImageFormat,
                        layer_origin,
                        &base.glyphRun,
                        cr.measuringMode,
                        D2D1_COLOR_BITMAP_GLYPH_SNAP_OPTION_DEFAULT,
                    );
                    drew_any = true;
                } else if !is_bitmap {
                    let color = if base.paletteIndex == DWRITE_NO_PALETTE_INDEX {
                        D2D1_COLOR_F {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: 1.0,
                        }
                    } else {
                        D2D1_COLOR_F {
                            r: base.runColor.r,
                            g: base.runColor.g,
                            b: base.runColor.b,
                            a: base.runColor.a,
                        }
                    };
                    brush.SetColor(&color);
                    rt.DrawGlyphRun(layer_origin, &base.glyphRun, brush, cr.measuringMode);
                    drew_any = true;
                }
            }

            rt.PopAxisAlignedClip();
            rt.EndDraw(None, None)
        };

        if end_res.is_err() || !drew_any {
            self.packer.restore(checkpoint);
            return None;
        }

        Some(AtlasEntry {
            x: ax,
            y: ay,
            w,
            h,
            bearing_x: left,
            bearing_y: top,
            is_color: true,
        })
    }
}

fn create_atlas_gpu(
    device: &ID3D11Device,
    size: u32,
    d2d_factory: Option<&ID2D1Factory>,
    rendering_params: &IDWriteRenderingParams,
    dpi_scale: f32,
) -> Result<AtlasGpuResources, GuiError> {
    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: size,
        Height: size,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let mut tex_opt: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut tex_opt))
            .map_err(|e| GuiError::Platform(format!("CreateTexture2D atlas failed: {e}")))?;
    }
    let texture = tex_opt.ok_or_else(|| {
        GuiError::Platform("CreateTexture2D atlas returned null".to_string())
    })?;

    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    unsafe {
        device
            .CreateShaderResourceView(&texture, None, Some(&mut srv_opt))
            .map_err(|e| GuiError::Platform(format!("CreateShaderResourceView atlas failed: {e}")))?;
    }
    let srv = srv_opt.ok_or_else(|| {
        GuiError::Platform("CreateShaderResourceView atlas returned null".to_string())
    })?;

    let mut d2d_rt = None;
    let mut d2d_dc = None;
    let mut d2d_dc4 = None;
    let mut d2d_brush = None;

    if let Some(factory) = d2d_factory
        && let Ok(surface) = texture.cast::<IDXGISurface>()
    {
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_R8G8B8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        if let Ok(rt) = unsafe { factory.CreateDxgiSurfaceRenderTarget(&surface, &props) } {
            unsafe {
                rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                rt.SetTextRenderingParams(rendering_params);
                let dpi = 96.0 * dpi_scale;
                rt.SetDpi(dpi, dpi);
            }
            if let Ok(dc) = rt.cast::<ID2D1DeviceContext>() {
                unsafe {
                    dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
                }
                d2d_dc4 = dc.cast::<ID2D1DeviceContext4>().ok();
                d2d_dc = Some(dc);
            }
            let white = D2D1_COLOR_F {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            };
            d2d_brush = unsafe { rt.CreateSolidColorBrush(&white, None).ok() };
            d2d_rt = Some(rt);
        }
    }

    Ok(AtlasGpuResources {
        texture,
        srv,
        d2d_rt,
        d2d_dc,
        d2d_dc4,
        d2d_brush,
    })
}
