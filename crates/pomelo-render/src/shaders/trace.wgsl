struct Trace {
    a: vec4f,
    b: vec4f,
    center: vec4f,
    arc: vec4f,
    bounds_min: vec4f,
    bounds_max: vec4f,
    ids: vec4u,
    flags: vec4u
}

@group(0) @binding(1)
var<storage, read> traces: array<Trace>;
struct Out {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(flat) a: vec4f,
    @location(1) @interpolate(flat) b: vec4f,
    @location(2) @interpolate(flat) center: vec4f,
    @location(3) @interpolate(flat) arc: vec4f,
    @location(4) @interpolate(flat) flags: vec4u,
    @location(5) @interpolate(flat) tint: vec4f,
    @location(6) @interpolate(flat) priority: u32,
}

@vertex
fn vertex_main(@builtin(vertex_index) vid: u32, @builtin(instance_index) iid: u32) -> Out {
    let t = traces[u.batch.x + iid];
    let low = relative(t.bounds_min);
    let high = relative(t.bounds_max);
    let px = u.viewport.z / u.view.x;
    let limit = u.canvas.zw * 0.5 / u.view.x;
    let lo = clamp(low.xy + low.zw - vec2f(2.0 * px), - limit, limit);
    let hi = clamp(high.xy + high.zw + vec2f(2.0 * px), - limit, limit);
    var o: Out;
    o.a = relative(t.a);
    o.b = relative(t.b);
    o.center = relative(t.center);
    o.arc = t.arc;
    o.flags = t.flags;
    let selected = (u.batch.z == 1u && t.ids.w == u.batch.y) || (u.batch.z == 2u && t.ids.x == u.batch.y) || (u.batch.z == 3u && t.ids.y == u.batch.y);
    var material = u.color;
    if u.view.z != 0.0 && t.ids.w != 0u && (t.flags.w & 4u) == 0u {
        material = vec4f(pcb_net_color(t.ids.w), material.a);
    }
    let is_highlighted = selected && (t.flags.w & 4u) == 0u;
    o.tint = select(material, u.highlight, is_highlighted);
    o.priority = select(0u, 1u, is_highlighted || (u.batch.w & 16u) != 0u);
    if (u.batch.w & 64u) != 0u && o.priority == 0u {
        o.position = vec4f(-4.0, -4.0, 0.0, 1.0);
        return o;
    }
    let corner = quad_corner(vid);
    var world_pos = mix(lo, hi, corner);
    let a_rel = o.a.xy + o.a.zw;
    let b_rel = o.b.xy + o.b.zw;
    let seg = b_rel - a_rel;
    let seg_len = length(seg);
    let max_coord = max(max(abs(a_rel.x), abs(a_rel.y)), max(abs(b_rel.x), abs(b_rel.y)));
    if t.flags.x == 0u && !any(lo >= hi) && max_coord <= 65536.0 * px {
        let width_world = select(bitcast<f32>(t.flags.z), 0.0, (t.flags.w & 4u) != 0u);
        let r = max(width_world * 0.5, px * 0.65) + 2.5 * px;
        if seg_len > r * 0.5 {
            let clip_box = limit + vec2f(r);
            var t0 = 0.0;
            var t1 = 1.0;
            var outside = false;
            if abs(seg.x) < 1e-20 {
                if a_rel.x < -clip_box.x || a_rel.x > clip_box.x {
                    outside = true;
                }
            } else {
                let inv_x = 1.0 / seg.x;
                let tx0 = (-clip_box.x - a_rel.x) * inv_x;
                let tx1 = (clip_box.x - a_rel.x) * inv_x;
                t0 = max(t0, min(tx0, tx1));
                t1 = min(t1, max(tx0, tx1));
            }
            if abs(seg.y) < 1e-20 {
                if a_rel.y < -clip_box.y || a_rel.y > clip_box.y {
                    outside = true;
                }
            } else {
                let inv_y = 1.0 / seg.y;
                let ty0 = (-clip_box.y - a_rel.y) * inv_y;
                let ty1 = (clip_box.y - a_rel.y) * inv_y;
                t0 = max(t0, min(ty0, ty1));
                t1 = min(t1, max(ty0, ty1));
            }
            if outside || t0 > t1 {
                o.position = vec4f(-4.0, -4.0, 0.0, 1.0);
                return o;
            }
            let ca = a_rel + seg * t0;
            let cb = a_rel + seg * t1;
            let dir = seg / seg_len;
            let perp = vec2f(-dir.y, dir.x);
            let along = mix(ca - dir * r, cb + dir * r, corner.x);
            world_pos = along + perp * ((corner.y * 2.0 - 1.0) * r);
        }
    }
    o.position = screen_position(u.canvas.xy + u.canvas.zw * 0.5 + world_pos * vec2f(u.view.y, - 1.0) * u.view.x);
    if t.flags.x == 0u && !any(lo >= hi) && seg_len * u.view.x / u.viewport.z > 16384.0 {
        let dx = ds_add(o.b.xz, - o.a.xz);
        let dy = ds_add(o.b.yw, - o.a.yw);
        let d = vec4f(dx.x, dy.x, dx.y, dy.y);
        let magnitude = length(d.xy + d.zw);
        let cross_value = ds_add(ds_mul(o.a.xz, d.yw), - ds_mul(o.a.yw, d.xz));
        let start = precise_dot(o.a, d) / magnitude;
        let end = precise_dot(o.b, d) / magnitude;
        o.a = vec4f((d.xy + d.zw) / magnitude, (cross_value.x + cross_value.y) / magnitude, start);
        o.b.x = end;
        o.flags.x = 2u;
    }
    return o;
}

