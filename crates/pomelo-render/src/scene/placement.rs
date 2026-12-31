//! Prepare source placement coverage once; Quickview switches reuse the same geometry.
use crate::{
    copper::{CopperLimits, PreparedCopper},
    tracks::PrepareError,
};
use pomelo_core::{
    copper::{CopperMesh, MeshLimits},
    geometry::flatten_path,
    memory::MemoryReservation,
    model::{BoardScene, NetId, Zone, ZoneKind},
    task::CancellationToken,
};
pub fn prepare(
    scene: &BoardScene,
    limits: CopperLimits,
    cancel: &CancellationToken,
) -> Result<PreparedCopper, PrepareError> {
    prepare_impl(scene, None, limits, cancel)
}

/// Incrementally grow `reservation` as each component body region is triangulated, avoiding any
/// upfront whole-pool lock while keeping intermediate meshes accounted against the shared budget.
pub fn prepare_reserved(
    scene: &BoardScene,
    reservation: &mut MemoryReservation,
    limits: CopperLimits,
    cancel: &CancellationToken,
) -> Result<PreparedCopper, PrepareError> {
    prepare_impl(scene, Some(reservation), limits, cancel)
}

fn prepare_impl(
    scene: &BoardScene,
    mut reservation: Option<&mut MemoryReservation>,
    limits: CopperLimits,
    cancel: &CancellationToken,
) -> Result<PreparedCopper, PrepareError> {
    let mut zones = Vec::new();
    let mut retained = 0usize;
    for component in &scene.components {
        if cancel.is_cancelled() {
            return Err(PrepareError::Cancelled);
        }
        let Some(body) = &component.body else {
            continue;
        };
        for region in &body.regions {
            if zones.len() >= limits.max_zones {
                return Err(PrepareError::Limit {
                    actual: zones.len() + 1,
                    limit: limits.max_zones,
                });
            }
            let mut rings = Vec::new();
            for path in &region.paths {
                let ring =
                    flatten_path(path, 0.001, limits.max_vertices, cancel).map_err(
                        |e| match e {
                            pomelo_core::geometry::PathError::Cancelled => PrepareError::Cancelled,
                            pomelo_core::geometry::PathError::PointLimit { actual, limit } => {
                                PrepareError::Limit { actual, limit }
                            }
                            _ => PrepareError::Invalid(component.id),
                        },
                    )?;
                rings.push(ring);
            }
            let mesh = CopperMesh::build(
                &rings,
                &[],
                &MeshLimits {
                    max_allocation_bytes: limits.max_bytes.saturating_sub(retained),
                    ..Default::default()
                },
                cancel,
            )
            .map_err(|e| match e {
                pomelo_core::copper::MeshError::Cancelled => PrepareError::Cancelled,
                pomelo_core::copper::MeshError::Limit { actual, limit, .. } => {
                    PrepareError::Limit { actual, limit }
                }
                pomelo_core::copper::MeshError::Allocation => PrepareError::Allocation,
                _ => PrepareError::Invalid(component.id),
            })?;
            let mesh_bytes = mesh.allocation_bytes();
            retained = retained.saturating_add(mesh_bytes);
            if retained > limits.max_bytes {
                return Err(PrepareError::Limit {
                    actual: retained,
                    limit: limits.max_bytes,
                });
            }
            if let Some(res) = reservation.as_deref_mut() {
                res.grow(mesh_bytes).map_err(|e| PrepareError::Limit {
                    actual: e.actual,
                    limit: e.limit,
                })?;
            }
            zones.push(Zone {
                id: component.id,
                layer: body.layer,
                net: NetId(0),
                kind: ZoneKind::Unknown,
                paths: vec![],
                mesh,
            });
        }
    }
    let output_limits = CopperLimits {
        max_bytes: limits.max_bytes.saturating_sub(retained),
        ..limits
    };
    if let Some(res) = reservation {
        let output_estimate = zones
            .len()
            .saturating_mul(size_of::<crate::copper::CopperBatch>())
            + retained;
        res.grow(output_estimate).map_err(|e| PrepareError::Limit {
            actual: e.actual,
            limit: e.limit,
        })?;
    }
    PreparedCopper::build(&zones, output_limits, cancel)
}
