//! DirectWrite font discovery, fallback chain, grapheme shaping, ClearType RGB subpixel
//! rasterization, procedural monochrome mask caching, and lazily-allocated Direct2D color
//! Emoji rendering into split text and color RGBA8 GPU atlases.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use dorat_client::UiFontMetrics;
use smallvec::SmallVec;
use windows::Win32::Foundation::{E_NOINTERFACE, RECT, S_OK};
use windows::Win32::Globalization::GetUserDefaultLocaleName;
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
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FACE_TYPE_TRUETYPE, DWRITE_FONT_FEATURE,
    DWRITE_FONT_FEATURE_TAG_CONTEXTUAL_ALTERNATES, DWRITE_FONT_FEATURE_TAG_STANDARD_LIGATURES,
    DWRITE_FONT_METRICS, DWRITE_FONT_SIMULATIONS, DWRITE_FONT_SIMULATIONS_BOLD,
    DWRITE_FONT_SIMULATIONS_NONE, DWRITE_FONT_SIMULATIONS_OBLIQUE, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_GLYPH_IMAGE_FORMATS_CFF, DWRITE_GLYPH_IMAGE_FORMATS_COLR,
    DWRITE_GLYPH_IMAGE_FORMATS_JPEG, DWRITE_GLYPH_IMAGE_FORMATS_PNG,
    DWRITE_GLYPH_IMAGE_FORMATS_PREMULTIPLIED_B8G8R8A8, DWRITE_GLYPH_IMAGE_FORMATS_SVG,
    DWRITE_GLYPH_IMAGE_FORMATS_TIFF, DWRITE_GLYPH_IMAGE_FORMATS_TRUETYPE, DWRITE_GLYPH_METRICS,
    DWRITE_GLYPH_OFFSET, DWRITE_GLYPH_RUN, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PIXEL_GEOMETRY_RGB, DWRITE_READING_DIRECTION, DWRITE_READING_DIRECTION_LEFT_TO_RIGHT,
    DWRITE_RENDERING_MODE, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_SCRIPT_ANALYSIS,
    DWRITE_SHAPING_GLYPH_PROPERTIES, DWRITE_SHAPING_TEXT_PROPERTIES,
    DWRITE_TEXTURE_CLEARTYPE_3x1, DWRITE_TYPOGRAPHIC_FEATURES, DWriteCreateFactory, IDWriteFactory,
    IDWriteFactory2, IDWriteFactory4, IDWriteFactory5, IDWriteFont, IDWriteFont1,
    IDWriteFontCollection, IDWriteFontFace, IDWriteFontFallback, IDWriteFontFamily,
    IDWriteFontFile, IDWriteInMemoryFontFileLoader, IDWriteLocalizedStrings,
    IDWriteRenderingParams, IDWriteTextAnalysisSource, IDWriteTextAnalysisSource_Vtbl,
    IDWriteTextAnalyzer,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR};

use crate::GuiError;
use crate::bundled_fonts::{
    BundledFontVariant, JETBRAINS_MONO_BOLD_TTF, JETBRAINS_MONO_REGULAR_TTF, match_bundled_font,
};
use crate::win_chrome::compute_cleartype_gamma_ratios;

/// Initial RGBA8 text glyph atlas dimension (`1024×1024`).
pub const INITIAL_ATLAS_SIZE: u32 = 1024;
/// Initial RGBA8 color Emoji atlas dimension (`512×512`, lazily allocated on first color glyph).
pub const INITIAL_COLOR_ATLAS_SIZE: u32 = 512;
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
/// Preferred system Nerd Font Symbols Only families probed once at font context init.
const SYMBOLS_NERD_FONT_FAMILIES: &[&str] = &["Symbols Nerd Font Mono", "Symbols Nerd Font"];

