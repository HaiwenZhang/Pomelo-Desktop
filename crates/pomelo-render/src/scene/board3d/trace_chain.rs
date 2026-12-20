//! Analytical 3D extrusion for chained straight & arc traces sharing `(layer, net, width)`.
//!
//! Adjacent straight and circular-arc segments without drill cutouts are joined at degree-2
//! vertices along the exact shared normal (for tangent/collinear joins) or angle bisector
//! (for corners): outer corners sweep a smooth circular arc, inner corners meet cleanly at
//! the miter point, internal seam walls and seam edge lines are omitted, and every original
//! segment retains its own `Source3d` identity for per-segment picking and highlighting.

use super::{Identity, Mesh3d, Vertex3d};
use pomelo_core::{
    geometry3d::Bounds3,
    interaction::selection::{MemberLayers, SelectedObject},
    model::{Arc, LayerId, NetId, Point, Segment},
    pad::PadPlacement,
};
use std::collections::{BTreeMap, HashMap};

/// Cosine threshold matching `edges::FEATURE_COS` for emitting a vertical inner-corner edge.
const SHARP_CORNER_COS: f64 = 0.85;
/// Break chains at extreme hairpins (> ~162 deg) so miters never invert or self-intersect.
const HAIRPIN_DOT_LIMIT: f64 = -0.95;
/// Break chains if the inner miter trim would reach past 49% of either adjacent segment/step.
const MAX_TRIM_FRACTION: f64 = 0.49;
/// Treat straight-straight turns with `|sin(theta)| < 1e-6` as collinear.
const STRAIGHT_COLLINEAR_SIN_EPS: f64 = 1e-6;
/// Treat tangent arc-line / arc-arc joins within ~1.1 deg (`|sin| < 0.02`, `dot > 0`) as
/// smooth tangent continuations to absorb integer DB-unit endpoint rounding in `.brd` files.
const ARC_TANGENT_SIN_EPS: f64 = 0.02;
/// Maximum angular step for full-detail 3D arcs and round corners: 7.5 deg (48 segments / circle).
const MAX_FINE_ARC_ANGLE: f64 = std::f64::consts::PI / 24.0;
/// Maximum angular step for coarse/low-memory 3D detail (`chord_mm >= 0.015`): 11.25 deg (32 / circle).
const MAX_COARSE_ARC_ANGLE: f64 = std::f64::consts::PI / 16.0;

type EndpointKey = (i64, i64);
type GroupKey = (LayerId, NetId, u64);

fn quantize(p: Point) -> EndpointKey {
    // 1 nm quantization in mm coordinates, matching `solid.rs` PRECISION = 6.
    (
        (p.x * 1_000_000.0).round() as i64,
        (p.y * 1_000_000.0).round() as i64,
    )
}

/// Returns true if `segment` (with empty drill cutouts) can participate in analytical chaining.
pub(super) fn is_chain_eligible(segment: &Segment) -> bool {
    if segment.bond_wire.is_some() || !segment.width.is_finite() || segment.width <= 0.0 {
        return false;
    }
    let radius = segment.width * 0.5;
    if let Some(arc) = segment.arc {
        if ![
            arc.center.x,
            arc.center.y,
            arc.radius,
            arc.start,
            arc.sweep,
            arc.start + arc.sweep,
            segment.a.x,
            segment.a.y,
            segment.b.x,
            segment.b.y,
        ]
        .into_iter()
        .all(f64::is_finite)
        {
            return false;
        }
        // Require non-degenerate open arc with strictly positive inner offset radius (R > w/2).
        if arc.radius <= radius + 1e-6
            || arc.sweep.abs() <= 1e-6
            || arc.sweep.abs() >= std::f64::consts::TAU - 1e-6
        {
            return false;
        }
        // Verify endpoints are consistent with the arc circle.
        let p_start = Point::new(
            arc.center.x + arc.radius * arc.start.cos(),
            arc.center.y + arc.radius * arc.start.sin(),
        );
        let end_ang = arc.start + arc.sweep;
        let p_end = Point::new(
            arc.center.x + arc.radius * end_ang.cos(),
            arc.center.y + arc.radius * end_ang.sin(),
        );
        let tol = (arc.radius * 1e-3).max(2e-2);
        p_start.distance(segment.a) <= tol && p_end.distance(segment.b) <= tol
    } else {
        let length = segment.a.distance(segment.b);
        length.is_finite() && length > 1e-9
    }
}

#[derive(Clone, Copy)]
struct OrientedArc {
    center: Point,
    radius: f64,
    start: f64,
    sweep: f64,
}

#[derive(Clone, Copy)]
struct OrientedSeg {
    seg_idx: usize,
    a: Point,
    b: Point,
    /// Unit tangent leaving `a`.
    t_start: Point,
    /// Unit left normal at `a`.
    n_start: Point,
    /// Unit tangent arriving at `b`.
    t_end: Point,
    /// Unit left normal at `b`.
    n_end: Point,
    /// Safe miter budget length at the start (`a`) and end (`b`).
    trim_len_start: f64,
    trim_len_end: f64,
    arc: Option<OrientedArc>,
}

