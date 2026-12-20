//! Metal GPU renderer targeting a 3-slot `IOSurface`-backed `MTLTexture` ring with
//! non-blocking `DispatchSemaphore` + `MTLCommandBuffer::addCompletedHandler` synchronization.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained, DispatchSemaphore, DispatchTime};
use dorat_client::{
    GlyphKind, GlyphRequest, IconAtlasKind, IconInstance, QuadInstance, RectF, SceneFrame,
    UiFontMetrics, UiTextRun,
};
use dorat_core::config::DEFAULT_UI_FONT_SIZE;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{Message, msg_send};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};
use objc2_foundation::NSString;
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceColorSpace,
    kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use objc2_metal::{
    MTLBlendFactor, MTLBlitCommandEncoder, MTLBuffer, MTLClearColor, MTLCommandBuffer,
    MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue, MTLCreateSystemDefaultDevice,
    MTLDevice, MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat, MTLPrimitiveType, MTLRegion,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLResourceOptions, MTLScissorRect, MTLSize, MTLStorageMode,
    MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};
use objc2_quartz_core::{CALayer, CATransaction};

use crate::GuiError;
use crate::icons_atlas::{
    ICON_ATLAS_DIM, ICON_TILE_PX, STATUS_ICON_ATLAS_DIM, STATUS_ICON_TILE_PX, UI_ICON_ATLAS_DIM,
    UI_ICON_TILE_PX, status_icon_atlas_bgra, status_icon_uv_px, ui_icon_atlas_bgra, ui_icon_uv_px,
    workspace_icon_atlas_bgra, workspace_icon_uv_px,
};
use crate::macos::font::{AtlasKind, AtlasUpload, CoreTextFontAtlas, FontMetrics};

pub const MAX_SURFACE_SLOTS: usize = 3;
const INITIAL_QUAD_CAPACITY: usize = 4096;
const INITIAL_TEXT_CAPACITY: usize = 8192;
const PIXEL_FORMAT_32BGRA: i32 = 0x4247_5241; // 'BGRA' (kCVPixelFormatType_32BGRA)
const SHADER_SOURCE: &str = include_str!("shaders.metal");

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct FrameUniforms {
    viewport_pt: [f32; 2],
    viewport_px: [f32; 2],
    scale: f32,
    gray_atlas_size: f32,
    color_atlas_size: f32,
    _pad0: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct GpuQuadInst {
    pos: [f32; 2],
    size: [f32; 2],
    color: [f32; 4],
    radius: f32,
    _pad: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct GpuTextInst {
    pos_px: [f32; 2],
    size_px: [f32; 2],
    uv_px: [f32; 2],
    uv_size_px: [f32; 2],
    fg_color: [f32; 4],
    color_flag: f32,
    linear_flag: f32,
    _pad: [f32; 2],
}

const _: () = {
    assert!(std::mem::size_of::<FrameUniforms>() == 32);
    assert!(std::mem::size_of::<GpuQuadInst>() == 48);
    assert!(std::mem::size_of::<GpuTextInst>() == 64);
};

/// RAII drop guard ensuring `MTLBlitCommandEncoder::endEncoding()` is always invoked on every
/// return path (including early `?` errors) so Metal never leaks an open command encoder.
struct BlitEncoderGuard(Retained<ProtocolObject<dyn MTLBlitCommandEncoder>>);

impl BlitEncoderGuard {
    fn new(encoder: Retained<ProtocolObject<dyn MTLBlitCommandEncoder>>) -> Self {
        Self(encoder)
    }

    fn encoder(&self) -> &ProtocolObject<dyn MTLBlitCommandEncoder> {
        &self.0
    }
}

impl Drop for BlitEncoderGuard {
    fn drop(&mut self) {
        self.0.endEncoding();
    }
}

type PendingAtlasTexture = (Retained<ProtocolObject<dyn MTLTexture>>, u32, u64);

struct PendingAtlasPair {
    new_gray: Option<PendingAtlasTexture>,
    new_color: Option<PendingAtlasTexture>,
}

struct PendingAtlasCommit {
    term: PendingAtlasPair,
    ui: PendingAtlasPair,
}

struct IconDrawBatch {
    atlas: IconAtlasKind,
    start: usize,
    count: usize,
}

struct PreparedOverlayLayer {
    scissor: Option<MTLScissorRect>,
    quad_start: usize,
    quad_count: usize,
    term_glyph_start: usize,
    term_glyph_count: usize,
    ui_glyph_start: usize,
    ui_glyph_count: usize,
    icon_batches: Vec<IconDrawBatch>,
}

struct SurfaceSlot {
    surface: CFRetained<IOSurfaceRef>,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    width_px: u32,
    height_px: u32,
    in_flight: Arc<AtomicBool>,
    quad_buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    quad_capacity: usize,
    text_buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    text_capacity: usize,
    last_present_seq: u64,
}

impl SurfaceSlot {
    fn create(
        device: &ProtocolObject<dyn MTLDevice>,
        width_px: u32,
        height_px: u32,
        srgb_colorspace: Option<&CGColorSpace>,
        storage_mode: MTLStorageMode,
    ) -> Result<Self, GuiError> {
        let surface = create_iosurface(width_px, height_px, srgb_colorspace)?;
        let tex_desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                width_px as usize,
                height_px as usize,
                false,
            )
        };
        tex_desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        tex_desc.setStorageMode(storage_mode);

        let texture: Option<Retained<ProtocolObject<dyn MTLTexture>>> = unsafe {
            msg_send![
                device,
                newTextureWithDescriptor: &*tex_desc,
                iosurface: CFRetained::as_ptr(&surface).as_ptr(),
                plane: 0usize
            ]
        };
        let texture = texture.ok_or_else(|| {
            GuiError::Platform("failed to bind MTLTexture to IOSurface".to_string())
        })?;

        let quad_buffer = create_shared_buffer(
            device,
            INITIAL_QUAD_CAPACITY * std::mem::size_of::<GpuQuadInst>(),
        )?;
        let text_buffer = create_shared_buffer(
            device,
            INITIAL_TEXT_CAPACITY * std::mem::size_of::<GpuTextInst>(),
        )?;

        Ok(Self {
            surface,
            texture,
            width_px,
            height_px,
            in_flight: Arc::new(AtomicBool::new(false)),
            quad_buffer,
            quad_capacity: INITIAL_QUAD_CAPACITY,
            text_buffer,
            text_capacity: INITIAL_TEXT_CAPACITY,
            last_present_seq: 0,
        })
    }

    fn ensure_quad_capacity(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        needed: usize,
    ) -> Result<(), GuiError> {
        if needed <= self.quad_capacity {
            return Ok(());
        }
        let next = needed.next_power_of_two().max(INITIAL_QUAD_CAPACITY);
        self.quad_buffer = create_shared_buffer(device, next * std::mem::size_of::<GpuQuadInst>())?;
        self.quad_capacity = next;
        Ok(())
    }

    fn ensure_text_capacity(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        needed: usize,
    ) -> Result<(), GuiError> {
        if needed <= self.text_capacity {
            return Ok(());
        }
        let next = needed.next_power_of_two().max(INITIAL_TEXT_CAPACITY);
        self.text_buffer = create_shared_buffer(device, next * std::mem::size_of::<GpuTextInst>())?;
        self.text_capacity = next;
        Ok(())
    }
}

/// Handle to an offscreen rendered frame backed by an `IOSurface`, synchronized asynchronously
/// via `DispatchSemaphore` signaled from `MTLCommandBuffer::addCompletedHandler`.
pub struct OffscreenFrame {
    slot_index: usize,
    surface: CFRetained<IOSurfaceRef>,
    width_px: u32,
    height_px: u32,
    completed_sem: DispatchRetained<DispatchSemaphore>,
    completed: AtomicBool,
}

impl OffscreenFrame {
    pub fn slot_index(&self) -> usize {
        self.slot_index
    }

    pub fn width_px(&self) -> u32 {
        self.width_px
    }

    pub fn height_px(&self) -> u32 {
        self.height_px
    }

    /// Waits on the `DispatchSemaphore` signaled by Metal's `addCompletedHandler` (zero
    /// `waitUntilCompleted` usage).
    pub fn wait_completed(&self, timeout: Duration) -> bool {
        if self.completed.load(Ordering::Acquire) {
            return true;
        }
        let delta_ns = i64::try_from(timeout.as_nanos()).unwrap_or(i64::MAX);
        let when = DispatchTime::NOW.time(delta_ns);
        let ok = self.completed_sem.wait(when) == 0;
        if ok {
            self.completed.store(true, Ordering::Release);
        }
        ok
    }

    /// Locks the underlying `IOSurface` read-only and copies all BGRA8 pixels out.
    pub fn read_pixels_bgra(&self) -> Result<(u32, u32, usize, Vec<u8>), GuiError> {
        if !self.completed.load(Ordering::Acquire) {
            return Err(GuiError::Platform(
                "offscreen frame read attempted before completion semaphore signaled".to_string(),
            ));
        }
        let kr = unsafe { self.surface.lock(IOSurfaceLockOptions::ReadOnly, ptr::null_mut()) };
        if kr != 0 {
            return Err(GuiError::Platform(format!(
                "IOSurfaceLock failed with kern_return_t {kr}"
            )));
        }

        let w = self.surface.width() as u32;
        let h = self.surface.height() as u32;
        let bpr = self.surface.bytes_per_row();
        let base = self.surface.base_address().as_ptr().cast::<u8>();
        let total_bytes = bpr.saturating_mul(h as usize);
        let mut out = vec![0u8; total_bytes];
        unsafe {
            ptr::copy_nonoverlapping(base, out.as_mut_ptr(), total_bytes);
            let _ = self.surface.unlock(IOSurfaceLockOptions::ReadOnly, ptr::null_mut());
        }
        Ok((w, h, bpr, out))
    }
}

pub struct MetalRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    command_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    quad_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    text_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    gray_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    gray_texture_size: u32,
    gray_texture_gen: u64,
    color_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    color_texture_size: u32,
    color_texture_gen: u64,
    ui_gray_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    ui_gray_texture_size: u32,
    ui_gray_texture_gen: u64,
    ui_color_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    ui_color_texture_size: u32,
    ui_color_texture_gen: u64,
    icon_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    ui_icon_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    status_icon_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    srgb_colorspace: Option<CFRetained<CGColorSpace>>,
    has_unified_memory: bool,
    surface_storage_mode: MTLStorageMode,
    slots: [Option<SurfaceSlot>; MAX_SURFACE_SLOTS],
    presented_slot: Arc<AtomicUsize>,
    present_seq: u64,
    presented_seq: Arc<AtomicU64>,
    in_flight_sem: DispatchRetained<DispatchSemaphore>,
    frame_deferred: Arc<AtomicBool>,
    gpu_error_repaint: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    font_atlas: CoreTextFontAtlas,
    ui_font_atlas: CoreTextFontAtlas,
}

