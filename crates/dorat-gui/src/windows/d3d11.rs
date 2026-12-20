//! Direct3D 11 + DirectComposition GPU renderer with dual-source ClearType HLSL shaders,
//! premultiplied alpha color Emoji blending, rounded-rect chrome quads, and dynamic 1:1 / scaled
//! viewport sampling.

use std::ffi::c_void;
use std::mem::size_of;

use dorat_client::{
    GlyphKind, GlyphRequest, IconAtlasKind, IconInstance, QuadInstance, RectF, SceneFrame,
    UiFontMetrics, UiTextRun,
};
use windows::Win32::Foundation::{DXGI_STATUS_OCCLUDED, HMODULE, HWND, RECT, S_OK};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_INV_SRC1_ALPHA,
    D3D11_BLEND_INV_SRC1_COLOR, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC1_COLOR,
    D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_INPUT_ELEMENT_DESC,
    D3D11_INPUT_PER_INSTANCE_DATA, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DYNAMIC,
    D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT, D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer,
    ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader,
    ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R32_FLOAT,
    DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT,
    DXGI_PRESENT_TEST, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGISwapChain1,
};
use windows::core::{BOOL, Interface, PCSTR, s};

use crate::GuiError;
use crate::icons_atlas::{
    ICON_ATLAS_DIM, ICON_TILE_PX, STATUS_ICON_ATLAS_DIM, STATUS_ICON_TILE_PX, UI_ICON_ATLAS_DIM,
    UI_ICON_TILE_PX, status_icon_atlas_bgra, status_icon_uv_px, ui_icon_atlas_bgra, ui_icon_uv_px,
    workspace_icon_atlas_bgra, workspace_icon_uv_px,
};
use crate::win_chrome::SHADERS_HLSL;
use crate::windows::font::{AtlasEntry, DWriteFontContext, FontMetrics, GlyphAtlas};

const INITIAL_INSTANCE_CAPACITY: usize = 4096;