impl OrientedSeg {
    fn from_segment(
        seg_idx: usize,
        seg: &Segment,
        reversed: bool,
        trace_radius: f64,
        tolerance: f64,
    ) -> Option<Self> {
        let (a, b) = if reversed {
            (seg.b, seg.a)
        } else {
            (seg.a, seg.b)
        };
        if let Some(Arc {
            center,
            radius,
            start,
            sweep,
        }) = seg.arc
        {
            let (start, sweep) = if reversed {
                (start + sweep, -sweep)
            } else {
                (start, sweep)
            };
            let end = start + sweep;
            let (t_start, n_start) = arc_frame(start, sweep);
            let (t_end, n_end) = arc_frame(end, sweep);
            let steps = arc_steps(radius + trace_radius, sweep, tolerance);
            let step_arc_len = (radius - trace_radius) * (sweep.abs() / steps as f64);
            Some(Self {
                seg_idx,
                a,
                b,
                t_start,
                n_start,
                t_end,
                n_end,
                trim_len_start: step_arc_len,
                trim_len_end: step_arc_len,
                arc: Some(OrientedArc {
                    center,
                    radius,
                    start,
                    sweep,
                }),
            })
        } else {
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let len = dx.hypot(dy);
            if !len.is_finite() || len <= 1e-9 {
                return None;
            }
            let t = Point::new(dx / len, dy / len);
            let n = Point::new(-t.y, t.x);
            Some(Self {
                seg_idx,
                a,
                b,
                t_start: t,
                n_start: n,
                t_end: t,
                n_end: n,
                trim_len_start: len,
                trim_len_end: len,
                arc: None,
            })
        }
    }
}

fn arc_frame(angle: f64, sweep: f64) -> (Point, Point) {
    let (s, c) = angle.sin_cos();
    let t = if sweep > 0.0 {
        Point::new(-s, c)
    } else {
        Point::new(s, -c)
    };
    let n = Point::new(-t.y, t.x);
    (t, n)
}

fn arc_steps(outer_radius: f64, sweep: f64, tolerance: f64) -> usize {
    let step = arc_angular_step(outer_radius, tolerance);
    (sweep.abs() / step).ceil().clamp(2.0, 128.0) as usize
}

#[derive(Clone, Copy)]
enum JointKind {
    Free,
    /// Collinear or tangent continuation sharing the exact seam `(left, right)` and left `normal`.
    Collinear {
        left: Point,
        right: Point,
        normal: Point,
    },
    Left {
        m_in: Point,
        o_mid: Point,
        /// Start angle of the outer arc (on `seg_prev`'s right side).
        start_angle: f64,
        /// Half-turn angle (> 0).
        half_theta: f64,
        sharp_inner: bool,
    },
    Right {
        m_in: Point,
        o_mid: Point,
        /// Angle of `O_mid` on the outer arc (on the left side).
        mid_angle: f64,
        /// Half-turn angle (> 0).
        half_theta: f64,
        sharp_inner: bool,
    },
}

fn compute_joint(prev: OrientedSeg, next: OrientedSeg, radius: f64) -> Option<JointKind> {
    let t0 = prev.t_end;
    let n0 = prev.n_end;
    let t1 = next.t_start;
    let n1 = next.n_start;
    let dot = (t0.x * t1.x + t0.y * t1.y).clamp(-1.0, 1.0);
    let cross = t0.x * t1.y - t0.y * t1.x;
    if dot < HAIRPIN_DOT_LIMIT {
        return None;
    }
    let p = prev.b;
    let has_arc = prev.arc.is_some() || next.arc.is_some();
    let tangent_eps = if has_arc {
        ARC_TANGENT_SIN_EPS
    } else {
        STRAIGHT_COLLINEAR_SIN_EPS
    };
    if cross.abs() < tangent_eps && dot > 0.0 {
        let nx = n0.x + n1.x;
        let ny = n0.y + n1.y;
        let nlen = nx.hypot(ny);
        let n = if nlen > 1e-9 {
            Point::new(nx / nlen, ny / nlen)
        } else {
            n0
        };
        return Some(JointKind::Collinear {
            left: Point::new(p.x + radius * n.x, p.y + radius * n.y),
            right: Point::new(p.x - radius * n.x, p.y - radius * n.y),
            normal: n,
        });
    }
    let denom = 1.0 + dot;
    if denom <= 1e-9 {
        return None;
    }
    let m = radius * cross.abs() / denom;
    if !m.is_finite() || m >= MAX_TRIM_FRACTION * prev.trim_len_end.min(next.trim_len_start) {
        return None;
    }
    let sharp_inner = dot < SHARP_CORNER_COS;
    if cross > 0.0 {
        let theta = cross.atan2(dot);
        let half_theta = theta * 0.5;
        let m_in = Point::new(
            p.x + radius * n0.x - m * t0.x,
            p.y + radius * n0.y - m * t0.y,
        );
        let start_angle = (-n0.y).atan2(-n0.x);
        let mid_angle = start_angle + half_theta;
        let o_mid = Point::new(
            p.x + radius * mid_angle.cos(),
            p.y + radius * mid_angle.sin(),
        );
        Some(JointKind::Left {
            m_in,
            o_mid,
            start_angle,
            half_theta,
            sharp_inner,
        })
    } else {
        let abs_theta = (-cross).atan2(dot);
        let half_theta = abs_theta * 0.5;
        let m_in = Point::new(
            p.x - radius * n0.x - m * t0.x,
            p.y - radius * n0.y - m * t0.y,
        );
        let start_angle = n0.y.atan2(n0.x);
        let mid_angle = start_angle - half_theta;
        let o_mid = Point::new(
            p.x + radius * mid_angle.cos(),
            p.y + radius * mid_angle.sin(),
        );
        Some(JointKind::Right {
            m_in,
            o_mid,
            mid_angle,
            half_theta,
            sharp_inner,
        })
    }
}

pub(super) struct ChainedSegmentMesh {
    pub meta: Identity,
    pub bounds: Bounds3,
    pub mesh: Mesh3d,
    pub edge_lines: Vec<u32>,
    pub layer: LayerId,
}

