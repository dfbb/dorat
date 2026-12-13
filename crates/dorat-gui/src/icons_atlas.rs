//! Embedded 64-icon modernized Macintosh workspace icon sprite atlas (`512x512` premultiplied BGRA),
//! 16-icon UI control sprite atlas (`256x256` premultiplied BGRA), and application icon assets
//! shared across macOS Metal and Windows D3D11 renderers.

use std::borrow::Cow;
use std::io::{Read, Write};
use std::sync::OnceLock;

use dorat_core::icons::{STATUS_ICON_FRAME_COUNT, UI_ICON_COUNT, WORKSPACE_ICON_COUNT};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::{Compression, Crc};

/// Square atlas side length in texels (`8 x 8` grid of `64 x 64` tiles = `512 x 512`).
pub const ICON_ATLAS_DIM: u32 = 512;

/// Single icon tile width/height in texels inside the atlas.
pub const ICON_TILE_PX: u32 = 64;

/// Number of icon columns/rows per side in the `8 x 8` atlas grid.
pub const ICON_GRID_COLS: u32 = 8;

/// Expected byte length of the decompressed `512 x 512` premultiplied BGRA8 atlas.
pub const ICON_ATLAS_BYTE_LEN: usize = (ICON_ATLAS_DIM as usize) * (ICON_ATLAS_DIM as usize) * 4;

/// Square UI icon atlas side length in texels (`4 x 4` grid of `64 x 64` tiles = `256 x 256`).
pub const UI_ICON_ATLAS_DIM: u32 = 256;

/// Single UI icon tile width/height in texels inside the UI atlas.
pub const UI_ICON_TILE_PX: u32 = 64;

/// Number of UI icon columns/rows per side in the `4 x 4` UI atlas grid.
pub const UI_ICON_GRID_COLS: u32 = 4;

/// Expected byte length of the decompressed `256 x 256` premultiplied BGRA8 UI icon atlas.
pub const UI_ICON_ATLAS_BYTE_LEN: usize =
    (UI_ICON_ATLAS_DIM as usize) * (UI_ICON_ATLAS_DIM as usize) * 4;

/// Square status icon atlas side length in texels (`8 x 8` grid of `64 x 64` tiles = `512 x 512`).
/// Rows `0..4` store the 40 animation frames (`5 states x 8 frames`); rows `5..7` are transparent.
pub const STATUS_ICON_ATLAS_DIM: u32 = 512;

/// Single status icon tile width/height in texels inside the status atlas.
pub const STATUS_ICON_TILE_PX: u32 = 64;

/// Number of status icon columns/rows per side in the `8 x 8` status atlas grid.
pub const STATUS_ICON_GRID_COLS: u32 = 8;

/// Expected byte length of the decompressed `512 x 512` premultiplied BGRA8 status icon atlas.
pub const STATUS_ICON_ATLAS_BYTE_LEN: usize =
    (STATUS_ICON_ATLAS_DIM as usize) * (STATUS_ICON_ATLAS_DIM as usize) * 4;

const WORKSPACE_ICON_ATLAS_ZLIB: &[u8] =
    include_bytes!("../../../assets/icons/workspaces/atlas-512.bgra.zlib");

const UI_ICON_ATLAS_ZLIB: &[u8] =
    include_bytes!("../../../assets/icons/ui/ui-atlas-256.bgra.zlib");

const STATUS_ICON_ATLAS_ZLIB: &[u8] =
    include_bytes!("../../../assets/icons/status/status-atlas-512.bgra.zlib");

/// Embedded 128x128 PNG of the dorat application icon (used for bare-CLI macOS Dock fallback).
pub const APP_ICON_PNG_128: &[u8] = include_bytes!("../../../assets/icons/app/dorat-128.png");

/// Side length in pixels of generated runtime application icons (`128 x 128`, matching `APP_ICON_PNG_128`).
pub const APP_ICON_DIM: u32 = 128;

/// Embedded multi-resolution Windows `.ico` (16..256px) for Win32 runtime window-icon fallback.
pub const APP_ICON_ICO: &[u8] = include_bytes!("../../../assets/icons/app/dorat.ico");

static DECODED_ATLAS: OnceLock<Vec<u8>> = OnceLock::new();
static DECODED_UI_ATLAS: OnceLock<Vec<u8>> = OnceLock::new();
static DECODED_STATUS_ATLAS: OnceLock<Vec<u8>> = OnceLock::new();