/// Result of presenting a frame to the DXGI DirectComposition swap chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentOutcome {
    /// Frame was presented to DWM (and DirectComposition committed if pending).
    Presented,
    /// Swap chain is currently occluded (e.g. minimized, locked desktop, or covered).
    Occluded,
    /// GPU device or swap chain was lost/reset and the renderer must be recreated.
    DeviceLost,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FrameConstants {
    screen_atlas: [f32; 4],
    ct_params: [f32; 4],
    gamma_ratios: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct QuadGpuInstance {
    pos: [f32; 2],
    size: [f32; 2],
    color: [f32; 4],
    radius: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GlyphGpuInstance {
    pos: [f32; 2],
    size: [f32; 2],
    uv_pos: [f32; 2],
    uv_size: [f32; 2],
    fg_color: [f32; 4],
}

pub struct D3d11Renderer {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    dcomp_device: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    _dcomp_visual: IDCompositionVisual,
    needs_dcomp_commit: bool,
    rtv: Option<ID3D11RenderTargetView>,

    #[allow(dead_code)]
    icon_texture: ID3D11Texture2D,
    icon_srv: ID3D11ShaderResourceView,
    #[allow(dead_code)]
    ui_icon_texture: ID3D11Texture2D,
    ui_icon_srv: ID3D11ShaderResourceView,
    #[allow(dead_code)]
    status_icon_texture: ID3D11Texture2D,
    status_icon_srv: ID3D11ShaderResourceView,

    vs_quad: ID3D11VertexShader,
    ps_quad: ID3D11PixelShader,
    quad_layout: ID3D11InputLayout,

    vs_glyph: ID3D11VertexShader,
    ps_glyph_cleartype: ID3D11PixelShader,
    ps_glyph_alpha: ID3D11PixelShader,
    ps_glyph_color: ID3D11PixelShader,
    glyph_layout: ID3D11InputLayout,

    premul_blend: ID3D11BlendState,
    cleartype_blend: ID3D11BlendState,
    rasterizer_state: ID3D11RasterizerState,
    point_sampler: ID3D11SamplerState,
    linear_sampler: ID3D11SamplerState,

    cb: ID3D11Buffer,
    quad_buf: ID3D11Buffer,
    quad_cap: usize,
    glyph_buf: ID3D11Buffer,
    glyph_cap: usize,

    font: DWriteFontContext,
    atlas: GlyphAtlas,
    ui_font: DWriteFontContext,
    ui_atlas: GlyphAtlas,

    phys_w: u32,
    phys_h: u32,
    dpi_scale: f32,

    // Reusable per-frame CPU staging buffers (avoid per-frame heap churn).
    quad_scratch: Vec<QuadGpuInstance>,
    ct_glyph_scratch: Vec<GlyphGpuInstance>,
    ct_linear_glyph_scratch: Vec<GlyphGpuInstance>,
    mask_glyph_scratch: Vec<GlyphGpuInstance>,
    color_glyph_scratch: Vec<GlyphGpuInstance>,
}

impl D3d11Renderer {
    pub fn new(
        hwnd: HWND,
        phys_w: u32,
        phys_h: u32,
        dpi_scale: f32,
        font_family: &str,
        font_size_pt: f32,
    ) -> Result<Self, GuiError> {
        Self::new_with_ui_font(
            hwnd,
            phys_w,
            phys_h,
            dpi_scale,
            font_family,
            font_size_pt,
            font_family,
            dorat_core::config::DEFAULT_UI_FONT_SIZE,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_ui_font(
        hwnd: HWND,
        phys_w: u32,
        phys_h: u32,
        dpi_scale: f32,
        font_family: &str,
        font_size_pt: f32,
        ui_font_family: &str,
        ui_font_size_pt: f32,
    ) -> Result<Self, GuiError> {
        let phys_w = phys_w.max(1);
        let phys_h = phys_h.max(1);

        let (device, ctx) = create_d3d11_device(D3D_DRIVER_TYPE_HARDWARE).or_else(|hw_err| {
            tracing::warn!(error = %hw_err, "hardware D3D11 device failed; falling back to WARP");
            create_d3d11_device(D3D_DRIVER_TYPE_WARP)
        })?;

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| GuiError::Platform(format!("ID3D11Device -> IDXGIDevice failed: {e}")))?;

        let factory2: IDXGIFactory2 = unsafe {
            CreateDXGIFactory1()
                .map_err(|e| GuiError::Platform(format!("CreateDXGIFactory1 failed: {e}")))?
        };

        let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: phys_w,
            Height: phys_h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: BOOL(0),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: 0,
        };

        let swap_chain = unsafe {
            factory2
                .CreateSwapChainForComposition(&device, &sc_desc, None)
                .map_err(|e| {
                    GuiError::Platform(format!("CreateSwapChainForComposition failed: {e}"))
                })?
        };

        let dcomp_device: IDCompositionDevice = unsafe {
            DCompositionCreateDevice(&dxgi_device)
                .map_err(|e| GuiError::Platform(format!("DCompositionCreateDevice failed: {e}")))?
        };
        let dcomp_target = unsafe {
            dcomp_device
                .CreateTargetForHwnd(hwnd, true)
                .map_err(|e| GuiError::Platform(format!("CreateTargetForHwnd failed: {e}")))?
        };
        let dcomp_visual = unsafe {
            dcomp_device
                .CreateVisual()
                .map_err(|e| GuiError::Platform(format!("CreateVisual failed: {e}")))?
        };
        unsafe {
            dcomp_visual
                .SetContent(&swap_chain)
                .map_err(|e| GuiError::Platform(format!("IDCompositionVisual::SetContent failed: {e}")))?;
            dcomp_target
                .SetRoot(&dcomp_visual)
                .map_err(|e| GuiError::Platform(format!("IDCompositionTarget::SetRoot failed: {e}")))?;
        }

        let rtv = create_backbuffer_rtv(&device, &swap_chain)?;
        let (icon_texture, icon_srv) =
            create_icon_atlas(&device, ICON_ATLAS_DIM, workspace_icon_atlas_bgra(), "workspace")?;
        let (ui_icon_texture, ui_icon_srv) =
            create_icon_atlas(&device, UI_ICON_ATLAS_DIM, ui_icon_atlas_bgra(), "ui")?;
        let (status_icon_texture, status_icon_srv) = create_icon_atlas(
            &device,
            STATUS_ICON_ATLAS_DIM,
            status_icon_atlas_bgra(),
            "status",
        )?;

        // Compile HLSL entrypoints.
        let vs_quad_blob = compile_shader(SHADERS_HLSL, s!("vs_quad"), s!("vs_4_0"))?;
        let ps_quad_blob = compile_shader(SHADERS_HLSL, s!("ps_quad"), s!("ps_4_0"))?;
        let vs_glyph_blob = compile_shader(SHADERS_HLSL, s!("vs_glyph"), s!("vs_4_0"))?;
        let ps_ct_blob = compile_shader(SHADERS_HLSL, s!("ps_glyph_cleartype"), s!("ps_4_0"))?;
        let ps_alpha_blob = compile_shader(SHADERS_HLSL, s!("ps_glyph_alpha"), s!("ps_4_0"))?;
        let ps_color_blob = compile_shader(SHADERS_HLSL, s!("ps_glyph_color"), s!("ps_4_0"))?;

        let vs_quad = create_vertex_shader(&device, &vs_quad_blob)?;
        let ps_quad = create_pixel_shader(&device, &ps_quad_blob)?;
        let vs_glyph = create_vertex_shader(&device, &vs_glyph_blob)?;
        let ps_glyph_cleartype = create_pixel_shader(&device, &ps_ct_blob)?;
        let ps_glyph_alpha = create_pixel_shader(&device, &ps_alpha_blob)?;
        let ps_glyph_color = create_pixel_shader(&device, &ps_color_blob)?;

        let quad_elements = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("IPOS"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("ISZ"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 8,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("ICOL"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 16,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("IRAD"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 32,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            },
        ];
        let quad_layout = create_input_layout(&device, &quad_elements, &vs_quad_blob)?;

        let glyph_elements = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("IPOS"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("ISZ"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 8,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("IUVP"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 16,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("IUVS"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 24,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("IFG"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 32,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            },
        ];
        let glyph_layout = create_input_layout(&device, &glyph_elements, &vs_glyph_blob)?;

        // Blend state 1: Premultiplied Src-Over (quads & Direct2D color Emoji).
        let premul_blend = create_blend_state(
            &device,
            D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: BOOL(1),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            },
        )?;

        // Blend state 2: Dual-source ClearType subpixel blending.
        let cleartype_blend = create_blend_state(
            &device,
            D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: BOOL(1),
                SrcBlend: D3D11_BLEND_SRC1_COLOR,
                DestBlend: D3D11_BLEND_INV_SRC1_COLOR,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC1_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            },
        )?;

        let rasterizer_state = create_rasterizer_state(&device)?;
        let point_sampler = create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_POINT)?;
        let linear_sampler = create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;

        let cb = create_dynamic_buffer(
            &device,
            size_of::<FrameConstants>(),
            D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        )?;
        let quad_buf = create_dynamic_buffer(
            &device,
            INITIAL_INSTANCE_CAPACITY * size_of::<QuadGpuInstance>(),
            D3D11_BIND_VERTEX_BUFFER.0 as u32,
        )?;
        let glyph_buf = create_dynamic_buffer(
            &device,
            INITIAL_INSTANCE_CAPACITY * size_of::<GlyphGpuInstance>(),
            D3D11_BIND_VERTEX_BUFFER.0 as u32,
        )?;

        let font = DWriteFontContext::new(font_family, font_size_pt, dpi_scale)?;
        let effective_dpi = font.metrics().dpi_scale;
        let atlas = GlyphAtlas::new(device.clone(), ctx.clone(), &font)?;
        let ui_font = DWriteFontContext::new(ui_font_family, ui_font_size_pt, effective_dpi)?;
        let ui_atlas = GlyphAtlas::new(device.clone(), ctx.clone(), &ui_font)?;

        Ok(Self {
            device,
            ctx,
            swap_chain,
            dcomp_device,
            _dcomp_target: dcomp_target,
            _dcomp_visual: dcomp_visual,
            needs_dcomp_commit: true,
            rtv: Some(rtv),
            icon_texture,
            icon_srv,
            ui_icon_texture,
            ui_icon_srv,
            status_icon_texture,
            status_icon_srv,
            vs_quad,
            ps_quad,
            quad_layout,
            vs_glyph,
            ps_glyph_cleartype,
            ps_glyph_alpha,
            ps_glyph_color,
            glyph_layout,
            premul_blend,
            cleartype_blend,
            rasterizer_state,
            point_sampler,
            linear_sampler,
            cb,
            quad_buf,
            quad_cap: INITIAL_INSTANCE_CAPACITY,
            glyph_buf,
            glyph_cap: INITIAL_INSTANCE_CAPACITY,
            font,
            atlas,
            ui_font,
            ui_atlas,
            phys_w,
            phys_h,
            dpi_scale: effective_dpi,
            quad_scratch: Vec::with_capacity(512),
            ct_glyph_scratch: Vec::with_capacity(1024),
            ct_linear_glyph_scratch: Vec::with_capacity(64),
            mask_glyph_scratch: Vec::with_capacity(128),
            color_glyph_scratch: Vec::with_capacity(64),
        })
    }

    pub fn font_metrics(&self) -> FontMetrics {
        self.font.metrics()
    }

    pub fn ui_font_metrics(&self) -> FontMetrics {
        self.ui_font.metrics()
    }

    pub fn ui_font_advance_metrics(&self) -> UiFontMetrics {
        self.ui_font.ui_font_metrics().clone()
    }

    pub fn dpi_scale(&self) -> f32 {
        self.dpi_scale
    }

    pub fn update_font(
        &mut self,
        font_family: &str,
        font_size_pt: f32,
        dpi_scale: f32,
    ) -> Result<(), GuiError> {
        let new_font = DWriteFontContext::new(font_family, font_size_pt, dpi_scale)?;
        self.atlas.clear_all(&new_font)?;
        self.dpi_scale = new_font.metrics().dpi_scale;
        self.font = new_font;
        Ok(())
    }

    pub fn update_ui_font(
        &mut self,
        ui_font_family: &str,
        ui_font_size_pt: f32,
        dpi_scale: f32,
    ) -> Result<(), GuiError> {
        let new_ui_font = DWriteFontContext::new(ui_font_family, ui_font_size_pt, dpi_scale)?;
        self.ui_atlas.clear_all(&new_ui_font)?;
        self.ui_font = new_ui_font;
        Ok(())
    }

    pub fn resize(&mut self, phys_w: u32, phys_h: u32) -> Result<(), GuiError> {
        let phys_w = phys_w.max(1);
        let phys_h = phys_h.max(1);
        if self.phys_w == phys_w && self.phys_h == phys_h && self.rtv.is_some() {
            return Ok(());
        }

        // Release RTV before resizing DXGI flip-model swap chain buffers.
        unsafe {
            self.ctx.OMSetRenderTargets(None, None);
        }
        self.rtv = None;

        unsafe {
            self.swap_chain
                .ResizeBuffers(
                    2,
                    phys_w,
                    phys_h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
                .map_err(|e| GuiError::Platform(format!("ResizeBuffers failed: {e}")))?;
        }
        self.rtv = Some(create_backbuffer_rtv(&self.device, &self.swap_chain)?);
        self.phys_w = phys_w;
        self.phys_h = phys_h;
        // Defer DirectComposition commit until AFTER the next valid frame is presented so
        // DWM never composites an empty resized backbuffer.
        self.needs_dcomp_commit = true;
        Ok(())
    }

    /// Probes DXGI swap-chain occlusion status without presenting a new frame.
    pub fn test_occlusion(&self) -> PresentOutcome {
        if self.rtv.is_none() {
            return PresentOutcome::DeviceLost;
        }
        let hr = unsafe { self.swap_chain.Present(0, DXGI_PRESENT_TEST) };
        if hr == DXGI_STATUS_OCCLUDED {
            PresentOutcome::Occluded
        } else if hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET {
            PresentOutcome::DeviceLost
        } else if hr == S_OK || hr.is_ok() {
            PresentOutcome::Presented
        } else {
            PresentOutcome::DeviceLost
        }
    }

    /// Pre-rasterizes every glyph referenced by terminal, base overlay, and all scissored
    /// overlay layers BEFORE binding any D3D11 render target or pipeline state, ensuring
    /// Direct2D `BeginDraw`/`EndDraw` (color Emoji) and 4096 atlas resets on either the
    /// terminal or UI glyph atlas never clobber the active `ID3D11DeviceContext` state.
    fn prerasterize_scene_glyphs(&mut self, scene: &SceneFrame) {
        let term_metrics = self.font.metrics();
        let ui_metrics = self.ui_font.metrics();
        let dpi = self.dpi_scale;
        for _round in 0..3 {
            let start_term_gen = self.atlas.generation();
            let start_ui_gen = self.ui_atlas.generation();
            let mut reset_mid_frame = false;

            let all_glyphs = scene
                .glyphs
                .iter()
                .chain(scene.overlay_glyphs.iter())
                .chain(scene.overlay_layers.iter().flat_map(|l| l.glyphs.iter()));

            for req in all_glyphs {
                if req.grapheme.is_empty() {
                    continue;
                }
                let (font, atlas, metrics, start_gen) = if req.use_ui_font {
                    (&self.ui_font, &mut self.ui_atlas, &ui_metrics, start_ui_gen)
                } else {
                    (&self.font, &mut self.atlas, &term_metrics, start_term_gen)
                };
                match req.kind {
                    GlyphKind::ProceduralMask => {
                        let (w_px, h_px) = procedural_mask_dims_px(metrics, req);
                        let _ =
                            atlas.get_or_rasterize_procedural_mask(req.grapheme[0], w_px, h_px);
                    }
                    GlyphKind::Ligature => {
                        let entry = atlas.get_or_rasterize_ligature(
                            font,
                            &req.grapheme,
                            req.bold,
                            req.italic,
                        );
                        if atlas.generation() != start_gen {
                            reset_mid_frame = true;
                            break;
                        }
                        if entry.is_none_or(|e| e.fallback_per_cell) {
                            for &ch in &req.grapheme {
                                let _ =
                                    atlas.get_or_rasterize(font, &[ch], req.bold, req.italic);
                                if atlas.generation() != start_gen {
                                    reset_mid_frame = true;
                                    break;
                                }
                            }
                            if reset_mid_frame {
                                break;
                            }
                        }
                    }
                    GlyphKind::Text | GlyphKind::NerdSymbol => {
                        if let Some(target_h_px) =
                            resolve_target_height_px(req.target_height_pt, dpi)
                        {
                            let _ = atlas.get_or_insert_at_height(
                                font,
                                &req.grapheme,
                                req.bold,
                                req.italic,
                                target_h_px,
                            );
                        } else {
                            let _ = atlas.get_or_rasterize(
                                font,
                                &req.grapheme,
                                req.bold,
                                req.italic,
                            );
                        }
                    }
                }
                if atlas.generation() != start_gen {
                    reset_mid_frame = true;
                    break;
                }
            }

            if !reset_mid_frame {
                let all_ui_texts = scene
                    .overlay_ui_texts
                    .iter()
                    .chain(scene.overlay_layers.iter().flat_map(|l| l.ui_texts.iter()));
                for run in all_ui_texts {
                    if run.text.is_empty() || !run.max_w.is_finite() || run.max_w <= 0.5 {
                        continue;
                    }
                    let scroll_zero = !run.scroll_x.is_finite() || run.scroll_x.abs() < 0.01;
                    let _ = self.ui_atlas.prerasterize_ui_text_run(
                        &self.ui_font,
                        &run.text,
                        run.bold,
                        run.scale,
                        run.max_w,
                        run.ellipsis && scroll_zero,
                    );
                    if self.ui_atlas.generation() != start_ui_gen {
                        reset_mid_frame = true;
                        break;
                    }
                }
            }

            if !reset_mid_frame {
                break;
            }
        }
    }

    fn full_scissor_rect(&self) -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: self.phys_w as i32,
            bottom: self.phys_h as i32,
        }
    }

    fn clamp_scissor_rect(&self, clip: RectF) -> Option<RECT> {
        let r = crate::win_chrome::clamp_scissor_win_rect(
            clip,
            self.dpi_scale,
            self.phys_w,
            self.phys_h,
        )?;
        Some(RECT {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        })
    }

    /// Renders a complete `SceneFrame` (terminal grid + chrome + popovers + icon atlases +
    /// hardware-scissored overlay layers) and presents it to DirectComposition.
    pub fn render(&mut self, scene: &SceneFrame) -> Result<PresentOutcome, GuiError> {
        let Some(rtv) = self.rtv.clone() else {
            return Ok(PresentOutcome::DeviceLost);
        };

        // Pre-rasterize all terminal + overlay + modal glyphs BEFORE touching D3D11 OM/RS/IA state
        // so Direct2D color Emoji rendering cannot clobber bound RTV/viewport/rasterizer state.
        self.prerasterize_scene_glyphs(scene);

        // Premultiply clear color for DXGI_ALPHA_MODE_PREMULTIPLIED DirectComposition transparency.
        let alpha = scene.clear_color[3].clamp(0.0, 1.0);
        let clear = [
            scene.clear_color[0] * alpha,
            scene.clear_color[1] * alpha,
            scene.clear_color[2] * alpha,
            alpha,
        ];

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.phys_w as f32,
            Height: self.phys_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let full_scissor = self.full_scissor_rect();

        unsafe {
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.ctx.RSSetState(&self.rasterizer_state);
            self.ctx.RSSetViewports(Some(&[viewport]));
            self.ctx.RSSetScissorRects(Some(&[full_scissor]));
            self.ctx.ClearRenderTargetView(&rtv, &clear);
            self.ctx
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
        }

        let term_scale = scene.terminal_viewport_transform.scale;
        let term_pixel_aligned = (term_scale - 1.0).abs() < 0.001;
        let term_metrics = self.font.metrics();
        let glyph_atlas_dim = self.atlas.text_size() as f32;

        // Pass 1, 2, 2.5: Bind hardware terminal scissor when `scene.terminal_clip_rect` is set
        // (skipping terminal passes on zero-area/out-of-bounds clip rects) and restore
        // `full_scissor` before chrome/overlay/modal passes.
        let (draw_terminal, restore_term_scissor) = match scene.terminal_clip_rect {
            Some(clip) => match self.clamp_scissor_rect(clip) {
                Some(scissor) => {
                    unsafe {
                        self.ctx.RSSetScissorRects(Some(&[scissor]));
                    }
                    (true, true)
                }
                None => (false, false),
            },
            None => (true, false),
        };

        if draw_terminal {
            // Pass 1: Terminal background / decoration / procedural box-drawing quads (edge-snapped).
            self.upload_constants(term_metrics, term_scale, glyph_atlas_dim)?;
            self.draw_quads(&scene.bg_quads, true)?;

            // Pass 2: Terminal glyphs (1:1 point-sampled when unscaled, linear-filtered if scaled).
            self.draw_glyphs(&scene.glyphs, term_pixel_aligned, term_scale)?;

            // Pass 2.5: Terminal-clipped overlay quads (non-block cursor & hovered link underlines).
            if !scene.terminal_overlay_quads.is_empty() {
                self.upload_constants(term_metrics, 1.0, glyph_atlas_dim)?;
                self.draw_quads(&scene.terminal_overlay_quads, false)?;
            }

            if restore_term_scissor {
                unsafe {
                    self.ctx.RSSetScissorRects(Some(&[full_scissor]));
                }
            }
        }

        // Pass 3: Chrome / top bar / exit banner / popovers / hollow cursor quads.
        self.upload_constants(term_metrics, 1.0, glyph_atlas_dim)?;
        self.draw_quads(&scene.overlay_quads, false)?;

        // Pass 4: Chrome / top bar / popover / IME preedit glyphs & shaped UI text runs.
        self.draw_glyphs(&scene.overlay_glyphs, true, 1.0)?;
        self.draw_ui_text_runs(&scene.overlay_ui_texts)?;

        // Pass 5: Base overlay icons (64-icon workspace atlas & 16-icon UI atlas).
        self.draw_icons(&scene.overlay_icons)?;

        // Pass 6: Hardware-scissored overlay layers (inline rename, modals, scrollable panels,
        // context menus), skipping zero-area/out-of-bounds clamped scissor rectangles.
        for layer in &scene.overlay_layers {
            if layer.is_empty() {
                continue;
            }
            let scissor = match layer.clip_rect {
                Some(rect) => match self.clamp_scissor_rect(rect) {
                    Some(r) => r,
                    None => continue,
                },
                None => full_scissor,
            };
            unsafe {
                self.ctx.RSSetScissorRects(Some(&[scissor]));
            }
            if !layer.quads.is_empty() {
                self.upload_constants(term_metrics, 1.0, glyph_atlas_dim)?;
                self.draw_quads(&layer.quads, false)?;
            }
            if !layer.glyphs.is_empty() {
                self.draw_glyphs(&layer.glyphs, true, 1.0)?;
            }
            if !layer.ui_texts.is_empty() {
                self.draw_ui_text_runs(&layer.ui_texts)?;
            }
            if !layer.icons.is_empty() {
                self.draw_icons(&layer.icons)?;
            }
            if layer.clip_rect.is_some() {
                unsafe {
                    self.ctx.RSSetScissorRects(Some(&[full_scissor]));
                }
            }
        }

        let hr = unsafe { self.swap_chain.Present(1, DXGI_PRESENT(0)) };
        if hr == DXGI_STATUS_OCCLUDED {
            return Ok(PresentOutcome::Occluded);
        }
        if hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET {
            return Ok(PresentOutcome::DeviceLost);
        }
        if hr == S_OK || hr.is_ok() {
            if self.needs_dcomp_commit {
                unsafe {
                    if let Err(err) = self.dcomp_device.Commit() {
                        tracing::warn!(error = %err, "IDCompositionDevice::Commit failed");
                        return Ok(PresentOutcome::DeviceLost);
                    }
                }
                self.needs_dcomp_commit = false;
            }
            return Ok(PresentOutcome::Presented);
        }

        Err(GuiError::Platform(format!(
            "IDXGISwapChain1::Present failed: {hr:?}"
        )))
    }

    fn upload_constants(
        &self,
        fm: FontMetrics,
        viewport_scale: f32,
        atlas_dim: f32,
    ) -> Result<(), GuiError> {
        let data = FrameConstants {
            screen_atlas: [self.phys_w as f32, self.phys_h as f32, atlas_dim, atlas_dim],
            ct_params: [fm.enhanced_contrast, viewport_scale, 0.0, 0.0],
            gamma_ratios: fm.gamma_ratios,
        };
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(|e| GuiError::Platform(format!("Map constant buffer failed: {e}")))?;
            std::ptr::copy_nonoverlapping(
                &data as *const FrameConstants as *const u8,
                mapped.pData as *mut u8,
                size_of::<FrameConstants>(),
            );
            self.ctx.Unmap(&self.cb, 0);
            let cbs = [Some(self.cb.clone())];
            self.ctx.VSSetConstantBuffers(0, Some(&cbs));
            self.ctx.PSSetConstantBuffers(0, Some(&cbs));
        }
        Ok(())
    }

    fn draw_quads(
        &mut self,
        quads: &[QuadInstance],
        snap_sharp_edges: bool,
    ) -> Result<(), GuiError> {
        if quads.is_empty() {
            return Ok(());
        }

        let scale = self.dpi_scale;
        self.quad_scratch.clear();
        self.quad_scratch.reserve(quads.len());
        for q in quads {
            if q.w <= 0.0 || q.h <= 0.0 {
                continue;
            }
            let (pos, size) = if snap_sharp_edges && q.radius <= 0.001 {
                let (p, s) = snap_quad_edges_px(q.x, q.y, q.w, q.h, scale);
                if s[0] <= 0.0 || s[1] <= 0.0 {
                    continue;
                }
                (p, s)
            } else {
                ([q.x * scale, q.y * scale], [q.w * scale, q.h * scale])
            };
            self.quad_scratch.push(QuadGpuInstance {
                pos,
                size,
                color: q.color,
                radius: q.radius * scale,
            });
        }
        if self.quad_scratch.is_empty() {
            return Ok(());
        }

        if self.quad_scratch.len() > self.quad_cap {
            let new_cap = self.quad_scratch.len().next_power_of_two();
            self.quad_buf = create_dynamic_buffer(
                &self.device,
                new_cap * size_of::<QuadGpuInstance>(),
                D3D11_BIND_VERTEX_BUFFER.0 as u32,
            )?;
            self.quad_cap = new_cap;
        }

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(
                    &self.quad_buf,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut mapped),
                )
                .map_err(|e| GuiError::Platform(format!("Map quad buffer failed: {e}")))?;
            std::ptr::copy_nonoverlapping(
                self.quad_scratch.as_ptr(),
                mapped.pData as *mut QuadGpuInstance,
                self.quad_scratch.len(),
            );
            self.ctx.Unmap(&self.quad_buf, 0);

            let stride = size_of::<QuadGpuInstance>() as u32;
            let offset = 0u32;
            let vb = [Some(self.quad_buf.clone())];
            self.ctx.IASetInputLayout(&self.quad_layout);
            self.ctx
                .IASetVertexBuffers(0, 1, Some(vb.as_ptr()), Some(&stride), Some(&offset));
            self.ctx.VSSetShader(&self.vs_quad, None);
            self.ctx.PSSetShader(&self.ps_quad, None);
            self.ctx
                .OMSetBlendState(&self.premul_blend, None, 0xFFFF_FFFF);
            self.ctx
                .DrawInstanced(4, self.quad_scratch.len() as u32, 0, 0);
        }

        Ok(())
    }

    fn draw_glyphs(
        &mut self,
        glyphs: &[GlyphRequest],
        pixel_aligned_1to1: bool,
        viewport_scale: f32,
    ) -> Result<(), GuiError> {
        if glyphs.is_empty() {
            return Ok(());
        }

        let mut has_term = false;
        let mut has_ui = false;
        for req in glyphs {
            if req.use_ui_font {
                has_ui = true;
            } else {
                has_term = true;
            }
            if has_term && has_ui {
                break;
            }
        }

        if has_term {
            self.draw_glyphs_for_atlas(glyphs, false, pixel_aligned_1to1, viewport_scale)?;
        }
        if has_ui {
            self.draw_glyphs_for_atlas(glyphs, true, pixel_aligned_1to1, viewport_scale)?;
        }
        Ok(())
    }

    fn draw_glyphs_for_atlas(
        &mut self,
        glyphs: &[GlyphRequest],
        use_ui_font: bool,
        pixel_aligned_1to1: bool,
        viewport_scale: f32,
    ) -> Result<(), GuiError> {
        let dpi = self.dpi_scale;
        let metrics = if use_ui_font {
            self.ui_font.metrics()
        } else {
            self.font.metrics()
        };
        let ascent_px = metrics.ascent_px;

        self.ct_glyph_scratch.clear();
        self.ct_linear_glyph_scratch.clear();
        self.mask_glyph_scratch.clear();
        self.color_glyph_scratch.clear();

        // All glyphs were pre-rasterized before OMSetRenderTargets; read-only cache lookups
        // guarantee Direct2D is never invoked while D3D11 pipeline state is bound.
        let atlas = if use_ui_font {
            &self.ui_atlas
        } else {
            &self.atlas
        };
        for req in glyphs {
            if req.use_ui_font != use_ui_font || req.grapheme.is_empty() {
                continue;
            }
            let req_scale = sanitize_req_scale(req.scale);

            match req.kind {
                GlyphKind::ProceduralMask => {
                    let (w_px, h_px) = procedural_mask_dims_px(&metrics, req);
                    let Some(entry) =
                        atlas.get_cached_procedural_mask(req.grapheme[0], w_px, h_px)
                    else {
                        continue;
                    };
                    if entry.w == 0 || entry.h == 0 {
                        continue;
                    }
                    let dst_x = (req.x * dpi).round();
                    let dst_y = (req.y * dpi).round();
                    self.mask_glyph_scratch.push(GlyphGpuInstance {
                        pos: [dst_x, dst_y],
                        size: [entry.w as f32, entry.h as f32],
                        uv_pos: [entry.x as f32, entry.y as f32],
                        uv_size: [entry.w as f32, entry.h as f32],
                        fg_color: req.color,
                    });
                }
                GlyphKind::Ligature => {
                    // Check `fallback_per_cell` BEFORE `entry.w == 0 || entry.h == 0` so
                    // negative-cached ligatures emit individual single-cell glyphs cleanly.
                    match atlas.get_cached_ligature(&req.grapheme, req.bold, req.italic) {
                        Some(entry) if !entry.fallback_per_cell => {
                            if entry.w == 0 || entry.h == 0 {
                                continue;
                            }
                            let is_1to1 = pixel_aligned_1to1 && (req_scale - 1.0).abs() < 0.001;
                            let span_cells = f32::from(req.cell_span.max(1));
                            let (dst_x, dst_y, dst_w, dst_h) = if is_1to1 {
                                let run_w_px = metrics.cell_w_px * span_cells;
                                let dst_w = entry.w as f32;
                                let dst_h = entry.h as f32;
                                let dst_x =
                                    (req.x * dpi).round() + ((run_w_px - dst_w) * 0.5).round();
                                let dst_y =
                                    (req.y * dpi).round() + ascent_px + entry.bearing_y as f32;
                                (dst_x, dst_y, dst_w, dst_h)
                            } else {
                                let run_w_px = metrics.cell_w_px * span_cells * req_scale;
                                let dst_w = entry.w as f32 * req_scale;
                                let dst_h = entry.h as f32 * req_scale;
                                let dst_x = req.x * dpi + (run_w_px - dst_w) * 0.5;
                                let dst_y =
                                    req.y * dpi + (ascent_px + entry.bearing_y as f32) * req_scale;
                                (dst_x, dst_y, dst_w, dst_h)
                            };
                            let inst = GlyphGpuInstance {
                                pos: [dst_x, dst_y],
                                size: [dst_w, dst_h],
                                uv_pos: [entry.x as f32, entry.y as f32],
                                uv_size: [entry.w as f32, entry.h as f32],
                                fg_color: req.color,
                            };
                            if is_1to1 {
                                self.ct_glyph_scratch.push(inst);
                            } else {
                                self.ct_linear_glyph_scratch.push(inst);
                            }
                        }
                        _ => {
                            let is_1to1 = pixel_aligned_1to1 && (req_scale - 1.0).abs() < 0.001;
                            for (i, &ch) in req.grapheme.iter().enumerate() {
                                let Some(single) = atlas.get_cached(&[ch], req.bold, req.italic)
                                else {
                                    continue;
                                };
                                if single.w == 0 || single.h == 0 {
                                    continue;
                                }
                                let cell_x_dip =
                                    req.x + (i as f32) * metrics.cell_w_dip * req_scale;
                                let inst = make_text_glyph_instance(
                                    req,
                                    cell_x_dip,
                                    req_scale,
                                    single,
                                    dpi,
                                    ascent_px,
                                    pixel_aligned_1to1,
                                );
                                if single.is_color {
                                    self.color_glyph_scratch.push(inst);
                                } else if is_1to1 {
                                    self.ct_glyph_scratch.push(inst);
                                } else {
                                    self.ct_linear_glyph_scratch.push(inst);
                                }
                            }
                        }
                    }
                }
                GlyphKind::NerdSymbol => {
                    if let Some(target_h_px) = resolve_target_height_px(req.target_height_pt, dpi) {
                        let Some(entry) = atlas.get_cached_at_height(
                            &req.grapheme,
                            req.bold,
                            req.italic,
                            target_h_px,
                        ) else {
                            continue;
                        };
                        if entry.w == 0 || entry.h == 0 {
                            continue;
                        }
                        let glyph_ascent_px = if entry.height_ascent_px > 0.0 {
                            entry.height_ascent_px
                        } else {
                            ascent_px
                        };
                        let inst = make_text_glyph_instance(
                            req,
                            req.x,
                            1.0,
                            entry,
                            dpi,
                            glyph_ascent_px,
                            true,
                        );
                        if entry.is_color {
                            self.color_glyph_scratch.push(inst);
                        } else {
                            self.ct_glyph_scratch.push(inst);
                        }
                        continue;
                    }
                    let Some(entry) = atlas.get_cached(&req.grapheme, req.bold, req.italic) else {
                        continue;
                    };
                    if entry.w == 0 || entry.h == 0 {
                        continue;
                    }
                    let max_w = (metrics.cell_w_px
                        * f32::from(req.draw_constraint_cells.max(1))
                        * req_scale)
                        .max(1.0);
                    let max_h = (metrics.cell_h_px * req_scale).max(1.0);
                    let raw_w = entry.w as f32 * req_scale;
                    let raw_h = entry.h as f32 * req_scale;
                    let fit = (max_w / raw_w).min(max_h / raw_h).min(1.0);
                    let needs_linear = (fit - 1.0).abs() > 0.001;
                    let dst_w = raw_w * fit;
                    let dst_h = raw_h * fit;
                    let is_1to1 =
                        pixel_aligned_1to1 && (req_scale - 1.0).abs() < 0.001 && !needs_linear;
                    let (dst_x, dst_y) = if is_1to1 {
                        (
                            (req.x * dpi).round() + ((max_w - dst_w) * 0.5).round(),
                            (req.y * dpi).round() + ((max_h - dst_h) * 0.5).round(),
                        )
                    } else {
                        (
                            (req.x * dpi).round() + (max_w - dst_w) * 0.5,
                            (req.y * dpi).round() + (max_h - dst_h) * 0.5,
                        )
                    };
                    let inst = GlyphGpuInstance {
                        pos: [dst_x, dst_y],
                        size: [dst_w, dst_h],
                        uv_pos: [entry.x as f32, entry.y as f32],
                        uv_size: [entry.w as f32, entry.h as f32],
                        fg_color: req.color,
                    };
                    if entry.is_color {
                        self.color_glyph_scratch.push(inst);
                    } else if is_1to1 {
                        self.ct_glyph_scratch.push(inst);
                    } else {
                        self.ct_linear_glyph_scratch.push(inst);
                    }
                }
                GlyphKind::Text => {
                    if let Some(target_h_px) = resolve_target_height_px(req.target_height_pt, dpi) {
                        let Some(entry) = atlas.get_cached_at_height(
                            &req.grapheme,
                            req.bold,
                            req.italic,
                            target_h_px,
                        ) else {
                            continue;
                        };
                        if entry.w == 0 || entry.h == 0 {
                            continue;
                        }
                        let glyph_ascent_px = if entry.height_ascent_px > 0.0 {
                            entry.height_ascent_px
                        } else {
                            ascent_px
                        };
                        // Height-targeted glyphs (e.g. full-height far-right workspace banner)
                        // are rasterized at exact physical height and drawn 1:1 with point sampling.
                        let inst = make_text_glyph_instance(
                            req,
                            req.x,
                            1.0,
                            entry,
                            dpi,
                            glyph_ascent_px,
                            true,
                        );
                        if entry.is_color {
                            self.color_glyph_scratch.push(inst);
                        } else {
                            self.ct_glyph_scratch.push(inst);
                        }
                        continue;
                    }
                    let Some(entry) = atlas.get_cached(&req.grapheme, req.bold, req.italic) else {
                        continue;
                    };
                    if entry.w == 0 || entry.h == 0 {
                        continue;
                    }
                    let is_1to1 = pixel_aligned_1to1 && (req_scale - 1.0).abs() < 0.001;
                    let inst = make_text_glyph_instance(
                        req,
                        req.x,
                        req_scale,
                        entry,
                        dpi,
                        ascent_px,
                        pixel_aligned_1to1,
                    );
                    if entry.is_color {
                        self.color_glyph_scratch.push(inst);
                    } else if is_1to1 {
                        self.ct_glyph_scratch.push(inst);
                    } else {
                        self.ct_linear_glyph_scratch.push(inst);
                    }
                }
            }
        }

        if self.ct_glyph_scratch.is_empty()
            && self.ct_linear_glyph_scratch.is_empty()
            && self.mask_glyph_scratch.is_empty()
            && self.color_glyph_scratch.is_empty()
        {
            return Ok(());
        }

        let (text_size, text_srv, color_size, color_srv) = {
            let atlas = if use_ui_font {
                &self.ui_atlas
            } else {
                &self.atlas
            };
            (
                atlas.text_size() as f32,
                atlas.text_srv().clone(),
                atlas.color_size() as f32,
                atlas.color_srv().cloned(),
            )
        };

        unsafe {
            self.ctx.IASetInputLayout(&self.glyph_layout);
            self.ctx.VSSetShader(&self.vs_glyph, None);
        }

        // Batches 1, 1b & 2: ClearType subpixel text (1:1 point + scaled linear) + procedural AA masks.
        if !self.ct_glyph_scratch.is_empty()
            || !self.ct_linear_glyph_scratch.is_empty()
            || !self.mask_glyph_scratch.is_empty()
        {
            self.upload_constants(metrics, viewport_scale, text_size)?;
            let text_srvs = [Some(text_srv)];
            unsafe {
                self.ctx.PSSetShaderResources(0, Some(&text_srvs));
            }

            // Batch 1: Crisp 1:1 dual-source ClearType subpixel text (point-sampled).
            if !self.ct_glyph_scratch.is_empty() {
                let count = self.ct_glyph_scratch.len();
                self.upload_glyph_instances_from_ct()?;
                let samplers = [Some(self.point_sampler.clone())];
                unsafe {
                    self.ctx.PSSetSamplers(0, Some(&samplers));
                    self.ctx.PSSetShader(&self.ps_glyph_cleartype, None);
                    self.ctx
                        .OMSetBlendState(&self.cleartype_blend, None, 0xFFFF_FFFF);
                    self.ctx.DrawInstanced(4, count as u32, 0, 0);
                }
            }

            // Batch 1b: Scaled ClearType text & downscaled Nerd Font symbols (linear-filtered).
            if !self.ct_linear_glyph_scratch.is_empty() {
                let count = self.ct_linear_glyph_scratch.len();
                self.upload_glyph_instances_from_ct_linear()?;
                let samplers = [Some(self.linear_sampler.clone())];
                unsafe {
                    self.ctx.PSSetSamplers(0, Some(&samplers));
                    self.ctx.PSSetShader(&self.ps_glyph_cleartype, None);
                    self.ctx
                        .OMSetBlendState(&self.cleartype_blend, None, 0xFFFF_FFFF);
                    self.ctx.DrawInstanced(4, count as u32, 0, 0);
                }
            }

            // Batch 2: Procedural AA monochrome masks (1:1 point-sampled + premultiplied alpha).
            if !self.mask_glyph_scratch.is_empty() {
                let count = self.mask_glyph_scratch.len();
                self.upload_glyph_instances_from_mask()?;
                let samplers = [Some(self.point_sampler.clone())];
                unsafe {
                    self.ctx.PSSetSamplers(0, Some(&samplers));
                    self.ctx.PSSetShader(&self.ps_glyph_alpha, None);
                    self.ctx
                        .OMSetBlendState(&self.premul_blend, None, 0xFFFF_FFFF);
                    self.ctx.DrawInstanced(4, count as u32, 0, 0);
                }
            }
        }

        // Batch 3: Direct2D premultiplied RGBA color Emoji from lazy color_atlas.
        if !self.color_glyph_scratch.is_empty()
            && let Some(color_srv) = color_srv
        {
            let count = self.color_glyph_scratch.len();
            self.upload_constants(metrics, viewport_scale, color_size)?;
            self.upload_glyph_instances_from_color()?;
            let color_srvs = [Some(color_srv)];
            // Explicitly re-bind linear_sampler so scaled Emoji never inherit point_sampler
            // from the procedural mask batch.
            let samplers = [Some(self.linear_sampler.clone())];
            unsafe {
                self.ctx.PSSetShaderResources(0, Some(&color_srvs));
                self.ctx.PSSetSamplers(0, Some(&samplers));
                self.ctx.PSSetShader(&self.ps_glyph_color, None);
                self.ctx
                    .OMSetBlendState(&self.premul_blend, None, 0xFFFF_FFFF);
                self.ctx.DrawInstanced(4, count as u32, 0, 0);
            }
        }

        // Unbind SRV cleanly so Direct2D can write to color_atlas on future frames without hazard.
        let null_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
        unsafe {
            self.ctx.PSSetShaderResources(0, Some(&null_srv));
        }

        Ok(())
    }

    fn draw_ui_text_runs(&mut self, runs: &[UiTextRun]) -> Result<(), GuiError> {
        if runs.is_empty() {
            return Ok(());
        }
        let dpi = self.dpi_scale;
        let metrics = self.ui_font.metrics();

        self.ct_glyph_scratch.clear();
        self.color_glyph_scratch.clear();

        for run in runs {
            if run.text.is_empty() || !run.max_w.is_finite() || run.max_w <= 0.5 {
                continue;
            }
            let run_x_px = (run.x * dpi).round();
            let scroll_px = if run.scroll_x.is_finite() {
                (run.scroll_x * dpi).round()
            } else {
                0.0
            };
            let clip_left_px = run_x_px;
            let clip_right_px = ((run.x + run.max_w) * dpi).round();
            if clip_right_px <= clip_left_px {
                continue;
            }
            let scroll_zero = !run.scroll_x.is_finite() || run.scroll_x.abs() < 0.01;
            let Some(line) = self.ui_atlas.get_cached_ui_line(
                &self.ui_font,
                &run.text,
                run.bold,
                run.scale,
                run.max_w,
                run.ellipsis && scroll_zero,
            ) else {
                continue;
            };
            if line.glyphs.is_empty() {
                continue;
            }

            let line_h_px = (run.line_h * dpi).max(line.ascent_px + line.descent_px);
            let half_leading = (line_h_px - (line.ascent_px + line.descent_px)).max(0.0) * 0.5;
            let baseline_y_px = (run.y * dpi + line.ascent_px + half_leading).round();

            for sg in &line.glyphs {
                let Some(entry) = self
                    .ui_atlas
                    .get_cached_ui_glyph(sg.face_id, sg.glyph_id, line.em_q)
                else {
                    continue;
                };
                if entry.w == 0 || entry.h == 0 {
                    continue;
                }
                let gw = entry.w as f32;
                let gh = entry.h as f32;

                let (draw_x, draw_y, draw_w, draw_h) = if entry.is_color {
                    let fit = (line_h_px / gh).min(1.0);
                    let w = gw * fit;
                    let h = gh * fit;
                    let x = run_x_px - scroll_px + (sg.pos_x_dip * dpi).round();
                    let y = (run.y * dpi + (line_h_px - h) * 0.5).round();
                    (x, y, w, h)
                } else {
                    let x =
                        run_x_px - scroll_px + (sg.pos_x_dip * dpi).round() + entry.bearing_x as f32;
                    let y = baseline_y_px + entry.bearing_y as f32 - (sg.pos_y_dip * dpi).round();
                    (x, y, gw, gh)
                };

                let vis_left = draw_x.max(clip_left_px);
                let vis_right = (draw_x + draw_w).min(clip_right_px);
                if vis_right <= vis_left {
                    continue;
                }
                let mut uv_x = entry.x as f32;
                let mut uv_w = gw;
                if vis_left > draw_x || vis_right < draw_x + draw_w {
                    let inv_w = 1.0 / draw_w.max(1.0);
                    let t0 = (vis_left - draw_x) * inv_w;
                    let t1 = (vis_right - draw_x) * inv_w;
                    uv_x = entry.x as f32 + gw * t0;
                    uv_w = gw * (t1 - t0);
                }

                let inst = GlyphGpuInstance {
                    pos: [vis_left, draw_y],
                    size: [vis_right - vis_left, draw_h],
                    uv_pos: [uv_x, entry.y as f32],
                    uv_size: [uv_w, gh],
                    fg_color: run.color,
                };
                if entry.is_color {
                    self.color_glyph_scratch.push(inst);
                } else {
                    self.ct_glyph_scratch.push(inst);
                }
            }
        }

        if self.ct_glyph_scratch.is_empty() && self.color_glyph_scratch.is_empty() {
            return Ok(());
        }

        let (text_size, text_srv, color_size, color_srv) = (
            self.ui_atlas.text_size() as f32,
            self.ui_atlas.text_srv().clone(),
            self.ui_atlas.color_size() as f32,
            self.ui_atlas.color_srv().cloned(),
        );

        unsafe {
            self.ctx.IASetInputLayout(&self.glyph_layout);
            self.ctx.VSSetShader(&self.vs_glyph, None);
        }

        if !self.ct_glyph_scratch.is_empty() {
            let count = self.ct_glyph_scratch.len();
            self.upload_constants(metrics, 1.0, text_size)?;
            self.upload_glyph_instances_from_ct()?;
            let text_srvs = [Some(text_srv)];
            let samplers = [Some(self.point_sampler.clone())];
            unsafe {
                self.ctx.PSSetShaderResources(0, Some(&text_srvs));
                self.ctx.PSSetSamplers(0, Some(&samplers));
                self.ctx.PSSetShader(&self.ps_glyph_cleartype, None);
                self.ctx
                    .OMSetBlendState(&self.cleartype_blend, None, 0xFFFF_FFFF);
                self.ctx.DrawInstanced(4, count as u32, 0, 0);
            }
        }

        if !self.color_glyph_scratch.is_empty()
            && let Some(color_srv) = color_srv
        {
            let count = self.color_glyph_scratch.len();
            self.upload_constants(metrics, 1.0, color_size)?;
            self.upload_glyph_instances_from_color()?;
            let color_srvs = [Some(color_srv)];
            let samplers = [Some(self.linear_sampler.clone())];
            unsafe {
                self.ctx.PSSetShaderResources(0, Some(&color_srvs));
                self.ctx.PSSetSamplers(0, Some(&samplers));
                self.ctx.PSSetShader(&self.ps_glyph_color, None);
                self.ctx
                    .OMSetBlendState(&self.premul_blend, None, 0xFFFF_FFFF);
                self.ctx.DrawInstanced(4, count as u32, 0, 0);
            }
        }

        let null_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
        unsafe {
            self.ctx.PSSetShaderResources(0, Some(&null_srv));
        }
        Ok(())
    }

    fn draw_icons(&mut self, icons: &[IconInstance]) -> Result<(), GuiError> {
        if icons.is_empty() {
            return Ok(());
        }

        let mut idx = 0;
        while idx < icons.len() {
            let kind = icons[idx].atlas;
            let start = idx;
            while idx < icons.len() && icons[idx].atlas == kind {
                idx += 1;
            }
            self.draw_icon_batch(&icons[start..idx], kind)?;
        }

        Ok(())
    }

    fn draw_icon_batch(
        &mut self,
        icons: &[IconInstance],
        kind: IconAtlasKind,
    ) -> Result<(), GuiError> {
        let dpi = self.dpi_scale;
        let (atlas_dim, tile_px) = match kind {
            IconAtlasKind::Workspace => (ICON_ATLAS_DIM as f32, ICON_TILE_PX as f32),
            IconAtlasKind::Ui => (UI_ICON_ATLAS_DIM as f32, UI_ICON_TILE_PX as f32),
            IconAtlasKind::Status => (STATUS_ICON_ATLAS_DIM as f32, STATUS_ICON_TILE_PX as f32),
        };

        self.color_glyph_scratch.clear();
        self.color_glyph_scratch.reserve(icons.len());

        for icon in icons {
            if icon.w <= 0.0 || icon.h <= 0.0 {
                continue;
            }
            let (ux, uy) = match kind {
                IconAtlasKind::Workspace => workspace_icon_uv_px(icon.icon_index),
                IconAtlasKind::Ui => ui_icon_uv_px(icon.icon_index),
                IconAtlasKind::Status => status_icon_uv_px(icon.icon_index),
            };
            self.color_glyph_scratch.push(GlyphGpuInstance {
                pos: [icon.x * dpi, icon.y * dpi],
                size: [icon.w * dpi, icon.h * dpi],
                uv_pos: [ux, uy],
                uv_size: [tile_px, tile_px],
                fg_color: [1.0, 1.0, 1.0, icon.alpha.clamp(0.0, 1.0)],
            });
        }

        if self.color_glyph_scratch.is_empty() {
            return Ok(());
        }

        let count = self.color_glyph_scratch.len();
        self.upload_constants(self.font.metrics(), 1.0, atlas_dim)?;
        self.upload_glyph_instances_from_color()?;

        let srv = match kind {
            IconAtlasKind::Workspace => self.icon_srv.clone(),
            IconAtlasKind::Ui => self.ui_icon_srv.clone(),
            IconAtlasKind::Status => self.status_icon_srv.clone(),
        };
        let srvs = [Some(srv)];
        let samplers = [Some(self.linear_sampler.clone())];

        unsafe {
            self.ctx.PSSetShaderResources(0, Some(&srvs));
            self.ctx.PSSetSamplers(0, Some(&samplers));
            self.ctx.IASetInputLayout(&self.glyph_layout);
            self.ctx.VSSetShader(&self.vs_glyph, None);
            self.ctx.PSSetShader(&self.ps_glyph_color, None);
            self.ctx
                .OMSetBlendState(&self.premul_blend, None, 0xFFFF_FFFF);
            self.ctx.DrawInstanced(4, count as u32, 0, 0);

            let null_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
            self.ctx.PSSetShaderResources(0, Some(&null_srv));
        }

        Ok(())
    }

    fn ensure_glyph_buf_capacity(&mut self, needed: usize) -> Result<(), GuiError> {
        if needed > self.glyph_cap {
            let new_cap = needed.next_power_of_two();
            self.glyph_buf = create_dynamic_buffer(
                &self.device,
                new_cap * size_of::<GlyphGpuInstance>(),
                D3D11_BIND_VERTEX_BUFFER.0 as u32,
            )?;
            self.glyph_cap = new_cap;
        }
        Ok(())
    }

    fn upload_glyph_instances_from_ct(&mut self) -> Result<(), GuiError> {
        let len = self.ct_glyph_scratch.len();
        self.ensure_glyph_buf_capacity(len)?;
        upload_glyph_slice(&self.ctx, &self.glyph_buf, &self.ct_glyph_scratch)
    }

    fn upload_glyph_instances_from_ct_linear(&mut self) -> Result<(), GuiError> {
        let len = self.ct_linear_glyph_scratch.len();
        self.ensure_glyph_buf_capacity(len)?;
        upload_glyph_slice(&self.ctx, &self.glyph_buf, &self.ct_linear_glyph_scratch)
    }

    fn upload_glyph_instances_from_mask(&mut self) -> Result<(), GuiError> {
        let len = self.mask_glyph_scratch.len();
        self.ensure_glyph_buf_capacity(len)?;
        upload_glyph_slice(&self.ctx, &self.glyph_buf, &self.mask_glyph_scratch)
    }

    fn upload_glyph_instances_from_color(&mut self) -> Result<(), GuiError> {
        let len = self.color_glyph_scratch.len();
        self.ensure_glyph_buf_capacity(len)?;
        upload_glyph_slice(&self.ctx, &self.glyph_buf, &self.color_glyph_scratch)
    }
}

