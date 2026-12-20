//! Analytical 3D extrusion for chained straight traces sharing `(layer, net, width)`.
//!
//! Adjacent straight segments without drill cutouts are joined at degree-2 vertices
//! along the exact angle bisector: the outer corner sweeps a smooth circular arc, the
//! inner corner meets cleanly at the miter point, internal seam walls and seam edge
//! lines are omitted, and every original segment retains its own `Source3d` identity
//! for per-segment picking and highlighting.

use super::{Identity, Mesh3d, Vertex3d};
use pomelo_core::{
    geometry3d::Bounds3,
    interaction::selection::{MemberLayers, SelectedObject},
    model::{LayerId, NetId, Point, Segment},
    pad::PadPlacement,
};
use std::collections::{BTreeMap, HashMap};

/// Cosine threshold matching `edges::FEATURE_COS` for emitting a vertical inner-corner edge.
const SHARP_CORNER_COS: f64 = 0.85;
/// Break chains at extreme hairpins (> ~162 deg) so miters never invert or self-intersect.
const HAIRPIN_DOT_LIMIT: f64 = -0.95;
/// Break chains if the inner miter trim would reach past 49% of either adjacent segment.
const MAX_TRIM_FRACTION: f64 = 0.49;
/// Treat turns with `|sin(theta)| < 1e-6` and `dot > 0` as collinear straight continuations.
const COLLINEAR_SIN_EPS: f64 = 1e-6;

type EndpointKey = (i64, i64);
type GroupKey = (LayerId, NetId, u64);

fn quantize(p: Point) -> EndpointKey {
    // 1 nm quantization in mm coordinates, matching `solid.rs` PRECISION = 6.
    (
        (p.x * 1_000_000.0).round() as i64,
        (p.y * 1_000_000.0).round() as i64,
    )
}

#[derive(Clone, Copy)]
struct OrientedSeg {
    seg_idx: usize,
    a: Point,
    b: Point,
    len: f64,
    t: Point,
    n: Point,
}

impl OrientedSeg {
    fn new(seg_idx: usize, a: Point, b: Point) -> Option<Self> {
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
            len,
            t,
            n,
        })
    }
}

#[derive(Clone, Copy)]
enum JointKind {
    Free,
    Collinear,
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
    let dot = (prev.t.x * next.t.x + prev.t.y * next.t.y).clamp(-1.0, 1.0);
    let cross = prev.t.x * next.t.y - prev.t.y * next.t.x;
    if dot < HAIRPIN_DOT_LIMIT {
        return None;
    }
    if cross.abs() < COLLINEAR_SIN_EPS && dot > 0.0 {
        return Some(JointKind::Collinear);
    }
    let denom = 1.0 + dot;
    if denom <= 1e-9 {
        return None;
    }
    let m = radius * cross.abs() / denom;
    if !m.is_finite() || m >= MAX_TRIM_FRACTION * prev.len.min(next.len) {
        return None;
    }
    let p = prev.b;
    let sharp_inner = dot < SHARP_CORNER_COS;
    if cross > 0.0 {
        let theta = cross.atan2(dot);
        let half_theta = theta * 0.5;
        let m_in = Point::new(
            p.x + radius * prev.n.x - m * prev.t.x,
            p.y + radius * prev.n.y - m * prev.t.y,
        );
        let start_angle = (-prev.n.y).atan2(-prev.n.x);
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
            p.x - radius * prev.n.x - m * prev.t.x,
            p.y - radius * prev.n.y - m * prev.t.y,
        );
        let start_angle = prev.n.y.atan2(prev.n.x);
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

/// Partition eligible straight segments (no arcs, no bond wires, no drill cutouts) into:
/// - `chained`: prebuilt per-segment analytical meshes for every chain of length >= 2;
/// - `singletons`: indices into `segments` that remain standalone and should use instanced capsules.
pub(super) fn build_trace_chains(
    segments: &[Segment],
    eligible_indices: &[usize],
    heights: &std::collections::BTreeMap<LayerId, [f64; 2]>,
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
    let mut endpoints = Vec::with_capacity(group.len());
    for (local, &seg_idx) in group.iter().enumerate() {
        let seg = &segments[seg_idx];
        let ka = quantize(seg.a);
        let kb = quantize(seg.b);
        endpoints.push((ka, kb));
        endpoint_adj.entry(ka).or_default().push((local, false));
        endpoint_adj.entry(kb).or_default().push((local, true));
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
        // Orient s0 entering the shared vertex, s1 leaving the shared vertex.
        let (s0_a, s0_b) = if e0 { (s0.a, s0.b) } else { (s0.b, s0.a) };
        let (s1_a, s1_b) = if e1 { (s1.b, s1.a) } else { (s1.a, s1.b) };
        let (Some(o0), Some(o1)) = (
            OrientedSeg::new(group[l0], s0_a, s0_b),
            OrientedSeg::new(group[l1], s1_a, s1_b),
        ) else {
            continue;
        };
        if compute_joint(o0, o1, radius).is_some() {
            links[l0][usize::from(e0)] = Some((l1, e1));
            links[l1][usize::from(e1)] = Some((l0, e0));
        }
    }

    let mut visited = vec![false; group.len()];

    // Pass 1: open chains starting from any segment with a free end (at least one `None` link).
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
        // Walk forward from the free end (`start_end` is the free end, so we walk out the other end).
        let walk_out = 1 - start_end;
        let chain = walk_chain(
            segments,
            group,
            &links,
            &mut visited,
            start,
            walk_out,
            false,
        );
        emit_chain(
            segments, &chain, false, layer, radius, z, origin, tolerance, chained, singletons,
        );
    }