/// Returns the lazily zlib-decompressed `512 x 512` premultiplied BGRA8 workspace icon atlas.
///
/// Both macOS Metal (`MTLPixelFormat::BGRA8Unorm`) and Windows Direct3D 11
/// (`DXGI_FORMAT_B8G8R8A8_UNORM`) upload these exact bytes directly with zero swizzling.
pub fn workspace_icon_atlas_bgra() -> &'static [u8] {
    DECODED_ATLAS
        .get_or_init(|| {
            let mut decoder = ZlibDecoder::new(WORKSPACE_ICON_ATLAS_ZLIB);
            let mut out = Vec::with_capacity(ICON_ATLAS_BYTE_LEN);
            decoder
                .read_to_end(&mut out)
                .expect("embedded workspace icon atlas zlib stream must be valid");
            assert_eq!(
                out.len(),
                ICON_ATLAS_BYTE_LEN,
                "embedded workspace icon atlas must decode to 512x512 BGRA8 ({ICON_ATLAS_BYTE_LEN} bytes)"
            );
            out
        })
        .as_slice()
}

/// Computes the texel origin `(uv_x, uv_y)` inside the `512 x 512` atlas for icon index `0..63`.
/// Any out-of-range index safely clamps/falls back to `0` (`terminal`, the default icon).
#[inline]
pub fn workspace_icon_uv_px(icon_index: u8) -> (f32, f32) {
    let idx = if (icon_index as usize) < WORKSPACE_ICON_COUNT {
        u32::from(icon_index)
    } else {
        0
    };
    let col = idx % ICON_GRID_COLS;
    let row = idx / ICON_GRID_COLS;
    ((col * ICON_TILE_PX) as f32, (row * ICON_TILE_PX) as f32)
}

/// Returns the lazily zlib-decompressed `256 x 256` premultiplied BGRA8 UI control icon atlas.
///
/// Both macOS Metal (`MTLPixelFormat::BGRA8Unorm`) and Windows Direct3D 11
/// (`DXGI_FORMAT_B8G8R8A8_UNORM`) upload these exact bytes directly with zero swizzling.
pub fn ui_icon_atlas_bgra() -> &'static [u8] {
    DECODED_UI_ATLAS
        .get_or_init(|| {
            let mut decoder = ZlibDecoder::new(UI_ICON_ATLAS_ZLIB);
            let mut out = Vec::with_capacity(UI_ICON_ATLAS_BYTE_LEN);
            decoder
                .read_to_end(&mut out)
                .expect("embedded UI icon atlas zlib stream must be valid");
            assert_eq!(
                out.len(),
                UI_ICON_ATLAS_BYTE_LEN,
                "embedded UI icon atlas must decode to 256x256 BGRA8 ({UI_ICON_ATLAS_BYTE_LEN} bytes)"
            );
            out
        })
        .as_slice()
}

/// Computes the texel origin `(uv_x, uv_y)` inside the `256 x 256` UI atlas for icon index `0..15`.
/// Any out-of-range index safely falls back to `0` (`settings`, the first UI icon).
#[inline]
pub fn ui_icon_uv_px(icon_index: u8) -> (f32, f32) {
    let idx = if (icon_index as usize) < UI_ICON_COUNT {
        u32::from(icon_index)
    } else {
        0
    };
    let col = idx % UI_ICON_GRID_COLS;
    let row = idx / UI_ICON_GRID_COLS;
    ((col * UI_ICON_TILE_PX) as f32, (row * UI_ICON_TILE_PX) as f32)
}

/// Returns the lazily zlib-decompressed `512 x 512` premultiplied BGRA8 status icon atlas.
///
/// Both macOS Metal (`MTLPixelFormat::BGRA8Unorm`) and Windows Direct3D 11
/// (`DXGI_FORMAT_B8G8R8A8_UNORM`) upload these exact bytes directly with zero swizzling.
pub fn status_icon_atlas_bgra() -> &'static [u8] {
    DECODED_STATUS_ATLAS
        .get_or_init(|| {
            let mut decoder = ZlibDecoder::new(STATUS_ICON_ATLAS_ZLIB);
            let mut out = Vec::with_capacity(STATUS_ICON_ATLAS_BYTE_LEN);
            decoder
                .read_to_end(&mut out)
                .expect("embedded status icon atlas zlib stream must be valid");
            assert_eq!(
                out.len(),
                STATUS_ICON_ATLAS_BYTE_LEN,
                "embedded status icon atlas must decode to 512x512 BGRA8 ({STATUS_ICON_ATLAS_BYTE_LEN} bytes)"
            );
            out
        })
        .as_slice()
}

