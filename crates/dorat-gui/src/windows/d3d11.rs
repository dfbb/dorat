//! Direct3D 11 + DirectComposition GPU renderer with dual-source ClearType HLSL shaders,
//! premultiplied alpha color Emoji blending, rounded-rect chrome quads, and dynamic 1:1 / scaled
//! viewport sampling.

use std::ffi::c_void;
use std::mem::size_of;

use dorat_client::{GlyphRequest, QuadInstance, SceneFrame};
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_VERTEX_BUFFER, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_INV_SRC1_ALPHA, D3D11_BLEND_INV_SRC1_COLOR,
    D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC1_COLOR, D3D11_BUFFER_DESC,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_INPUT_ELEMENT_DESC,
    D3D11_INPUT_PER_INSTANCE_DATA, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT, D3D11CreateDevice,
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout,
    ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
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
    CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
};
use windows::core::{BOOL, Interface, PCSTR, s};

use crate::GuiError;
use crate::win_chrome::SHADERS_HLSL;
use crate::windows::font::{DWriteFontContext, FontMetrics, GlyphAtlas};

const INITIAL_INSTANCE_CAPACITY: usize = 4096;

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
    rtv: Option<ID3D11RenderTargetView>,

    vs_quad: ID3D11VertexShader,
    ps_quad: ID3D11PixelShader,
    quad_layout: ID3D11InputLayout,

    vs_glyph: ID3D11VertexShader,
    ps_glyph_cleartype: ID3D11PixelShader,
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

    phys_w: u32,
    phys_h: u32,
    dpi_scale: f32,

    // Reusable per-frame CPU staging buffers (avoid per-frame heap churn).
    quad_scratch: Vec<QuadGpuInstance>,
    ct_glyph_scratch: Vec<GlyphGpuInstance>,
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
            dcomp_device
                .Commit()
                .map_err(|e| GuiError::Platform(format!("IDCompositionDevice::Commit failed: {e}")))?;
        }

        let rtv = create_backbuffer_rtv(&device, &swap_chain)?;

        // Compile HLSL entrypoints.
        let vs_quad_blob = compile_shader(SHADERS_HLSL, s!("vs_quad"), s!("vs_4_0"))?;
        let ps_quad_blob = compile_shader(SHADERS_HLSL, s!("ps_quad"), s!("ps_4_0"))?;
        let vs_glyph_blob = compile_shader(SHADERS_HLSL, s!("vs_glyph"), s!("vs_4_0"))?;
        let ps_ct_blob = compile_shader(SHADERS_HLSL, s!("ps_glyph_cleartype"), s!("ps_4_0"))?;
        let ps_color_blob = compile_shader(SHADERS_HLSL, s!("ps_glyph_color"), s!("ps_4_0"))?;

        let vs_quad = create_vertex_shader(&device, &vs_quad_blob)?;
        let ps_quad = create_pixel_shader(&device, &ps_quad_blob)?;
        let vs_glyph = create_vertex_shader(&device, &vs_glyph_blob)?;
        let ps_glyph_cleartype = create_pixel_shader(&device, &ps_ct_blob)?;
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
        let atlas = GlyphAtlas::new(device.clone(), ctx.clone(), &font)?;

        Ok(Self {
            device,
            ctx,
            swap_chain,
            dcomp_device,
            _dcomp_target: dcomp_target,
            _dcomp_visual: dcomp_visual,
            rtv: Some(rtv),
            vs_quad,
            ps_quad,
            quad_layout,
            vs_glyph,
            ps_glyph_cleartype,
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
            phys_w,
            phys_h,
            dpi_scale,
            quad_scratch: Vec::with_capacity(512),
            ct_glyph_scratch: Vec::with_capacity(1024),
            color_glyph_scratch: Vec::with_capacity(64),
        })
    }

    pub fn font_metrics(&self) -> FontMetrics {
        self.font.metrics()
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
        self.dpi_scale = new_font.metrics().dpi_scale;
        self.font = new_font;
        self.atlas.clear(&self.font);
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
        unsafe {
            let _ = self.dcomp_device.Commit();
        }
        Ok(())
    }

    /// Renders a complete `SceneFrame` (terminal grid + chrome + popovers) and presents it.
    ///
    /// Pass `sync_interval = 0` during live modal resize drags so resizing stays tear-free without
    /// blocking the Win32 modal resize loop, and `1` for normal event-driven frames.
    pub fn render(&mut self, scene: &SceneFrame, sync_interval: u32) -> Result<(), GuiError> {
        let Some(rtv) = self.rtv.clone() else {
            return Ok(());
        };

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

        unsafe {
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.ctx.RSSetState(&self.rasterizer_state);
            self.ctx.RSSetViewports(Some(&[viewport]));
            self.ctx.ClearRenderTargetView(&rtv, &clear);
            self.ctx
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
        }

        let term_scale = scene.terminal_viewport_transform.scale;
        let term_pixel_aligned = (term_scale - 1.0).abs() < 0.001;

        // Pass 1: Terminal background / decoration / procedural box-drawing quads.
        self.upload_constants(term_scale)?;
        self.draw_quads(&scene.bg_quads)?;

        // Pass 2: Terminal glyphs (1:1 point-sampled when >= 80x25, linear-filtered when scaled).
        self.draw_glyphs(&scene.glyphs, term_pixel_aligned, term_scale)?;

        // Pass 3: Chrome / top bar / exit banner / popovers / hollow cursor quads.
        self.upload_constants(1.0)?;
        self.draw_quads(&scene.overlay_quads)?;

        // Pass 4: Chrome / top bar / popover / IME preedit glyphs.
        self.draw_glyphs(&scene.overlay_glyphs, false, 1.0)?;

        unsafe {
            let _ = self.swap_chain.Present(sync_interval, DXGI_PRESENT(0));
        }

        Ok(())
    }

    fn upload_constants(&self, viewport_scale: f32) -> Result<(), GuiError> {
        let fm = self.font.metrics();
        let atlas_sz = self.atlas.size() as f32;
        let data = FrameConstants {
            screen_atlas: [self.phys_w as f32, self.phys_h as f32, atlas_sz, atlas_sz],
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

    fn draw_quads(&mut self, quads: &[QuadInstance]) -> Result<(), GuiError> {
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
            self.quad_scratch.push(QuadGpuInstance {
                pos: [q.x * scale, q.y * scale],
                size: [q.w * scale, q.h * scale],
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

        let dpi = self.dpi_scale;
        let ascent_px = self.font.metrics().ascent_px;

        for _attempt in 0..2 {
            let start_gen = self.atlas.generation();
            let mut reset_mid_frame = false;

            self.ct_glyph_scratch.clear();
            self.color_glyph_scratch.clear();

            for req in glyphs {
                if req.grapheme.is_empty() {
                    continue;
                }
                let Some(entry) = self.atlas.get_or_rasterize(
                    &self.font,
                    &req.grapheme,
                    req.bold,
                    req.italic,
                ) else {
                    continue;
                };
                if self.atlas.generation() != start_gen {
                    reset_mid_frame = true;
                    break;
                }
                if entry.w == 0 || entry.h == 0 {
                    continue;
                }

                let req_scale = if req.scale.is_finite() && req.scale > 0.05 {
                    req.scale
                } else {
                    1.0
                };
                let is_1to1 = pixel_aligned_1to1 && (req_scale - 1.0).abs() < 0.001;

                let (dst_x, dst_y, dst_w, dst_h) = if is_1to1 {
                    (
                        (req.x * dpi).round() + entry.bearing_x as f32,
                        (req.y * dpi).round() + ascent_px + entry.bearing_y as f32,
                        entry.w as f32,
                        entry.h as f32,
                    )
                } else {
                    (
                        req.x * dpi + entry.bearing_x as f32 * req_scale,
                        req.y * dpi + (ascent_px + entry.bearing_y as f32) * req_scale,
                        entry.w as f32 * req_scale,
                        entry.h as f32 * req_scale,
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
                } else {
                    self.ct_glyph_scratch.push(inst);
                }
            }

            if !reset_mid_frame {
                break;
            }
        }

        if self.ct_glyph_scratch.is_empty() && self.color_glyph_scratch.is_empty() {
            return Ok(());
        }

        // Re-upload constant buffer after rasterization in case the atlas grew (1024 -> 2048 -> 4096).
        self.upload_constants(viewport_scale)?;

        let sampler = if pixel_aligned_1to1 {
            self.point_sampler.clone()
        } else {
            self.linear_sampler.clone()
        };
        let srvs = [Some(self.atlas.srv().clone())];
        let samplers = [Some(sampler)];

        unsafe {
            self.ctx.PSSetShaderResources(0, Some(&srvs));
            self.ctx.PSSetSamplers(0, Some(&samplers));
            self.ctx.IASetInputLayout(&self.glyph_layout);
            self.ctx.VSSetShader(&self.vs_glyph, None);
        }

        // Draw ClearType subpixel text batch (dual-source SRC1_COLOR / INV_SRC1_COLOR).
        if !self.ct_glyph_scratch.is_empty() {
            let count = self.ct_glyph_scratch.len();
            self.upload_glyph_instances_from_ct()?;
            unsafe {
                self.ctx.PSSetShader(&self.ps_glyph_cleartype, None);
                self.ctx
                    .OMSetBlendState(&self.cleartype_blend, None, 0xFFFF_FFFF);
                self.ctx.DrawInstanced(4, count as u32, 0, 0);
            }
        }

        // Draw Direct2D color Emoji batch (premultiplied alpha ONE / INV_SRC_ALPHA).
        if !self.color_glyph_scratch.is_empty() {
            let count = self.color_glyph_scratch.len();
            self.upload_glyph_instances_from_color()?;
            unsafe {
                self.ctx.PSSetShader(&self.ps_glyph_color, None);
                self.ctx
                    .OMSetBlendState(&self.premul_blend, None, 0xFFFF_FFFF);
                self.ctx.DrawInstanced(4, count as u32, 0, 0);
            }
        }

        // Unbind SRV cleanly so Direct2D can write to the atlas RT on future frames without hazard.
        let null_srv: [Option<windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView>; 1] =
            [None];
        unsafe {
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

    fn upload_glyph_instances_from_color(&mut self) -> Result<(), GuiError> {
        let len = self.color_glyph_scratch.len();
        self.ensure_glyph_buf_capacity(len)?;
        upload_glyph_slice(&self.ctx, &self.glyph_buf, &self.color_glyph_scratch)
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
        ScissorEnable: BOOL(0),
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
