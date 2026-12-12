//! Embedded 64-icon modernized Macintosh workspace icon sprite atlas (`512x512` premultiplied BGRA),
//! 16-icon UI control sprite atlas (`256x256` premultiplied BGRA), and application icon assets
//! shared across macOS Metal and Windows D3D11 renderers.

use std::io::Read;
use std::sync::OnceLock;

use dorat_core::icons::{UI_ICON_COUNT, WORKSPACE_ICON_COUNT};
use flate2::read::ZlibDecoder;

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

const WORKSPACE_ICON_ATLAS_ZLIB: &[u8] =
    include_bytes!("../../../assets/icons/workspaces/atlas-512.bgra.zlib");

const UI_ICON_ATLAS_ZLIB: &[u8] =
    include_bytes!("../../../assets/icons/ui/ui-atlas-256.bgra.zlib");

/// Embedded 128x128 PNG of the dorat application icon (used for bare-CLI macOS Dock fallback).
pub const APP_ICON_PNG_128: &[u8] = include_bytes!("../../../assets/icons/app/dorat-128.png");

/// Embedded multi-resolution Windows `.ico` (16..256px) for Win32 runtime window-icon fallback.
pub const APP_ICON_ICO: &[u8] = include_bytes!("../../../assets/icons/app/dorat.ico");

static DECODED_ATLAS: OnceLock<Vec<u8>> = OnceLock::new();
static DECODED_UI_ATLAS: OnceLock<Vec<u8>> = OnceLock::new();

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
}