/// Computes the texel origin `(uv_x, uv_y)` inside the `512 x 512` status atlas for frame index
/// `0..39`. Any out-of-range index safely falls back to `0` (`working` frame 0).
#[inline]
pub fn status_icon_uv_px(frame_index: u8) -> (f32, f32) {
    let idx = if (frame_index as usize) < STATUS_ICON_FRAME_COUNT {
        u32::from(frame_index)
    } else {
        0
    };
    let col = idx % STATUS_ICON_GRID_COLS;
    let row = idx / STATUS_ICON_GRID_COLS;
    (
        (col * STATUS_ICON_TILE_PX) as f32,
        (row * STATUS_ICON_TILE_PX) as f32,
    )
}

/// Normalizes an optional active workspace icon index to a valid preset index (`0..64`),
/// returning `0` (the default `dorat` application icon) for `None` or out-of-range values.
#[inline]
pub fn resolve_workspace_app_icon_index(active_icon: Option<u8>) -> u8 {
    match active_icon {
        Some(idx) if (idx as usize) < WORKSPACE_ICON_COUNT => idx,
        _ => 0,
    }
}

/// Returns PNG bytes for the macOS/runtime application icon representing `icon_index`.
///
/// Uses the high-detail default `APP_ICON_PNG_128` for `None`, index `0` (`"terminal"`), or any
/// out-of-range index, and renders a crisp `128 x 128` straight-RGBA PNG from the embedded
/// premultiplied BGRA8 workspace icon atlas for indices `1..WORKSPACE_ICON_COUNT`.
pub fn app_icon_png_for_workspace(icon_index: Option<u8>) -> Cow<'static, [u8]> {
    match resolve_workspace_app_icon_index(icon_index) {
        0 => Cow::Borrowed(APP_ICON_PNG_128),
        idx => Cow::Owned(workspace_icon_png_128(idx)),
    }
}

/// Extracts workspace icon tile `icon_index` (`0..63`, out-of-range clamped to `0`) from the
/// `512 x 512` premultiplied BGRA8 atlas, bilinearly upscales `64 x 64 -> 128 x 128` in
/// premultiplied space (avoiding dark alpha fringes), un-premultiplies to straight RGBA8,
/// and encodes a valid 8-bit RGBA PNG.
pub fn workspace_icon_png_128(icon_index: u8) -> Vec<u8> {
    let atlas = workspace_icon_atlas_bgra();
    let (ux, uy) = workspace_icon_uv_px(icon_index);
    let ox = ux as usize;
    let oy = uy as usize;
    let atlas_w = ICON_ATLAS_DIM as usize;
    let tile = ICON_TILE_PX as usize;
    let dst = APP_ICON_DIM as usize;

    let sample = |x: usize, y: usize| -> [f32; 4] {
        let off = ((oy + y) * atlas_w + (ox + x)) * 4;
        [
            f32::from(atlas[off]),     // premultiplied B
            f32::from(atlas[off + 1]), // premultiplied G
            f32::from(atlas[off + 2]), // premultiplied R
            f32::from(atlas[off + 3]), // A
        ]
    };

    let mut scanlines = Vec::with_capacity(dst * (1 + dst * 4));
    let scale = (tile as f32) / (dst as f32);
    let max_src = (tile - 1) as f32;
    for dy in 0..dst {
        scanlines.push(0u8); // PNG filter type 0 (None)
        let sy = ((dy as f32 + 0.5) * scale - 0.5).clamp(0.0, max_src);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(tile - 1);
        let fy = sy - y0 as f32;
        for dx in 0..dst {
            let sx = ((dx as f32 + 0.5) * scale - 0.5).clamp(0.0, max_src);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(tile - 1);
            let fx = sx - x0 as f32;

            let p00 = sample(x0, y0);
            let p10 = sample(x1, y0);
            let p01 = sample(x0, y1);
            let p11 = sample(x1, y1);
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;

            let b = p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11;
            let g = p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11;
            let r = p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11;
            let a = p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11;

            let a_u8 = a.round().clamp(0.0, 255.0) as u8;
            if a_u8 == 0 {
                scanlines.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let inv = 255.0 / a.max(1.0);
                let r_u8 = (r * inv).round().clamp(0.0, 255.0) as u8;
                let g_u8 = (g * inv).round().clamp(0.0, 255.0) as u8;
                let b_u8 = (b * inv).round().clamp(0.0, 255.0) as u8;
                scanlines.extend_from_slice(&[r_u8, g_u8, b_u8, a_u8]);
            }
        }
    }

    encode_rgba_png(APP_ICON_DIM, APP_ICON_DIM, &scanlines)
}

