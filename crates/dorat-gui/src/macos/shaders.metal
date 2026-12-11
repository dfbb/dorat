#include <metal_stdlib>
using namespace metal;

struct FrameUniforms {
    float2 viewport_pt;      // logical points (SceneFrame.win_w, SceneFrame.win_h)
    float2 viewport_px;      // physical backing pixels (IOSurface width, height)
    float scale;             // HiDPI backing scale factor (e.g. 1.0 or 2.0)
    float gray_atlas_size;   // R8Unorm monochrome glyph atlas dimension (px)
    float color_atlas_size;  // BGRA8Unorm color emoji atlas dimension (px)
    float _pad0;
};

struct QuadInst {
    float2 pos;              // top-left in logical points
    float2 size;             // width, height in logical points
    float4 color;            // straight RGBA in [0, 1]
    float radius;            // corner radius in logical points (0 = sharp rect)
    float _pad0;             // scalar pads keep 48B stride matching Rust GpuQuadInst
    float _pad1;
    float _pad2;
};

struct QuadOut {
    float4 position [[position]];
    float4 color;
    float2 local_px;
    float2 size_px;
    float radius_px;
};

vertex QuadOut quad_vs(
    uint vid [[vertex_id]],
    uint iid [[instance_id]],
    const device QuadInst* insts [[buffer(0)]],
    constant FrameUniforms& u [[buffer(1)]]
) {
    const device QuadInst& inst = insts[iid];
    float2 corner = float2(float(vid & 1u), float(vid >> 1u));
    float2 pos_px = (inst.pos + corner * inst.size) * u.scale;
    float2 ndc = (pos_px / max(u.viewport_px, float2(1.0))) * 2.0 - 1.0;

    QuadOut out;
    out.position = float4(ndc.x, -ndc.y, 0.0, 1.0);
    out.color = inst.color;
    out.local_px = corner * inst.size * u.scale;
    out.size_px = inst.size * u.scale;
    out.radius_px = inst.radius * u.scale;
    return out;
}

fragment float4 quad_fs(QuadOut in [[stage_in]]) {
    float cov = 1.0;
    if (in.radius_px > 0.001) {
        float2 half_sz = in.size_px * 0.5;
        float r = min(in.radius_px, min(half_sz.x, half_sz.y));
        float2 p = in.local_px - half_sz;
        float2 q = abs(p) - (half_sz - float2(r));
        float dist = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
        cov = clamp(0.5 - dist, 0.0, 1.0);
        if (cov <= 0.0) {
            discard_fragment();
        }
    }
    float a = in.color.a * cov;
    return float4(in.color.rgb * a, a);
}

struct TextInst {
    float2 pos_px;           // top-left destination in physical pixels
    float2 size_px;          // destination width, height in physical pixels
    float2 uv_px;            // atlas origin in texels
    float2 uv_size_px;       // atlas glyph size in texels
    float4 fg_color;         // straight RGBA in [0, 1]
    float color_flag;        // 0.0 = grayscale tint, 1.0 = color emoji (premultiplied BGRA)
    float linear_flag;       // 0.0 = nearest (1:1 >= 80x25), 1.0 = linear (< 80x25 / UI scale)
    float2 _pad;
};

struct TextOut {
    float4 position [[position]];
    float2 uv;
    float4 fg_color;
    float color_flag;
    float linear_flag;
};

vertex TextOut text_vs(
    uint vid [[vertex_id]],
    uint iid [[instance_id]],
    const device TextInst* insts [[buffer(0)]],
    constant FrameUniforms& u [[buffer(1)]]
) {
    const device TextInst& inst = insts[iid];
    float2 corner = float2(float(vid & 1u), float(vid >> 1u));
    float2 pos_px = inst.pos_px + corner * inst.size_px;
    float2 ndc = (pos_px / max(u.viewport_px, float2(1.0))) * 2.0 - 1.0;
    float atlas_sz = (inst.color_flag > 0.5) ? u.color_atlas_size : u.gray_atlas_size;

    TextOut out;
    out.position = float4(ndc.x, -ndc.y, 0.0, 1.0);
    out.uv = (inst.uv_px + corner * inst.uv_size_px) / max(atlas_sz, 1.0);
    out.fg_color = inst.fg_color;
    out.color_flag = inst.color_flag;
    out.linear_flag = inst.linear_flag;
    return out;
}

fragment float4 text_fs(
    TextOut in [[stage_in]],
    texture2d<float> gray_tex [[texture(0)]],
    texture2d<float> color_tex [[texture(1)]]
) {
    constexpr sampler nearest_smp(coord::normalized, address::clamp_to_edge, filter::nearest);
    constexpr sampler linear_smp(coord::normalized, address::clamp_to_edge, filter::linear);

    if (in.color_flag > 0.5) {
        float4 sample = (in.linear_flag > 0.5)
            ? color_tex.sample(linear_smp, in.uv)
            : color_tex.sample(nearest_smp, in.uv);
        return sample * in.fg_color.a;
    }

    float cov = (in.linear_flag > 0.5)
        ? gray_tex.sample(linear_smp, in.uv).r
        : gray_tex.sample(nearest_smp, in.uv).r;
    float a = cov * in.fg_color.a;
    return float4(in.fg_color.rgb * a, a);
}