    // Pass 2: closed loops (every remaining unvisited segment has both ends linked).
    for start in 0..group.len() {
        if visited[start] {
            continue;
        }
        let chain = walk_chain(segments, group, &links, &mut visited, start, 1, true);
        emit_chain(
            segments, &chain, true, layer, radius, z, origin, tolerance, chained, singletons,
        );
    }
}

fn walk_chain(
    segments: &[Segment],
    group: &[usize],
    links: &[[Option<(usize, bool)>; 2]],
    visited: &mut [bool],
    start: usize,
    mut out_end: usize,
    is_loop: bool,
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
        let (a, b) = if out_end == 1 {
            (seg.a, seg.b)
        } else {
            (seg.b, seg.a)
        };
        if let Some(oriented) = OrientedSeg::new(seg_idx, a, b) {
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

    // Compute each vertex's joint ONCE so adjacent segments share bit-identical bisector points.
    // `joints[i]` is the joint at `chain[i].a` (between `chain[i-1]` and `chain[i]`),
    // and for open chains `joints[chain.len()]` is `Free` at `chain.last().b`.
    let mut joints = Vec::with_capacity(chain.len() + 1);
    if closed {
        let wrap = compute_joint(chain[chain.len() - 1], chain[0], radius);
        let Some(first_joint) = wrap else {
            // Unexpected wrap failure: emit as open chain.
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

    for (i, &seg_o) in chain.iter().enumerate() {
        let start_joint = joints[i];
        let end_joint = joints[i + 1];
        if let Some(built) = extrude_chain_segment(
            &segments[seg_o.seg_idx],
            seg_o,
            start_joint,
            end_joint,
            layer,
            radius,
            z,
            origin,
            step,
        ) {
            chained.push(built);
        } else {
            singletons.push(seg_o.seg_idx);
        }
    }
}

fn arc_angular_step(radius: f64, tolerance: f64) -> f64 {
    if !radius.is_finite() || radius <= 0.0 || !tolerance.is_finite() || tolerance <= 0.0 {
        return std::f64::consts::FRAC_PI_4;
    }
    let ratio = (1.0 - tolerance / radius).clamp(-1.0, 1.0);
    let step = 2.0 * ratio.acos();
    if step.is_finite() && step > 1e-4 {
        step
    } else {
        std::f64::consts::FRAC_PI_4
    }
}

#[derive(Clone, Copy)]
struct PerimeterVertex {
    point: Point,
    /// True if the perimeter edge from this vertex to the next vertex is an external boundary
    /// (emits side wall + top/bottom edge lines); false for internal bisector seams.
    external_next: bool,
    /// True if this vertex is a sharp inner miter corner that should emit one vertical crease edge.
    sharp_vertical: bool,
}

#[allow(clippy::too_many_arguments)]
fn extrude_chain_segment(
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
    match start_joint {
        JointKind::Free => {
            let start_angle = seg.n.y.atan2(seg.n.x);
            let steps = (std::f64::consts::PI / angular_step)
                .ceil()
                .clamp(4.0, 32.0) as usize;
            for k in 0..=steps {
                let ang = start_angle + std::f64::consts::PI * (k as f64) / (steps as f64);
                let p = Point::new(seg.a.x + radius * ang.cos(), seg.a.y + radius * ang.sin());
                ring.push(PerimeterVertex {
                    point: p,
                    external_next: true,
                    sharp_vertical: false,
                });
            }
        }
        JointKind::Collinear => {
            let a_left = Point::new(seg.a.x + radius * seg.n.x, seg.a.y + radius * seg.n.y);
            let a_right = Point::new(seg.a.x - radius * seg.n.x, seg.a.y - radius * seg.n.y);
            ring.push(PerimeterVertex {
                point: a_left,
                external_next: false,
                sharp_vertical: false,
            });
            ring.push(PerimeterVertex {
                point: a_right,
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
            // Left turn entering `seg`: inner side is LEFT (`m_in`), outer arc second half is RIGHT (`o_mid -> O1`).
            ring.push(PerimeterVertex {
                point: m_in,
                external_next: false, // seam `m_in -> o_mid`
                sharp_vertical: false,
            });
            let steps = (half_theta / angular_step).ceil().clamp(1.0, 16.0) as usize;
            let mid_angle = start_angle + half_theta;
            ring.push(PerimeterVertex {
                point: o_mid,
                external_next: true,
                sharp_vertical: false,
            });
            for k in 1..steps {
                let ang = mid_angle + half_theta * (k as f64) / (steps as f64);
                let p = Point::new(seg.a.x + radius * ang.cos(), seg.a.y + radius * ang.sin());
                ring.push(PerimeterVertex {
                    point: p,
                    external_next: true,
                    sharp_vertical: false,
                });
            }
            let o1 = Point::new(seg.a.x - radius * seg.n.x, seg.a.y - radius * seg.n.y);
            ring.push(PerimeterVertex {
                point: o1,
                external_next: true, // straight right side `o1 -> end_right`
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
            // Right turn entering `seg`: outer arc second half is LEFT (`O1 -> o_mid` CCW), inner side is RIGHT (`m_in`).
            let o1 = Point::new(seg.a.x + radius * seg.n.x, seg.a.y + radius * seg.n.y);
            let o1_angle = mid_angle - half_theta;
            let steps = (half_theta / angular_step).ceil().clamp(1.0, 16.0) as usize;
            ring.push(PerimeterVertex {
                point: o1,
                external_next: true,
                sharp_vertical: false,
            });
            for k in 1..steps {
                let ang = o1_angle + half_theta * (k as f64) / (steps as f64);
                let p = Point::new(seg.a.x + radius * ang.cos(), seg.a.y + radius * ang.sin());
                ring.push(PerimeterVertex {
                    point: p,
                    external_next: true,
                    sharp_vertical: false,
                });
            }
            ring.push(PerimeterVertex {
                point: o_mid,
                external_next: false, // seam `o_mid -> m_in`
                sharp_vertical: false,
            });
            ring.push(PerimeterVertex {
                point: m_in,
                external_next: true, // straight right side `m_in -> end_right`
                sharp_vertical: false,
            });
        }
    }

    // 2. End boundary at `seg.b` in CCW order (from right side to left side).
    match end_joint {
        JointKind::Free => {
            let start_angle = (-seg.n.y).atan2(-seg.n.x);
            let steps = (std::f64::consts::PI / angular_step)
                .ceil()
                .clamp(4.0, 32.0) as usize;
            for k in 0..=steps {
                let ang = start_angle + std::f64::consts::PI * (k as f64) / (steps as f64);
                let p = Point::new(seg.b.x + radius * ang.cos(), seg.b.y + radius * ang.sin());
                ring.push(PerimeterVertex {
                    point: p,
                    external_next: true,
                    sharp_vertical: false,
                });
            }
        }
        JointKind::Collinear => {
            let b_right = Point::new(seg.b.x - radius * seg.n.x, seg.b.y - radius * seg.n.y);
            let b_left = Point::new(seg.b.x + radius * seg.n.x, seg.b.y + radius * seg.n.y);
            ring.push(PerimeterVertex {
                point: b_right,
                external_next: false,
                sharp_vertical: false,
            });
            ring.push(PerimeterVertex {
                point: b_left,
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
            // Left turn leaving `seg`: outer arc first half is RIGHT (`O0 -> o_mid` CCW), inner side is LEFT (`m_in`).
            let o0 = Point::new(seg.b.x - radius * seg.n.x, seg.b.y - radius * seg.n.y);
            let steps = (half_theta / angular_step).ceil().clamp(1.0, 16.0) as usize;
            ring.push(PerimeterVertex {
                point: o0,
                external_next: true,
                sharp_vertical: false,
            });
            for k in 1..steps {
                let ang = start_angle + half_theta * (k as f64) / (steps as f64);
                let p = Point::new(seg.b.x + radius * ang.cos(), seg.b.y + radius * ang.sin());
                ring.push(PerimeterVertex {
                    point: p,
                    external_next: true,
                    sharp_vertical: false,
                });
            }
            ring.push(PerimeterVertex {
                point: o_mid,
                external_next: false, // seam `o_mid -> m_in`
                sharp_vertical: false,
            });
            ring.push(PerimeterVertex {
                point: m_in,
                external_next: true, // straight left side `m_in -> start_left`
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
            // Right turn leaving `seg`: inner side is RIGHT (`m_in`), outer arc first half is LEFT (`o_mid -> O0` CCW).
            ring.push(PerimeterVertex {
                point: m_in,
                external_next: false, // seam `m_in -> o_mid`
                sharp_vertical: sharp_inner,
            });
            let steps = (half_theta / angular_step).ceil().clamp(1.0, 16.0) as usize;
            ring.push(PerimeterVertex {
                point: o_mid,
                external_next: true,
                sharp_vertical: false,
            });
            for k in 1..steps {
                let ang = mid_angle + half_theta * (k as f64) / (steps as f64);
                let p = Point::new(seg.b.x + radius * ang.cos(), seg.b.y + radius * ang.sin());
                ring.push(PerimeterVertex {
                    point: p,
                    external_next: true,
                    sharp_vertical: false,
                });
            }
            let o0 = Point::new(seg.b.x + radius * seg.n.x, seg.b.y + radius * seg.n.y);
            ring.push(PerimeterVertex {
                point: o0,
                external_next: true, // straight left side `o0 -> start_left`
                sharp_vertical: false,
            });
        }
    }

    let n = ring.len();
    if n < 3 {
        return None;
    }

    // Sanity check: perimeter must have positive signed area (valid non-inverted CCW polygon).
    let mut area2 = 0.0;
    for i in 0..n {
        let p0 = ring[i].point;
        let p1 = ring[(i + 1) % n].point;
        area2 += p0.x * p1.y - p1.x * p0.y;
    }
    if !area2.is_finite() || area2 <= 1e-12 {
        return None;
    }

    // Build welded vertices: `[0..n]` at top `z[1]`, `[n..2*n]` at bottom `z[0]`.
    let z0 = z[0].min(z[1]);
    let z1 = z[0].max(z[1]);
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    let mut vertices = Vec::with_capacity(n * 2);
    for pv in &ring {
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
            normal: [0.0, 0.0, 1.0, 0.0],
            owner: [0; 4],
        });
    }
    for pv in &ring {
        let x = (pv.point.x - origin.x) as f32;
        let y = (pv.point.y - origin.y) as f32;
        vertices.push(Vertex3d {
            position: [x, y, z0 as f32, 1.0],
            normal: [0.0, 0.0, -1.0, 0.0],
            owner: [0; 4],
        });
    }

    let n_u32 = n as u32;
    let mut indices = Vec::with_capacity((n - 2) * 6 + n * 6);
    let mut edge_lines = Vec::with_capacity(n * 4 + 4);

    // Top face fan (CCW, +Z normal).
    for i in 1..(n - 1) {
        indices.extend([0, i as u32, (i + 1) as u32]);
    }
    // Bottom face fan (CW when viewed from +Z, -Z normal).
    for i in 1..(n - 1) {
        indices.extend([n_u32, n_u32 + (i + 1) as u32, n_u32 + i as u32]);
    }
    // External side walls + external perimeter edges only (skip internal bisector seams!).
    for (i, pv) in ring.iter().enumerate() {
        let next = (i + 1) % n;
        let t0 = i as u32;
        let t1 = next as u32;
        let b0 = n_u32 + t0;
        let b1 = n_u32 + t1;
        if pv.external_next {
            // Outward-facing wall quad.
            indices.extend([b0, b1, t1, b0, t1, t0]);
            // Top and bottom outline edges.
            edge_lines.extend([t0, t1, b0, b1]);
        }
        if pv.sharp_vertical {
            edge_lines.extend([t0, b0]);
        }
    }

    let bounds = Bounds3 {
        min: [min_x, min_y, z0],
        max: [max_x, max_y, z1],
    };
    let meta = Identity {
        object: SelectedObject::Segment(segment.id),
        layers: MemberLayers::Single(layer),
        net: segment.net,
        placement: PadPlacement::default(),
        extension: 0.0,
        smooth_round: false,
    };
    Some(ChainedSegmentMesh {
        meta,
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