/// Quantizes logical quad edges independently in physical pixels so adjacent sharp rectangles
/// (`bg_quads` with `radius <= 0.001`) share identical integer boundaries at fractional DPI.
pub fn snap_quad_edges_px(x: f32, y: f32, w: f32, h: f32, scale: f32) -> ([f32; 2], [f32; 2]) {
    let x0 = (x * scale).round();
    let y0 = (y * scale).round();
    let x1 = ((x + w) * scale).round();
    let y1 = ((y + h) * scale).round();
    ([x0, y0], [(x1 - x0).max(0.0), (y1 - y0).max(0.0)])
}

#[inline]
fn sanitize_req_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.05 {
        scale
    } else {
        1.0
    }
}

#[inline]
fn resolve_target_height_px(target_height_pt: Option<f32>, dpi_scale: f32) -> Option<u32> {
    let th_pt = target_height_pt?;
    if !th_pt.is_finite() || th_pt <= 0.0 {
        return None;
    }
    Some((th_pt * dpi_scale).round().clamp(1.0, 256.0) as u32)
}

#[inline]
fn procedural_mask_dims_px(metrics: &FontMetrics, req: &GlyphRequest) -> (u32, u32) {
    let scale = sanitize_req_scale(req.scale);
    let w_px = (metrics.cell_w_px * f32::from(req.cell_span.max(1)) * scale)
        .round()
        .max(1.0) as u32;
    let h_px = (metrics.cell_h_px * scale).round().max(1.0) as u32;
    (w_px, h_px)
}