fn trace_sdf(i: Out) -> vec3f {
    if clipped(i.position.xy) {
        return vec3f(-1.0, 0.0, 0.0);
    }
    let dynamic_base = (i.flags.w & 128u) != 0u && u.view.w < 0.5 && (u.batch.w & 15u) != 0u;
    let screen = board_position(i.position.xy);
    let a = delta(screen, i.a);
    let b = delta(screen, i.b);
    var distance: f32;
    if i.flags.x == 2u {
        let along = dot(screen, i.a.xy);
        let normal = dot(screen, vec2f(- i.a.y, i.a.x)) + i.a.z;
        let cap = max(max(i.a.w - along, along - i.b.x), 0.0);
        distance = length(vec2f(cap, normal));
    }
    else if i.flags.x == 0u {
        let ab = (a.xy + a.zw) - (b.xy + b.zw);
        let ap = a.xy + a.zw;
        let t = clamp(dot(ap, ab) / max(dot(ab, ab), 1e-30), 0.0, 1.0);
        distance = length(ap - ab * t);
    }
    else {
        let p = delta(screen, i.center);
        let r = i.arc.xy;
        let square = ds_add(ds_add(ds_mul(p.xz, p.xz), ds_mul(p.yw, p.yw)), - ds_mul(r, r));
        let radial = (square.x + square.y) / max(length(p.xy + p.zw) + r.x + r.y, 1e-30);
        let direction = sign(i.arc.w);
        let after = precise_dot(a, tangent(i.a, i.center)) * direction >= 0.0;
        let before = precise_dot(b, tangent(i.b, i.center)) * direction <= 0.0;
        let full = (i.flags.w & 1u) != 0u;
        let long_arc = (i.flags.w & 2u) != 0u;
        let inside = full || (direction != 0.0 && select(after && before, after || before, long_arc));
        distance = select(min(length(a.xy + a.zw), length(b.xy + b.zw)), abs(radial), inside);
    }
    let px = u.viewport.z / u.view.x;
    let width = select(bitcast<f32>(i.flags.z), 0.0, (i.flags.w & 4u) != 0u);
    let aa = select(px * 0.65, 0.5 / u.view.x, dynamic_base);
    distance -= select(select(max(width * 0.5, px * 0.5), px * 0.65, (i.flags.w & 8u) != 0u), 0.5 / u.view.x, dynamic_base);
    let alpha = 1.0 - smoothstep(- aa, aa, distance);
    return vec3f(alpha, distance, px);
}

fn fragment_color(i: Out) -> vec4f {
    let sdf = trace_sdf(i);
    if sdf.x < 0.0 {
        discard;
    }
    let alpha = sdf.x;
    let distance = sdf.y;
    let px = sdf.z;
    if u.view.w > 0.5 {
        let edge = 1.0 - smoothstep(px * 0.6, px * 1.6, abs(distance));
        let logical = i.position.xy / u.viewport.z;
        let cell = logical - floor(logical / 5.0) * 5.0 - vec2f(2.5);
        let dots = 1.0 - smoothstep(0.65, 1.25, length(cell));
        let coverage = max(edge, select(dots * alpha, 0.0, u.view.w > 1.5 && u.view.w < 2.5));
        return vec4f(select(vec3f(1.0), vec3f(0.63, 1.0, 0.85), u.view.w > 1.5), coverage * 0.9);
    }
    if alpha < 0.001 {
        discard;
    }
    return vec4f(i.tint.rgb, i.tint.a * alpha);
}
