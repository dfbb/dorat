//! Metal GPU renderer targeting a 3-slot `IOSurface`-backed `MTLTexture` ring with
//! non-blocking `DispatchSemaphore` + `MTLCommandBuffer::addCompletedHandler` synchronization.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained, DispatchSemaphore, DispatchTime};
use dorat_client::{GlyphRequest, QuadInstance, SceneFrame};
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
    MTLCommandEncoder, MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary,
    MTLLoadAction, MTLOrigin, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState,
    MTLResourceOptions, MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};
use objc2_quartz_core::{CALayer, CATransaction};

use crate::GuiError;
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
    color_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    color_texture_size: u32,
    srgb_colorspace: Option<CFRetained<CGColorSpace>>,
    has_unified_memory: bool,
    surface_storage_mode: MTLStorageMode,
    slots: [Option<SurfaceSlot>; MAX_SURFACE_SLOTS],
    shown_slot: Option<usize>,
    present_seq: u64,
    presented_seq: Arc<AtomicU64>,
    in_flight_sem: DispatchRetained<DispatchSemaphore>,
    frame_deferred: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    font_atlas: CoreTextFontAtlas,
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

        let gray_texture = create_atlas_texture(&device, MTLPixelFormat::R8Unorm, gray_size)?;
        let color_texture = create_atlas_texture(&device, MTLPixelFormat::BGRA8Unorm, color_size)?;

        let has_unified_memory = device.hasUnifiedMemory();
        let surface_storage_mode = if has_unified_memory {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        };
        let srgb_colorspace = unsafe { CGColorSpace::with_name(Some(kCGColorSpaceSRGB)) };

        Ok(Self {
            device,
            command_queue,
            quad_pipeline,
            text_pipeline,
            gray_texture,
            gray_texture_size: gray_size,
            color_texture,
            color_texture_size: color_size,
            srgb_colorspace,
            has_unified_memory,
            surface_storage_mode,
            slots: [None, None, None],
            shown_slot: None,
            present_seq: 0,
            presented_seq: Arc::new(AtomicU64::new(0)),
            in_flight_sem: DispatchSemaphore::new(MAX_SURFACE_SLOTS as isize),
            frame_deferred: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
            font_atlas,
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
        self.gray_texture = create_atlas_texture(&self.device, MTLPixelFormat::R8Unorm, gray_size)?;
        self.gray_texture_size = gray_size;
        self.color_texture =
            create_atlas_texture(&self.device, MTLPixelFormat::BGRA8Unorm, color_size)?;
        self.color_texture_size = color_size;
        self.font_atlas = new_atlas;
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

        // Non-blocking semaphore acquisition: if 3 GPU frames are already in flight, defer instead
        // of blocking the main thread.
        if self.in_flight_sem.wait(DispatchTime::NOW) != 0 {
            self.frame_deferred.store(true, Ordering::Release);
            return Ok(None);
        }

        let slot_idx = match self.acquire_slot(width_px, height_px) {
            Ok(Some(idx)) => idx,
            Ok(None) => {
                self.in_flight_sem.signal();
                self.frame_deferred.store(true, Ordering::Release);
                return Ok(None);
            }
            Err(e) => {
                self.in_flight_sem.signal();
                return Err(e);
            }
        };

        // Build CPU-side quad and glyph instance arrays (populating font atlas on demand).
        let bg_quad_count = scene.bg_quads.len();
        let overlay_quad_count = scene.overlay_quads.len();
        let total_quads = bg_quad_count + overlay_quad_count;

        let mut quads: Vec<GpuQuadInst> = Vec::with_capacity(total_quads);
        for q in &scene.bg_quads {
            quads.push(quad_to_gpu(q));
        }
        for q in &scene.overlay_quads {
            quads.push(quad_to_gpu(q));
        }

        let mut term_glyphs: Vec<GpuTextInst> = Vec::with_capacity(scene.glyphs.len());
        let mut overlay_glyphs: Vec<GpuTextInst> = Vec::with_capacity(scene.overlay_glyphs.len());
        let gen_before = self.font_atlas.atlas_generation();
        for g in &scene.glyphs {
            if let Some(inst) = self.build_glyph_instance(g) {
                term_glyphs.push(inst);
            }
        }
        for g in &scene.overlay_glyphs {
            if let Some(inst) = self.build_glyph_instance(g) {
                overlay_glyphs.push(inst);
            }
        }
        // If a saturated 4096x4096 atlas reset mid-frame, rebuild instances so all UVs are valid.
        if self.font_atlas.atlas_generation() != gen_before {
            term_glyphs.clear();
            overlay_glyphs.clear();
            for g in &scene.glyphs {
                if let Some(inst) = self.build_glyph_instance(g) {
                    term_glyphs.push(inst);
                }
            }
            for g in &scene.overlay_glyphs {
                if let Some(inst) = self.build_glyph_instance(g) {
                    overlay_glyphs.push(inst);
                }
            }
        }

        let term_glyph_count = term_glyphs.len();
        let overlay_glyph_count = overlay_glyphs.len();
        let total_glyphs = term_glyph_count + overlay_glyph_count;

        // Upload instance buffers into the chosen slot's dedicated buffers (safe for triple-buffering).
        {
            let slot = self.slots[slot_idx].as_mut().expect("slot exists");
            if let Err(e) = slot.ensure_quad_capacity(&self.device, total_quads.max(1)) {
                self.in_flight_sem.signal();
                return Err(e);
            }
            if let Err(e) = slot.ensure_text_capacity(&self.device, total_glyphs.max(1)) {
                self.in_flight_sem.signal();
                return Err(e);
            }

            if !quads.is_empty() {
                let dst = slot.quad_buffer.contents().as_ptr().cast::<GpuQuadInst>();
                unsafe {
                    ptr::copy_nonoverlapping(quads.as_ptr(), dst, quads.len());
                }
            }
            if total_glyphs > 0 {
                let dst = slot.text_buffer.contents().as_ptr().cast::<GpuTextInst>();
                unsafe {
                    if !term_glyphs.is_empty() {
                        ptr::copy_nonoverlapping(term_glyphs.as_ptr(), dst, term_glyphs.len());
                    }
                    if !overlay_glyphs.is_empty() {
                        ptr::copy_nonoverlapping(
                            overlay_glyphs.as_ptr(),
                            dst.add(term_glyphs.len()),
                            overlay_glyphs.len(),
                        );
                    }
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

        // Step 1: Grow GPU atlas textures if needed and blit all newly rasterized glyph rects.
        let uploads = self.font_atlas.take_pending_uploads();
        if let Err(e) = self.encode_atlas_updates(&cmd_buf, &uploads) {
            self.in_flight_sem.signal();
            return Err(e);
        }

        // Step 2: Encode render pass into slot's IOSurface-backed MTLTexture.
        let uniforms = FrameUniforms {
            viewport_pt: [scene.win_w.max(1.0), scene.win_h.max(1.0)],
            viewport_px: [width_px as f32, height_px as f32],
            scale,
            gray_atlas_size: self.gray_texture_size as f32,
            color_atlas_size: self.color_texture_size as f32,
            _pad0: 0.0,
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

        encoder.setViewport(MTLViewport {
            originX: 0.0,
            originY: 0.0,
            width: f64::from(width_px),
            height: f64::from(height_px),
            znear: 0.0,
            zfar: 1.0,
        });

        let uniforms_ptr = NonNull::from(&uniforms).cast::<c_void>();
        let uniforms_len = std::mem::size_of::<FrameUniforms>();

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
        if term_glyph_count > 0 {
            encoder.setRenderPipelineState(&self.text_pipeline);
            unsafe {
                encoder.setVertexBuffer_offset_atIndex(Some(&slot.text_buffer), 0, 0);
                encoder.setVertexBytes_length_atIndex(uniforms_ptr, uniforms_len, 1);
                encoder.setFragmentTexture_atIndex(Some(&self.gray_texture), 0);
                encoder.setFragmentTexture_atIndex(Some(&self.color_texture), 1);
                encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                    term_glyph_count,
                );
            }
        }

        // 3) Chrome, cursor, IME preedit, banner & popover quads
        if overlay_quad_count > 0 {
            let offset = bg_quad_count * std::mem::size_of::<GpuQuadInst>();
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

        // 4) Chrome, IME preedit, banner & popover glyphs
        if overlay_glyph_count > 0 {
            let offset = term_glyph_count * std::mem::size_of::<GpuTextInst>();
            encoder.setRenderPipelineState(&self.text_pipeline);
            unsafe {
                encoder.setVertexBuffer_offset_atIndex(Some(&slot.text_buffer), offset, 0);
                encoder.setVertexBytes_length_atIndex(uniforms_ptr, uniforms_len, 1);
                encoder.setFragmentTexture_atIndex(Some(&self.gray_texture), 0);
                encoder.setFragmentTexture_atIndex(Some(&self.color_texture), 1);
                encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                    overlay_glyph_count,
                );
            }
        }

        encoder.endEncoding();

        // On discrete Intel GPUs (Managed storage), synchronize the IOSurface texture back for CPU readback.
        if sync_for_cpu_readback && !self.has_unified_memory
            && let Some(blit) = cmd_buf.blitCommandEncoder()
        {
            blit.synchronizeResource(ProtocolObject::from_ref(&*slot.texture));
            blit.endEncoding();
        }

        // Step 3: Non-blocking completion handler signaling semaphores and updating CALayer.contents.
        slot.in_flight.store(true, Ordering::Release);
        self.present_seq = self.present_seq.wrapping_add(1);
        let frame_seq = self.present_seq;
        slot.last_present_seq = frame_seq;
        self.shown_slot = Some(slot_idx);

        let completed_sem = DispatchSemaphore::new(0);
        let completed_sem_cb = completed_sem.clone();
        let in_flight_sem_cb = self.in_flight_sem.clone();
        let slot_in_flight_cb = Arc::clone(&slot.in_flight);
        let deferred_cb = Arc::clone(&self.frame_deferred);
        let alive_cb = Arc::clone(&self.alive);
        let presented_seq_cb = Arc::clone(&self.presented_seq);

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
            move |_cb: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                completed_sem_cb.signal();

                let raw_layer = layer_ptr.swap(0, Ordering::AcqRel);
                let raw_surface = surface_for_layer_ptr.swap(0, Ordering::AcqRel);
                if raw_layer != 0 && raw_surface != 0 {
                    let alive_main = Arc::clone(&alive_cb);
                    let presented_seq_main = Arc::clone(&presented_seq_cb);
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
                        // Monotonic presentation guard: an older GPU completion handler must
                        // never overwrite a newer frame already installed on CALayer.contents.
                        let prev_seq = presented_seq_main.fetch_max(frame_seq, Ordering::AcqRel);
                        if frame_seq > prev_seq
                            && alive_main.load(Ordering::Acquire)
                            && let Some(layer_ref) = layer_obj.as_deref()
                        {
                            CATransaction::begin();
                            CATransaction::setDisableActions(true);
                            let contents_ptr =
                                CFRetained::as_ptr(&surf_obj).as_ptr().cast::<AnyObject>();
                            unsafe {
                                layer_ref.setContents(Some(&*contents_ptr));
                            }
                            layer_ref.setContentsScale(scale_f64);
                            layer_ref.setOpaque(opaque);
                            CATransaction::commit();
                        }
                        drop(surf_obj);
                        drop(layer_obj);

                        // Release slot & semaphore AFTER CALayer.contents has been updated so
                        // `acquire_slot` cannot recycle this IOSurface before presentation, and
                        // any deferred retry immediately observes the newly freed slot.
                        slot_in_flight_main.store(false, Ordering::Release);
                        in_flight_sem_main.signal();

                        if deferred_main.swap(false, Ordering::AcqRel)
                            && alive_main.load(Ordering::Acquire)
                            && let Some(wake) = &wake_main
                        {
                            wake();
                        }
                    });
                } else {
                    // Headless offscreen path (no CALayer / main RunLoop): release immediately.
                    slot_in_flight_cb.store(false, Ordering::Release);
                    in_flight_sem_cb.signal();

                    if deferred_cb.swap(false, Ordering::AcqRel)
                        && let Some(wake) = &on_deferred_wake
                    {
                        wake();
                    }
                }
            },
        );

        unsafe {
            cmd_buf.addCompletedHandler(RcBlock::as_ptr(&block));
        }
        cmd_buf.commit();

        Ok(Some(OffscreenFrame {
            slot_index: slot_idx,
            surface: slot.surface.clone(),
            width_px,
            height_px,
            completed_sem,
            completed: AtomicBool::new(false),
        }))
    }

    fn acquire_slot(&mut self, width_px: u32, height_px: u32) -> Result<Option<usize>, GuiError> {
        let mut best_reuse: Option<(usize, u64)> = None;
        let mut first_empty: Option<usize> = None;

        for i in 0..MAX_SURFACE_SLOTS {
            if self.shown_slot == Some(i) {
                continue;
            }
            match &self.slots[i] {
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
                        self.slots[i] = None;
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
        &mut self,
        cmd_buf: &ProtocolObject<dyn MTLCommandBuffer>,
        uploads: &[AtlasUpload],
    ) -> Result<(), GuiError> {
        let want_gray_size = self.font_atlas.gray_atlas_size();
        let want_color_size = self.font_atlas.color_atlas_size();
        let gray_grew = want_gray_size != self.gray_texture_size;
        let color_grew = want_color_size != self.color_texture_size;

        if !gray_grew && !color_grew && uploads.is_empty() {
            return Ok(());
        }

        let blit = cmd_buf.blitCommandEncoder().ok_or_else(|| {
            GuiError::Platform("MTLCommandBuffer::blitCommandEncoder returned nil".to_string())
        })?;

        if gray_grew {
            let new_tex =
                create_atlas_texture(&self.device, MTLPixelFormat::R8Unorm, want_gray_size)?;
            let copy_dim = self.gray_texture_size.min(want_gray_size) as usize;
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    &self.gray_texture,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                    MTLSize {
                        width: copy_dim,
                        height: copy_dim,
                        depth: 1,
                    },
                    &new_tex,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                );
            }
            self.gray_texture = new_tex;
            self.gray_texture_size = want_gray_size;
        }

        if color_grew {
            let new_tex =
                create_atlas_texture(&self.device, MTLPixelFormat::BGRA8Unorm, want_color_size)?;
            let copy_dim = self.color_texture_size.min(want_color_size) as usize;
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    &self.color_texture,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                    MTLSize {
                        width: copy_dim,
                        height: copy_dim,
                        depth: 1,
                    },
                    &new_tex,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                );
            }
            self.color_texture = new_tex;
            self.color_texture_size = want_color_size;
        }

        if !uploads.is_empty() {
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
                let staging = create_shared_buffer(&self.device, total_bytes)?;
                let base_ptr = staging.contents().as_ptr().cast::<u8>();
                for (u, &off) in uploads.iter().zip(offsets.iter()) {
                    if !u.bytes.is_empty() {
                        unsafe {
                            ptr::copy_nonoverlapping(u.bytes.as_ptr(), base_ptr.add(off), u.bytes.len());
                        }
                    }
                }

                for (u, &off) in uploads.iter().zip(offsets.iter()) {
                    if u.w == 0 || u.h == 0 || u.bytes.is_empty() {
                        continue;
                    }
                    let (tex, bpp) = match u.kind {
                        AtlasKind::Gray => (&self.gray_texture, 1usize),
                        AtlasKind::Color => (&self.color_texture, 4usize),
                    };
                    let bpr = (u.w as usize) * bpp;
                    let bpi = bpr * (u.h as usize);
                    unsafe {
                        blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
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

        blit.endEncoding();
        Ok(())
    }

    fn build_glyph_instance(&mut self, req: &GlyphRequest) -> Option<GpuTextInst> {
        let entry = self
            .font_atlas
            .get_or_insert(&req.grapheme, req.bold, req.italic)?;
        if entry.is_empty() {
            return None;
        }

        let metrics = self.font_atlas.metrics();
        let backing_scale = metrics.scale_factor;
        let gscale = if req.scale.is_finite() && req.scale > 0.0 {
            req.scale
        } else {
            1.0
        };
        let mut use_linear = (gscale - 1.0).abs() > 0.001;

        let cell_x_px = req.x * backing_scale;
        let cell_y_px = req.y * backing_scale;
        let span = f32::from(req.cell_span.max(1));
        let box_w = metrics.cell_w_px as f32 * span * gscale;
        let box_h = metrics.cell_h_px as f32 * gscale;

        let gw = entry.width_px as f32;
        let gh = entry.height_px as f32;

        let (draw_x, draw_y, draw_w, draw_h) = if entry.is_color {
            // Color emoji: aspect-fit cleanly within the cell span box and center.
            let max_w = box_w.max(1.0);
            let max_h = box_h.max(1.0);
            let fit = (max_w / gw).min(max_h / gh).min(gscale);
            if (fit - 1.0).abs() > 0.001 {
                use_linear = true;
            }
            let w = gw * fit;
            let h = gh * fit;
            let x = cell_x_px + (max_w - w) * 0.5;
            let y = cell_y_px + (max_h - h) * 0.5;
            (x, y, w, h)
        } else {
            let half_leading =
                ((metrics.cell_h_px as f32) - (metrics.ascent_px + metrics.descent_px)).max(0.0)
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
        };

        Some(GpuTextInst {
            pos_px: [draw_x, draw_y],
            size_px: [draw_w, draw_h],
            uv_px: [entry.atlas_x as f32, entry.atlas_y as f32],
            uv_size_px: [gw, gh],
            fg_color: req.color,
            color_flag: if entry.is_color { 1.0 } else { 0.0 },
            linear_flag: if use_linear { 1.0 } else { 0.0 },
            _pad: [0.0, 0.0],
        })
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