fn make_text_glyph_instance(
    req: &GlyphRequest,
    x_dip: f32,
    req_scale: f32,
    entry: AtlasEntry,
    dpi: f32,
    ascent_px: f32,
    pixel_aligned_1to1: bool,
) -> GlyphGpuInstance {
    let is_1to1 = pixel_aligned_1to1 && (req_scale - 1.0).abs() < 0.001;
    let (dst_x, dst_y, dst_w, dst_h) = if is_1to1 {
        (
            (x_dip * dpi).round() + entry.bearing_x as f32,
            (req.y * dpi).round() + ascent_px + entry.bearing_y as f32,
            entry.w as f32,
            entry.h as f32,
        )
    } else {
        (
            x_dip * dpi + entry.bearing_x as f32 * req_scale,
            req.y * dpi + (ascent_px + entry.bearing_y as f32) * req_scale,
            entry.w as f32 * req_scale,
            entry.h as f32 * req_scale,
        )
    };
    GlyphGpuInstance {
        pos: [dst_x, dst_y],
        size: [dst_w, dst_h],
        uv_pos: [entry.x as f32, entry.y as f32],
        uv_size: [entry.w as f32, entry.h as f32],
        fg_color: req.color,
    }
}

fn upload_glyph_slice(
    ctx: &ID3D11DeviceContext,
    buf: &ID3D11Buffer,
    instances: &[GlyphGpuInstance],
) -> Result<(), GuiError> {
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(buf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
            .map_err(|e| GuiError::Platform(format!("Map glyph buffer failed: {e}")))?;
        std::ptr::copy_nonoverlapping(
            instances.as_ptr(),
            mapped.pData as *mut GlyphGpuInstance,
            instances.len(),
        );
        ctx.Unmap(buf, 0);

        let stride = size_of::<GlyphGpuInstance>() as u32;
        let offset = 0u32;
        let vb = [Some(buf.clone())];
        ctx.IASetVertexBuffers(0, 1, Some(vb.as_ptr()), Some(&stride), Some(&offset));
    }
    Ok(())
}