/// Partition eligible straight & arc segments (no bond wires, no drill cutouts) into:
/// - `chained`: prebuilt per-segment analytical meshes for every chain of length >= 2;
/// - `singletons`: indices into `segments` that remain standalone and use `add_trace`.
pub(super) fn build_trace_chains(
    segments: &[Segment],
    eligible_indices: &[usize],
    heights: &BTreeMap<LayerId, [f64; 2]>,
    origin: Point,
    tolerance: f64,
) -> (Vec<ChainedSegmentMesh>, Vec<usize>) {
    if eligible_indices.len() < 2 {
        return (Vec::new(), eligible_indices.to_vec());
    }

    // Group eligible segment indices deterministically by (layer, net, width_bits).
    let mut by_group: BTreeMap<GroupKey, Vec<usize>> = BTreeMap::new();
    for &idx in eligible_indices {
        let seg = &segments[idx];
        let key = (seg.layer, seg.net, seg.width.to_bits());
        by_group.entry(key).or_default().push(idx);
    }

    let mut chained = Vec::new();
    let mut singletons = Vec::new();

    for ((layer, _net, width_bits), group) in by_group {
        let Some(&z) = heights.get(&layer) else {
            continue;
        };
        if group.len() < 2 {
            singletons.extend(group);
            continue;
        }
        let radius = f64::from_bits(width_bits) * 0.5;
        build_group_chains(
            segments,
            &group,
            layer,
            radius,
            z,
            origin,
            tolerance,
            &mut chained,
            &mut singletons,
        );
    }
    singletons.sort_unstable();

    (chained, singletons)
}