/// Non-CJK fallback font families searched only after the primary font and Windows'
/// locale-aware `IDWriteFontFallback::MapCharacters` (so CJK always follows OS defaults).
const DEFAULT_FALLBACK_FAMILIES: &[&str] = &[
    "Cascadia Mono",
    "Cascadia Code",
    "Consolas",
    "Courier New",
    "Segoe UI Emoji",
    "Segoe UI Symbol",
    "Segoe UI",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FontStyleKey {
    pub bold: bool,
    pub italic: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct FontMetrics {
    pub font_size_pt: f32,
    pub em_size_dip: f32,
    pub dpi_scale: f32,
    pub cell_w_px: f32,
    pub cell_h_px: f32,
    pub cell_w_dip: f32,
    pub cell_h_dip: f32,
    pub ascent_px: f32,
    pub descent_px: f32,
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
    pub is_mask: bool,
    pub fallback_per_cell: bool,
    /// Height-specific baseline ascent in physical pixels for glyphs rasterized via
    /// `get_or_insert_at_height`; `0.0` for standard base-size glyphs.
    pub height_ascent_px: f32,
}

const NEGATIVE_LIGATURE_ENTRY: AtlasEntry = AtlasEntry {
    x: 0,
    y: 0,
    w: 0,
    h: 0,
    bearing_x: 0,
    bearing_y: 0,
    is_color: false,
    is_mask: false,
    fallback_per_cell: true,
    height_ascent_px: 0.0,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AtlasCacheKey {
    grapheme: SmallVec<[char; 4]>,
    bold: bool,
    italic: bool,
    ligature: bool,
    /// Physical pixel target line height (`0` for standard base-size glyphs & ligatures).
    target_height_px: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ShapedUiLineKey {
    text: String,
    bold: bool,
    em_q: u32,
    trunc_w_q: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UiGlyphKey {
    face_id: u32,
    glyph_id: u16,
    em_q: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct ShapedUiGlyph {
    pub face_id: u32,
    pub glyph_id: u16,
    pub pos_x_dip: f32,
    pub pos_y_dip: f32,
    pub advance_dip: f32,
}

#[derive(Debug, Clone)]
pub struct ShapedUiLine {
    pub em_size_dip: f32,
    pub em_q: u32,
    pub ascent_px: f32,
    pub descent_px: f32,
    pub width_dip: f32,
    pub glyphs: Vec<ShapedUiGlyph>,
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

/// Cached OS user default locale (UTF-16 NUL-terminated) so DirectWrite CJK fallback
/// follows the Windows system locale (e.g., zh-CN -> Microsoft YaHei, ja-JP -> Yu Gothic UI).
fn system_locale_utf16() -> &'static [u16] {
    static LOCALE: OnceLock<Vec<u16>> = OnceLock::new();
    LOCALE
        .get_or_init(|| {
            let mut buf = [0u16; 85];
            let len = unsafe { GetUserDefaultLocaleName(&mut buf) };
            if len > 0 && (len as usize) <= buf.len() {
                buf[..len as usize].to_vec()
            } else {
                vec![0]
            }
        })
        .as_slice()
}

/// Manual COM implementation of `IDWriteTextAnalysisSource` backed by an owned UTF-16 buffer for
/// `IDWriteFontFallback::MapCharacters` (avoids requiring a direct `windows-core` proc-macro dep).
#[repr(C)]
struct BufferTextAnalysisSource {
    vtbl: *const IDWriteTextAnalysisSource_Vtbl,
    ref_count: AtomicU32,
    utf16: Vec<u16>,
    locale_z: Vec<u16>,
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
            locale_z: system_locale_utf16().to_vec(),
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

/// Enumerates ALL installed system font families (both proportional and monospace) via DirectWrite
/// (`IDWriteFactory::GetSystemFontCollection`), deduplicated and sorted alphabetically, falling
/// back to `["Consolas", "Segoe UI"]` if empty.
pub fn enumerate_all_fonts() -> Vec<String> {
    static CACHED_ALL_FONTS: OnceLock<Vec<String>> = OnceLock::new();
    CACHED_ALL_FONTS
        .get_or_init(|| {
            let mut fonts: Vec<String> = Vec::new();

            if let Ok(factory) =
                unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) }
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
                        if let Some(name) = family_canonical_name(&fam) {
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
                fonts.push("Segoe UI".to_string());
            }
            fonts
        })
        .clone()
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

fn create_in_memory_face(
    factory: &IDWriteFactory,
    loader: &IDWriteInMemoryFontFileLoader,
    ttf_bytes: &[u8],
    simulations: DWRITE_FONT_SIMULATIONS,
) -> Option<IDWriteFontFace> {
    let font_file: IDWriteFontFile = unsafe {
        loader
            .CreateInMemoryFontFileReference(
                factory,
                ttf_bytes.as_ptr().cast::<c_void>(),
                u32::try_from(ttf_bytes.len()).ok()?,
                None,
            )
            .ok()?
    };
    let files = [Some(font_file)];
    unsafe {
        factory
            .CreateFontFace(DWRITE_FONT_FACE_TYPE_TRUETYPE, &files, 0, simulations)
            .ok()
    }
}

fn load_bundled_dwrite_faces(
    factory: &IDWriteFactory,
    variant: BundledFontVariant,
) -> Option<(StyledChainFaces, IDWriteInMemoryFontFileLoader)> {
    let factory5 = factory.cast::<IDWriteFactory5>().ok()?;
    let loader = unsafe { factory5.CreateInMemoryFontFileLoader().ok()? };
    unsafe {
        factory.RegisterFontFileLoader(&loader).ok()?;
    }

    let styled = match variant {
        BundledFontVariant::Regular => {
            let regular = create_in_memory_face(
                factory,
                &loader,
                JETBRAINS_MONO_REGULAR_TTF,
                DWRITE_FONT_SIMULATIONS_NONE,
            );
            let bold = create_in_memory_face(
                factory,
                &loader,
                JETBRAINS_MONO_BOLD_TTF,
                DWRITE_FONT_SIMULATIONS_NONE,
            );
            let italic = create_in_memory_face(
                factory,
                &loader,
                JETBRAINS_MONO_REGULAR_TTF,
                DWRITE_FONT_SIMULATIONS_OBLIQUE,
            );
            let bold_italic = create_in_memory_face(
                factory,
                &loader,
                JETBRAINS_MONO_BOLD_TTF,
                DWRITE_FONT_SIMULATIONS_OBLIQUE,
            );
            match (regular, bold, italic, bold_italic) {
                (Some(regular), Some(bold), Some(italic), Some(bold_italic)) => Some(StyledChainFaces {
                    regular,
                    bold,
                    italic,
                    bold_italic,
                }),
                _ => None,
            }
        }
        BundledFontVariant::Bold => {
            let regular = create_in_memory_face(
                factory,
                &loader,
                JETBRAINS_MONO_BOLD_TTF,
                DWRITE_FONT_SIMULATIONS_NONE,
            );
            let bold = create_in_memory_face(
                factory,
                &loader,
                JETBRAINS_MONO_BOLD_TTF,
                DWRITE_FONT_SIMULATIONS_BOLD,
            );
            let italic = create_in_memory_face(
                factory,
                &loader,
                JETBRAINS_MONO_BOLD_TTF,
                DWRITE_FONT_SIMULATIONS_OBLIQUE,
            );
            let bold_italic = create_in_memory_face(
                factory,
                &loader,
                JETBRAINS_MONO_BOLD_TTF,
                DWRITE_FONT_SIMULATIONS_BOLD | DWRITE_FONT_SIMULATIONS_OBLIQUE,
            );
            match (regular, bold, italic, bold_italic) {
                (Some(regular), Some(bold), Some(italic), Some(bold_italic)) => Some(StyledChainFaces {
                    regular,
                    bold,
                    italic,
                    bold_italic,
                }),
                _ => None,
            }
        }
    };

    match styled {
        Some(faces) => Some((faces, loader)),
        None => {
            let _ = unsafe { factory.UnregisterFontFileLoader(&loader) };
            None
        }
    }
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
    symbols_face: Option<IDWriteFontFace>,
    in_memory_loader: Option<IDWriteInMemoryFontFileLoader>,
    primary_is_bundled: bool,
    primary_family_w: Vec<u16>,
    rendering_params: IDWriteRenderingParams,
    rendering_mode: DWRITE_RENDERING_MODE,
    metrics: FontMetrics,
    ui_font_metrics: UiFontMetrics,
}

impl Drop for DWriteFontContext {
    fn drop(&mut self) {
        // Release all IDWriteFontFace instances referencing the in-memory loader first.
        self.chain.clear();
        if let Some(loader) = self.in_memory_loader.take() {
            let _ = unsafe { self.factory.UnregisterFontFileLoader(&loader) };
        }
    }
}

struct ShapedDWriteUiRun {
    glyph_indices: Vec<u16>,
    advances: Vec<f32>,
    offsets: Vec<DWRITE_GLYPH_OFFSET>,
    cluster_map: Vec<u16>,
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
        let mut in_memory_loader: Option<IDWriteInMemoryFontFileLoader> = None;
        let mut primary_is_bundled = false;

        if let Some(variant) = match_bundled_font(primary_family)
            && let Some((styled, loader)) = load_bundled_dwrite_faces(&factory, variant)
        {
            primary_canonical = variant.canonical_name().to_string();
            seen_norm.push(normalize_family_name(&primary_canonical));
            chain.push(styled);
            in_memory_loader = Some(loader);
            primary_is_bundled = true;
        }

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

        if !primary_is_bundled {
            try_push(primary_family);
        }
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

        let symbols_face = SYMBOLS_NERD_FONT_FAMILIES.iter().find_map(|&name| {
            let (fam, _) = find_font_family(&font_collection, name)?;
            unsafe {
                let font = fam
                    .GetFirstMatchingFont(
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        DWRITE_FONT_STYLE_NORMAL,
                    )
                    .ok()?;
                font.CreateFontFace().ok()
            }
        });

        let metrics = compute_font_metrics(
            &chain[0].regular,
            font_size_pt,
            em_size_dip,
            dpi_scale,
            sys_contrast.clamp(0.0, 2.0),
            compute_cleartype_gamma_ratios(sys_gamma),
        );

        let mut ctx = Self {
            factory,
            factory2,
            factory4,
            font_collection,
            font_fallback,
            text_analyzer,
            chain,
            symbols_face,
            in_memory_loader,
            primary_is_bundled,
            primary_family_w: to_wide_null(&primary_canonical),
            rendering_params,
            rendering_mode,
            metrics,
            ui_font_metrics: UiFontMetrics::fallback(metrics.cell_w_dip, metrics.cell_h_dip),
        };
        ctx.ui_font_metrics = ctx.compute_ui_font_metrics();
        Ok(ctx)
    }

    pub fn metrics(&self) -> FontMetrics {
        self.metrics
    }

    pub fn ui_font_metrics(&self) -> &UiFontMetrics {
        &self.ui_font_metrics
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

    /// Computes `(effective_pt, effective_em_dip, height_ascent_px)` from the primary face's
    /// base `ascent_px + descent_px` ratio so that glyphs sized for `target_height_px` fit
    /// crisply inside the requested physical height without clipping.
    pub fn effective_size_for_height_px(&self, target_height_px: u32) -> (f32, f32, f32) {
        let base_metrics = self.metrics;
        let base_line_px = (base_metrics.ascent_px + base_metrics.descent_px).max(1.0);
        let effective_pt = (base_metrics.font_size_pt
            * (target_height_px.max(1) as f32 / base_line_px))
            .clamp(4.0, 128.0);
        let effective_em_dip = effective_pt * (96.0 / 72.0);
        let height_ascent_px = self.ascent_px_for_em_dip(effective_em_dip);
        (effective_pt, effective_em_dip, height_ascent_px)
    }

    fn ascent_px_for_em_dip(&self, em_size_dip: f32) -> f32 {
        self.vertical_metrics_px_for_em_dip(em_size_dip).0
    }

    fn vertical_metrics_px_for_em_dip(&self, em_size_dip: f32) -> (f32, f32) {
        if let Some(primary) = self.chain.first() {
            let mut fm = DWRITE_FONT_METRICS::default();
            unsafe {
                primary.regular.GetMetrics(&mut fm);
            }
            let upem = f32::from(fm.designUnitsPerEm.max(1));
            let em_px = em_size_dip * self.metrics.dpi_scale;
            let asc = (em_px * f32::from(fm.ascent) / upem).round().max(1.0);
            let desc = (em_px * f32::from(fm.descent) / upem).max(0.0);
            (asc, desc)
        } else {
            let ratio = em_size_dip / self.metrics.em_size_dip.max(1.0);
            (
                (self.metrics.ascent_px * ratio).round().max(1.0),
                (self.metrics.descent_px * ratio).max(0.0),
            )
        }
    }

    fn measure_char_advance_dip(&self, ch: char, style: FontStyleKey) -> Option<f32> {
        let shaped = self.shape_grapheme(&[ch], style)?;
        let gid = *shaped.glyph_indices.first()?;
        face_glyph_advance_dip(&shaped.face, gid, self.metrics.em_size_dip)
    }

    fn compute_ui_font_metrics(&self) -> UiFontMetrics {
        let fallback_w = self.metrics.cell_w_dip;
        let em_dip = self.metrics.em_size_dip;
        let mut ascii_regular = [fallback_w; 95];
        let mut ascii_bold = [fallback_w; 95];
        if let Some(primary) = self.chain.first() {
            for i in 0..95 {
                let cp = 0x20u32 + i as u32;
                let ch = char::from_u32(cp).unwrap_or(' ');
                if let Some(gid) = lookup_single_glyph(&primary.regular, cp)
                    && let Some(w) = face_glyph_advance_dip(&primary.regular, gid, em_dip)
                {
                    ascii_regular[i] = w;
                } else if let Some(w) = self.measure_char_advance_dip(
                    ch,
                    FontStyleKey {
                        bold: false,
                        italic: false,
                    },
                ) {
                    ascii_regular[i] = w;
                }

                if let Some(gid) = lookup_single_glyph(&primary.bold, cp)
                    && let Some(w) = face_glyph_advance_dip(&primary.bold, gid, em_dip)
                {
                    ascii_bold[i] = w;
                } else if let Some(w) = self.measure_char_advance_dip(
                    ch,
                    FontStyleKey {
                        bold: true,
                        italic: false,
                    },
                ) {
                    ascii_bold[i] = w;
                }
            }
        }

        let m_adv = ascii_regular[(b'M' - 0x20) as usize];
        let i_adv = ascii_regular[(b'i' - 0x20) as usize];
        let zero_adv = ascii_regular[(b'0' - 0x20) as usize];
        let is_monospace = (m_adv - i_adv).abs() <= 0.05;
        let cell_w = if zero_adv.is_finite() && zero_adv > 0.0 {
            zero_adv
        } else {
            fallback_w
        };
        let reg_style = FontStyleKey {
            bold: false,
            italic: false,
        };
        let wide_advance = self
            .measure_char_advance_dip('中', reg_style)
            .unwrap_or(cell_w * 2.0)
            .max(cell_w);
        let bullet_advance = self
            .measure_char_advance_dip('\u{2022}', reg_style)
            .unwrap_or(cell_w)
            .max(cell_w * 0.4);
        let ellipsis_advance = self
            .measure_char_advance_dip('\u{2026}', reg_style)
            .unwrap_or(cell_w)
            .max(cell_w * 0.4);

        UiFontMetrics {
            cell_w,
            cell_h: self.metrics.cell_h_dip,
            is_monospace,
            ascii_regular,
            ascii_bold,
            wide_advance,
            bullet_advance,
            ellipsis_advance,
        }
    }

    fn map_fallback_slice(
        &self,
        utf16: &[u16],
        style: FontStyleKey,
    ) -> Option<(usize, IDWriteFontFace, String)> {
        let fallback = self.font_fallback.as_ref()?;
        if utf16.is_empty() {
            return None;
        }
        let text_len = utf16.len() as u32;
        let source = BufferTextAnalysisSource::into_interface(utf16.to_vec());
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
        let base_family = if self.primary_is_bundled {
            PCWSTR::null()
        } else {
            PCWSTR(self.primary_family_w.as_ptr())
        };
        unsafe {
            fallback
                .MapCharacters(
                    &source,
                    0,
                    text_len,
                    &self.font_collection,
                    base_family,
                    weight,
                    dw_style,
                    DWRITE_FONT_STRETCH_NORMAL,
                    &mut mapped_len,
                    &mut mapped_font,
                    &mut scale,
                )
                .ok()?;
            let font = mapped_font?;
            let face = font.CreateFontFace().ok()?;
            let fam_name = font
                .GetFontFamily()
                .ok()
                .and_then(|f| family_canonical_name(&f))
                .unwrap_or_else(|| "fallback".to_string());
            let key = format!(
                "{}:{}:{}:{}",
                fam_name,
                font.GetWeight().0,
                font.GetStyle().0,
                font.GetSimulations().0
            );
            Some(((mapped_len as usize).max(1).min(utf16.len()), face, key))
        }
    }

    fn shape_ui_run_on_face(
        &self,
        face: &IDWriteFontFace,
        utf16: &[u16],
        em_size_dip: f32,
    ) -> Option<ShapedDWriteUiRun> {
        let analyzer = self.text_analyzer.as_ref()?;
        if utf16.is_empty() {
            return Some(ShapedDWriteUiRun {
                glyph_indices: Vec::new(),
                advances: Vec::new(),
                offsets: Vec::new(),
                cluster_map: Vec::new(),
            });
        }
        let mut text_z = Vec::with_capacity(utf16.len() + 1);
        text_z.extend_from_slice(utf16);
        text_z.push(0);

        let text_len = utf16.len() as u32;
        let max_glyphs = (utf16.len() * 3 / 2 + 16).max(32);
        let script = DWRITE_SCRIPT_ANALYSIS::default();
        let mut cluster_map = vec![0u16; utf16.len()];
        let mut text_props = vec![DWRITE_SHAPING_TEXT_PROPERTIES::default(); utf16.len()];
        let mut glyph_indices = vec![0u16; max_glyphs];
        let mut glyph_props = vec![DWRITE_SHAPING_GLYPH_PROPERTIES::default(); max_glyphs];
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
                    max_glyphs as u32,
                    cluster_map.as_mut_ptr(),
                    text_props.as_mut_ptr(),
                    glyph_indices.as_mut_ptr(),
                    glyph_props.as_mut_ptr(),
                    &mut actual_glyph_count,
                )
                .ok()?;
        }

        let count = actual_glyph_count as usize;
        if count == 0 || count > max_glyphs {
            return None;
        }
        glyph_indices.truncate(count);
        glyph_props.truncate(count);

        let mut advances = vec![0.0f32; count];
        let mut offsets = vec![DWRITE_GLYPH_OFFSET::default(); count];
        unsafe {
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
                    em_size_dip,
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
                .ok()?;
        }
        Some(ShapedDWriteUiRun {
            glyph_indices,
            advances,
            offsets,
            cluster_map,
        })
    }

    /// Resolves and shapes a single codepoint or multi-codepoint grapheme cluster (CJK, combining
    /// marks, Emoji ZWJ sequences) using the configured chain and DirectWrite system fallback.
    fn shape_grapheme(&self, grapheme: &[char], style: FontStyleKey) -> Option<ShapedRun> {
        self.shape_grapheme_at_em(grapheme, style, self.metrics.em_size_dip)
    }

    fn shape_grapheme_at_em(
        &self,
        grapheme: &[char],
        style: FontStyleKey,
        em_size_dip: f32,
    ) -> Option<ShapedRun> {
        if grapheme.is_empty() {
            return None;
        }

        // Fast path: single non-emoji-selector codepoint.
        // Order: primary font (`chain[0]`) -> Windows locale-aware `IDWriteFontFallback::MapCharacters`
        // (so CJK & Emoji follow OS defaults) -> secondary non-CJK fallback fonts (`chain[1..]`).
        if grapheme.len() == 1 {
            let ch = grapheme[0];
            let cp = ch as u32;
            let prefer_emoji = is_default_emoji_presentation(cp);
            if !prefer_emoji
                && let Some(primary) = self.chain.first()
            {
                let face = primary.face(style);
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

            // Prioritized system `Symbols Nerd Font Mono` / `Symbols Nerd Font` fallback for
            // Nerd Font PUA & IEC power symbols BEFORE OS platform `IDWriteFontFallback`.
            if dorat_core::is_nerd_font_symbol(ch)
                && let Some(sym_face) = &self.symbols_face
                && let Some(glyph_idx) = lookup_single_glyph(sym_face, cp)
            {
                let mut indices = SmallVec::new();
                indices.push(glyph_idx);
                return Some(ShapedRun {
                    face: sym_face.clone(),
                    glyph_indices: indices,
                    advances_dip: SmallVec::new(),
                    offsets_dip: SmallVec::new(),
                    has_placements: false,
                });
            }

            // System fallback via IDWriteFontFallback::MapCharacters (handles OS-default CJK & Emoji).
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

            // Secondary fallback across remaining chain entries (or full chain if emoji preference missed).
            let rest = if prefer_emoji {
                &self.chain[..]
            } else {
                self.chain.get(1..).unwrap_or(&[])
            };
            for entry in rest {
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

            return None;
        }

        // Multi-codepoint grapheme cluster (combining marks, VS16/VS15, ZWJ Emoji):
        // Try system fallback first when VS16 or ZWJ/emoji is present, else primary -> system fallback -> secondary.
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
            && let Some(shaped) =
                self.shape_cluster_on_face_at_em(&face, &utf16, false, em_size_dip)
        {
            return Some(shaped);
        }

        if let Some(primary) = self.chain.first() {
            let face = primary.face(style);
            if let Some(shaped) = self.shape_cluster_on_face_at_em(face, &utf16, false, em_size_dip)
            {
                return Some(shaped);
            }
        }

        if !has_emoji_hint
            && let Some(face) = self.map_fallback_face(grapheme, style)
            && let Some(shaped) =
                self.shape_cluster_on_face_at_em(&face, &utf16, false, em_size_dip)
        {
            return Some(shaped);
        }

        for entry in self.chain.get(1..).unwrap_or(&[]) {
            let face = entry.face(style);
            if let Some(shaped) = self.shape_cluster_on_face_at_em(face, &utf16, false, em_size_dip)
            {
                return Some(shaped);
            }
        }

        // Graceful degradation: render base character if full cluster shaping fails.
        self.shape_grapheme_at_em(&grapheme[..1], style, em_size_dip)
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

        let base_family = if self.primary_is_bundled {
            PCWSTR::null()
        } else {
            PCWSTR(self.primary_family_w.as_ptr())
        };

        unsafe {
            fallback
                .MapCharacters(
                    &source,
                    0,
                    text_len,
                    &self.font_collection,
                    base_family,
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

    fn shape_cluster_on_face(
        &self,
        face: &IDWriteFontFace,
        utf16: &[u16],
        enable_ligatures: bool,
    ) -> Option<ShapedRun> {
        self.shape_cluster_on_face_at_em(face, utf16, enable_ligatures, self.metrics.em_size_dip)
    }

    fn shape_cluster_on_face_at_em(
        &self,
        face: &IDWriteFontFace,
        utf16: &[u16],
        enable_ligatures: bool,
        em_size_dip: f32,
    ) -> Option<ShapedRun> {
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
        let mut lig_features = [
            DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_CONTEXTUAL_ALTERNATES,
                parameter: 1,
            },
            DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_STANDARD_LIGATURES,
                parameter: 1,
            },
        ];
        let typo_features = DWRITE_TYPOGRAPHIC_FEATURES {
            features: lig_features.as_mut_ptr(),
            featureCount: lig_features.len() as u32,
        };
        let feature_ptrs = [&raw const typo_features];
        let feature_lens = [text_len];
        let (features_arg, feature_lens_arg, feature_ranges) = if enable_ligatures {
            (Some(feature_ptrs.as_ptr()), Some(feature_lens.as_ptr()), 1)
        } else {
            (None, None, 0)
        };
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
                    features_arg,
                    feature_lens_arg,
                    feature_ranges,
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
                    em_size_dip,
                    false,
                    false,
                    &script,
                    PCWSTR::null(),
                    features_arg,
                    feature_lens_arg,
                    feature_ranges,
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

    /// Shapes a `2..=4`-char programming operator run strictly on the primary style face,
    /// requiring valid glyph placements AND an actual OpenType substitution compared to
    /// individual single-character glyph IDs.
    fn shape_ligature_on_primary(
        &self,
        grapheme: &[char],
        style: FontStyleKey,
    ) -> Option<ShapedRun> {
        if grapheme.len() < 2 {
            return None;
        }
        let face = self.chain.first()?.face(style);
        let mut utf16 = SmallVec::<[u16; 16]>::new();
        for &ch in grapheme {
            let mut tmp = [0u16; 2];
            utf16.extend_from_slice(ch.encode_utf16(&mut tmp));
        }

        let shaped = self.shape_cluster_on_face(face, &utf16, true)?;
        if !shaped.has_placements {
            return None;
        }

        let substituted = if shaped.glyph_indices.len() != grapheme.len() {
            true
        } else {
            let mut changed = false;
            for (&ch, &shaped_gid) in grapheme.iter().zip(shaped.glyph_indices.iter()) {
                let single_gid = lookup_single_glyph(face, ch as u32)?;
                if shaped_gid != single_gid {
                    changed = true;
                    break;
                }
            }
            changed
        };

        if !substituted {
            return None;
        }
        Some(shaped)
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

fn face_glyph_advance_dip(
    face: &IDWriteFontFace,
    glyph_id: u16,
    em_size_dip: f32,
) -> Option<f32> {
    let mut fm = DWRITE_FONT_METRICS::default();
    let mut gm = DWRITE_GLYPH_METRICS::default();
    unsafe {
        face.GetMetrics(&mut fm);
        face.GetDesignGlyphMetrics(&glyph_id, 1, &mut gm, false)
            .ok()?;
    }
    let upem = f32::from(fm.designUnitsPerEm.max(1));
    let adv = em_size_dip * (gm.advanceWidth as f32) / upem;
    if adv.is_finite() && adv > 0.0 {
        Some(adv)
    } else {
        None
    }
}

fn decode_utf16_scalar(utf16: &[u16], idx: usize) -> Option<(char, usize)> {
    let first = *utf16.get(idx)?;
    if (0xD800..=0xDBFF).contains(&first)
        && let Some(&second) = utf16.get(idx + 1)
        && (0xDC00..=0xDFFF).contains(&second)
    {
        let cp = 0x10000 + (((u32::from(first) - 0xD800) << 10) | (u32::from(second) - 0xDC00));
        return char::from_u32(cp).map(|ch| (ch, 2));
    }
    char::from_u32(u32::from(first)).map(|ch| (ch, 1))
}

fn compute_font_metrics(
    face: &IDWriteFontFace,
    font_size_pt: f32,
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
    let descent_px = (em_px * f32::from(fm.descent) / upem).max(0.0);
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
        font_size_pt,
        em_size_dip,
        dpi_scale,
        cell_w_px,
        cell_h_px,
        cell_w_dip: cell_w_px / dpi_scale,
        cell_h_dip: cell_h_px / dpi_scale,
        ascent_px,
        descent_px,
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

struct TextAtlasGpu {
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

struct ColorAtlasGpu {
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    d2d_rt: ID2D1RenderTarget,
    d2d_dc: ID2D1DeviceContext,
    d2d_dc4: Option<ID2D1DeviceContext4>,
    d2d_brush: ID2D1SolidColorBrush,
}

/// Split GPU RGBA8 glyph atlas:
/// - `text_gpu`: `D3D11_BIND_SHADER_RESOURCE`-only atlas (`1024→4096`) storing DirectWrite
///   ClearType 3×1 RGB subpixel masks and anti-aliased procedural masks (`ps_glyph_alpha`).
/// - `color_gpu`: lazily-allocated `SHADER_RESOURCE | RENDER_TARGET` + Direct2D atlas (`512→4096`)
///   created ONLY on the first real color Emoji glyph.
pub struct GlyphAtlas {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    d2d_factory: Option<ID2D1Factory>,
    text_gpu: TextAtlasGpu,
    text_packer: AtlasPacker,
    text_generation: u64,
    color_gpu: Option<ColorAtlasGpu>,
    color_packer: AtlasPacker,
    color_generation: u64,
    cache: HashMap<AtlasCacheKey, AtlasEntry>,
    procedural_cache: HashMap<(char, u32, u32), AtlasEntry>,
    ui_face_pool: Vec<IDWriteFontFace>,
    ui_face_key_map: HashMap<String, u32>,
    ui_glyph_cache: HashMap<UiGlyphKey, AtlasEntry>,
    ui_line_cache: HashMap<ShapedUiLineKey, Arc<ShapedUiLine>>,
    ct_buf: Vec<u8>,
    rgba_buf: Vec<u8>,
}

impl GlyphAtlas {
    pub fn new(
        device: ID3D11Device,
        ctx: ID3D11DeviceContext,
        _font: &DWriteFontContext,
    ) -> Result<Self, GuiError> {
        let d2d_factory: Option<ID2D1Factory> =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok() };
        let text_gpu = create_text_atlas_gpu(&device, INITIAL_ATLAS_SIZE)?;

        Ok(Self {
            device,
            ctx,
            d2d_factory,
            text_gpu,
            text_packer: AtlasPacker::new(INITIAL_ATLAS_SIZE),
            text_generation: 0,
            color_gpu: None,
            color_packer: AtlasPacker::new(INITIAL_COLOR_ATLAS_SIZE),
            color_generation: 0,
            cache: HashMap::with_capacity(512),
            procedural_cache: HashMap::with_capacity(64),
            ui_face_pool: Vec::new(),
            ui_face_key_map: HashMap::new(),
            ui_glyph_cache: HashMap::with_capacity(256),
            ui_line_cache: HashMap::with_capacity(128),
            ct_buf: vec![0u8; (MAX_GLYPH_DIM * MAX_GLYPH_DIM * 3) as usize],
            rgba_buf: vec![0u8; (MAX_GLYPH_DIM * MAX_GLYPH_DIM * 4) as usize],
        })
    }

    pub fn generation(&self) -> (u64, u64) {
        (self.text_generation, self.color_generation)
    }

    pub fn text_size(&self) -> u32 {
        self.text_packer.size
    }

    pub fn text_srv(&self) -> &ID3D11ShaderResourceView {
        &self.text_gpu.srv
    }

    pub fn color_size(&self) -> u32 {
        self.color_packer.size
    }

    pub fn color_srv(&self) -> Option<&ID3D11ShaderResourceView> {
        self.color_gpu.as_ref().map(|g| &g.srv)
    }

    /// Full invalidation used on font or DPI rebuilds: recreates a fresh `1024×1024` text atlas,
    /// drops `color_gpu = None` & resets `color_packer` to `512`, clears all caches (including
    /// negative ligatures and procedural masks), and bumps both generations.
    pub fn clear_all(&mut self, _font: &DWriteFontContext) -> Result<(), GuiError> {
        let text_gpu = create_text_atlas_gpu(&self.device, INITIAL_ATLAS_SIZE)?;
        self.text_gpu = text_gpu;
        self.text_packer = AtlasPacker::new(INITIAL_ATLAS_SIZE);
        self.color_gpu = None;
        self.color_packer = AtlasPacker::new(INITIAL_COLOR_ATLAS_SIZE);
        self.cache.clear();
        self.procedural_cache.clear();
        self.ui_face_pool.clear();
        self.ui_face_key_map.clear();
        self.ui_glyph_cache.clear();
        self.ui_line_cache.clear();
        self.text_generation = self.text_generation.wrapping_add(1);
        self.color_generation = self.color_generation.wrapping_add(1);
        Ok(())
    }

    fn intern_ui_face(&mut self, key: String, face: IDWriteFontFace) -> u32 {
        if let Some(&id) = self.ui_face_key_map.get(&key) {
            return id;
        }
        let id = self.ui_face_pool.len() as u32;
        self.ui_face_pool.push(face);
        self.ui_face_key_map.insert(key, id);
        id
    }

    fn quantize_ui_line_key(
        font: &DWriteFontContext,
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
        let effective_em_dip = ((font.metrics().em_size_dip * s) * 4.0)
            .round()
            .clamp(16.0, 512.0)
            / 4.0;
        let em_q = (effective_em_dip * 4.0).round() as u32;
        let trunc_w_q = if ellipsis && max_w.is_finite() && max_w > 0.0 {
            (max_w * 4.0).round().max(1.0) as u32
        } else {
            0
        };
        (
            ShapedUiLineKey {
                text: text.to_string(),
                bold,
                em_q,
                trunc_w_q,
            },
            effective_em_dip,
        )
    }

    /// Read-only lookup of a pre-shaped UI text line (safe while D3D11 render targets are bound).
    pub fn get_cached_ui_line(
        &self,
        font: &DWriteFontContext,
        text: &str,
        bold: bool,
        scale: f32,
        max_w: f32,
        ellipsis: bool,
    ) -> Option<Arc<ShapedUiLine>> {
        let (key, _) = Self::quantize_ui_line_key(font, text, bold, scale, max_w, ellipsis);
        self.ui_line_cache.get(&key).cloned()
    }

    /// Read-only lookup of a pre-rasterized individual UI glyph entry.
    pub fn get_cached_ui_glyph(&self, face_id: u32, glyph_id: u16, em_q: u32) -> Option<AtlasEntry> {
        self.ui_glyph_cache
            .get(&UiGlyphKey {
                face_id,
                glyph_id,
                em_q,
            })
            .copied()
    }

    fn shape_ui_utf16_runs(
        &mut self,
        font: &DWriteFontContext,
        utf16: &[u16],
        style: FontStyleKey,
        em_size_dip: f32,
    ) -> (Vec<ShapedUiGlyph>, Vec<usize>, f32) {
        let mut glyphs_out = Vec::with_capacity(utf16.len());
        let mut glyph_clusters = Vec::with_capacity(utf16.len());
        let mut pen_x = 0.0f32;
        let primary_face = font.chain.first().map(|c| c.face(style).clone());
        let primary_key = format!("primary:{}", style.bold);

        let mut pos = 0usize;
        while pos < utf16.len() {
            let Some((ch, step)) = decode_utf16_scalar(utf16, pos) else {
                pos += 1;
                continue;
            };
            let cp = ch as u32;
            let prefer_emoji = is_default_emoji_presentation(cp);

            // Coalesce contiguous runs handled directly by the primary UI font.
            let (run_face, run_key, run_end) = if !prefer_emoji
                && let Some(ref pface) = primary_face
                && lookup_single_glyph(pface, cp).is_some()
            {
                let mut end = pos + step;
                while end < utf16.len() {
                    let Some((nch, nstep)) = decode_utf16_scalar(utf16, end) else {
                        break;
                    };
                    let ncp = nch as u32;
                    if is_default_emoji_presentation(ncp) || lookup_single_glyph(pface, ncp).is_none()
                    {
                        break;
                    }
                    end += nstep;
                }
                (pface.clone(), primary_key.clone(), end)
            } else if dorat_core::is_nerd_font_symbol(ch)
                && let Some(ref sym) = font.symbols_face
                && lookup_single_glyph(sym, cp).is_some()
            {
                (sym.clone(), "symbols".to_string(), pos + step)
            } else if let Some((mapped_len, fb_face, fb_key)) =
                font.map_fallback_slice(&utf16[pos..], style)
            {
                let end = (pos + mapped_len).min(utf16.len()).max(pos + step);
                (fb_face, fb_key, end)
            } else {
                let mut found: Option<(IDWriteFontFace, String)> = None;
                for (ci, chain_entry) in font.chain.iter().enumerate() {
                    let f = chain_entry.face(style);
                    if lookup_single_glyph(f, cp).is_some() {
                        found = Some((f.clone(), format!("chain:{ci}:{}", style.bold)));
                        break;
                    }
                }
                match found {
                    Some((f, k)) => (f, k, pos + step),
                    None => {
                        pos += step;
                        continue;
                    }
                }
            };

            let face_id = self.intern_ui_face(run_key, run_face.clone());
            let slice = &utf16[pos..run_end];
            if let Some(ShapedDWriteUiRun {
                glyph_indices: gids,
                advances,
                offsets,
                cluster_map,
            }) = font.shape_ui_run_on_face(&run_face, slice, em_size_dip)
            {
                let mut glyph_to_u16 = vec![pos; gids.len()];
                for (u_off, &g_idx) in cluster_map.iter().enumerate() {
                    if let Some(slot) = glyph_to_u16.get_mut(g_idx as usize) {
                        *slot = (*slot).min(pos + u_off);
                    }
                }
                for (gi, &gid) in gids.iter().enumerate() {
                    let adv = advances.get(gi).copied().unwrap_or(0.0).max(0.0);
                    let off = offsets.get(gi).copied().unwrap_or_default();
                    glyphs_out.push(ShapedUiGlyph {
                        face_id,
                        glyph_id: gid,
                        pos_x_dip: pen_x + off.advanceOffset,
                        pos_y_dip: off.ascenderOffset,
                        advance_dip: adv,
                    });
                    glyph_clusters.push(glyph_to_u16[gi]);
                    pen_x += adv;
                }
            } else {
                let mut sub = pos;
                while sub < run_end {
                    let Some((sch, sstep)) = decode_utf16_scalar(utf16, sub) else {
                        sub += 1;
                        continue;
                    };
                    if let Some(gid) = lookup_single_glyph(&run_face, sch as u32) {
                        let adv = face_glyph_advance_dip(&run_face, gid, em_size_dip)
                            .unwrap_or(font.metrics().cell_w_dip);
                        glyphs_out.push(ShapedUiGlyph {
                            face_id,
                            glyph_id: gid,
                            pos_x_dip: pen_x,
                            pos_y_dip: 0.0,
                            advance_dip: adv,
                        });
                        glyph_clusters.push(sub);
                        pen_x += adv;
                    }
                    sub += sstep;
                }
            }
            pos = run_end;
        }
        (glyphs_out, glyph_clusters, pen_x)
    }

    /// Shapes (with caching) and pre-rasterizes every glyph of a `UiTextRun` at exact 1:1
    /// physical pixels for `em_size_dip * scale` BEFORE D3D11 render targets are bound.
    pub fn prerasterize_ui_text_run(
        &mut self,
        font: &DWriteFontContext,
        text: &str,
        bold: bool,
        scale: f32,
        max_w: f32,
        ellipsis: bool,
    ) -> Option<Arc<ShapedUiLine>> {
        if text.is_empty() {
            return None;
        }
        let (cache_key, effective_em_dip) =
            Self::quantize_ui_line_key(font, text, bold, scale, max_w, ellipsis);
        let em_q = cache_key.em_q;

        let line = if let Some(cached) = self.ui_line_cache.get(&cache_key) {
            Arc::clone(cached)
        } else {
            let style = FontStyleKey {
                bold,
                italic: false,
            };
            let (ascent_px, descent_px) = font.vertical_metrics_px_for_em_dip(effective_em_dip);
            let utf16: Vec<u16> = text.encode_utf16().collect();
            let (mut glyphs, clusters, mut total_w) =
                self.shape_ui_utf16_runs(font, &utf16, style, effective_em_dip);

            if cache_key.trunc_w_q != 0 && total_w > max_w + 0.25 {
                let ell_utf16: Vec<u16> = "\u{2026}".encode_utf16().collect();
                let (ell_glyphs, _, ell_w) =
                    self.shape_ui_utf16_runs(font, &ell_utf16, style, effective_em_dip);
                if max_w < ell_w {
                    glyphs.clear();
                    total_w = 0.0;
                } else {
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
                        let cluster_w: f32 = glyphs[i..j].iter().map(|g| g.advance_dip).sum();
                        if prefix_w + cluster_w <= budget + 0.05 {
                            prefix_w += cluster_w;
                            keep = j;
                            i = j;
                        } else {
                            break;
                        }
                    }
                    glyphs.truncate(keep);
                    for mut eg in ell_glyphs {
                        eg.pos_x_dip += prefix_w;
                        glyphs.push(eg);
                    }
                    total_w = prefix_w + ell_w;
                }
            }

            let shaped = Arc::new(ShapedUiLine {
                em_size_dip: effective_em_dip,
                em_q,
                ascent_px,
                descent_px,
                width_dip: total_w,
                glyphs,
            });
            if self.ui_line_cache.len() >= 512 {
                self.ui_line_cache.clear();
            }
            self.ui_line_cache.insert(cache_key, Arc::clone(&shaped));
            shaped
        };

        let start_gen = self.generation();
        for sg in &line.glyphs {
            let gkey = UiGlyphKey {
                face_id: sg.face_id,
                glyph_id: sg.glyph_id,
                em_q,
            };
            if self.ui_glyph_cache.contains_key(&gkey) {
                continue;
            }
            let Some(face) = self.ui_face_pool.get(sg.face_id as usize).cloned() else {
                continue;
            };
            let mut gids = SmallVec::new();
            gids.push(sg.glyph_id);
            let single = ShapedRun {
                face,
                glyph_indices: gids,
                advances_dip: SmallVec::new(),
                offsets_dip: SmallVec::new(),
                has_placements: false,
            };
            if let Some(entry) = self
                .rasterize_color_at_em(font, &single, effective_em_dip)
                .or_else(|| self.rasterize_cleartype_at_em(font, &single, effective_em_dip))
            {
                self.ui_glyph_cache.insert(gkey, entry);
            }
            if self.generation() != start_gen {
                break;
            }
        }
        Some(line)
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
            ligature: false,
            target_height_px: 0,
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
            ligature: false,
            target_height_px: 0,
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

    /// Read-only lookup of an already-rasterized height-targeted glyph entry (never invokes
    /// Direct2D or mutates GPU resources, so it is safe to call while D3D11 render targets are bound).
    pub fn get_cached_at_height(
        &self,
        grapheme: &[char],
        bold: bool,
        italic: bool,
        target_height_px: u32,
    ) -> Option<AtlasEntry> {
        if grapheme.is_empty() || target_height_px == 0 {
            return None;
        }
        let key = AtlasCacheKey {
            grapheme: SmallVec::from_slice(grapheme),
            bold,
            italic,
            ligature: false,
            target_height_px,
        };
        self.cache.get(&key).copied()
    }

    /// Rasterizes (or fetches from cache) a glyph sized so that `ascent + descent` fits crisply
    /// within `target_height_px` physical pixels, recording the height-specific `height_ascent_px`
    /// on the returned [`AtlasEntry`].
    pub fn get_or_insert_at_height(
        &mut self,
        font: &DWriteFontContext,
        grapheme: &[char],
        bold: bool,
        italic: bool,
        target_height_px: u32,
    ) -> Option<AtlasEntry> {
        if grapheme.is_empty() || target_height_px == 0 {
            return None;
        }
        let key = AtlasCacheKey {
            grapheme: SmallVec::from_slice(grapheme),
            bold,
            italic,
            ligature: false,
            target_height_px,
        };
        if let Some(&entry) = self.cache.get(&key) {
            return Some(entry);
        }

        let (_effective_pt, effective_em_dip, height_ascent_px) =
            font.effective_size_for_height_px(target_height_px);
        let style = FontStyleKey { bold, italic };
        let shaped = font.shape_grapheme_at_em(grapheme, style, effective_em_dip)?;

        let mut entry = self
            .rasterize_color_at_em(font, &shaped, effective_em_dip)
            .or_else(|| self.rasterize_cleartype_at_em(font, &shaped, effective_em_dip))?;
        entry.height_ascent_px = height_ascent_px;

        self.cache.insert(key, entry);
        Some(entry)
    }

    /// Read-only lookup of an already-cached programming ligature entry (positive or negative).
    pub fn get_cached_ligature(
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
            ligature: true,
            target_height_px: 0,
        };
        self.cache.get(&key).copied()
    }

    /// Shapes and rasterizes a programming operator ligature strictly on the primary style face.
    /// Caches a negative `fallback_per_cell: true` sentinel if shaping fails, placements are
    /// absent, no OpenType substitution occurred, or the rasterized ink exceeds `MAX_GLYPH_DIM`.
    pub fn get_or_rasterize_ligature(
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
            ligature: true,
            target_height_px: 0,
        };
        if let Some(&entry) = self.cache.get(&key) {
            return Some(entry);
        }

        let style = FontStyleKey { bold, italic };
        if let Some(shaped) = font.shape_ligature_on_primary(grapheme, style)
            && let Some(entry) = self.rasterize_cleartype(font, &shaped)
            && entry.w > 0
            && entry.h > 0
        {
            self.cache.insert(key, entry);
            return Some(entry);
        }

        self.cache.insert(key, NEGATIVE_LIGATURE_ENTRY);
        Some(NEGATIVE_LIGATURE_ENTRY)
    }

    /// Read-only lookup of an already-cached procedural anti-aliased monochrome mask.
    pub fn get_cached_procedural_mask(&self, ch: char, w_px: u32, h_px: u32) -> Option<AtlasEntry> {
        self.procedural_cache.get(&(ch, w_px, h_px)).copied()
    }

    /// Rasterizes a procedural anti-aliased glyph (Powerline, rounded corners, diagonals) once at
    /// exact physical dimensions `(w_px, h_px)` and uploads it into `text_gpu`.
    pub fn get_or_rasterize_procedural_mask(
        &mut self,
        ch: char,
        w_px: u32,
        h_px: u32,
    ) -> Option<AtlasEntry> {
        if w_px == 0
            || h_px == 0
            || w_px > MAX_ATLAS_SIZE - ATLAS_PADDING * 2
            || h_px > MAX_ATLAS_SIZE - ATLAS_PADDING * 2
        {
            return None;
        }
        let key = (ch, w_px, h_px);
        if let Some(&entry) = self.procedural_cache.get(&key) {
            return Some(entry);
        }

        let mask = dorat_client::rasterize_procedural_mask(ch, w_px, h_px)?;
        let pixel_count = (w_px as usize).checked_mul(h_px as usize)?;
        if mask.len() != pixel_count {
            return None;
        }

        let need = pixel_count.checked_mul(4)?;
        if need > self.rgba_buf.len() {
            self.rgba_buf.resize(need, 0);
        }
        for (i, &cov) in mask.iter().enumerate() {
            let dst = i * 4;
            self.rgba_buf[dst] = cov;
            self.rgba_buf[dst + 1] = cov;
            self.rgba_buf[dst + 2] = cov;
            self.rgba_buf[dst + 3] = 0xFF;
        }

        let (ax, ay) = self.allocate_text_region(w_px, h_px)?;
        let dst_box = D3D11_BOX {
            left: ax,
            top: ay,
            front: 0,
            right: ax + w_px,
            bottom: ay + h_px,
            back: 1,
        };
        let rgba_pitch = w_px * 4;
        unsafe {
            self.ctx.UpdateSubresource(
                &self.text_gpu.texture,
                0,
                Some(&dst_box),
                self.rgba_buf.as_ptr() as *const c_void,
                rgba_pitch,
                0,
            );
        }

        let entry = AtlasEntry {
            x: ax,
            y: ay,
            w: w_px,
            h: h_px,
            bearing_x: 0,
            bearing_y: 0,
            is_color: false,
            is_mask: true,
            fallback_per_cell: false,
            height_ascent_px: 0.0,
        };
        self.procedural_cache.insert(key, entry);
        Some(entry)
    }

    fn reset_text_atlas(&mut self) -> Result<(), GuiError> {
        let text_gpu = create_text_atlas_gpu(&self.device, self.text_packer.size)?;
        self.text_gpu = text_gpu;
        self.text_packer.reset();
        self.cache.retain(|_, v| v.is_color);
        self.ui_glyph_cache.retain(|_, v| v.is_color);
        self.procedural_cache.clear();
        self.text_generation = self.text_generation.wrapping_add(1);
        Ok(())
    }

    fn prepare_text_allocation_space(&mut self, w: u32, h: u32) -> bool {
        if self.text_packer.can_alloc(w, h) {
            return true;
        }

        // Grow text texture up to MAX_ATLAS_SIZE (1024 -> 2048 -> 4096), preserving text glyphs.
        while self.text_packer.size < MAX_ATLAS_SIZE {
            let old_size = self.text_packer.size;
            let new_size = (old_size * 2).min(MAX_ATLAS_SIZE);
            if !self.grow_text_texture(old_size, new_size) {
                break;
            }
            if self.text_packer.can_alloc(w, h) {
                return true;
            }
        }

        // Text atlas reached 4096×4096 and filled up: evict ONLY text & procedural entries,
        // leaving color_atlas intact.
        if let Err(err) = self.reset_text_atlas() {
            tracing::warn!(error = %err, "failed to recreate full D3D11 text glyph atlas");
            return false;
        }
        self.text_packer.can_alloc(w, h)
    }

    fn allocate_text_region(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if !self.prepare_text_allocation_space(w, h) {
            return None;
        }
        self.text_packer.alloc(w, h)
    }

    fn grow_text_texture(&mut self, old_size: u32, new_size: u32) -> bool {
        let Ok(new_gpu) = create_text_atlas_gpu(&self.device, new_size) else {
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
                &self.text_gpu.texture,
                0,
                Some(&src_box),
            );
        }
        self.text_gpu = new_gpu;
        self.text_packer.grow(new_size);
        tracing::debug!(old_size, new_size, "grew Windows D3D11 text glyph atlas");
        true
    }

    fn ensure_color_atlas(&mut self, font: &DWriteFontContext) -> Option<()> {
        if self.color_gpu.is_some() {
            return Some(());
        }
        let d2d_factory = self.d2d_factory.as_ref()?;
        let gpu = create_color_atlas_gpu(
            &self.device,
            self.color_packer.size,
            d2d_factory,
            font.rendering_params(),
            font.metrics().dpi_scale,
        )
        .ok()?;
        self.color_gpu = Some(gpu);
        Some(())
    }

    fn reset_color_atlas(&mut self, font: &DWriteFontContext) -> Result<(), GuiError> {
        let d2d_factory = self
            .d2d_factory
            .as_ref()
            .ok_or_else(|| GuiError::Platform("Direct2D factory unavailable".to_string()))?;
        let color_gpu = create_color_atlas_gpu(
            &self.device,
            self.color_packer.size,
            d2d_factory,
            font.rendering_params(),
            font.metrics().dpi_scale,
        )?;
        self.color_gpu = Some(color_gpu);
        self.color_packer.reset();
        self.cache.retain(|_, v| !v.is_color);
        self.ui_glyph_cache.retain(|_, v| !v.is_color);
        self.color_generation = self.color_generation.wrapping_add(1);
        Ok(())
    }

    fn prepare_color_allocation_space(&mut self, w: u32, h: u32, font: &DWriteFontContext) -> bool {
        if self.color_packer.can_alloc(w, h) {
            return true;
        }

        // Grow color texture up to MAX_ATLAS_SIZE (512 -> 1024 -> 2048 -> 4096).
        while self.color_packer.size < MAX_ATLAS_SIZE {
            let old_size = self.color_packer.size;
            let new_size = (old_size * 2).min(MAX_ATLAS_SIZE);
            if !self.grow_color_texture(old_size, new_size, font) {
                break;
            }
            if self.color_packer.can_alloc(w, h) {
                return true;
            }
        }

        // Color atlas reached 4096×4096 and filled up: evict ONLY color entries, leaving
        // text_atlas, ligature cache, and procedural masks intact.
        if let Err(err) = self.reset_color_atlas(font) {
            tracing::warn!(error = %err, "failed to recreate full D3D11 color glyph atlas");
            return false;
        }
        self.color_packer.can_alloc(w, h)
    }

    fn allocate_color_region(
        &mut self,
        w: u32,
        h: u32,
        font: &DWriteFontContext,
    ) -> Option<(u32, u32, PackerCheckpoint)> {
        if !self.prepare_color_allocation_space(w, h, font) {
            return None;
        }
        let checkpoint = self.color_packer.checkpoint();
        let (ax, ay) = self.color_packer.alloc(w, h)?;
        Some((ax, ay, checkpoint))
    }

    fn grow_color_texture(
        &mut self,
        old_size: u32,
        new_size: u32,
        font: &DWriteFontContext,
    ) -> bool {
        let Some(d2d_factory) = self.d2d_factory.as_ref() else {
            return false;
        };
        let Some(old_gpu) = self.color_gpu.as_ref() else {
            return false;
        };
        let Ok(new_gpu) = create_color_atlas_gpu(
            &self.device,
            new_size,
            d2d_factory,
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
                &old_gpu.texture,
                0,
                Some(&src_box),
            );
        }
        self.color_gpu = Some(new_gpu);
        self.color_packer.grow(new_size);
        tracing::debug!(old_size, new_size, "grew Windows D3D11 color glyph atlas");
        true
    }

    /// Rasterizes a monochrome / ClearType glyph or multi-glyph cluster via
    /// `IDWriteGlyphRunAnalysis` (`DWRITE_TEXTURE_CLEARTYPE_3x1`) and uploads to the RGBA8 atlas.
    fn rasterize_cleartype(
        &mut self,
        font: &DWriteFontContext,
        shaped: &ShapedRun,
    ) -> Option<AtlasEntry> {
        self.rasterize_cleartype_at_em(font, shaped, font.metrics().em_size_dip)
    }

    fn rasterize_cleartype_at_em(
        &mut self,
        font: &DWriteFontContext,
        shaped: &ShapedRun,
        em_size_dip: f32,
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
            em_size_dip,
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
                is_mask: false,
                fallback_per_cell: false,
                height_ascent_px: 0.0,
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

        let (ax, ay) = self.allocate_text_region(w, h)?;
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
                &self.text_gpu.texture,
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
            is_mask: false,
            fallback_per_cell: false,
            height_ascent_px: 0.0,
        })
    }

    /// Rasterizes a color Emoji glyph run (COLR/CPAL, SVG, PNG/JPEG/TIFF) directly into the
    /// lazily-allocated color RGBA8 atlas texture via Direct2D (`ID2D1RenderTarget` +
    /// `ID2D1DeviceContext4`).
    fn rasterize_color(
        &mut self,
        font: &DWriteFontContext,
        shaped: &ShapedRun,
    ) -> Option<AtlasEntry> {
        self.rasterize_color_at_em(font, shaped, font.metrics().em_size_dip)
    }

    fn rasterize_color_at_em(
        &mut self,
        font: &DWriteFontContext,
        shaped: &ShapedRun,
        em_size_dip: f32,
    ) -> Option<AtlasEntry> {
        let factory4 = font.factory4()?;

        let metrics = font.metrics();
        let em_px = em_size_dip * metrics.dpi_scale;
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

        // Probe DirectWrite for color layers BEFORE allocating `color_gpu`!
        // Non-color glyphs immediately get `Err(DWRITE_E_NOCOLOR)` and return `None` without
        // ever allocating `color_gpu` or touching Direct2D.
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

        // Only lazily allocate the color atlas once a genuine color glyph run is detected.
        self.ensure_color_atlas(font)?;

        // Pass 1: union layer world bounds via Direct2D device context.
        let mut fbounds = D2D_RECT_F {
            left: f32::MAX,
            top: f32::MAX,
            right: f32::MIN,
            bottom: f32::MIN,
        };
        {
            let dc = &self.color_gpu.as_ref()?.d2d_dc;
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

        // Acquire the second color-glyph enumerator BEFORE touching the color atlas packer so
        // any failure falls back to ClearType without wasting an atlas slot or triggering growth.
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

        let (ax, ay, checkpoint) = self.allocate_color_region(w, h, font)?;

        // Re-fetch D2D render target, DC4, and brush from `self.color_gpu` AFTER
        // `allocate_color_region` in case the color atlas grew or reset!
        let color_gpu = self.color_gpu.as_ref()?;
        let rt = &color_gpu.d2d_rt;
        let brush = &color_gpu.d2d_brush;
        let dc4 = color_gpu.d2d_dc4.as_ref();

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
            self.color_packer.restore(checkpoint);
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
            is_mask: false,
            fallback_per_cell: false,
            height_ascent_px: 0.0,
        })
    }
}

fn create_text_atlas_gpu(device: &ID3D11Device, size: u32) -> Result<TextAtlasGpu, GuiError> {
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
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let mut tex_opt: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut tex_opt))
            .map_err(|e| GuiError::Platform(format!("CreateTexture2D text atlas failed: {e}")))?;
    }
    let texture = tex_opt.ok_or_else(|| {
        GuiError::Platform("CreateTexture2D text atlas returned null".to_string())
    })?;

    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    unsafe {
        device
            .CreateShaderResourceView(&texture, None, Some(&mut srv_opt))
            .map_err(|e| {
                GuiError::Platform(format!("CreateShaderResourceView text atlas failed: {e}"))
            })?;
    }
    let srv = srv_opt.ok_or_else(|| {
        GuiError::Platform("CreateShaderResourceView text atlas returned null".to_string())
    })?;

    Ok(TextAtlasGpu { texture, srv })
}

fn create_color_atlas_gpu(
    device: &ID3D11Device,
    size: u32,
    d2d_factory: &ID2D1Factory,
    rendering_params: &IDWriteRenderingParams,
    dpi_scale: f32,
) -> Result<ColorAtlasGpu, GuiError> {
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
            .map_err(|e| GuiError::Platform(format!("CreateTexture2D color atlas failed: {e}")))?;
    }
    let texture = tex_opt.ok_or_else(|| {
        GuiError::Platform("CreateTexture2D color atlas returned null".to_string())
    })?;

    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    unsafe {
        device
            .CreateShaderResourceView(&texture, None, Some(&mut srv_opt))
            .map_err(|e| {
                GuiError::Platform(format!("CreateShaderResourceView color atlas failed: {e}"))
            })?;
    }
    let srv = srv_opt.ok_or_else(|| {
        GuiError::Platform("CreateShaderResourceView color atlas returned null".to_string())
    })?;

    let surface: IDXGISurface = texture
        .cast()
        .map_err(|e| GuiError::Platform(format!("color atlas IDXGISurface cast failed: {e}")))?;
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
    let d2d_rt = unsafe {
        d2d_factory
            .CreateDxgiSurfaceRenderTarget(&surface, &props)
            .map_err(|e| {
                GuiError::Platform(format!("CreateDxgiSurfaceRenderTarget failed: {e}"))
            })?
    };
    unsafe {
        d2d_rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        d2d_rt.SetTextRenderingParams(rendering_params);
        let dpi = 96.0 * dpi_scale;
        d2d_rt.SetDpi(dpi, dpi);
    }
    let d2d_dc: ID2D1DeviceContext = d2d_rt.cast().map_err(|e| {
        GuiError::Platform(format!("color atlas ID2D1DeviceContext cast failed: {e}"))
    })?;
    unsafe {
        d2d_dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
    }
    let d2d_dc4 = d2d_dc.cast::<ID2D1DeviceContext4>().ok();
    let white = D2D1_COLOR_F {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    let d2d_brush = unsafe {
        d2d_rt
            .CreateSolidColorBrush(&white, None)
            .map_err(|e| GuiError::Platform(format!("CreateSolidColorBrush failed: {e}")))?
    };

    Ok(ColorAtlasGpu {
        texture,
        srv,
        d2d_rt,
        d2d_dc,
        d2d_dc4,
        d2d_brush,
    })
}