fn encode_rgba_png(width: u32, height: u32, filtered_scanlines: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(filtered_scanlines)
        .expect("zlib encoder write to Vec cannot fail");
    let compressed = enc
        .finish()
        .expect("zlib encoder finish to Vec cannot fail");

    let mut out = Vec::with_capacity(64 + compressed.len());
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type RGBA
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace
    write_png_chunk(&mut out, *b"IHDR", &ihdr);
    write_png_chunk(&mut out, *b"IDAT", &compressed);
    write_png_chunk(&mut out, *b"IEND", &[]);
    out
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).expect("PNG chunk length fits u32");
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let mut crc = Crc::new();
    crc.update(&chunk_type);
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icon_atlas_decompresses_to_exact_512x512_bgra() {
        let bytes = workspace_icon_atlas_bgra();
        assert_eq!(bytes.len(), ICON_ATLAS_BYTE_LEN);
        // Verify non-empty alpha across multiple tiles (default terminal=0 and compass=63)
        let tile_has_alpha = |idx: u8| {
            let (ux, uy) = workspace_icon_uv_px(idx);
            let ux = ux as usize;
            let uy = uy as usize;
            for y in uy..(uy + ICON_TILE_PX as usize) {
                for x in ux..(ux + ICON_TILE_PX as usize) {
                    if bytes[(y * ICON_ATLAS_DIM as usize + x) * 4 + 3] > 0 {
                        return true;
                    }
                }
            }
            false
        };
        assert!(tile_has_alpha(0), "default terminal icon tile must have opaque pixels");
        assert!(tile_has_alpha(63), "last compass icon tile must have opaque pixels");
    }

    #[test]
    fn icon_uv_fallback_handles_out_of_range() {
        assert_eq!(workspace_icon_uv_px(0), (0.0, 0.0));
        assert_eq!(workspace_icon_uv_px(9), (64.0, 64.0));
        assert_eq!(workspace_icon_uv_px(63), (448.0, 448.0));
        assert_eq!(workspace_icon_uv_px(99), (0.0, 0.0));
    }

    #[test]
    fn embedded_ui_icon_atlas_decompresses_to_exact_256x256_bgra() {
        let bytes = ui_icon_atlas_bgra();
        assert_eq!(bytes.len(), 256 * 256 * 4);
        assert_eq!(bytes.len(), UI_ICON_ATLAS_BYTE_LEN);

        for idx in 0..UI_ICON_COUNT {
            let (ux, uy) = ui_icon_uv_px(idx as u8);
            let ux = ux as usize;
            let uy = uy as usize;
            let mut has_alpha = false;
            for y in uy..(uy + UI_ICON_TILE_PX as usize) {
                for x in ux..(ux + UI_ICON_TILE_PX as usize) {
                    if bytes[(y * UI_ICON_ATLAS_DIM as usize + x) * 4 + 3] > 0 {
                        has_alpha = true;
                        break;
                    }
                }
                if has_alpha {
                    break;
                }
            }
            assert!(has_alpha, "UI icon tile {idx} must have opaque pixels");
        }
    }

    #[test]
    fn ui_icon_uv_px_covers_all_16_tiles_and_clamps_out_of_range() {
        for idx in 0..UI_ICON_COUNT {
            let col = (idx as u32) % UI_ICON_GRID_COLS;
            let row = (idx as u32) / UI_ICON_GRID_COLS;
            assert_eq!(
                ui_icon_uv_px(idx as u8),
                ((col * UI_ICON_TILE_PX) as f32, (row * UI_ICON_TILE_PX) as f32)
            );
        }
        assert_eq!(ui_icon_uv_px(0), (0.0, 0.0));
        assert_eq!(ui_icon_uv_px(3), (192.0, 0.0));
        assert_eq!(ui_icon_uv_px(4), (0.0, 64.0));
        assert_eq!(ui_icon_uv_px(15), (192.0, 192.0));
        assert_eq!(ui_icon_uv_px(16), (0.0, 0.0));
        assert_eq!(ui_icon_uv_px(255), (0.0, 0.0));
    }

    #[test]
    fn embedded_status_icon_atlas_decompresses_to_exact_512x512_bgra() {
        let bytes = status_icon_atlas_bgra();
        assert_eq!(bytes.len(), 512 * 512 * 4);
        assert_eq!(bytes.len(), STATUS_ICON_ATLAS_BYTE_LEN);

        // Rows 0..4 (40 frames) must each have non-zero alpha pixels and unique in-bounds UVs.
        for idx in 0..STATUS_ICON_FRAME_COUNT {
            let (ux, uy) = status_icon_uv_px(idx as u8);
            let col = (idx as u32) % STATUS_ICON_GRID_COLS;
            let row = (idx as u32) / STATUS_ICON_GRID_COLS;
            assert_eq!(
                (ux, uy),
                (
                    (col * STATUS_ICON_TILE_PX) as f32,
                    (row * STATUS_ICON_TILE_PX) as f32
                )
            );
            let ux = ux as usize;
            let uy = uy as usize;
            let mut has_alpha = false;
            for y in uy..(uy + STATUS_ICON_TILE_PX as usize) {
                for x in ux..(ux + STATUS_ICON_TILE_PX as usize) {
                    if bytes[(y * STATUS_ICON_ATLAS_DIM as usize + x) * 4 + 3] > 0 {
                        has_alpha = true;
                        break;
                    }
                }
                if has_alpha {
                    break;
                }
            }
            assert!(has_alpha, "status icon frame {idx} must have opaque pixels");
        }

        // Rows 5..7 (y = 320..512) must be completely transparent.
        let pad_start_y = 5 * (STATUS_ICON_TILE_PX as usize);
        for y in pad_start_y..(STATUS_ICON_ATLAS_DIM as usize) {
            for x in 0..(STATUS_ICON_ATLAS_DIM as usize) {
                let off = (y * STATUS_ICON_ATLAS_DIM as usize + x) * 4;
                assert_eq!(
                    bytes[off + 3],
                    0,
                    "status atlas padding row pixel ({x}, {y}) must be transparent"
                );
            }
        }

        // UV boundary and out-of-range fallback assertions.
        assert_eq!(status_icon_uv_px(0), (0.0, 0.0));
        assert_eq!(status_icon_uv_px(7), (448.0, 0.0));
        assert_eq!(status_icon_uv_px(8), (0.0, 64.0));
        assert_eq!(status_icon_uv_px(39), (448.0, 256.0));
        assert_eq!(status_icon_uv_px(STATUS_ICON_FRAME_COUNT as u8), (0.0, 0.0));
        assert_eq!(status_icon_uv_px(255), (0.0, 0.0));
    }

    #[test]
    fn app_icon_png_defaults_for_terminal_and_encodes_valid_128_rgba_png_for_others() {
        assert_eq!(app_icon_png_for_workspace(None).as_ref(), APP_ICON_PNG_128);
        assert_eq!(app_icon_png_for_workspace(Some(0)).as_ref(), APP_ICON_PNG_128);
        assert_eq!(app_icon_png_for_workspace(Some(99)).as_ref(), APP_ICON_PNG_128);

        let rocket_png = app_icon_png_for_workspace(Some(7));
        let coffee_png = app_icon_png_for_workspace(Some(62));
        assert_ne!(rocket_png.as_ref(), APP_ICON_PNG_128);
        assert_ne!(rocket_png.as_ref(), coffee_png.as_ref());

        for png in [rocket_png.as_ref(), coffee_png.as_ref()] {
            assert_eq!(&png[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
            assert_eq!(&png[12..16], b"IHDR");
            assert_eq!(u32::from_be_bytes([png[16], png[17], png[18], png[19]]), APP_ICON_DIM);
            assert_eq!(u32::from_be_bytes([png[20], png[21], png[22], png[23]]), APP_ICON_DIM);
            assert_eq!(png[24], 8); // 8-bit depth
            assert_eq!(png[25], 6); // RGBA
            assert!(png.ends_with(b"IEND\xAE\x42\x60\x82"));
        }
    }
}