impl Drop for MetalRenderer {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

impl MetalRenderer {
    /// Initializes a Metal + CoreText renderer without touching AppKit (`NSApplication`/`NSWindow`),
    /// safe in both live Aqua GUI sessions and headless SSH `Background` test sessions.
    pub fn new(
        font_family: &str,
        font_size_pt: f32,
        scale_factor: f32,
    ) -> Result<Self, GuiError> {
        Self::new_with_ui_font(
            font_family,
            font_size_pt,
            font_family,
            DEFAULT_UI_FONT_SIZE,
            scale_factor,
        )
    }

    /// Initializes a Metal + CoreText renderer with independent terminal and UI font atlases.
    pub fn new_with_ui_font(
        font_family: &str,
        font_size_pt: f32,
        ui_font_family: &str,
        ui_font_size_pt: f32,
        scale_factor: f32,
    ) -> Result<Self, GuiError> {
        let device = MTLCreateSystemDefaultDevice().ok_or_else(|| {
            GuiError::Platform("MTLCreateSystemDefaultDevice returned nil".to_string())
        })?;
        let command_queue = device.newCommandQueue().ok_or_else(|| {
            GuiError::Platform("MTLDevice::newCommandQueue returned nil".to_string())
        })?;

        let source = NSString::from_str(SHADER_SOURCE);
        let library = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|e| GuiError::Platform(format!("Metal shader compile failed: {e}")))?;

        let quad_vs = library
            .newFunctionWithName(&NSString::from_str("quad_vs"))
            .ok_or_else(|| GuiError::Platform("missing Metal function quad_vs".to_string()))?;
        let quad_fs = library
            .newFunctionWithName(&NSString::from_str("quad_fs"))
            .ok_or_else(|| GuiError::Platform("missing Metal function quad_fs".to_string()))?;
        let text_vs = library
            .newFunctionWithName(&NSString::from_str("text_vs"))
            .ok_or_else(|| GuiError::Platform("missing Metal function text_vs".to_string()))?;
        let text_fs = library
            .newFunctionWithName(&NSString::from_str("text_fs"))
            .ok_or_else(|| GuiError::Platform("missing Metal function text_fs".to_string()))?;

        let quad_pipeline = create_pipeline(&device, &quad_vs, &quad_fs)?;
        let text_pipeline = create_pipeline(&device, &text_vs, &text_fs)?;

        let font_atlas = CoreTextFontAtlas::new(font_family, font_size_pt, scale_factor)?;
        let gray_size = font_atlas.gray_atlas_size();
        let color_size = font_atlas.color_atlas_size();
        let gray_gen = font_atlas.gray_generation();
        let color_gen = font_atlas.color_generation();

        let ui_font_atlas = CoreTextFontAtlas::new(ui_font_family, ui_font_size_pt, scale_factor)?;
        let ui_gray_size = ui_font_atlas.gray_atlas_size();
        let ui_color_size = ui_font_atlas.color_atlas_size();
        let ui_gray_gen = ui_font_atlas.gray_generation();
        let ui_color_gen = ui_font_atlas.color_generation();

        let has_unified_memory = device.hasUnifiedMemory();
        let surface_storage_mode = if has_unified_memory {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        };

        let gray_texture = create_atlas_texture(&device, MTLPixelFormat::R8Unorm, gray_size)?;
        let color_texture = create_atlas_texture(&device, MTLPixelFormat::BGRA8Unorm, color_size)?;
        let ui_gray_texture =
            create_atlas_texture(&device, MTLPixelFormat::R8Unorm, ui_gray_size)?;
        let ui_color_texture =
            create_atlas_texture(&device, MTLPixelFormat::BGRA8Unorm, ui_color_size)?;
        let icon_texture = create_static_bgra_atlas_texture(
            &device,
            surface_storage_mode,
            ICON_ATLAS_DIM,
            workspace_icon_atlas_bgra(),
            "512x512 workspace icon atlas",
        )?;
        let ui_icon_texture = create_static_bgra_atlas_texture(
            &device,
            surface_storage_mode,
            UI_ICON_ATLAS_DIM,
            ui_icon_atlas_bgra(),
            "256x256 UI icon atlas",
        )?;
        let status_icon_texture = create_static_bgra_atlas_texture(
            &device,
            surface_storage_mode,
            STATUS_ICON_ATLAS_DIM,
            status_icon_atlas_bgra(),
            "512x512 status icon atlas",
        )?;
        let srgb_colorspace = unsafe { CGColorSpace::with_name(Some(kCGColorSpaceSRGB)) };

        Ok(Self {
            device,
            command_queue,
            quad_pipeline,
            text_pipeline,
            gray_texture,
            gray_texture_size: gray_size,
            gray_texture_gen: gray_gen,
            color_texture,
            color_texture_size: color_size,
            color_texture_gen: color_gen,
            ui_gray_texture,
            ui_gray_texture_size: ui_gray_size,
            ui_gray_texture_gen: ui_gray_gen,
            ui_color_texture,
            ui_color_texture_size: ui_color_size,
            ui_color_texture_gen: ui_color_gen,
            icon_texture,
            ui_icon_texture,
            status_icon_texture,
            srgb_colorspace,
            has_unified_memory,
            surface_storage_mode,
            slots: [None, None, None],
            presented_slot: Arc::new(AtomicUsize::new(usize::MAX)),
            present_seq: 0,
            presented_seq: Arc::new(AtomicU64::new(0)),
            in_flight_sem: DispatchSemaphore::new((MAX_SURFACE_SLOTS - 1) as isize),
            frame_deferred: Arc::new(AtomicBool::new(false)),
            gpu_error_repaint: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
            font_atlas,
            ui_font_atlas,
        })
    }

    pub fn font_metrics(&self) -> FontMetrics {
        self.font_atlas.metrics()
    }

    pub fn font_atlas(&self) -> &CoreTextFontAtlas {
        &self.font_atlas
    }

    pub fn font_atlas_mut(&mut self) -> &mut CoreTextFontAtlas {
        &mut self.font_atlas
    }

    pub fn ui_font_metrics(&self) -> FontMetrics {
        self.ui_font_atlas.metrics()
    }

    pub fn ui_font_advance_metrics(&self) -> UiFontMetrics {
        self.ui_font_atlas.ui_font_metrics().clone()
    }

    pub fn ui_font_atlas(&self) -> &CoreTextFontAtlas {
        &self.ui_font_atlas
    }

    pub fn ui_font_atlas_mut(&mut self) -> &mut CoreTextFontAtlas {
        &mut self.ui_font_atlas
    }

    pub fn allocated_slot_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    pub fn rebuild_font(
        &mut self,
        font_family: &str,
        font_size_pt: f32,
        scale_factor: f32,
    ) -> Result<(), GuiError> {
        let new_atlas = CoreTextFontAtlas::new(font_family, font_size_pt, scale_factor)?;
        let gray_size = new_atlas.gray_atlas_size();
        let color_size = new_atlas.color_atlas_size();
        let gray_gen = new_atlas.gray_generation();
        let color_gen = new_atlas.color_generation();
        self.gray_texture = create_atlas_texture(&self.device, MTLPixelFormat::R8Unorm, gray_size)?;
        self.gray_texture_size = gray_size;
        self.gray_texture_gen = gray_gen;
        self.color_texture =
            create_atlas_texture(&self.device, MTLPixelFormat::BGRA8Unorm, color_size)?;
        self.color_texture_size = color_size;
        self.color_texture_gen = color_gen;
        self.font_atlas = new_atlas;
        Ok(())
    }

    pub fn rebuild_ui_font(
        &mut self,
        ui_font_family: &str,
        ui_font_size_pt: f32,
        scale_factor: f32,
    ) -> Result<(), GuiError> {
        let new_atlas = CoreTextFontAtlas::new(ui_font_family, ui_font_size_pt, scale_factor)?;
        let gray_size = new_atlas.gray_atlas_size();
        let color_size = new_atlas.color_atlas_size();
        let gray_gen = new_atlas.gray_generation();
        let color_gen = new_atlas.color_generation();
        self.ui_gray_texture =
            create_atlas_texture(&self.device, MTLPixelFormat::R8Unorm, gray_size)?;
        self.ui_gray_texture_size = gray_size;
        self.ui_gray_texture_gen = gray_gen;
        self.ui_color_texture =
            create_atlas_texture(&self.device, MTLPixelFormat::BGRA8Unorm, color_size)?;
        self.ui_color_texture_size = color_size;
        self.ui_color_texture_gen = color_gen;
        self.ui_font_atlas = new_atlas;
        Ok(())
    }

    /// Renders `scene` offscreen into the next available `IOSurface` slot using non-blocking
    /// `DispatchSemaphore` + `addCompletedHandler` synchronization.
    pub fn render_offscreen(
        &mut self,
        scene: &SceneFrame,
    ) -> Result<Option<OffscreenFrame>, GuiError> {
        self.render_internal(scene, None, true, None, true)
    }