#[allow(clippy::too_many_arguments)]
fn build_group_chains(
    segments: &[Segment],
    group: &[usize],
    layer: LayerId,
    radius: f64,
    z: [f64; 2],
    origin: Point,
    tolerance: f64,
    chained: &mut Vec<ChainedSegmentMesh>,
    singletons: &mut Vec<usize>,
) {
    // Map quantized endpoint -> list of (local_idx_in_group, end_is_b).
    let mut endpoint_adj: HashMap<EndpointKey, Vec<(usize, bool)>> =
        HashMap::with_capacity(group.len() * 2);
    for (local, &seg_idx) in group.iter().enumerate() {
        let seg = &segments[seg_idx];
        endpoint_adj
            .entry(quantize(seg.a))
            .or_default()
            .push((local, false));
        endpoint_adj
            .entry(quantize(seg.b))
            .or_default()
            .push((local, true));
    }

    // Build validated 1-to-1 neighbor links for degree-2 endpoints whose joint geometry is safe.
    // `links[local][0]` = neighbor connected to `a`, `links[local][1]` = neighbor connected to `b`.
    let mut links: Vec<[Option<(usize, bool)>; 2]> = vec![[None, None]; group.len()];
    for adj in endpoint_adj.values() {
        if adj.len() != 2 {
            continue;
        }
        let (l0, e0) = adj[0];
        let (l1, e1) = adj[1];
        if l0 == l1 {
            continue;
        }
        let s0 = &segments[group[l0]];
        let s1 = &segments[group[l1]];
        // Orient s0 entering the shared vertex (`b` at shared vertex -> reversed = !e0),
        // and s1 leaving the shared vertex (`a` at shared vertex -> reversed = e1).
        let (Some(o0), Some(o1)) = (
            OrientedSeg::from_segment(group[l0], s0, !e0, radius, tolerance),
            OrientedSeg::from_segment(group[l1], s1, e1, radius, tolerance),
        ) else {
            continue;
        };
        if compute_joint(o0, o1, radius).is_some() {
            links[l0][usize::from(e0)] = Some((l1, e1));
            links[l1][usize::from(e1)] = Some((l0, e0));
        }
    }

    let mut visited = vec![false; group.len()];

    // Pass 1: open chains starting from any segment with a free end.
    for start in 0..group.len() {
        if visited[start] {
            continue;
        }
        let start_end = if links[start][0].is_none() {
            0usize
        } else if links[start][1].is_none() {
            1usize
        } else {
            continue;
        };
        let walk_out = 1 - start_end;
        let chain = walk_chain(
            segments,
            group,
            &links,
            &mut visited,
            start,
            walk_out,
            false,
            radius,
            tolerance,
        );
        emit_chain(
            segments, &chain, false, layer, radius, z, origin, tolerance, chained, singletons,
        );
    }

    // Pass 2: closed loops.
    for start in 0..group.len() {
        if visited[start] {
            continue;
        }
        let chain = walk_chain(
            segments,
            group,
            &links,
            &mut visited,
            start,
            1,
            true,
            radius,
            tolerance,
        );
        emit_chain(
            segments, &chain, true, layer, radius, z, origin, tolerance, chained, singletons,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_chain(
    segments: &[Segment],
    group: &[usize],
    links: &[[Option<(usize, bool)>; 2]],
    visited: &mut [bool],
    start: usize,
    mut out_end: usize,
    is_loop: bool,
    radius: f64,
    tolerance: f64,
) -> Vec<OrientedSeg> {
    let mut chain = Vec::new();
    let mut cur = start;
    loop {
        if visited[cur] {
            break;
        }
        visited[cur] = true;
        let seg_idx = group[cur];
        let seg = &segments[seg_idx];
        let reversed = out_end == 0;
        if let Some(oriented) = OrientedSeg::from_segment(seg_idx, seg, reversed, radius, tolerance)
        {
            chain.push(oriented);
        }
        let Some((next, entered_end)) = links[cur][out_end] else {
            break;
        };
        if is_loop && next == start {
            break;
        }
        cur = next;
        out_end = 1 - usize::from(entered_end);
    }
    chain
}

#[allow(clippy::too_many_arguments)]
fn emit_chain(
    segments: &[Segment],
    chain: &[OrientedSeg],
    closed: bool,
    layer: LayerId,
    radius: f64,
    z: [f64; 2],
    origin: Point,
    tolerance: f64,
    chained: &mut Vec<ChainedSegmentMesh>,
    singletons: &mut Vec<usize>,
) {
    if chain.len() < 2 {
        for item in chain {
            singletons.push(item.seg_idx);
        }
        return;
    }

    // Compute each vertex's joint ONCE so adjacent segments share bit-identical seam points.
    let mut joints = Vec::with_capacity(chain.len() + 1);
    if closed {
        let Some(first_joint) = compute_joint(chain[chain.len() - 1], chain[0], radius) else {
            emit_chain(
                segments, chain, false, layer, radius, z, origin, tolerance, chained, singletons,
            );
            return;
        };
        joints.push(first_joint);
    } else {
        joints.push(JointKind::Free);
    }
    for pair in chain.windows(2) {
        let Some(joint) = compute_joint(pair[0], pair[1], radius) else {
            for item in chain {
                singletons.push(item.seg_idx);
            }
            return;
        };
        joints.push(joint);
    }
    if closed {
        joints.push(joints[0]);
    } else {
        joints.push(JointKind::Free);
    }

    let step = arc_angular_step(radius, tolerance);
    let mut built_chain = Vec::with_capacity(chain.len());

    for (i, &seg_o) in chain.iter().enumerate() {
        let start_joint = joints[i];
        let end_joint = joints[i + 1];
        let built = if let Some(arc) = seg_o.arc {
            extrude_arc_segment(
                &segments[seg_o.seg_idx],
                seg_o,
                arc,
                start_joint,
                end_joint,
                layer,
                radius,
                z,
                origin,
                tolerance,
                step,
            )
        } else {
            extrude_straight_segment(
                &segments[seg_o.seg_idx],
                seg_o,
                start_joint,
                end_joint,
                layer,
                radius,
                z,
                origin,
                step,
            )
        };
        if let Some(built) = built {
            built_chain.push(built);
        } else {
            // All-or-nothing: never leave an uncapped neighbor next to a fallen-back singleton.
            for item in chain {
                singletons.push(item.seg_idx);
            }
            return;
        }
    }
    chained.extend(built_chain);
}

fn arc_angular_step(radius: f64, tolerance: f64) -> f64 {
    let max_angle = if tolerance >= 0.015 {
        MAX_COARSE_ARC_ANGLE
    } else {
        MAX_FINE_ARC_ANGLE
    };
    if !radius.is_finite() || radius <= 0.0 || !tolerance.is_finite() || tolerance <= 0.0 {
        return max_angle;
    }
    let ratio = (1.0 - (tolerance * 0.5) / radius).clamp(-1.0, 1.0);
    let step = 2.0 * ratio.acos();
    if step.is_finite() && step > 1e-4 {
        step.min(max_angle)
    } else {
        max_angle
    }
}

#[derive(Clone, Copy)]
struct PerimeterVertex {
    point: Point,
    /// `[nx, ny, 0.0, 1.0]` for smooth curved walls; `[0.0; 4]` for crisp sharp corners.
    smooth_normal: [f32; 4],
    external_next: bool,
    sharp_vertical: bool,
}

#[inline]
fn radial_normal(nx: f64, ny: f64) -> [f32; 4] {
    [nx as f32, ny as f32, 0.0, 1.0]
}

const FLAT_NORMAL: [f32; 4] = [0.0, 0.0, 0.0, 0.0];

#[allow(clippy::too_many_arguments)]
fn extrude_straight_segment(
    segment: &Segment,
    seg: OrientedSeg,
    start_joint: JointKind,
    end_joint: JointKind,
    layer: LayerId,
    radius: f64,
    z: [f64; 2],
    origin: Point,
    angular_step: f64,
) -> Option<ChainedSegmentMesh> {
    let mut ring: Vec<PerimeterVertex> = Vec::with_capacity(24);

    // 1. Start boundary at `seg.a` in CCW order (from left side to right side).
    push_start_boundary(&mut ring, seg, start_joint, radius, angular_step);

    // 2. End boundary at `seg.b` in CCW order (from right side to left side).
    push_end_boundary(&mut ring, seg, end_joint, radius, angular_step);

    let n = ring.len();
    if n < 3 {
        return None;
    }

    let mut area2 = 0.0;
    for i in 0..n {
        let p0 = ring[i].point;
        let p1 = ring[(i + 1) % n].point;
        area2 += p0.x * p1.y - p1.x * p0.y;
    }
    if !area2.is_finite() || area2 <= 1e-12 {
        return None;
    }

    let z0 = z[0].min(z[1]);
    let z1 = z[0].max(z[1]);
    let (vertices, bounds) = build_ring_vertices(&ring, z0, z1, origin)?;

    let n_u32 = n as u32;
    let mut indices = Vec::with_capacity((n - 2) * 6 + n * 6);
    let mut edge_lines = Vec::with_capacity(n * 4 + 4);

    for i in 1..(n - 1) {
        indices.extend([0, i as u32, (i + 1) as u32]);
    }
    for i in 1..(n - 1) {
        indices.extend([n_u32, n_u32 + (i + 1) as u32, n_u32 + i as u32]);
    }
    for (i, pv) in ring.iter().enumerate() {
        let next = (i + 1) % n;
        let t0 = i as u32;
        let t1 = next as u32;
        let b0 = n_u32 + t0;
        let b1 = n_u32 + t1;
        if pv.external_next {
            indices.extend([b0, b1, t1, b0, t1, t0]);
            edge_lines.extend([t0, t1, b0, b1]);
        }
        if pv.sharp_vertical {
            edge_lines.extend([t0, b0]);
        }
    }

    Some(ChainedSegmentMesh {
        meta: Identity {
            object: SelectedObject::Segment(segment.id),
            layers: MemberLayers::Single(layer),
            net: segment.net,
            placement: PadPlacement::default(),
            extension: 0.0,
            smooth_round: false,
        },
        bounds,
        mesh: Mesh3d {
            vertices,
            indices,
            round_lods: Vec::new(),
            edges: 0..0,
        },
        edge_lines,
        layer,
    })
}

/// Analytical quad-strip extrusion for a circular arc segment with arbitrary start/end joints.
/// Works for any arc sweep `< 2*PI` without convexity assumptions or Clipper2/CDT overhead.
#[allow(clippy::too_many_arguments)]
fn extrude_arc_segment(
    segment: &Segment,
    seg: OrientedSeg,
    arc: OrientedArc,
    start_joint: JointKind,
    end_joint: JointKind,
    layer: LayerId,
    radius: f64,
    z: [f64; 2],
    origin: Point,
    tolerance: f64,
    cap_angular_step: f64,
) -> Option<ChainedSegmentMesh> {
    let steps = arc_steps(arc.radius + radius, arc.sweep, tolerance);
    let r_left = if arc.sweep > 0.0 {
        arc.radius - radius
    } else {
        arc.radius + radius
    };
    let r_right = if arc.sweep > 0.0 {
        arc.radius + radius
    } else {
        arc.radius - radius
    };

    // Build interior left/right station chains `[0..=steps]` with smooth outward radial normals.
    let mut left_pts = Vec::with_capacity(steps + 1);
    let mut right_pts = Vec::with_capacity(steps + 1);
    let mut left_normals = Vec::with_capacity(steps + 1);
    let mut right_normals = Vec::with_capacity(steps + 1);
    for k in 0..=steps {
        let ang = arc.start + arc.sweep * (k as f64) / (steps as f64);
        let (s, c) = ang.sin_cos();
        left_pts.push(Point::new(
            arc.center.x + r_left * c,
            arc.center.y + r_left * s,
        ));
        right_pts.push(Point::new(
            arc.center.x + r_right * c,
            arc.center.y + r_right * s,
        ));
        if arc.sweep > 0.0 {
            left_normals.push(radial_normal(-c, -s));
            right_normals.push(radial_normal(c, s));
        } else {
            left_normals.push(radial_normal(c, s));
            right_normals.push(radial_normal(-c, -s));
        }
    }

    // Snap start and end stations to the exact shared joint vertices and normals.
    let mut start_cap: Vec<PerimeterVertex> = Vec::new();
    match start_joint {
        JointKind::Free => {
            left_pts[0] = Point::new(
                seg.a.x + radius * seg.n_start.x,
                seg.a.y + radius * seg.n_start.y,
            );
            right_pts[0] = Point::new(
                seg.a.x - radius * seg.n_start.x,
                seg.a.y - radius * seg.n_start.y,
            );
            left_normals[0] = radial_normal(seg.n_start.x, seg.n_start.y);
            right_normals[0] = radial_normal(-seg.n_start.x, -seg.n_start.y);
            push_start_boundary(&mut start_cap, seg, start_joint, radius, cap_angular_step);
        }
        JointKind::Collinear {
            left,
            right,
            normal,
        } => {
            left_pts[0] = left;
            right_pts[0] = right;
            left_normals[0] = radial_normal(normal.x, normal.y);
            right_normals[0] = radial_normal(-normal.x, -normal.y);
        }
        JointKind::Left { m_in, .. } => {
            left_pts[0] = m_in;
            right_pts[0] = Point::new(
                seg.a.x - radius * seg.n_start.x,
                seg.a.y - radius * seg.n_start.y,
            );
            left_normals[0] = FLAT_NORMAL;
            right_normals[0] = radial_normal(-seg.n_start.x, -seg.n_start.y);
            push_start_boundary(&mut start_cap, seg, start_joint, radius, cap_angular_step);
        }
        JointKind::Right { m_in, .. } => {
            left_pts[0] = Point::new(
                seg.a.x + radius * seg.n_start.x,
                seg.a.y + radius * seg.n_start.y,
            );
            right_pts[0] = m_in;
            left_normals[0] = radial_normal(seg.n_start.x, seg.n_start.y);
            right_normals[0] = FLAT_NORMAL;
            push_start_boundary(&mut start_cap, seg, start_joint, radius, cap_angular_step);
        }
    }

    let mut end_cap: Vec<PerimeterVertex> = Vec::new();
    let mut end_sharp_left = false;
    let mut end_sharp_right = false;
    match end_joint {
        JointKind::Free => {
            left_pts[steps] = Point::new(
                seg.b.x + radius * seg.n_end.x,
                seg.b.y + radius * seg.n_end.y,
            );
            right_pts[steps] = Point::new(
                seg.b.x - radius * seg.n_end.x,
                seg.b.y - radius * seg.n_end.y,
            );
            left_normals[steps] = radial_normal(seg.n_end.x, seg.n_end.y);
            right_normals[steps] = radial_normal(-seg.n_end.x, -seg.n_end.y);
            push_end_boundary(&mut end_cap, seg, end_joint, radius, cap_angular_step);
        }
        JointKind::Collinear {
            left,
            right,
            normal,
        } => {
            left_pts[steps] = left;
            right_pts[steps] = right;
            left_normals[steps] = radial_normal(normal.x, normal.y);
            right_normals[steps] = radial_normal(-normal.x, -normal.y);
        }
        JointKind::Left {
            m_in, sharp_inner, ..
        } => {
            left_pts[steps] = m_in;
            right_pts[steps] = Point::new(
                seg.b.x - radius * seg.n_end.x,
                seg.b.y - radius * seg.n_end.y,
            );
            left_normals[steps] = FLAT_NORMAL;
            right_normals[steps] = radial_normal(-seg.n_end.x, -seg.n_end.y);
            end_sharp_left = sharp_inner;
            push_end_boundary(&mut end_cap, seg, end_joint, radius, cap_angular_step);
        }
        JointKind::Right {
            m_in, sharp_inner, ..
        } => {
            left_pts[steps] = Point::new(
                seg.b.x + radius * seg.n_end.x,
                seg.b.y + radius * seg.n_end.y,
            );
            right_pts[steps] = m_in;
            left_normals[steps] = radial_normal(seg.n_end.x, seg.n_end.y);
            right_normals[steps] = FLAT_NORMAL;
            end_sharp_right = sharp_inner;
            push_end_boundary(&mut end_cap, seg, end_joint, radius, cap_angular_step);
        }
    }

    // Verify every strip quad has strictly positive CCW area (no inverted/folded end quads).
    for k in 0..steps {
        let a1 = signed_tri_area2(left_pts[k], right_pts[k], right_pts[k + 1]);
        let a2 = signed_tri_area2(left_pts[k], right_pts[k + 1], left_pts[k + 1]);
        if !a1.is_finite() || !a2.is_finite() || a1 <= 1e-12 || a2 <= 1e-12 {
            return None;
        }
    }

    // Assemble unique 2D vertex table + matching smooth wall normals:
    let cap_extra = start_cap.len() + end_cap.len();
    let mut pts_2d: Vec<Point> = Vec::with_capacity((steps + 1) * 2 + cap_extra);
    let mut normals_2d: Vec<[f32; 4]> = Vec::with_capacity((steps + 1) * 2 + cap_extra);
    pts_2d.extend_from_slice(&left_pts);
    pts_2d.extend_from_slice(&right_pts);
    normals_2d.extend_from_slice(&left_normals);
    normals_2d.extend_from_slice(&right_normals);

    let left_idx = |k: usize| k as u32;
    let right_idx = |k: usize| (steps + 1 + k) as u32;

    let mut start_cap_indices: Vec<u32> = Vec::with_capacity(start_cap.len());
    if start_cap.len() >= 3 {
        start_cap_indices.push(left_idx(0));
        for pv in &start_cap[1..start_cap.len() - 1] {
            let idx = pts_2d.len() as u32;
            pts_2d.push(pv.point);
            normals_2d.push(pv.smooth_normal);
            start_cap_indices.push(idx);
        }
        start_cap_indices.push(right_idx(0));
    }

    let mut end_cap_indices: Vec<u32> = Vec::with_capacity(end_cap.len());
    if end_cap.len() >= 3 {
        end_cap_indices.push(right_idx(steps));
        for pv in &end_cap[1..end_cap.len() - 1] {
            let idx = pts_2d.len() as u32;
            pts_2d.push(pv.point);
            normals_2d.push(pv.smooth_normal);
            end_cap_indices.push(idx);
        }
        end_cap_indices.push(left_idx(steps));
    }

    let n = pts_2d.len();
    let n_u32 = n as u32;
    let z0 = z[0].min(z[1]);
    let z1 = z[0].max(z[1]);

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut vertices = Vec::with_capacity(n * 2);
    for (&p, &normal) in pts_2d.iter().zip(&normals_2d) {
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
        let x = (p.x - origin.x) as f32;
        let y = (p.y - origin.y) as f32;
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        vertices.push(Vertex3d {
            position: [x, y, z1 as f32, 1.0],
            normal,
            owner: [0; 4],
        });
    }
    for (&p, &normal) in pts_2d.iter().zip(&normals_2d) {
        let x = (p.x - origin.x) as f32;
        let y = (p.y - origin.y) as f32;
        vertices.push(Vertex3d {
            position: [x, y, z0 as f32, 1.0],
            normal,
            owner: [0; 4],
        });
    }

    let mut indices = Vec::with_capacity(steps * 24 + (start_cap.len() + end_cap.len()) * 12);
    let mut edge_lines = Vec::with_capacity(steps * 8 + (start_cap.len() + end_cap.len()) * 4);

    // 1. Arc ribbon body quads (top + bottom + left & right external walls + edges).
    for k in 0..steps {
        let l0 = left_idx(k);
        let l1 = left_idx(k + 1);
        let r0 = right_idx(k);
        let r1 = right_idx(k + 1);
        // Top face (CCW).
        indices.extend([l0, r0, r1, l0, r1, l1]);
        // Bottom face (CW from +Z).
        indices.extend([
            n_u32 + l0,
            n_u32 + r1,
            n_u32 + r0,
            n_u32 + l0,
            n_u32 + l1,
            n_u32 + r1,
        ]);
        // Right external wall (`r0 -> r1`).
        indices.extend([n_u32 + r0, n_u32 + r1, r1, n_u32 + r0, r1, r0]);
        edge_lines.extend([r0, r1, n_u32 + r0, n_u32 + r1]);
        // Left external wall (`l1 -> l0`).
        indices.extend([n_u32 + l1, n_u32 + l0, l0, n_u32 + l1, l0, l1]);
        edge_lines.extend([l1, l0, n_u32 + l1, n_u32 + l0]);
    }

    // 2. Start cap / outer corner fan (`start_cap_indices` runs CCW from `left_idx(0)` to `right_idx(0)`).
    if start_cap_indices.len() >= 3 {
        let root = start_cap_indices[0];
        for i in 1..(start_cap_indices.len() - 1) {
            let a = start_cap_indices[i];
            let b = start_cap_indices[i + 1];
            indices.extend([root, a, b]);
            indices.extend([n_u32 + root, n_u32 + b, n_u32 + a]);
        }
        for i in 0..(start_cap_indices.len() - 1) {
            if start_cap[i].external_next {
                let t0 = start_cap_indices[i];
                let t1 = start_cap_indices[i + 1];
                indices.extend([n_u32 + t0, n_u32 + t1, t1, n_u32 + t0, t1, t0]);
                edge_lines.extend([t0, t1, n_u32 + t0, n_u32 + t1]);
            }
        }
    }

    // 3. End cap / outer corner fan (`end_cap_indices` runs CCW from `right_idx(steps)` to `left_idx(steps)`).
    if end_cap_indices.len() >= 3 {
        let root = end_cap_indices[0];
        for i in 1..(end_cap_indices.len() - 1) {
            let a = end_cap_indices[i];
            let b = end_cap_indices[i + 1];
            indices.extend([root, a, b]);
            indices.extend([n_u32 + root, n_u32 + b, n_u32 + a]);
        }
        for i in 0..(end_cap_indices.len() - 1) {
            if end_cap[i].external_next {
                let t0 = end_cap_indices[i];
                let t1 = end_cap_indices[i + 1];
                indices.extend([n_u32 + t0, n_u32 + t1, t1, n_u32 + t0, t1, t0]);
                edge_lines.extend([t0, t1, n_u32 + t0, n_u32 + t1]);
            }
        }
    }
    if end_sharp_left {
        let t = left_idx(steps);
        edge_lines.extend([t, n_u32 + t]);
    }
    if end_sharp_right {
        let t = right_idx(steps);
        edge_lines.extend([t, n_u32 + t]);
    }

    Some(ChainedSegmentMesh {
        meta: Identity {
            object: SelectedObject::Segment(segment.id),
            layers: MemberLayers::Single(layer),
            net: segment.net,
            placement: PadPlacement::default(),
            extension: 0.0,
            smooth_round: false,
        },
        bounds: Bounds3 {
            min: [min_x, min_y, z0],
            max: [max_x, max_y, z1],
        },
        mesh: Mesh3d {
            vertices,
            indices,
            round_lods: Vec::new(),
            edges: 0..0,
        },
        edge_lines,
        layer,
    })
}

fn signed_tri_area2(a: Point, b: Point, c: Point) -> f64 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn build_ring_vertices(
    ring: &[PerimeterVertex],
    z0: f64,
    z1: f64,
    origin: Point,
) -> Option<(Vec<Vertex3d>, Bounds3)> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut vertices = Vec::with_capacity(ring.len() * 2);
    for pv in ring {
        min_x = min_x.min(pv.point.x);
        min_y = min_y.min(pv.point.y);
        max_x = max_x.max(pv.point.x);
        max_y = max_y.max(pv.point.y);
        let x = (pv.point.x - origin.x) as f32;
        let y = (pv.point.y - origin.y) as f32;
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        vertices.push(Vertex3d {
            position: [x, y, z1 as f32, 1.0],
            normal: pv.smooth_normal,
            owner: [0; 4],
        });
    }
    for pv in ring {
        let x = (pv.point.x - origin.x) as f32;
        let y = (pv.point.y - origin.y) as f32;
        vertices.push(Vertex3d {
            position: [x, y, z0 as f32, 1.0],
            normal: pv.smooth_normal,
            owner: [0; 4],
        });
    }
    Some((
        vertices,
        Bounds3 {
            min: [min_x, min_y, z0],
            max: [max_x, max_y, z1],
        },
    ))
}

fn push_start_boundary(
    ring: &mut Vec<PerimeterVertex>,
    seg: OrientedSeg,
    start_joint: JointKind,
    radius: f64,
    angular_step: f64,
) {
    match start_joint {
        JointKind::Free => {
            let start_angle = seg.n_start.y.atan2(seg.n_start.x);
            let steps = (std::f64::consts::PI / angular_step)
                .ceil()
                .clamp(4.0, 48.0) as usize;
            for k in 0..=steps {
                let ang = start_angle + std::f64::consts::PI * (k as f64) / (steps as f64);
                let (s, c) = ang.sin_cos();
                let p = Point::new(seg.a.x + radius * c, seg.a.y + radius * s);
                ring.push(PerimeterVertex {
                    point: p,
                    smooth_normal: radial_normal(c, s),
                    external_next: true,
                    sharp_vertical: false,
                });
            }
        }
        JointKind::Collinear {
            left,
            right,
            normal,
        } => {
            ring.push(PerimeterVertex {
                point: left,
                smooth_normal: radial_normal(normal.x, normal.y),
                external_next: false,
                sharp_vertical: false,
            });
            ring.push(PerimeterVertex {
                point: right,
                smooth_normal: radial_normal(-normal.x, -normal.y),
                external_next: true,
                sharp_vertical: false,
            });
        }
        JointKind::Left {
            m_in,
            o_mid,
            start_angle,
            half_theta,
            ..
        } => {
            ring.push(PerimeterVertex {
                point: m_in,
                smooth_normal: FLAT_NORMAL,
                external_next: false,
                sharp_vertical: false,
            });
            let steps = (half_theta / angular_step).ceil().clamp(1.0, 24.0) as usize;
            let mid_angle = start_angle + half_theta;
            let (ms, mc) = mid_angle.sin_cos();
            ring.push(PerimeterVertex {
                point: o_mid,
                smooth_normal: radial_normal(mc, ms),
                external_next: true,
                sharp_vertical: false,
            });
            for k in 1..steps {
                let ang = mid_angle + half_theta * (k as f64) / (steps as f64);
                let (s, c) = ang.sin_cos();
                let p = Point::new(seg.a.x + radius * c, seg.a.y + radius * s);
                ring.push(PerimeterVertex {
                    point: p,
                    smooth_normal: radial_normal(c, s),
                    external_next: true,
                    sharp_vertical: false,
                });
            }
            let o1 = Point::new(
                seg.a.x - radius * seg.n_start.x,
                seg.a.y - radius * seg.n_start.y,
            );
            ring.push(PerimeterVertex {
                point: o1,
                smooth_normal: radial_normal(-seg.n_start.x, -seg.n_start.y),
                external_next: true,
                sharp_vertical: false,
            });
        }
        JointKind::Right {
            m_in,
            o_mid,
            mid_angle,
            half_theta,
            ..
        } => {
            let o1 = Point::new(
                seg.a.x + radius * seg.n_start.x,
                seg.a.y + radius * seg.n_start.y,
            );
            let o1_angle = mid_angle - half_theta;
            let steps = (half_theta / angular_step).ceil().clamp(1.0, 24.0) as usize;
            ring.push(PerimeterVertex {
                point: o1,
                smooth_normal: radial_normal(seg.n_start.x, seg.n_start.y),
                external_next: true,
                sharp_vertical: false,
            });
            for k in 1..steps {
                let ang = o1_angle + half_theta * (k as f64) / (steps as f64);
                let (s, c) = ang.sin_cos();
                let p = Point::new(seg.a.x + radius * c, seg.a.y + radius * s);
                ring.push(PerimeterVertex {
                    point: p,
                    smooth_normal: radial_normal(c, s),
                    external_next: true,
                    sharp_vertical: false,
                });
            }
            let (ms, mc) = mid_angle.sin_cos();
            ring.push(PerimeterVertex {
                point: o_mid,
                smooth_normal: radial_normal(mc, ms),
                external_next: false,
                sharp_vertical: false,
            });
            ring.push(PerimeterVertex {
                point: m_in,
                smooth_normal: FLAT_NORMAL,
                external_next: true,
                sharp_vertical: false,
            });
        }
    }
}

fn push_end_boundary(
    ring: &mut Vec<PerimeterVertex>,
    seg: OrientedSeg,
    end_joint: JointKind,
    radius: f64,
    angular_step: f64,
) {
    match end_joint {
        JointKind::Free => {
            let start_angle = (-seg.n_end.y).atan2(-seg.n_end.x);
            let steps = (std::f64::consts::PI / angular_step)
                .ceil()
                .clamp(4.0, 48.0) as usize;
            for k in 0..=steps {
                let ang = start_angle + std::f64::consts::PI * (k as f64) / (steps as f64);
                let (s, c) = ang.sin_cos();
                let p = Point::new(seg.b.x + radius * c, seg.b.y + radius * s);
                ring.push(PerimeterVertex {
                    point: p,
                    smooth_normal: radial_normal(c, s),
                    external_next: true,
                    sharp_vertical: false,
                });
            }
        }
        JointKind::Collinear {
            left,
            right,
            normal,
        } => {
            ring.push(PerimeterVertex {
                point: right,
                smooth_normal: radial_normal(-normal.x, -normal.y),
                external_next: false,
                sharp_vertical: false,
            });
            ring.push(PerimeterVertex {
                point: left,
                smooth_normal: radial_normal(normal.x, normal.y),
                external_next: true,
                sharp_vertical: false,
            });
        }
        JointKind::Left {
            m_in,
            o_mid,
            start_angle,
            half_theta,
            sharp_inner,
        } => {
            let o0 = Point::new(
                seg.b.x - radius * seg.n_end.x,
                seg.b.y - radius * seg.n_end.y,
            );
            let steps = (half_theta / angular_step).ceil().clamp(1.0, 24.0) as usize;
            ring.push(PerimeterVertex {
                point: o0,
                smooth_normal: radial_normal(-seg.n_end.x, -seg.n_end.y),
                external_next: true,
                sharp_vertical: false,
            });
            for k in 1..steps {
                let ang = start_angle + half_theta * (k as f64) / (steps as f64);
                let (s, c) = ang.sin_cos();
                let p = Point::new(seg.b.x + radius * c, seg.b.y + radius * s);
                ring.push(PerimeterVertex {
                    point: p,
                    smooth_normal: radial_normal(c, s),
                    external_next: true,
                    sharp_vertical: false,
                });
            }
            let mid_angle = start_angle + half_theta;
            let (ms, mc) = mid_angle.sin_cos();
            ring.push(PerimeterVertex {
                point: o_mid,
                smooth_normal: radial_normal(mc, ms),
                external_next: false,
                sharp_vertical: false,
            });
            ring.push(PerimeterVertex {
                point: m_in,
                smooth_normal: FLAT_NORMAL,
                external_next: true,
                sharp_vertical: sharp_inner,
            });
        }
        JointKind::Right {
            m_in,
            o_mid,
            mid_angle,
            half_theta,
            sharp_inner,
        } => {
            ring.push(PerimeterVertex {
                point: m_in,
                smooth_normal: FLAT_NORMAL,
                external_next: false,
                sharp_vertical: sharp_inner,
            });
            let steps = (half_theta / angular_step).ceil().clamp(1.0, 24.0) as usize;
            let (ms, mc) = mid_angle.sin_cos();
            ring.push(PerimeterVertex {
                point: o_mid,
                smooth_normal: radial_normal(mc, ms),
                external_next: true,
                sharp_vertical: false,
            });
            for k in 1..steps {
                let ang = mid_angle + half_theta * (k as f64) / (steps as f64);
                let (s, c) = ang.sin_cos();
                let p = Point::new(seg.b.x + radius * c, seg.b.y + radius * s);
                ring.push(PerimeterVertex {
                    point: p,
                    smooth_normal: radial_normal(c, s),
                    external_next: true,
                    sharp_vertical: false,
                });
            }
            let o0 = Point::new(
                seg.b.x + radius * seg.n_end.x,
                seg.b.y + radius * seg.n_end.y,
            );
            ring.push(PerimeterVertex {
                point: o0,
                smooth_normal: radial_normal(seg.n_end.x, seg.n_end.y),
                external_next: true,
                sharp_vertical: false,
            });
        }
    }
}