fn create_d3d11_device(
    driver: D3D_DRIVER_TYPE,
) -> Result<(ID3D11Device, ID3D11DeviceContext), GuiError> {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let mut device: Option<ID3D11Device> = None;
    let mut ctx: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )
        .map_err(|e| GuiError::Platform(format!("D3D11CreateDevice failed: {e}")))?;
    }
    let device = device.ok_or_else(|| {
        GuiError::Platform("D3D11CreateDevice returned null device".to_string())
    })?;
    let ctx = ctx.ok_or_else(|| {
        GuiError::Platform("D3D11CreateDevice returned null context".to_string())
    })?;
    Ok((device, ctx))
}

fn create_icon_atlas(
    device: &ID3D11Device,
    dim: u32,
    bytes: &[u8],
    label: &str,
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), GuiError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: dim,
        Height: dim,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init_data = D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr() as *const c_void,
        SysMemPitch: dim * 4,
        SysMemSlicePitch: 0,
    };

    let mut tex_opt: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, Some(&init_data), Some(&mut tex_opt))
            .map_err(|e| {
                GuiError::Platform(format!("CreateTexture2D {label} icon atlas failed: {e}"))
            })?;
    }
    let texture = tex_opt.ok_or_else(|| {
        GuiError::Platform(format!("CreateTexture2D {label} icon atlas returned null"))
    })?;

    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    unsafe {
        device
            .CreateShaderResourceView(&texture, None, Some(&mut srv_opt))
            .map_err(|e| {
                GuiError::Platform(format!(
                    "CreateShaderResourceView {label} icon atlas failed: {e}"
                ))
            })?;
    }
    let srv = srv_opt.ok_or_else(|| {
        GuiError::Platform(format!(
            "CreateShaderResourceView {label} icon atlas returned null"
        ))
    })?;

    Ok((texture, srv))
}