    /// Renders `scene` offscreen with an optional deferred-frame wake callback (used by tests to
    /// verify burst-deferral wakeup semantics without initializing AppKit).
    pub fn render_offscreen_with_wake(
        &mut self,
        scene: &SceneFrame,
        on_deferred_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Option<OffscreenFrame>, GuiError> {
        self.render_internal(scene, None, true, on_deferred_wake, true)
    }

    /// Returns whether the previous render attempt was deferred due to all `IOSurface` slots
    /// being busy.
    pub fn is_frame_deferred(&self) -> bool {
        self.frame_deferred.load(Ordering::Acquire)
    }

    /// Consumes and returns whether an asynchronous Metal command buffer completed with a
    /// non-`Completed` status and requires the window to repaint.
    pub fn take_gpu_error_repaint(&self) -> bool {
        self.gpu_error_repaint.swap(false, Ordering::SeqCst)
    }

    /// Renders `scene` into the next available `IOSurface` slot and schedules `CALayer.contents`
    /// update on the main GCD queue as soon as the GPU finishes (never blocks the UI thread).
    pub fn render_to_layer(
        &mut self,
        scene: &SceneFrame,
        layer: &CALayer,
        opaque: bool,
        on_deferred_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<bool, GuiError> {
        let res = self.render_internal(scene, Some(layer), opaque, on_deferred_wake, false)?;
        Ok(res.is_some())
    }

    fn render_internal(
        &mut self,
        scene: &SceneFrame,
        layer: Option<&CALayer>,
        opaque: bool,
        on_deferred_wake: Option<Arc<dyn Fn() + Send + Sync>>,
        sync_for_cpu_readback: bool,
    ) -> Result<Option<OffscreenFrame>, GuiError> {
        let metrics = self.font_atlas.metrics();
        let scale = metrics.scale_factor;
        let width_px = (scene.win_w * scale).round().max(1.0) as u32;
        let height_px = (scene.win_h * scale).round().max(1.0) as u32;

        // Non-blocking semaphore acquisition with Dekker-safe deferral signaling:
        // At most `MAX_SURFACE_SLOTS - 1` (2) GPU frames may be in flight simultaneously, keeping
        // 1 slot strictly reserved for the currently presented IOSurface.
        if self.in_flight_sem.wait(DispatchTime::NOW) != 0 {
            self.frame_deferred.store(true, Ordering::SeqCst);
            if self.in_flight_sem.wait(DispatchTime::NOW) != 0 {
                return Ok(None);
            }
        }

        let slot_idx = match self.acquire_slot(width_px, height_px) {
            Ok(Some(idx)) => idx,
            Ok(None) => {
                // Arm `frame_deferred` before re-checking slots so a concurrent completion
                // handler freeing a slot cannot observe `false` after we decide to defer.
                self.frame_deferred.store(true, Ordering::SeqCst);
                match self.acquire_slot(width_px, height_px) {
                    Ok(Some(idx)) => idx,
                    Ok(None) => {
                        self.in_flight_sem.signal();
                        return Ok(None);
                    }
                    Err(e) => {
                        self.in_flight_sem.signal();
                        return Err(e);
                    }
                }
            }
            Err(e) => {
                self.in_flight_sem.signal();
                return Err(e);
            }
        };

        // Compute optional hardware scissor rect clipping Pass 1/2/2.5 terminal geometry.
        // If `terminal_clip_rect` is present but collapses to zero physical pixels, skip
        // terminal passes safely without passing a zero-area `MTLScissorRect` to Metal.
        let (draw_terminal, terminal_scissor) = match scene.terminal_clip_rect {
            Some(rect) => match compute_scissor_rect(rect, scale, width_px, height_px) {
                Some(sr) => (true, Some(sr)),
                None => (false, None),
            },
            None => (true, None),
        };

        // Filter overlay layers up-front: skip empty layers and any layer whose clamped
        // physical scissor rectangle has zero width or height (never pass zero-area or
        // out-of-bounds MTLScissorRect to Metal).
        let mut active_layers: Vec<(usize, Option<MTLScissorRect>)> =
            Vec::with_capacity(scene.overlay_layers.len());
        for (idx, layer) in scene.overlay_layers.iter().enumerate() {
            if layer.is_empty() {
                continue;
            }
            let scissor = match layer.clip_rect {
                Some(rect) => match compute_scissor_rect(rect, scale, width_px, height_px) {
                    Some(sr) => Some(sr),
                    None => continue,
                },
                None => None,
            };
            active_layers.push((idx, scissor));
        }

        // Build CPU-side quad and glyph instance arrays (populating font atlas on demand).
        let bg_quad_count = if draw_terminal {
            scene.bg_quads.len()
        } else {
            0
        };
        let terminal_overlay_quad_count = if draw_terminal {
            scene.terminal_overlay_quads.len()
        } else {
            0
        };
        let overlay_quad_count = scene.overlay_quads.len();
        let layer_quads_total: usize = active_layers
            .iter()
            .map(|(idx, _)| scene.overlay_layers[*idx].quads.len())
            .sum();
        let total_quads =
            bg_quad_count + terminal_overlay_quad_count + overlay_quad_count + layer_quads_total;

        let mut quads: Vec<GpuQuadInst> = Vec::with_capacity(total_quads);
        if draw_terminal {
            for q in &scene.bg_quads {
                quads.push(quad_to_gpu_snapped(q, scale));
            }
            for q in &scene.terminal_overlay_quads {
                quads.push(quad_to_gpu(q));
            }
        }
        for q in &scene.overlay_quads {
            quads.push(quad_to_gpu(q));
        }
        let mut layer_quad_ranges: Vec<(usize, usize)> = Vec::with_capacity(active_layers.len());
        for &(layer_idx, _) in &active_layers {
            let start = quads.len();
            for q in &scene.overlay_layers[layer_idx].quads {
                quads.push(quad_to_gpu(q));
            }
            layer_quad_ranges.push((start, quads.len() - start));
        }

        // Allow up to 3 packing rounds so even a dual gray + color 4096x4096 atlas wrap inside a
        // single frame rebuilds EVERY glyph instance (terminal + chrome + all scissored overlay
        // layers) across BOTH terminal and UI atlases with valid, non-stale UV coordinates.
        let mut term_glyphs: Vec<GpuTextInst> = Vec::with_capacity(scene.glyphs.len());
        let mut overlay_term_glyphs: Vec<GpuTextInst> = Vec::new();
        let mut overlay_ui_glyphs: Vec<GpuTextInst> =
            Vec::with_capacity(scene.overlay_glyphs.len());
        let mut layer_term_glyphs: Vec<Vec<GpuTextInst>> =
            active_layers.iter().map(|_| Vec::new()).collect();
        let mut layer_ui_glyphs: Vec<Vec<GpuTextInst>> = active_layers
            .iter()
            .map(|(idx, _)| Vec::with_capacity(scene.overlay_layers[*idx].glyphs.len()))
            .collect();
        for _round in 0..3 {
            term_glyphs.clear();
            overlay_term_glyphs.clear();
            overlay_ui_glyphs.clear();
            for lg in &mut layer_term_glyphs {
                lg.clear();
            }
            for lg in &mut layer_ui_glyphs {
                lg.clear();
            }
            let term_gen_before = self.font_atlas.atlas_generation();
            let ui_gen_before = self.ui_font_atlas.atlas_generation();
            if draw_terminal {
                for g in &scene.glyphs {
                    append_glyph_instances_for_atlas(&mut self.font_atlas, g, &mut term_glyphs);
                }
            }
            for g in &scene.overlay_glyphs {
                if g.use_ui_font {
                    append_glyph_instances_for_atlas(
                        &mut self.ui_font_atlas,
                        g,
                        &mut overlay_ui_glyphs,
                    );
                } else {
                    append_glyph_instances_for_atlas(
                        &mut self.font_atlas,
                        g,
                        &mut overlay_term_glyphs,
                    );
                }
            }
            for run in &scene.overlay_ui_texts {
                append_ui_text_run_for_atlas(&mut self.ui_font_atlas, run, &mut overlay_ui_glyphs);
            }
            for (pos, &(layer_idx, _)) in active_layers.iter().enumerate() {
                for g in &scene.overlay_layers[layer_idx].glyphs {
                    if g.use_ui_font {
                        append_glyph_instances_for_atlas(
                            &mut self.ui_font_atlas,
                            g,
                            &mut layer_ui_glyphs[pos],
                        );
                    } else {
                        append_glyph_instances_for_atlas(
                            &mut self.font_atlas,
                            g,
                            &mut layer_term_glyphs[pos],
                        );
                    }
                }
                for run in &scene.overlay_layers[layer_idx].ui_texts {
                    append_ui_text_run_for_atlas(
                        &mut self.ui_font_atlas,
                        run,
                        &mut layer_ui_glyphs[pos],
                    );
                }
            }
            if self.font_atlas.atlas_generation() == term_gen_before
                && self.ui_font_atlas.atlas_generation() == ui_gen_before
            {
                break;
            }
        }

        let layer_text_est: usize = layer_term_glyphs.iter().map(Vec::len).sum::<usize>()
            + layer_ui_glyphs.iter().map(Vec::len).sum::<usize>()
            + active_layers
                .iter()
                .map(|(idx, _)| scene.overlay_layers[*idx].icons.len())
                .sum::<usize>();
        let mut text_insts: Vec<GpuTextInst> = Vec::with_capacity(
            term_glyphs.len()
                + overlay_term_glyphs.len()
                + overlay_ui_glyphs.len()
                + scene.overlay_icons.len()
                + layer_text_est,
        );

        let term_glyph_count = term_glyphs.len();
        text_insts.extend_from_slice(&term_glyphs);

        let overlay_term_start = text_insts.len();
        let overlay_term_count = overlay_term_glyphs.len();
        text_insts.extend_from_slice(&overlay_term_glyphs);

        let overlay_ui_start = text_insts.len();
        let overlay_ui_count = overlay_ui_glyphs.len();
        text_insts.extend_from_slice(&overlay_ui_glyphs);

        let base_icon_batches =
            append_icon_instances(&scene.overlay_icons, scale, &mut text_insts);

        let mut prepared_layers: Vec<PreparedOverlayLayer> =
            Vec::with_capacity(active_layers.len());
        for (pos, &(layer_idx, scissor)) in active_layers.iter().enumerate() {
            let (quad_start, quad_count) = layer_quad_ranges[pos];
            let term_glyph_start = text_insts.len();
            let term_glyph_count = layer_term_glyphs[pos].len();
            text_insts.extend_from_slice(&layer_term_glyphs[pos]);
            let ui_glyph_start = text_insts.len();
            let ui_glyph_count = layer_ui_glyphs[pos].len();
            text_insts.extend_from_slice(&layer_ui_glyphs[pos]);
            let icon_batches = append_icon_instances(
                &scene.overlay_layers[layer_idx].icons,
                scale,
                &mut text_insts,
            );
            prepared_layers.push(PreparedOverlayLayer {
                scissor,
                quad_start,
                quad_count,
                term_glyph_start,
                term_glyph_count,
                ui_glyph_start,
                ui_glyph_count,
                icon_batches,
            });
        }

        let total_text_insts = text_insts.len();

        // Upload instance buffers into the chosen slot's dedicated buffers (safe for triple-buffering).
        {
            let slot = self.slots[slot_idx].as_mut().expect("slot exists");
            if let Err(e) = slot.ensure_quad_capacity(&self.device, total_quads.max(1)) {
                self.in_flight_sem.signal();
                return Err(e);
            }
            if let Err(e) = slot.ensure_text_capacity(&self.device, total_text_insts.max(1)) {
                self.in_flight_sem.signal();
                return Err(e);
            }

            if !quads.is_empty() {
                let dst = slot.quad_buffer.contents().as_ptr().cast::<GpuQuadInst>();
                unsafe {
                    ptr::copy_nonoverlapping(quads.as_ptr(), dst, quads.len());
                }
            }
            if !text_insts.is_empty() {
                let dst = slot.text_buffer.contents().as_ptr().cast::<GpuTextInst>();
                unsafe {
                    ptr::copy_nonoverlapping(text_insts.as_ptr(), dst, text_insts.len());
                }
            }
        }

        let cmd_buf = match self.command_queue.commandBuffer() {
            Some(cb) => cb,
            None => {
                self.in_flight_sem.signal();
                return Err(GuiError::Platform(
                    "MTLCommandQueue::commandBuffer returned nil".to_string(),
                ));
            }
        };

        // Step 1: Grow/reset GPU atlas textures if needed and blit all pending glyph rects.
        // Pending uploads & texture swaps are committed ONLY after `cmd_buf.commit()` succeeds.
        let pending_atlas = match self.encode_atlas_updates(&cmd_buf) {
            Ok(commit) => commit,
            Err(e) => {
                self.in_flight_sem.signal();
                return Err(e);
            }
        };

        let active_gray_tex: &ProtocolObject<dyn MTLTexture> = pending_atlas
            .term
            .new_gray
            .as_ref()
            .map(|(t, _, _)| &**t)
            .unwrap_or(&self.gray_texture);
        let active_gray_size = pending_atlas
            .term
            .new_gray
            .as_ref()
            .map(|(_, sz, _)| *sz)
            .unwrap_or(self.gray_texture_size);
        let active_color_tex: &ProtocolObject<dyn MTLTexture> = pending_atlas
            .term
            .new_color
            .as_ref()
            .map(|(t, _, _)| &**t)
            .unwrap_or(&self.color_texture);
        let active_color_size = pending_atlas
            .term
            .new_color
            .as_ref()
            .map(|(_, sz, _)| *sz)
            .unwrap_or(self.color_texture_size);

        let active_ui_gray_tex: &ProtocolObject<dyn MTLTexture> = pending_atlas
            .ui
            .new_gray
            .as_ref()
            .map(|(t, _, _)| &**t)
            .unwrap_or(&self.ui_gray_texture);
        let active_ui_gray_size = pending_atlas
            .ui
            .new_gray
            .as_ref()
            .map(|(_, sz, _)| *sz)
            .unwrap_or(self.ui_gray_texture_size);
        let active_ui_color_tex: &ProtocolObject<dyn MTLTexture> = pending_atlas
            .ui
            .new_color
            .as_ref()
            .map(|(t, _, _)| &**t)
            .unwrap_or(&self.ui_color_texture);
        let active_ui_color_size = pending_atlas
            .ui
            .new_color
            .as_ref()
            .map(|(_, sz, _)| *sz)
            .unwrap_or(self.ui_color_texture_size);

        // Step 2: Encode render pass into slot's IOSurface-backed MTLTexture.
        let term_uniforms = FrameUniforms {
            viewport_pt: [scene.win_w.max(1.0), scene.win_h.max(1.0)],
            viewport_px: [width_px as f32, height_px as f32],
            scale,
            gray_atlas_size: active_gray_size as f32,
            color_atlas_size: active_color_size as f32,
            _pad0: 0.0,
        };
        let ui_uniforms = FrameUniforms {
            gray_atlas_size: active_ui_gray_size as f32,
            color_atlas_size: active_ui_color_size as f32,
            ..term_uniforms
        };

        let slot = self.slots[slot_idx].as_mut().expect("slot exists");
        let rpd = MTLRenderPassDescriptor::renderPassDescriptor();
        let color_att = unsafe { rpd.colorAttachments().objectAtIndexedSubscript(0) };
        color_att.setTexture(Some(&slot.texture));
        color_att.setLoadAction(MTLLoadAction::Clear);
        color_att.setStoreAction(MTLStoreAction::Store);
        let [cr, cg, cb, ca] = scene.clear_color;
        color_att.setClearColor(MTLClearColor {
            red: f64::from(cr * ca),
            green: f64::from(cg * ca),
            blue: f64::from(cb * ca),
            alpha: f64::from(ca),
        });

        let encoder = match cmd_buf.renderCommandEncoderWithDescriptor(&rpd) {
            Some(enc) => enc,
            None => {
                self.in_flight_sem.signal();
                return Err(GuiError::Platform(
                    "MTLCommandBuffer::renderCommandEncoderWithDescriptor returned nil".to_string(),
                ));
            }
        };

        let full_scissor = MTLScissorRect {
            x: 0,
            y: 0,
            width: width_px as usize,
            height: height_px as usize,
        };
        encoder.setViewport(MTLViewport {
            originX: 0.0,
            originY: 0.0,
            width: f64::from(width_px),
            height: f64::from(height_px),
            znear: 0.0,
            zfar: 1.0,
        });
        encoder.setScissorRect(full_scissor);

        let uniforms_ptr = NonNull::from(&term_uniforms).cast::<c_void>();
        let uniforms_len = std::mem::size_of::<FrameUniforms>();

        // 1–2.5) Terminal background quads, terminal glyphs, and terminal-clipped overlay quads
        //        (non-block cursors & hovered link underlines), all bounded by `terminal_clip_rect`.
        if draw_terminal
            && (bg_quad_count > 0 || term_glyph_count > 0 || terminal_overlay_quad_count > 0)
        {
            if let Some(sr) = terminal_scissor {
                encoder.setScissorRect(sr);
            }

            // 1) Terminal & cell background quads
            if bg_quad_count > 0 {
                encoder.setRenderPipelineState(&self.quad_pipeline);
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(Some(&slot.quad_buffer), 0, 0);
                    encoder.setVertexBytes_length_atIndex(uniforms_ptr, uniforms_len, 1);
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::TriangleStrip,
                        0,
                        4,
                        bg_quad_count,
                    );
                }
            }

            // 2) Terminal glyphs (grayscale + color emoji)
            encode_text_batch(
                &encoder,
                &self.text_pipeline,
                &slot.text_buffer,
                &term_uniforms,
                active_gray_tex,
                active_color_tex,
                0,
                term_glyph_count,
            );

            // 2.5) Terminal-clipped overlay quads (non-block cursor & hovered link underlines)
            if terminal_overlay_quad_count > 0 {
                let offset = bg_quad_count * std::mem::size_of::<GpuQuadInst>();
                encoder.setRenderPipelineState(&self.quad_pipeline);
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(Some(&slot.quad_buffer), offset, 0);
                    encoder.setVertexBytes_length_atIndex(uniforms_ptr, uniforms_len, 1);
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::TriangleStrip,
                        0,
                        4,
                        terminal_overlay_quad_count,
                    );
                }
            }

