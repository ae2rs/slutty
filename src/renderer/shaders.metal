#include <metal_stdlib>
using namespace metal;

// Layouts match RectInstance and GlyphInstance in scene.rs, and
// ImageInstance in metal.rs.
struct Uniforms {
    float2 viewport;
    float2 origin;
    // Saturation and brightness factors, as WezTerm's inactive_pane_hsb.
    float2 tint;
};

struct RectInstance {
    float2 pos;
    float2 size;
    uchar4 color;
    uint pad;
};

struct GlyphInstance {
    float2 pos;
    float2 size;
    float2 uv;
    uchar4 color;
    uint colored;
};

struct ImageInstance {
    float2 pos;
    float2 size;
    // The part of the texture drawn, in its own 0..1 coordinates.
    float2 uv;
    float2 uv_size;
};

struct RectOut {
    float4 position [[position]];
    half4 color;
};

struct GlyphOut {
    float4 position [[position]];
    float2 uv;
    half4 color;
    uint colored [[flat]];
    float2 tint [[flat]];
};

static float4 clip(float2 px, constant Uniforms& u) {
    float2 p = (px + u.origin) / u.viewport * 2.0 - 1.0;
    return float4(p.x, -p.y, 0.0, 1.0);
}

// Scaling HSV saturation by s moves each channel toward the largest one;
// brightness scales all three. Both are linear, so premultiplied colors
// work as they are.
static half3 tint(half3 c, float2 t) {
    half top = max(c.r, max(c.g, c.b));
    return mix(half3(top), c, half(t.x)) * half(t.y);
}

// Triangle strip corners: (0,0) (1,0) (0,1) (1,1).
static float2 corner(uint vid) {
    return float2(vid & 1, vid >> 1);
}

vertex RectOut rect_vertex(
    uint vid [[vertex_id]],
    uint iid [[instance_id]],
    constant Uniforms& u [[buffer(0)]],
    const device RectInstance* rects [[buffer(1)]]
) {
    RectInstance r = rects[iid];
    RectOut out;
    out.position = clip(r.pos + corner(vid) * r.size, u);
    half4 c = half4(r.color) / 255.0h;
    out.color = half4(tint(c.rgb, u.tint) * c.a, c.a);
    return out;
}

fragment half4 rect_fragment(RectOut in [[stage_in]]) {
    return in.color;
}

vertex GlyphOut glyph_vertex(
    uint vid [[vertex_id]],
    uint iid [[instance_id]],
    constant Uniforms& u [[buffer(0)]],
    const device GlyphInstance* glyphs [[buffer(1)]]
) {
    GlyphInstance g = glyphs[iid];
    float2 c = corner(vid);
    GlyphOut out;
    out.position = clip(g.pos + c * g.size, u);
    out.uv = g.uv + c * g.size;
    out.color = half4(g.color) / 255.0h;
    out.color.rgb = tint(out.color.rgb, u.tint);
    out.colored = g.colored;
    out.tint = u.tint;
    return out;
}

fragment half4 glyph_fragment(GlyphOut in [[stage_in]], texture2d<half> atlas [[texture(0)]]) {
    constexpr sampler s(coord::pixel, filter::nearest);
    // The atlas is premultiplied; text is white, so alpha is its coverage.
    half4 t = atlas.sample(s, in.uv);
    if (in.colored != 0) {
        return half4(tint(t.rgb, in.tint), t.a);
    }
    return half4(in.color.rgb, 1.0h) * (t.a * in.color.a);
}

struct ImageOut {
    float4 position [[position]];
    float2 uv;
    float2 tint [[flat]];
};

vertex ImageOut image_vertex(
    uint vid [[vertex_id]],
    uint iid [[instance_id]],
    constant Uniforms& u [[buffer(0)]],
    const device ImageInstance* images [[buffer(1)]]
) {
    ImageInstance i = images[iid];
    float2 c = corner(vid);
    ImageOut out;
    out.position = clip(i.pos + c * i.size, u);
    out.uv = i.uv + c * i.uv_size;
    out.tint = u.tint;
    return out;
}

fragment half4 image_fragment(ImageOut in [[stage_in]], texture2d<half> image [[texture(0)]]) {
    constexpr sampler s(coord::normalized, filter::linear, address::clamp_to_edge);
    // Straight alpha in the texture; the blend wants it premultiplied.
    half4 t = image.sample(s, in.uv);
    return half4(tint(t.rgb, in.tint) * t.a, t.a);
}
