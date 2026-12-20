struct BlitUniforms {
    viewport: vec4f,
    rect: vec4f,
    base_uv: vec4f,
    overview_uv: vec4f,
    base_bounds: vec4f,
    overview_bounds: vec4f,
    flags: vec4u,
    inherited: vec4f,
    material_pattern: array<vec4u, 4>,
}

@group(0) @binding(0)
var<uniform> u: BlitUniforms;
@group(0) @binding(2)
var base_tex: texture_2d<f32>;
@group(0) @binding(3)
var blit_sampler: sampler;
@group(0) @binding(4)
var overview_tex: texture_2d<f32>;

@vertex
fn vertex_main(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4f {
    let corner = vec2f(f32(vid & 1u), f32((vid >> 1u) & 1u));
    let screen = mix(u.rect.xy, u.rect.zw, corner);
    return vec4f(screen / u.viewport.xy * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), 0.0, 1.0);
}

@fragment
fn fragment_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let buv = position.xy * u.base_uv.xy + u.base_uv.zw;
    let ouv = position.xy * u.overview_uv.xy + u.overview_uv.zw;
    let base_sample = textureSample(base_tex, blit_sampler, clamp(buv, u.base_bounds.xy, u.base_bounds.zw));
    let overview_sample = textureSample(overview_tex, blit_sampler, clamp(ouv, u.overview_bounds.xy, u.overview_bounds.zw));
    let in_base = all(buv >= u.base_bounds.xy) && all(buv <= u.base_bounds.zw);
    let in_overview = u.flags.x != 0u && all(ouv >= u.overview_bounds.xy) && all(ouv <= u.overview_bounds.zw);
    var sample = vec4f(0.0);
    if in_base {
        sample = base_sample;
    } else if in_overview {
        sample = overview_sample;
    }
    if sample.a <= 0.001 {
        discard;
    }
    return sample * u.inherited.x;
}