            if terminal_scissor.is_some() {
                encoder.setScissorRect(full_scissor);
            }
        }

        // 3) Chrome, IME preedit, banner & popover quads (always rendered with full scissor)
        if overlay_quad_count > 0 {
            let offset =
                (bg_quad_count + terminal_overlay_quad_count) * std::mem::size_of::<GpuQuadInst>();
            encoder.setRenderPipelineState(&self.quad_pipeline);
            unsafe {
                encoder.setVertexBuffer_offset_atIndex(Some(&slot.quad_buffer), offset, 0);
                encoder.setVertexBytes_length_atIndex(uniforms_ptr, uniforms_len, 1);
                encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                    overlay_quad_count,
                );
            }
        }

        // 4) Chrome, IME preedit, banner & popover glyphs (dual-atlas sub-batched: terminal then UI)
        encode_text_batch(
            &encoder,
            &self.text_pipeline,
            &slot.text_buffer,
            &term_uniforms,
            active_gray_tex,
            active_color_tex,
            overlay_term_start,
            overlay_term_count,
        );
        encode_text_batch(
            &encoder,
            &self.text_pipeline,
            &slot.text_buffer,
            &ui_uniforms,
            active_ui_gray_tex,
            active_ui_color_tex,
            overlay_ui_start,
            overlay_ui_count,
        );

        // 5) Chrome & popover sprite icons (Workspace 512x512 + UI 256x256 + Status 512x512)
        encode_icon_batches(
            &encoder,
            &self.text_pipeline,
            &slot.text_buffer,
            &term_uniforms,
            active_gray_tex,
            &self.icon_texture,
            &self.ui_icon_texture,
            &self.status_icon_texture,
            &base_icon_batches,
        );

        // 6) Hardware-scissored overlay layers (modals, scroll panels, inline rename, context menu)
        for layer in &prepared_layers {
            if let Some(sr) = layer.scissor {
                encoder.setScissorRect(sr);
            }
            if layer.quad_count > 0 {
                let offset = layer.quad_start * std::mem::size_of::<GpuQuadInst>();
                encoder.setRenderPipelineState(&self.quad_pipeline);
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(Some(&slot.quad_buffer), offset, 0);
                    encoder.setVertexBytes_length_atIndex(uniforms_ptr, uniforms_len, 1);
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::TriangleStrip,
                        0,
                        4,
                        layer.quad_count,
                    );
                }
            }
            encode_text_batch(
                &encoder,
                &self.text_pipeline,
                &slot.text_buffer,
                &term_uniforms,
                active_gray_tex,
                active_color_tex,
                layer.term_glyph_start,
                layer.term_glyph_count,
            );
            encode_text_batch(
                &encoder,
                &self.text_pipeline,
                &slot.text_buffer,
                &ui_uniforms,
                active_ui_gray_tex,
                active_ui_color_tex,
                layer.ui_glyph_start,
                layer.ui_glyph_count,
            );
            encode_icon_batches(
                &encoder,
                &self.text_pipeline,
                &slot.text_buffer,
                &term_uniforms,
                active_gray_tex,
                &self.icon_texture,
                &self.ui_icon_texture,
                &self.status_icon_texture,
                &layer.icon_batches,
            );
            if layer.scissor.is_some() {
                encoder.setScissorRect(full_scissor);
            }
        }

        encoder.endEncoding();

        // On discrete Intel GPUs (Managed storage), synchronize the IOSurface texture back for CPU readback.
        if sync_for_cpu_readback
            && !self.has_unified_memory
            && let Some(blit) = cmd_buf.blitCommandEncoder()
        {
            let blit = BlitEncoderGuard::new(blit);
            blit.encoder()
                .synchronizeResource(ProtocolObject::from_ref(&*slot.texture));
        }

        // Step 3: Non-blocking completion handler verifying GPU status, updating CALayer.contents
        // and `presented_slot`, and releasing slot/semaphore permits.
        slot.in_flight.store(true, Ordering::Release);
        self.present_seq = self.present_seq.wrapping_add(1);
        let frame_seq = self.present_seq;
        slot.last_present_seq = frame_seq;

        let completed_sem = DispatchSemaphore::new(0);
        let completed_sem_cb = completed_sem.clone();
        let in_flight_sem_cb = self.in_flight_sem.clone();
        let slot_in_flight_cb = Arc::clone(&slot.in_flight);
        let deferred_cb = Arc::clone(&self.frame_deferred);
        let gpu_error_cb = Arc::clone(&self.gpu_error_repaint);
        let alive_cb = Arc::clone(&self.alive);
        let presented_seq_cb = Arc::clone(&self.presented_seq);
        let presented_slot_cb = Arc::clone(&self.presented_slot);
        let surface_for_offscreen = slot.surface.clone();

        // Transfer retained raw pointers safely across completion boundary (consumed once on main queue).
        let layer_ptr = Arc::new(AtomicUsize::new(
            layer
                .map(|l| Retained::into_raw(l.retain()) as usize)
                .unwrap_or(0),
        ));
        let surface_for_layer_ptr = Arc::new(AtomicUsize::new(if layer.is_some() {
            CFRetained::into_raw(slot.surface.clone()).as_ptr() as usize
        } else {
            0
        }));
        let scale_f64 = f64::from(scale);

        let block = RcBlock::new(
            move |cb: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                let status = unsafe { cb.as_ref().status() };
                let gpu_ok = status == MTLCommandBufferStatus::Completed;
                if !gpu_ok {
                    tracing::warn!(
                        status = status.0,
                        "Metal command buffer did not complete cleanly; skipping presentation and signaling retry"
                    );
                    gpu_error_cb.store(true, Ordering::SeqCst);
                }

                let raw_layer = layer_ptr.swap(0, Ordering::AcqRel);
                let raw_surface = surface_for_layer_ptr.swap(0, Ordering::AcqRel);
                if raw_layer != 0 && raw_surface != 0 {
                    let alive_main = Arc::clone(&alive_cb);
                    let presented_seq_main = Arc::clone(&presented_seq_cb);
                    let presented_slot_main = Arc::clone(&presented_slot_cb);
                    let slot_in_flight_main = Arc::clone(&slot_in_flight_cb);
                    let in_flight_sem_main = in_flight_sem_cb.clone();
                    let deferred_main = Arc::clone(&deferred_cb);
                    let wake_main = on_deferred_wake.clone();

                    DispatchQueue::main().exec_async(move || {
                        let layer_obj =
                            unsafe { Retained::from_raw(raw_layer as *mut CALayer) };
                        let surf_obj = unsafe {
                            CFRetained::from_raw(NonNull::new_unchecked(
                                raw_surface as *mut IOSurfaceRef,
                            ))
                        };
                        // Monotonic presentation guard: only present if GPU completed cleanly and
                        // an older completion handler cannot overwrite a newer CALayer frame.
                        if gpu_ok && alive_main.load(Ordering::Acquire) {
                            let prev_seq =
                                presented_seq_main.fetch_max(frame_seq, Ordering::AcqRel);
                            if frame_seq > prev_seq
                                && let Some(layer_ref) = layer_obj.as_deref()
                            {
                                CATransaction::begin();
                                CATransaction::setDisableActions(true);
                                let contents_ptr =
                                    CFRetained::as_ptr(&surf_obj).as_ptr().cast::<AnyObject>();
                                unsafe {
                                    layer_ref.setContents(Some(&*contents_ptr));
                                }
                                presented_slot_main.store(slot_idx, Ordering::SeqCst);
                                layer_ref.setContentsScale(scale_f64);
                                layer_ref.setOpaque(opaque);
                                CATransaction::commit();
                            }
                        }
                        drop(surf_obj);
                        drop(layer_obj);

                        // Release slot & semaphore AFTER CALayer.contents and `presented_slot`
                        // have been updated so `acquire_slot` cannot recycle an active surface.
                        slot_in_flight_main.store(false, Ordering::SeqCst);
                        in_flight_sem_main.signal();

                        let was_deferred = deferred_main.swap(false, Ordering::SeqCst);
                        if (!gpu_ok || was_deferred)
                            && alive_main.load(Ordering::Acquire)
                            && let Some(wake) = &wake_main
                        {
                            wake();
                        }
                    });
                    completed_sem_cb.signal();
                } else {
                    if raw_layer != 0 {
                        drop(unsafe { Retained::from_raw(raw_layer as *mut CALayer) });
                    }
                    if raw_surface != 0 {
                        drop(unsafe {
                            CFRetained::from_raw(NonNull::new_unchecked(
                                raw_surface as *mut IOSurfaceRef,
                            ))
                        });
                    }
                    // Headless offscreen path (no CALayer / main RunLoop): release slot & semaphore
                    // BEFORE signaling `completed_sem` so `wait_completed()` observes the freed slot.
                    slot_in_flight_cb.store(false, Ordering::SeqCst);
                    in_flight_sem_cb.signal();

                    let was_deferred = deferred_cb.swap(false, Ordering::SeqCst);
                    if (!gpu_ok || was_deferred)
                        && let Some(wake) = &on_deferred_wake
                    {
                        wake();
                    }
                    completed_sem_cb.signal();
                }
            },
        );

        // Clear deferred flag on successful submit right before committing the command buffer.
        self.frame_deferred.store(false, Ordering::SeqCst);
        unsafe {
            cmd_buf.addCompletedHandler(RcBlock::as_ptr(&block));
        }
        cmd_buf.commit();

        // Commit atlas texture swaps and clear pending CPU glyph uploads ONLY after commit().
        if let Some((tex, sz, tex_gen)) = pending_atlas.term.new_gray {
            self.gray_texture = tex;
            self.gray_texture_size = sz;
            self.gray_texture_gen = tex_gen;
        }
        if let Some((tex, sz, tex_gen)) = pending_atlas.term.new_color {
            self.color_texture = tex;
            self.color_texture_size = sz;
            self.color_texture_gen = tex_gen;
        }
        if let Some((tex, sz, tex_gen)) = pending_atlas.ui.new_gray {
            self.ui_gray_texture = tex;
            self.ui_gray_texture_size = sz;
            self.ui_gray_texture_gen = tex_gen;
        }
        if let Some((tex, sz, tex_gen)) = pending_atlas.ui.new_color {
            self.ui_color_texture = tex;
            self.ui_color_texture_size = sz;
            self.ui_color_texture_gen = tex_gen;
        }
        self.font_atlas.clear_pending_uploads();
        self.ui_font_atlas.clear_pending_uploads();

        Ok(Some(OffscreenFrame {
            slot_index: slot_idx,
            surface: surface_for_offscreen,
            width_px,
            height_px,
            completed_sem,
            completed: AtomicBool::new(false),
        }))
    }

    fn acquire_slot(&mut self, width_px: u32, height_px: u32) -> Result<Option<usize>, GuiError> {
        let mut best_reuse: Option<(usize, u64)> = None;
        let mut first_empty: Option<usize> = None;
        let current_presented = self.presented_slot.load(Ordering::Acquire);

        for (i, slot_opt) in self.slots.iter_mut().enumerate() {
            if current_presented == i {
                continue;
            }
            match slot_opt.as_ref() {
                None => {
                    if first_empty.is_none() {
                        first_empty = Some(i);
                    }
                }
                Some(slot) => {
                    if slot.in_flight.load(Ordering::Acquire) || slot.surface.is_in_use() {
                        continue;
                    }
                    if slot.width_px != width_px || slot.height_px != height_px {
                        // Retire idle mismatched-size surface and reuse slot index.
                        *slot_opt = None;
                        if first_empty.is_none() {
                            first_empty = Some(i);
                        }
                        continue;
                    }
                    if best_reuse.is_none_or(|(_, seq)| slot.last_present_seq < seq) {
                        best_reuse = Some((i, slot.last_present_seq));
                    }
                }
            }
        }

        // Warm up unallocated slots first so the 3-slot pool smoothly rotates through all 3
        // IOSurfaces without contending on the compositor's previous frame.
        if let Some(empty_idx) = first_empty {
            let slot = SurfaceSlot::create(
                &self.device,
                width_px,
                height_px,
                self.srgb_colorspace.as_deref(),
                self.surface_storage_mode,
            )?;
            self.slots[empty_idx] = Some(slot);
            return Ok(Some(empty_idx));
        }

        if let Some((reuse_idx, _)) = best_reuse {
            return Ok(Some(reuse_idx));
        }

        Ok(None)
    }

    fn encode_atlas_updates(
        &self,
        cmd_buf: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<PendingAtlasCommit, GuiError> {
        let term_uploads = self.font_atlas.pending_uploads();
        let term_want_gray_size = self.font_atlas.gray_atlas_size();
        let term_want_color_size = self.font_atlas.color_atlas_size();
        let term_want_gray_gen = self.font_atlas.gray_generation();
        let term_want_color_gen = self.font_atlas.color_generation();

        let term_gray_reset = term_want_gray_gen != self.gray_texture_gen;
        let term_color_reset = term_want_color_gen != self.color_texture_gen;
        let term_gray_grew = !term_gray_reset && term_want_gray_size != self.gray_texture_size;
        let term_color_grew = !term_color_reset && term_want_color_size != self.color_texture_size;

        let ui_uploads = self.ui_font_atlas.pending_uploads();
        let ui_want_gray_size = self.ui_font_atlas.gray_atlas_size();
        let ui_want_color_size = self.ui_font_atlas.color_atlas_size();
        let ui_want_gray_gen = self.ui_font_atlas.gray_generation();
        let ui_want_color_gen = self.ui_font_atlas.color_generation();

        let ui_gray_reset = ui_want_gray_gen != self.ui_gray_texture_gen;
        let ui_color_reset = ui_want_color_gen != self.ui_color_texture_gen;
        let ui_gray_grew = !ui_gray_reset && ui_want_gray_size != self.ui_gray_texture_size;
        let ui_color_grew = !ui_color_reset && ui_want_color_size != self.ui_color_texture_size;

        // On 4096x4096 atlas reset, allocate a fresh zeroed GPU texture so stale padding never
        // bleeds into newly packed glyphs under bilinear filtering.
        let term_new_gray = if term_gray_reset || term_gray_grew {
            let tex =
                create_atlas_texture(&self.device, MTLPixelFormat::R8Unorm, term_want_gray_size)?;
            Some((tex, term_want_gray_size, term_want_gray_gen))
        } else {
            None
        };
        let term_new_color = if term_color_reset || term_color_grew {
            let tex = create_atlas_texture(
                &self.device,
                MTLPixelFormat::BGRA8Unorm,
                term_want_color_size,
            )?;
            Some((tex, term_want_color_size, term_want_color_gen))
        } else {
            None
        };
        let ui_new_gray = if ui_gray_reset || ui_gray_grew {
            let tex =
                create_atlas_texture(&self.device, MTLPixelFormat::R8Unorm, ui_want_gray_size)?;
            Some((tex, ui_want_gray_size, ui_want_gray_gen))
        } else {
            None
        };
        let ui_new_color = if ui_color_reset || ui_color_grew {
            let tex = create_atlas_texture(
                &self.device,
                MTLPixelFormat::BGRA8Unorm,
                ui_want_color_size,
            )?;
            Some((tex, ui_want_color_size, ui_want_color_gen))
        } else {
            None
        };

        let term_needs_blit = term_gray_grew || term_color_grew || !term_uploads.is_empty();
        let ui_needs_blit = ui_gray_grew || ui_color_grew || !ui_uploads.is_empty();

        if term_needs_blit || ui_needs_blit {
            let blit = BlitEncoderGuard::new(cmd_buf.blitCommandEncoder().ok_or_else(|| {
                GuiError::Platform("MTLCommandBuffer::blitCommandEncoder returned nil".to_string())
            })?);

            if term_needs_blit {
                encode_single_atlas_blit(
                    &self.device,
                    blit.encoder(),
                    &self.gray_texture,
                    self.gray_texture_size,
                    &self.color_texture,
                    self.color_texture_size,
                    term_gray_grew,
                    term_color_grew,
                    term_new_gray.as_ref(),
                    term_new_color.as_ref(),
                    term_uploads,
                )?;
            }
            if ui_needs_blit {
                encode_single_atlas_blit(
                    &self.device,
                    blit.encoder(),
                    &self.ui_gray_texture,
                    self.ui_gray_texture_size,
                    &self.ui_color_texture,
                    self.ui_color_texture_size,
                    ui_gray_grew,
                    ui_color_grew,
                    ui_new_gray.as_ref(),
                    ui_new_color.as_ref(),
                    ui_uploads,
                )?;
            }
        }

        Ok(PendingAtlasCommit {
            term: PendingAtlasPair {
                new_gray: term_new_gray,
                new_color: term_new_color,
            },
            ui: PendingAtlasPair {
                new_gray: ui_new_gray,
                new_color: ui_new_color,
            },
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_single_atlas_blit(
    device: &ProtocolObject<dyn MTLDevice>,
    blit_encoder: &ProtocolObject<dyn MTLBlitCommandEncoder>,
    old_gray: &ProtocolObject<dyn MTLTexture>,
    old_gray_size: u32,
    old_color: &ProtocolObject<dyn MTLTexture>,
    old_color_size: u32,
    gray_grew: bool,
    color_grew: bool,
    new_gray: Option<&PendingAtlasTexture>,
    new_color: Option<&PendingAtlasTexture>,
    uploads: &[AtlasUpload],
) -> Result<(), GuiError> {
    if gray_grew
        && let Some((new_tex, want_gray_size, _)) = new_gray
    {
        let copy_dim = old_gray_size.min(*want_gray_size) as usize;
        unsafe {
            blit_encoder.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                old_gray,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize {
                    width: copy_dim,
                    height: copy_dim,
                    depth: 1,
                },
                new_tex,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
            );
        }
    }

    if color_grew
        && let Some((new_tex, want_color_size, _)) = new_color
    {
        let copy_dim = old_color_size.min(*want_color_size) as usize;
        unsafe {
            blit_encoder.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                old_color,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize {
                    width: copy_dim,
                    height: copy_dim,
                    depth: 1,
                },
                new_tex,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
            );
        }
    }

    if !uploads.is_empty() {
        let gray_target: &ProtocolObject<dyn MTLTexture> = new_gray
            .map(|(t, _, _)| &**t)
            .unwrap_or(old_gray);
        let color_target: &ProtocolObject<dyn MTLTexture> = new_color
            .map(|(t, _, _)| &**t)
            .unwrap_or(old_color);

        // Pack all dirty glyph uploads into one temporary staging buffer (aligned to 16 bytes)
        // and GPU-blit them into the atlas textures in strict command-buffer order.
        let mut total_bytes: usize = 0;
        let mut offsets: Vec<usize> = Vec::with_capacity(uploads.len());
        for u in uploads {
            let aligned = (total_bytes + 15) & !15;
            offsets.push(aligned);
            total_bytes = aligned + u.bytes.len();
        }

        if total_bytes > 0 {
            let staging = create_shared_buffer(device, total_bytes)?;
            let base_ptr = staging.contents().as_ptr().cast::<u8>();
            for (u, &off) in uploads.iter().zip(offsets.iter()) {
                if !u.bytes.is_empty() {
                    unsafe {
                        ptr::copy_nonoverlapping(
                            u.bytes.as_ptr(),
                            base_ptr.add(off),
                            u.bytes.len(),
                        );
                    }
                }
            }

            for (u, &off) in uploads.iter().zip(offsets.iter()) {
                if u.w == 0 || u.h == 0 || u.bytes.is_empty() {
                    continue;
                }
                let (tex, bpp) = match u.kind {
                    AtlasKind::Gray => (gray_target, 1usize),
                    AtlasKind::Color => (color_target, 4usize),
                };
                let bpr = (u.w as usize) * bpp;
                let bpi = bpr * (u.h as usize);
                unsafe {
                    blit_encoder.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                        &staging,
                        off,
                        bpr,
                        bpi,
                        MTLSize {
                            width: u.w as usize,
                            height: u.h as usize,
                            depth: 1,
                        },
                        tex,
                        0,
                        0,
                        MTLOrigin {
                            x: u.x as usize,
                            y: u.y as usize,
                            z: 0,
                        },
                    );
                }
            }
        }
    }

    Ok(())
}

fn append_ui_text_run_for_atlas(
    atlas: &mut CoreTextFontAtlas,
    run: &UiTextRun,
    out: &mut Vec<GpuTextInst>,
) {
    if run.text.is_empty() || !run.max_w.is_finite() || run.max_w <= 0.5 {
        return;
    }
    let backing_scale = atlas.metrics().scale_factor;
    let run_x_px = (run.x * backing_scale).round();
    let scroll_px = if run.scroll_x.is_finite() {
        (run.scroll_x * backing_scale).round()
    } else {
        0.0
    };
    let clip_left_px = run_x_px;
    let clip_right_px = ((run.x + run.max_w) * backing_scale).round();
    if clip_right_px <= clip_left_px {
        return;
    }

    let line = atlas.shape_ui_text_run(
        &run.text,
        run.bold,
        run.scale,
        run.max_w,
        run.ellipsis && scroll_px.abs() < 0.5,
    );
    if line.glyphs.is_empty() {
        return;
    }

    let line_h_px = (run.line_h * backing_scale).max(line.ascent_px + line.descent_px);
    let half_leading = (line_h_px - (line.ascent_px + line.descent_px)).max(0.0) * 0.5;
    let baseline_y_px = (run.y * backing_scale + line.ascent_px + half_leading).round();

    for sg in &line.glyphs {
        let Some(entry) =
            atlas.get_or_insert_ui_glyph(sg.face_id, sg.glyph_id, sg.is_color, sg.synth_bold)
        else {
            continue;
        };
        if entry.is_empty() {
            continue;
        }
        let gw = entry.width_px as f32;
        let gh = entry.height_px as f32;

        let (draw_x, draw_y, draw_w, draw_h, linear_flag) = if entry.is_color {
            let fit = (line_h_px / gh).min(1.0);
            let w = gw * fit;
            let h = gh * fit;
            let x = run_x_px - scroll_px + (sg.pos_x_pt * backing_scale).round();
            let y = (run.y * backing_scale + (line_h_px - h) * 0.5).round();
            let linear = if (fit - 1.0).abs() > 0.001 { 1.0 } else { 0.0 };
            (x, y, w, h, linear)
        } else {
            let x = run_x_px - scroll_px + (sg.pos_x_pt * backing_scale + entry.bearing_x_px).round();
            let y = baseline_y_px - (entry.bearing_y_px + gh) - (sg.pos_y_pt * backing_scale).round();
            (x, y, gw, gh, 0.0)
        };

        let vis_left = draw_x.max(clip_left_px);
        let vis_right = (draw_x + draw_w).min(clip_right_px);
        if vis_right <= vis_left {
            continue;
        }
        let mut uv_x = entry.atlas_x as f32;
        let mut uv_w = gw;
        if vis_left > draw_x || vis_right < draw_x + draw_w {
            let inv_w = 1.0 / draw_w.max(1.0);
            let t0 = (vis_left - draw_x) * inv_w;
            let t1 = (vis_right - draw_x) * inv_w;
            uv_x = entry.atlas_x as f32 + gw * t0;
            uv_w = gw * (t1 - t0);
        }

        out.push(GpuTextInst {
            pos_px: [vis_left, draw_y],
            size_px: [vis_right - vis_left, draw_h],
            uv_px: [uv_x, entry.atlas_y as f32],
            uv_size_px: [uv_w, gh],
            fg_color: run.color,
            color_flag: if entry.is_color { 1.0 } else { 0.0 },
            linear_flag,
            _pad: [0.0, 0.0],
        });
    }
}

fn append_glyph_instances_for_atlas(
    atlas: &mut CoreTextFontAtlas,
    req: &GlyphRequest,
    out: &mut Vec<GpuTextInst>,
) {
    if req.grapheme.is_empty() {
        return;
    }

    let metrics = atlas.metrics();
    let backing_scale = metrics.scale_factor;
    let gscale = if req.scale.is_finite() && req.scale > 0.0 {
        req.scale
    } else {
        1.0
    };
    let cell_x_px = req.x * backing_scale;
    let cell_y_px = req.y * backing_scale;

    match req.kind {
        GlyphKind::ProceduralMask => {
            let span_cells = u32::from(req.cell_span.max(1));
            let (w_px, h_px) = if (gscale - 1.0).abs() <= 0.001 {
                (
                    metrics.cell_w_px.saturating_mul(span_cells).max(1),
                    metrics.cell_h_px.max(1),
                )
            } else {
                (
                    ((metrics.cell_w_px as f32) * (span_cells as f32) * gscale)
                        .round()
                        .max(1.0) as u32,
                    ((metrics.cell_h_px as f32) * gscale).round().max(1.0) as u32,
                )
            };
            let Some(entry) = atlas.get_or_insert_procedural_mask(req.grapheme[0], w_px, h_px)
            else {
                return;
            };
            if entry.is_empty() {
                return;
            }
            let gw = entry.width_px as f32;
            let gh = entry.height_px as f32;
            out.push(GpuTextInst {
                pos_px: [cell_x_px.round(), cell_y_px.round()],
                size_px: [gw, gh],
                uv_px: [entry.atlas_x as f32, entry.atlas_y as f32],
                uv_size_px: [gw, gh],
                fg_color: req.color,
                color_flag: 0.0,
                linear_flag: 0.0,
                _pad: [0.0, 0.0],
            });
        }
        GlyphKind::Ligature => {
            let entry_opt = atlas.get_or_insert_ligature(&req.grapheme, req.bold, req.italic);
            // Check `fallback_per_cell` BEFORE `is_empty()` because negative sentinels have 0x0 size.
            let Some(entry) = entry_opt.filter(|e| !e.fallback_per_cell) else {
                let step_x_px = (metrics.cell_w_px as f32) * gscale;
                for (i, &ch) in req.grapheme.iter().enumerate() {
                    let single_x_px = cell_x_px + (i as f32) * step_x_px;
                    append_text_or_symbol_instance_for_atlas(
                        atlas,
                        &[ch],
                        [single_x_px, cell_y_px],
                        req,
                        TextPlacement::Text { span_cells: 1 },
                        out,
                    );
                }
                return;
            };
            if entry.is_empty() {
                return;
            }
            let use_linear = (gscale - 1.0).abs() > 0.001;
            let span = f32::from(req.cell_span.max(1));
            let gw = entry.width_px as f32;
            let gh = entry.height_px as f32;
            let run_w_px = (metrics.cell_w_px as f32) * span * gscale;
            let w = gw * gscale;
            let h = gh * gscale;
            let half_leading =
                ((metrics.cell_h_px as f32) - (metrics.ascent_px + metrics.descent_px))
                    .max(0.0)
                    * 0.5;
            let baseline_y = cell_y_px + (metrics.ascent_px + half_leading) * gscale;
            let mut x = cell_x_px + ((run_w_px - w) * 0.5).round();
            let mut y = baseline_y - (entry.bearing_y_px + gh) * gscale;
            if !use_linear {
                x = x.round();
                y = y.round();
            }
            out.push(GpuTextInst {
                pos_px: [x, y],
                size_px: [w, h],
                uv_px: [entry.atlas_x as f32, entry.atlas_y as f32],
                uv_size_px: [gw, gh],
                fg_color: req.color,
                color_flag: 0.0,
                linear_flag: if use_linear { 1.0 } else { 0.0 },
                _pad: [0.0, 0.0],
            });
        }
        GlyphKind::NerdSymbol => {
            append_text_or_symbol_instance_for_atlas(
                atlas,
                &req.grapheme,
                [cell_x_px, cell_y_px],
                req,
                TextPlacement::NerdSymbol {
                    constraint_cells: req.draw_constraint_cells.max(1),
                    span_cells: req.cell_span.max(1),
                },
                out,
            );
        }
        GlyphKind::Text => {
            append_text_or_symbol_instance_for_atlas(
                atlas,
                &req.grapheme,
                [cell_x_px, cell_y_px],
                req,
                TextPlacement::Text {
                    span_cells: req.cell_span.max(1),
                },
                out,
            );
        }
    }
}

fn append_text_or_symbol_instance_for_atlas(
    atlas: &mut CoreTextFontAtlas,
    grapheme: &[char],
    pos_px: [f32; 2],
    req: &GlyphRequest,
    placement: TextPlacement,
    out: &mut Vec<GpuTextInst>,
) {
    let metrics = atlas.metrics();
    let backing_scale = metrics.scale_factor;

    // Height-targeted chrome glyph (e.g. far-right full-height workspace banner):
    // rasterize directly at target physical height for crisp 1:1 native pixels.
    if let Some(th_pt) = req.target_height_pt
        && th_pt.is_finite()
        && th_pt > 0.0
        && matches!(placement, TextPlacement::Text { .. })
    {
        let target_height_px = (th_pt * backing_scale).round().max(1.0) as u32;
        let Some(entry) =
            atlas.get_or_insert_at_height(grapheme, req.bold, req.italic, target_height_px)
        else {
            return;
        };
        if entry.is_empty() {
            return;
        }
        let [cell_x_px, cell_y_px] = pos_px;
        let gw = entry.width_px as f32;
        let gh = entry.height_px as f32;
        let target_h = target_height_px as f32;

        let (draw_x, draw_y, draw_w, draw_h, use_linear) = if entry.is_color {
            let max_h = target_h.max(1.0);
            let max_w = target_h.max(1.0);
            let fit = (max_w / gw).min(max_h / gh).min(1.0);
            let w = gw * fit;
            let h = gh * fit;
            let x = cell_x_px + (max_w - w) * 0.5;
            let y = cell_y_px + (max_h - h) * 0.5;
            (x, y, w, h, (fit - 1.0).abs() > 0.001)
        } else {
            let half_leading = (target_h - (entry.ascent_px + entry.descent_px)).max(0.0) * 0.5;
            let baseline_y = cell_y_px + entry.ascent_px + half_leading;
            let x = (cell_x_px + entry.bearing_x_px).round();
            let y = (baseline_y - (entry.bearing_y_px + gh)).round();
            (x, y, gw, gh, false)
        };

        out.push(GpuTextInst {
            pos_px: [draw_x, draw_y],
            size_px: [draw_w, draw_h],
            uv_px: [entry.atlas_x as f32, entry.atlas_y as f32],
            uv_size_px: [gw, gh],
            fg_color: req.color,
            color_flag: if entry.is_color { 1.0 } else { 0.0 },
            linear_flag: if use_linear { 1.0 } else { 0.0 },
            _pad: [0.0, 0.0],
        });
        return;
    }

    let Some(entry) = atlas.get_or_insert(grapheme, req.bold, req.italic) else {
        return;
    };
    if entry.is_empty() {
        return;
    }

    let gscale = if req.scale.is_finite() && req.scale > 0.0 {
        req.scale
    } else {
        1.0
    };
    let mut use_linear = (gscale - 1.0).abs() > 0.001;
    let [cell_x_px, cell_y_px] = pos_px;
    let gw = entry.width_px as f32;
    let gh = entry.height_px as f32;

    let (draw_x, draw_y, draw_w, draw_h) = match (placement, entry.is_color) {
        (TextPlacement::Text { span_cells }, true) => {
            // Color emoji: aspect-fit cleanly within the cell span box and center.
            let max_w =
                (metrics.cell_w_px as f32 * f32::from(span_cells.max(1)) * gscale).max(1.0);
            let max_h = (metrics.cell_h_px as f32 * gscale).max(1.0);
            let fit = (max_w / gw).min(max_h / gh).min(gscale);
            if (fit - 1.0).abs() > 0.001 {
                use_linear = true;
            }
            let w = gw * fit;
            let h = gh * fit;
            let x = cell_x_px + (max_w - w) * 0.5;
            let y = cell_y_px + (max_h - h) * 0.5;
            (x, y, w, h)
        }
        (
            TextPlacement::NerdSymbol {
                constraint_cells,
                span_cells,
            },
            is_color,
        ) => {
            let fit_cells = if is_color {
                constraint_cells.max(span_cells.max(1))
            } else {
                constraint_cells.max(1)
            };
            let max_w = (metrics.cell_w_px as f32 * f32::from(fit_cells) * gscale).max(1.0);
            let max_h = (metrics.cell_h_px as f32 * gscale).max(1.0);
            let fit = (max_w / gw).min(max_h / gh).min(gscale);
            if (fit - 1.0).abs() > 0.001 {
                use_linear = true;
            }
            let w = gw * fit;
            let h = gh * fit;
            let mut x = cell_x_px + (max_w - w) * 0.5;
            let mut y = cell_y_px + (max_h - h) * 0.5;
            if !is_color && !use_linear {
                x = x.round();
                y = y.round();
            }
            (x, y, w, h)
        }
        (TextPlacement::Text { .. }, false) => {
            let half_leading =
                ((metrics.cell_h_px as f32) - (metrics.ascent_px + metrics.descent_px))
                    .max(0.0)
                    * 0.5;
            let baseline_y = cell_y_px + (metrics.ascent_px + half_leading) * gscale;
            let mut x = cell_x_px + entry.bearing_x_px * gscale;
            let mut y = baseline_y - (entry.bearing_y_px + gh) * gscale;
            let w = gw * gscale;
            let h = gh * gscale;
            if !use_linear {
                // >= 80x25 1:1 pixel-aligned snapping for razor-sharp text.
                x = x.round();
                y = y.round();
            }
            (x, y, w, h)
        }
    };

    out.push(GpuTextInst {
        pos_px: [draw_x, draw_y],
        size_px: [draw_w, draw_h],
        uv_px: [entry.atlas_x as f32, entry.atlas_y as f32],
        uv_size_px: [gw, gh],
        fg_color: req.color,
        color_flag: if entry.is_color { 1.0 } else { 0.0 },
        linear_flag: if use_linear { 1.0 } else { 0.0 },
        _pad: [0.0, 0.0],
    });
}

#[allow(clippy::too_many_arguments)]
fn encode_text_batch(
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    text_pipeline: &ProtocolObject<dyn MTLRenderPipelineState>,
    text_buffer: &ProtocolObject<dyn MTLBuffer>,
    uniforms: &FrameUniforms,
    gray_tex: &ProtocolObject<dyn MTLTexture>,
    color_tex: &ProtocolObject<dyn MTLTexture>,
    start: usize,
    count: usize,
) {
    if count == 0 {
        return;
    }
    let offset = start * std::mem::size_of::<GpuTextInst>();
    let uniforms_ptr = NonNull::from(uniforms).cast::<c_void>();
    let uniforms_len = std::mem::size_of::<FrameUniforms>();
    encoder.setRenderPipelineState(text_pipeline);
    unsafe {
        encoder.setVertexBuffer_offset_atIndex(Some(text_buffer), offset, 0);
        encoder.setVertexBytes_length_atIndex(uniforms_ptr, uniforms_len, 1);
        encoder.setFragmentTexture_atIndex(Some(gray_tex), 0);
        encoder.setFragmentTexture_atIndex(Some(color_tex), 1);
        encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
            MTLPrimitiveType::TriangleStrip,
            0,
            4,
            count,
        );
    }
}