fn create_backbuffer_rtv(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain1,
) -> Result<ID3D11RenderTargetView, GuiError> {
    let backbuffer: ID3D11Texture2D = unsafe {
        swap_chain
            .GetBuffer(0)
            .map_err(|e| GuiError::Platform(format!("IDXGISwapChain1::GetBuffer failed: {e}")))?
    };
    let mut rtv: Option<ID3D11RenderTargetView> = None;
    unsafe {
        device
            .CreateRenderTargetView(&backbuffer, None, Some(&mut rtv))
            .map_err(|e| GuiError::Platform(format!("CreateRenderTargetView failed: {e}")))?;
    }
    rtv.ok_or_else(|| GuiError::Platform("CreateRenderTargetView returned null".to_string()))
}

fn compile_shader(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, GuiError> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let res = unsafe {
        D3DCompile(
            source.as_ptr() as *const c_void,
            source.len(),
            s!("shaders.hlsl"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(err) = res {
        let msg = errors
            .map(|blob| unsafe {
                let slice = std::slice::from_raw_parts(
                    blob.GetBufferPointer() as *const u8,
                    blob.GetBufferSize(),
                );
                String::from_utf8_lossy(slice).into_owned()
            })
            .unwrap_or_default();
        return Err(GuiError::Platform(format!(
            "D3DCompile failed: {err} {msg}"
        )));
    }
    code.ok_or_else(|| GuiError::Platform("D3DCompile returned null bytecode".to_string()))
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    }
}

fn create_vertex_shader(
    device: &ID3D11Device,
    blob: &ID3DBlob,
) -> Result<ID3D11VertexShader, GuiError> {
    let mut shader: Option<ID3D11VertexShader> = None;
    unsafe {
        device
            .CreateVertexShader(blob_bytes(blob), None, Some(&mut shader))
            .map_err(|e| GuiError::Platform(format!("CreateVertexShader failed: {e}")))?;
    }
    shader.ok_or_else(|| GuiError::Platform("CreateVertexShader returned null".to_string()))
}

fn create_pixel_shader(
    device: &ID3D11Device,
    blob: &ID3DBlob,
) -> Result<ID3D11PixelShader, GuiError> {
    let mut shader: Option<ID3D11PixelShader> = None;
    unsafe {
        device
            .CreatePixelShader(blob_bytes(blob), None, Some(&mut shader))
            .map_err(|e| GuiError::Platform(format!("CreatePixelShader failed: {e}")))?;
    }
    shader.ok_or_else(|| GuiError::Platform("CreatePixelShader returned null".to_string()))
}

fn create_input_layout(
    device: &ID3D11Device,
    elements: &[D3D11_INPUT_ELEMENT_DESC],
    vs_blob: &ID3DBlob,
) -> Result<ID3D11InputLayout, GuiError> {
    let mut layout: Option<ID3D11InputLayout> = None;
    unsafe {
        device
            .CreateInputLayout(elements, blob_bytes(vs_blob), Some(&mut layout))
            .map_err(|e| GuiError::Platform(format!("CreateInputLayout failed: {e}")))?;
    }
    layout.ok_or_else(|| GuiError::Platform("CreateInputLayout returned null".to_string()))
}

fn create_blend_state(
    device: &ID3D11Device,
    rt_blend: D3D11_RENDER_TARGET_BLEND_DESC,
) -> Result<ID3D11BlendState, GuiError> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0] = rt_blend;
    let mut state: Option<ID3D11BlendState> = None;
    unsafe {
        device
            .CreateBlendState(&desc, Some(&mut state))
            .map_err(|e| GuiError::Platform(format!("CreateBlendState failed: {e}")))?;
    }
    state.ok_or_else(|| GuiError::Platform("CreateBlendState returned null".to_string()))
}

