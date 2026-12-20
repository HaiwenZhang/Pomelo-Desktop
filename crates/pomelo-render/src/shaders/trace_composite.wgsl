struct CompositeUniforms {
    viewport: vec4f,
    canvas: vec4f,
    rect: vec4f,
    color: vec4f,
    params: vec4u,
    inherited: vec4f,
    material_pattern: array<vec4u, 4>,
}

@group(0) @binding(0)
var<uniform> u: CompositeUniforms;
@group(0) @binding(2)
var coverage_tex: texture_2d<f32>;
@group(0) @binding(4)
var paint_tex: texture_2d<f32>;

@vertex
fn vertex_main(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4f {
    let corner = vec2f(f32(vid & 1u), f32((vid >> 1u) & 1u));
    let screen = mix(u.rect.xy, u.rect.zw, corner);
    return vec4f(screen / u.viewport.xy * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), 0.0, 1.0);
}

fn neighbor_min(px: vec2i, lo: vec2i, hi: vec2i, step: i32) -> f32 {
    let n0 = textureLoad(coverage_tex, clamp(px + vec2i(step, 0), lo, hi), 0).r;
    let n1 = textureLoad(coverage_tex, clamp(px + vec2i(-step, 0), lo, hi), 0).r;
    let n2 = textureLoad(coverage_tex, clamp(px + vec2i(0, step), lo, hi), 0).r;
    let n3 = textureLoad(coverage_tex, clamp(px + vec2i(0, -step), lo, hi), 0).r;
    let n4 = textureLoad(coverage_tex, clamp(px + vec2i(step, step), lo, hi), 0).r;
    let n5 = textureLoad(coverage_tex, clamp(px + vec2i(-step, step), lo, hi), 0).r;
    let n6 = textureLoad(coverage_tex, clamp(px + vec2i(step, -step), lo, hi), 0).r;
    let n7 = textureLoad(coverage_tex, clamp(px + vec2i(-step, -step), lo, hi), 0).r;
    return min(min(min(n0, n1), min(n2, n3)), min(min(n4, n5), min(n6, n7)));
}

@fragment
fn fragment_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let tex_hi = vec2i(max(i32(u.params.z) - 1, 0), max(i32(u.params.w) - 1, 0));
    let lo = clamp(vec2i(floor(u.rect.xy)), vec2i(0), tex_hi);
    let hi = clamp(vec2i(ceil(u.rect.zw)) - vec2i(1), lo, tex_hi);
    let px = clamp(vec2i(floor(position.xy)), lo, hi);
    let cov = textureLoad(coverage_tex, px, 0).r;
    if cov < 0.001 {
        discard;
    }
    let col = select(u.color, textureLoad(paint_tex, px, 0), u.params.y != 0u);
    if u.params.x == 0u {
        let cell = vec2u(max(floor((position.xy - u.canvas.xy) / u.viewport.z), vec2f(0.0))) & vec2u(15u);
        let row = u.material_pattern[cell.y >> 2u][cell.y & 3u];
        let ink = f32((row >> cell.x) & 1u);
        let alpha = cov * col.a * u.inherited.x * ink;
        if alpha < 0.001 {
            discard;
        }
        return vec4f(col.rgb * u.inherited.y, alpha);
    }
    let step = max(1, i32(round(u.viewport.z)));
    let edge = clamp(cov - neighbor_min(px, lo, hi, step), 0.0, 1.0);
    if u.params.x == 1u {
        let alpha = edge * col.a * u.inherited.x;
        if alpha < 0.001 {
            discard;
        }
        return vec4f(col.rgb * u.inherited.y, alpha);
    }
    let logical = position.xy / u.viewport.z;
    let cell = logical - floor(logical / 5.0) * 5.0 - vec2f(2.5);
    let dots = 1.0 - smoothstep(0.65, 1.25, length(cell));
    let show_dots = u.params.x != 3u;
    let coverage = max(edge, select(0.0, dots * cov, show_dots));
    let alpha = coverage * 0.9 * u.inherited.x;
    if alpha < 0.001 {
        discard;
    }
    let overlay_rgb = select(vec3f(0.63, 1.0, 0.85), vec3f(1.0), u.params.x == 2u);
    return vec4f(overlay_rgb * u.inherited.y, alpha);
}