#[derive(Clone, Copy)]
enum TextPlacement {
    Text { span_cells: u8 },
    NerdSymbol { constraint_cells: u8, span_cells: u8 },
}

/// Converts a logical-point `clip_rect` into a clamped physical-pixel `MTLScissorRect`
/// within `[0, surface_w] × [0, surface_h]`.
///
/// Returns `None` when the clamped rectangle has zero width or height (or non-finite inputs),
/// instructing callers to skip drawing the entire layer without calling `setScissorRect`.
fn compute_scissor_rect(
    clip_rect: RectF,
    scale: f32,
    surface_w: u32,
    surface_h: u32,
) -> Option<MTLScissorRect> {
    if surface_w == 0 || surface_h == 0 {
        return None;
    }
    if !clip_rect.x.is_finite()
        || !clip_rect.y.is_finite()
        || !clip_rect.w.is_finite()
        || !clip_rect.h.is_finite()
        || clip_rect.w <= 0.0
        || clip_rect.h <= 0.0
    {
        return None;
    }
    let s = f64::from(scale);
    let max_w = f64::from(surface_w);
    let max_h = f64::from(surface_h);
    let x0 = (f64::from(clip_rect.x) * s).floor().clamp(0.0, max_w) as usize;
    let y0 = (f64::from(clip_rect.y) * s).floor().clamp(0.0, max_h) as usize;
    let x1 = ((f64::from(clip_rect.x) + f64::from(clip_rect.w)) * s)
        .ceil()
        .clamp(0.0, max_w) as usize;
    let y1 = ((f64::from(clip_rect.y) + f64::from(clip_rect.h)) * s)
        .ceil()
        .clamp(0.0, max_h) as usize;
    let width = x1.saturating_sub(x0);
    let height = y1.saturating_sub(y0);
    if width == 0 || height == 0 {
        return None;
    }
    debug_assert!(x0 + width <= surface_w as usize);
    debug_assert!(y0 + height <= surface_h as usize);
    Some(MTLScissorRect {
        x: x0,
        y: y0,
        width,
        height,
    })
}