fn create_rasterizer_state(device: &ID3D11Device) -> Result<ID3D11RasterizerState, GuiError> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: BOOL(0),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: BOOL(0),
        ScissorEnable: BOOL(1),
        MultisampleEnable: BOOL(0),
        AntialiasedLineEnable: BOOL(0),
    };
    let mut state: Option<ID3D11RasterizerState> = None;
    unsafe {
        device
            .CreateRasterizerState(&desc, Some(&mut state))
            .map_err(|e| GuiError::Platform(format!("CreateRasterizerState failed: {e}")))?;
    }
    state.ok_or_else(|| GuiError::Platform("CreateRasterizerState returned null".to_string()))
}

fn create_sampler(
    device: &ID3D11Device,
    filter: windows::Win32::Graphics::Direct3D11::D3D11_FILTER,
) -> Result<ID3D11SamplerState, GuiError> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: 0.0,
    };
    let mut sampler: Option<ID3D11SamplerState> = None;
    unsafe {
        device
            .CreateSamplerState(&desc, Some(&mut sampler))
            .map_err(|e| GuiError::Platform(format!("CreateSamplerState failed: {e}")))?;
    }
    sampler.ok_or_else(|| GuiError::Platform("CreateSamplerState returned null".to_string()))
}

fn create_dynamic_buffer(
    device: &ID3D11Device,
    byte_width: usize,
    bind_flags: u32,
) -> Result<ID3D11Buffer, GuiError> {
    let aligned = byte_width.max(16).div_ceil(16) * 16;
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: aligned as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: bind_flags,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buf: Option<ID3D11Buffer> = None;
    unsafe {
        device
            .CreateBuffer(&desc, None, Some(&mut buf))
            .map_err(|e| GuiError::Platform(format!("CreateBuffer failed: {e}")))?;
    }
    buf.ok_or_else(|| GuiError::Platform("CreateBuffer returned null".to_string()))
}

