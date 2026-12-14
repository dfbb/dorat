// dorat Windows Direct3D 11 HLSL shaders (Shader Model 4.0)
//
// Pipelines:
// 1. Instanced rounded-rectangle quads (`vs_quad` + `ps_quad`), premultiplied alpha output
//    for DirectComposition (`DXGI_ALPHA_MODE_PREMULTIPLIED`).
// 2. Instanced glyph quads (`vs_glyph` + `ps_glyph_cleartype` / `ps_glyph_color`):
//    - `ps_glyph_cleartype`: dual-source color blending (`D3D11_BLEND_SRC1_COLOR` /
//      `D3D11_BLEND_INV_SRC1_COLOR`) with DirectWrite enhanced contrast and gamma correction.
//    - `ps_glyph_color`: premultiplied RGBA color Emoji rendered by Direct2D into the shared atlas.

cbuffer FrameConstants : register(b0) {
    // xy = render target physical size (px), zw = glyph atlas texture size (px)
    float4 screen_atlas;
    // x = DirectWrite enhanced contrast, y = viewport scale, z = 0, w = 0
    float4 ct_params;
    // DirectWrite ClearType gamma polynomial ratios (4 floats)
    float4 gamma_ratios;
};

Texture2D atlas_tex : register(t0);
SamplerState atlas_sampler : register(s0);

// ---- Quad Pipeline ----

struct QuadInstanceIn {
    float2 pos    : IPOS;
    float2 size   : ISZ;
    float4 color  : ICOL;
    float  radius : IRAD;
    uint   vid    : SV_VertexID;
};

struct QuadVSOut {
    float4 pos      : SV_POSITION;
    float2 local_px : TEXCOORD0;
    float2 size     : TEXCOORD1;
    float4 color    : COLOR0;
    float  radius   : TEXCOORD2;
};

QuadVSOut vs_quad(QuadInstanceIn i) {
    float2 corner = float2((float)(i.vid & 1u), (float)(i.vid >> 1u));
    float2 px = i.pos + corner * i.size;
    float2 ndc = (px / max(screen_atlas.xy, float2(1.0, 1.0))) * 2.0 - 1.0;

    QuadVSOut o;
    o.pos = float4(ndc.x, -ndc.y, 0.0, 1.0);
    o.local_px = corner * i.size;
    o.size = i.size;
    o.color = i.color;
    o.radius = i.radius;
    return o;
}

float4 ps_quad(QuadVSOut i) : SV_Target0 {
    float coverage = 1.0;
    if (i.radius > 0.001) {
        float2 half_size = i.size * 0.5;
        float r = min(i.radius, min(half_size.x, half_size.y));
        float2 q = abs(i.local_px - half_size) - (half_size - float2(r, r));
        float dist = length(max(q, float2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
        coverage = saturate(0.5 - dist);
    }

    float alpha = saturate(i.color.a * coverage);
    // Output premultiplied RGBA for DXGI_ALPHA_MODE_PREMULTIPLIED swap chains.
    return float4(i.color.rgb * alpha, alpha);
}

// ---- Glyph Pipeline ----

struct GlyphInstanceIn {
    float2 pos      : IPOS;
    float2 size     : ISZ;
    float2 uv_pos   : IUVP;
    float2 uv_size  : IUVS;
    float4 fg_color : IFG;
    uint   vid      : SV_VertexID;
};

struct GlyphVSOut {
    float4 pos      : SV_POSITION;
    float2 uv       : TEXCOORD0;
    float4 fg_color : COLOR0;
};

struct DualSourceOut {
    float4 color : SV_Target0;
    float4 blend : SV_Target1;
};

GlyphVSOut vs_glyph(GlyphInstanceIn i) {
    float2 corner = float2((float)(i.vid & 1u), (float)(i.vid >> 1u));
    float2 px = i.pos + corner * i.size;
    float2 ndc = (px / max(screen_atlas.xy, float2(1.0, 1.0))) * 2.0 - 1.0;

    GlyphVSOut o;
    o.pos = float4(ndc.x, -ndc.y, 0.0, 1.0);
    o.uv = (i.uv_pos + corner * i.uv_size) / max(screen_atlas.zw, float2(1.0, 1.0));
    o.fg_color = i.fg_color;
    return o;
}

float cleartype_enhance_contrast(float alpha, float k) {
    return alpha * (k + 1.0) / (alpha * k + 1.0);
}

float cleartype_gamma_correct(float alpha, float fg_channel, float4 ratios) {
    return alpha + alpha * (1.0 - alpha) * ((ratios.x * fg_channel + ratios.y) * alpha + (ratios.z * fg_channel + ratios.w));
}

float cleartype_lod_adjust(float k, float3 fg_rgb) {
    return k * saturate(dot(fg_rgb, float3(0.30, 0.59, 0.11) * -4.0) + 3.0);
}

// Dual-source ClearType pixel shader.
// Paired with D3D11_BLEND_SRC1_COLOR / D3D11_BLEND_INV_SRC1_COLOR (color) and
// D3D11_BLEND_ONE / D3D11_BLEND_INV_SRC1_ALPHA (alpha):
//   Out.rgb = c0.rgb * c1.rgb + Dst.rgb * (1 - c1.rgb)
//   Out.a   = c0.a   * 1      + Dst.a   * (1 - c1.a)
DualSourceOut ps_glyph_cleartype(GlyphVSOut i) {
    float3 subpixel = atlas_tex.Sample(atlas_sampler, i.uv).rgb;
    float k = cleartype_lod_adjust(ct_params.x, i.fg_color.rgb);

    float3 ct = float3(
        cleartype_enhance_contrast(subpixel.r, k),
        cleartype_enhance_contrast(subpixel.g, k),
        cleartype_enhance_contrast(subpixel.b, k)
    );
    ct = saturate(float3(
        cleartype_gamma_correct(ct.r, i.fg_color.r, gamma_ratios),
        cleartype_gamma_correct(ct.g, i.fg_color.g, gamma_ratios),
        cleartype_gamma_correct(ct.b, i.fg_color.b, gamma_ratios)
    ));

    float3 cov = ct * saturate(i.fg_color.a);
    float max_cov = max(cov.r, max(cov.g, cov.b));

    DualSourceOut o;
    o.color = float4(i.fg_color.rgb, max_cov);
    o.blend = float4(cov, max_cov);
    return o;
}

// Premultiplied alpha color Emoji pixel shader.
// Direct2D writes premultiplied RGBA into the atlas, so paired with
// D3D11_BLEND_ONE / D3D11_BLEND_INV_SRC_ALPHA this performs exact premultiplied Src-Over.
float4 ps_glyph_color(GlyphVSOut i) : SV_Target0 {
    float4 sample_premul = atlas_tex.Sample(atlas_sampler, i.uv);
    return sample_premul * saturate(i.fg_color.a);
}

// Monochrome anti-aliased procedural mask pixel shader (Powerline, rounded corners, diagonals).
// Samples `.r` coverage from the text atlas and outputs premultiplied RGBA for ONE / INV_SRC_ALPHA.
float4 ps_glyph_alpha(GlyphVSOut i) : SV_Target0 {
    float cov = atlas_tex.Sample(atlas_sampler, i.uv).r;
    float a = saturate(cov * i.fg_color.a);
    return float4(i.fg_color.rgb * a, a);
}