fn append_icon_instances(
    icons: &[IconInstance],
    scale: f32,
    out: &mut Vec<GpuTextInst>,
) -> Vec<IconDrawBatch> {
    let mut batches: Vec<IconDrawBatch> = Vec::new();
    for icon in icons {
        let alpha = if icon.alpha.is_finite() {
            icon.alpha.clamp(0.0, 1.0)
        } else {
            1.0
        };
        if !icon.x.is_finite()
            || !icon.y.is_finite()
            || !icon.w.is_finite()
            || !icon.h.is_finite()
            || icon.w <= 0.0
            || icon.h <= 0.0
            || alpha <= 0.0
        {
            continue;
        }
        let ((ux, uy), tile_px) = match icon.atlas {
            IconAtlasKind::Workspace => (workspace_icon_uv_px(icon.icon_index), ICON_TILE_PX as f32),
            IconAtlasKind::Ui => (ui_icon_uv_px(icon.icon_index), UI_ICON_TILE_PX as f32),
            IconAtlasKind::Status => (
                status_icon_uv_px(icon.icon_index),
                STATUS_ICON_TILE_PX as f32,
            ),
        };
        let idx = out.len();
        out.push(GpuTextInst {
            pos_px: [icon.x * scale, icon.y * scale],
            size_px: [icon.w * scale, icon.h * scale],
            uv_px: [ux, uy],
            uv_size_px: [tile_px, tile_px],
            fg_color: [1.0, 1.0, 1.0, alpha],
            color_flag: 1.0,
            linear_flag: 1.0,
            _pad: [0.0, 0.0],
        });
        if let Some(last) = batches.last_mut()
            && last.atlas == icon.atlas
            && last.start + last.count == idx
        {
            last.count += 1;
        } else {
            batches.push(IconDrawBatch {
                atlas: icon.atlas,
                start: idx,
                count: 1,
            });
        }
    }
    batches
}