#[cfg(test)]
mod tests {
    use super::snap_quad_edges_px;

    #[test]
    fn test_snap_quad_edges_px_fractional_dpi() {
        // 125% DPI: x0_px = 31, w_px = 13 -> logical 24.8 + 10.4 has 1-ULP f32 drift vs 35.2,
        // yet independent edge snapping matches x1 == next_x0 == 44.0 identically.
        let s = 1.25_f32;
        let (p0, sz0) = snap_quad_edges_px(31.0 / s, 53.0 / s, 13.0 / s, 21.0 / s, s);
        let (p1, sz1) = snap_quad_edges_px(44.0 / s, 53.0 / s, 13.0 / s, 21.0 / s, s);
        assert_eq!(p0, [31.0, 53.0]);
        assert_eq!(sz0, [13.0, 21.0]);
        assert_eq!(p1, [44.0, 53.0]);
        assert_eq!(sz1, [13.0, 21.0]);
        assert_eq!(p0[0] + sz0[0], p1[0]);

        // 175% DPI: 80 adjacent 19px columns stay completely seam-free.
        let s175 = 1.75_f32;
        for col in 0..80u32 {
            let x0 = (7.0 + col as f32 * 19.0) / s175;
            let x1 = (7.0 + (col + 1) as f32 * 19.0) / s175;
            let (pa, sza) = snap_quad_edges_px(x0, 74.0 / s175, 19.0 / s175, 34.0 / s175, s175);
            let (pb, _) = snap_quad_edges_px(x1, 74.0 / s175, 19.0 / s175, 34.0 / s175, s175);
            assert_eq!(pa[0] + sza[0], pb[0]);
            assert_eq!(sza, [19.0, 34.0]);
        }
    }
}