#[allow(clippy::too_many_arguments)]
fn encode_icon_batches(
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    text_pipeline: &ProtocolObject<dyn MTLRenderPipelineState>,
    text_buffer: &ProtocolObject<dyn MTLBuffer>,
    base_uniforms: &FrameUniforms,
    gray_tex: &ProtocolObject<dyn MTLTexture>,
    workspace_icon_tex: &ProtocolObject<dyn MTLTexture>,
    ui_icon_tex: &ProtocolObject<dyn MTLTexture>,
    status_icon_tex: &ProtocolObject<dyn MTLTexture>,
    batches: &[IconDrawBatch],
) {
    if batches.is_empty() {
        return;
    }
    let uniforms_len = std::mem::size_of::<FrameUniforms>();
    encoder.setRenderPipelineState(text_pipeline);
    for batch in batches {
        if batch.count == 0 {
            continue;
        }
        let (color_atlas_size, tex) = match batch.atlas {
            IconAtlasKind::Workspace => (ICON_ATLAS_DIM as f32, workspace_icon_tex),
            IconAtlasKind::Ui => (UI_ICON_ATLAS_DIM as f32, ui_icon_tex),
            IconAtlasKind::Status => (STATUS_ICON_ATLAS_DIM as f32, status_icon_tex),
        };
        let icon_uniforms = FrameUniforms {
            color_atlas_size,
            ..*base_uniforms
        };
        let icon_uniforms_ptr = NonNull::from(&icon_uniforms).cast::<c_void>();
        let offset = batch.start * std::mem::size_of::<GpuTextInst>();
        unsafe {
            encoder.setVertexBuffer_offset_atIndex(Some(text_buffer), offset, 0);
            encoder.setVertexBytes_length_atIndex(icon_uniforms_ptr, uniforms_len, 1);
            encoder.setFragmentTexture_atIndex(Some(gray_tex), 0);
            encoder.setFragmentTexture_atIndex(Some(tex), 1);
            encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                batch.count,
            );
        }
    }
}

#[inline]
fn quad_to_gpu(q: &QuadInstance) -> GpuQuadInst {
    GpuQuadInst {
        pos: [q.x, q.y],
        size: [q.w, q.h],
        color: q.color,
        radius: q.radius,
        _pad: [0.0; 3],
    }
}

/// Snaps sharp terminal `bg_quads` edges to exact integer physical pixels while preserving the
/// logical-point contract expected by `shaders.metal::quad_vs` (which multiplies by `u.scale`).
#[inline]
fn quad_to_gpu_snapped(q: &QuadInstance, scale: f32) -> GpuQuadInst {
    if q.radius <= 0.001 && scale.is_finite() && scale > 0.0 {
        let x0 = (q.x * scale).round();
        let y0 = (q.y * scale).round();
        let x1 = ((q.x + q.w) * scale).round();
        let y1 = ((q.y + q.h) * scale).round();
        GpuQuadInst {
            pos: [x0 / scale, y0 / scale],
            size: [(x1 - x0).max(0.0) / scale, (y1 - y0).max(0.0) / scale],
            color: q.color,
            radius: q.radius,
            _pad: [0.0; 3],
        }
    } else {
        quad_to_gpu(q)
    }
}

fn create_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    vs: &ProtocolObject<dyn objc2_metal::MTLFunction>,
    fs: &ProtocolObject<dyn objc2_metal::MTLFunction>,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, GuiError> {
    let desc = MTLRenderPipelineDescriptor::new();
    desc.setVertexFunction(Some(vs));
    desc.setFragmentFunction(Some(fs));

    let att = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
    att.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    att.setBlendingEnabled(true);
    att.setSourceRGBBlendFactor(MTLBlendFactor::One);
    att.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    att.setSourceAlphaBlendFactor(MTLBlendFactor::One);
    att.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);

    device
        .newRenderPipelineStateWithDescriptor_error(&desc)
        .map_err(|e| GuiError::Platform(format!("failed to create Metal pipeline state: {e}")))
}

fn create_shared_buffer(
    device: &ProtocolObject<dyn MTLDevice>,
    byte_len: usize,
) -> Result<Retained<ProtocolObject<dyn MTLBuffer>>, GuiError> {
    let len = byte_len.max(64);
    device
        .newBufferWithLength_options(len, MTLResourceOptions::StorageModeShared)
        .ok_or_else(|| GuiError::Platform(format!("failed to allocate MTLBuffer ({len} bytes)")))
}

fn create_atlas_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    pixel_format: MTLPixelFormat,
    size: u32,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, GuiError> {
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            pixel_format,
            size as usize,
            size as usize,
            false,
        )
    };
    desc.setUsage(MTLTextureUsage::ShaderRead);
    desc.setStorageMode(MTLStorageMode::Private);

    device
        .newTextureWithDescriptor(&desc)
        .ok_or_else(|| GuiError::Platform(format!("failed to create {size}x{size} atlas texture")))
}

fn create_static_bgra_atlas_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    storage_mode: MTLStorageMode,
    dim: u32,
    bytes: &[u8],
    label: &str,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, GuiError> {
    let dim_usize = dim as usize;
    debug_assert_eq!(bytes.len(), dim_usize * dim_usize * 4);
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::BGRA8Unorm,
            dim_usize,
            dim_usize,
            false,
        )
    };
    desc.setUsage(MTLTextureUsage::ShaderRead);
    desc.setStorageMode(storage_mode);

    let tex = device.newTextureWithDescriptor(&desc).ok_or_else(|| {
        GuiError::Platform(format!("failed to create {label} texture"))
    })?;

    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: dim_usize,
            height: dim_usize,
            depth: 1,
        },
    };
    unsafe {
        tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
            region,
            0,
            NonNull::new_unchecked(bytes.as_ptr() as *mut c_void),
            dim_usize * 4,
        );
    }
    Ok(tex)
}

fn create_iosurface(
    width_px: u32,
    height_px: u32,
    srgb_colorspace: Option<&CGColorSpace>,
) -> Result<CFRetained<IOSurfaceRef>, GuiError> {
    let n_w = CFNumber::new_i32(width_px as i32);
    let n_h = CFNumber::new_i32(height_px as i32);
    let n_bpe = CFNumber::new_i32(4);
    let n_pf = CFNumber::new_i32(PIXEL_FORMAT_32BGRA);

    let keys: [&CFString; 4] = unsafe {
        [
            kIOSurfaceWidth,
            kIOSurfaceHeight,
            kIOSurfaceBytesPerElement,
            kIOSurfacePixelFormat,
        ]
    };
    let values: [&CFType; 4] = [n_w.as_ref(), n_h.as_ref(), n_bpe.as_ref(), n_pf.as_ref()];
    let props: CFRetained<CFDictionary<CFString, CFType>> =
        CFDictionary::from_slices(&keys, &values);

    let surface = unsafe { IOSurfaceRef::new(props.as_opaque()) }
        .ok_or_else(|| GuiError::Platform("IOSurfaceCreate returned nil".to_string()))?;

    if let Some(cs) = srgb_colorspace
        && let Some(plist) = cs.property_list()
    {
        unsafe {
            surface.set_value(kIOSurfaceColorSpace, &plist);
        }
    }

    Ok(surface)
}
