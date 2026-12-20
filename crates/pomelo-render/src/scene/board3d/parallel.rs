//! Bounded CPU preparation, with a shared process ceiling and disjoint byte allowances.
use super::*;
use pomelo_core::task::preparation::PreparationPermit;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
pub(super) fn worker_limit() -> usize {
    pomelo_core::task::preparation::worker_limit()
}
struct Permit {
    _permit: PreparationPermit,
}
impl Permit {
    fn acquire(cancel: &CancellationToken) -> Result<Self, SolidPrepareError> {
        Ok(Self {
            _permit: PreparationPermit::acquire(cancel).map_err(|e| Builder::error(e.into()))?,
        })
    }
}
fn reserve<T>(out: &mut Vec<T>, count: usize) -> Result<(), SolidPrepareError> {
    out.try_reserve_exact(count)
        .map_err(|_| Builder::error(SolidError::Allocation))
}
fn memory_error(error: &SolidPrepareError) -> bool {
    matches!(
        error,
        SolidPrepareError::Scene(SolidError::Limit { .. } | SolidError::Allocation)
            | SolidPrepareError::Geometry {
                source: SolidError::Limit { .. } | SolidError::Allocation,
                ..
            }
            | SolidPrepareError::Curve {
                source: pomelo_core::geometry::PathError::PointLimit { .. },
                ..
            }
    )
}
impl PreparedBoard3d {
    /// Prepare on at most `max_workers` CPU threads. One requests serial preparation;
    /// the default also reserves CPU capacity for UI/rendering and caps workers at four.
    pub fn preview_with_workers(
        board: &BoardScene,
        preview: PreviewStackup,
        limits: SolidLimits,
        cancel: &CancellationToken,
        max_workers: usize,
    ) -> Result<Self, SolidPrepareError> {
        Self::preview_with_workers_and_layers(board, preview, None, limits, cancel, max_workers)
    }

    pub(super) fn preview_with_workers_and_layers(
        board: &BoardScene,
        preview: PreviewStackup,
        included: Option<&std::collections::BTreeSet<LayerId>>,
        limits: SolidLimits,
        cancel: &CancellationToken,
        max_workers: usize,
    ) -> Result<Self, SolidPrepareError> {
        cancel.check().map_err(|e| Builder::error(e.into()))?;
        let workers = max_workers.clamp(1, worker_limit());
        let work = board
            .segments
            .len()
            .saturating_add(
                board
                    .zones
                    .iter()
                    .map(|z| z.mesh.vertices.len())
                    .sum::<usize>(),
            )
            .saturating_add(board.pins.iter().map(|p| p.pads.len()).sum::<usize>())
            .saturating_add(board.vias.iter().map(|v| v.pads.len() + 1).sum::<usize>());
        if workers > 1 && work >= 10_000 {
            match Self::prepare_parallel(board, preview, included, limits, cancel, workers) {
                // A skewed layer or a small allowance can outgrow its share. Drop all
                // partial outputs before retrying with the original serial budget.
                Err(e) if memory_error(&e) => {}
                result => return result,
            }
        }
        let _permit = Permit::acquire(cancel)?;
        Self::preview_partition(board, preview, limits, cancel, None, included)
    }

    fn prepare_parallel(
        board: &BoardScene,
        preview: PreviewStackup,
        included: Option<&std::collections::BTreeSet<LayerId>>,
        limits: SolidLimits,
        cancel: &CancellationToken,
        workers: usize,
    ) -> Result<Self, SolidPrepareError> {
        let copper_layers: Vec<LayerId> = board
            .layers
            .iter()
            .filter(|l| {
                l.id.is_copper()
                    && l.function != LayerFunction::Dielectric
                    && included.is_none_or(|set| set.contains(&l.id))
            })
            .map(|l| l.id)
            .collect();
        if copper_layers.len() < 2 {
            let _permit = Permit::acquire(cancel)?;
            return Self::preview_partition(board, preview, limits, cancel, None, included);
        }
        // Build shared pin-hole spatial index ONCE and pre-bucket all board elements
        // by layer in a single pass, instead of repeating both per worker layer.
        let shared_holes = SharedHoles::build(board, limits, cancel)?;
        let shared_hole_bytes = shared_holes.allocation_bytes();
        let mut layer_index: HashMap<LayerId, usize> = HashMap::with_capacity(copper_layers.len());
        for (idx, &layer) in copper_layers.iter().enumerate() {
            layer_index.insert(layer, idx);
        }
        let mut buckets: Vec<LayerBucket> = (0..copper_layers.len())
            .map(|_| LayerBucket {
                weight: 1,
                ..Default::default()
            })
            .collect();
        for (seg_idx, segment) in board.segments.iter().enumerate() {
            if seg_idx.is_multiple_of(4096) {
                cancel.check().map_err(|e| Builder::error(e.into()))?;
            }
            if let Some(&idx) = layer_index.get(&segment.layer) {
                buckets[idx].segments.push(seg_idx);
                buckets[idx].weight = buckets[idx].weight.saturating_add(128);
            }
        }
        for (zone_idx, zone) in board.zones.iter().enumerate() {
            if zone_idx.is_multiple_of(256) {
                cancel.check().map_err(|e| Builder::error(e.into()))?;
            }
            if let Some(&idx) = layer_index.get(&zone.layer) {
                buckets[idx].zones.push(zone_idx);
                buckets[idx].weight = buckets[idx]
                    .weight
                    .saturating_add(zone.mesh.vertices.len().saturating_mul(16));
            }
        }
        for (pin_idx, pin) in board.pins.iter().enumerate() {
            if pin_idx.is_multiple_of(1024) {
                cancel.check().map_err(|e| Builder::error(e.into()))?;
            }
            for (pad_idx, pad) in pin.pads.iter().enumerate() {
                if let Some(&idx) = layer_index.get(&pad.layer) {
                    buckets[idx].pin_pads.push((pin_idx, pad_idx));
                    buckets[idx].weight = buckets[idx].weight.saturating_add(32);
                }
            }
        }
        for (via_idx, via) in board.vias.iter().enumerate() {
            if via_idx.is_multiple_of(1024) {
                cancel.check().map_err(|e| Builder::error(e.into()))?;
            }
            for (pad_idx, pad) in via.pads.iter().enumerate() {
                if let Some(&idx) = layer_index.get(&pad.layer) {
                    buckets[idx].via_pads.push((via_idx, pad_idx));
                    buckets[idx].weight = buckets[idx].weight.saturating_add(32);
                }
            }
            if via.drill_shape.plated
                && via.drill_shape.pad().is_some()
                && included.is_none_or(|set| via.pads.iter().any(|p| set.contains(&p.layer)))
            {
                let target_idx = via
                    .start_layer
                    .and_then(|a| layer_index.get(&a).copied())
                    .unwrap_or(0);
                buckets[target_idx].via_bodies.push(via_idx);
                buckets[target_idx].weight = buckets[target_idx].weight.saturating_add(32);
            }
        }
        let mut jobs: Vec<(usize, LayerId, usize)> = copper_layers
            .iter()
            .enumerate()
            .map(|(order, &layer)| (order, layer, buckets[order].weight))
            .collect();
        // Keep up to 128 MiB (or 1/8 on small budgets) for merge metadata and rebuilt spatial indexes.
        let merge_reserve = (limits.max_allocation_bytes / 8).min(128 * 1024 * 1024);
        let allowance = limits
            .max_allocation_bytes
            .saturating_sub(merge_reserve)
            .saturating_sub(shared_hole_bytes);
        jobs.sort_by_key(|j| std::cmp::Reverse(j.2));
        let worker_count = workers.min(jobs.len());
        struct BudgetPool {
            reserved: usize,
            active: usize,
        }
        // Strictly bounds finished_bytes + sum(active_worker_grants) <= allowance while
        // giving each active worker 1/active_slots of remaining headroom instead of 1/N_layers.
        let pool = std::sync::Mutex::new(BudgetPool {
            reserved: 0,
            active: 0,
        });
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let batches = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut spawn_failed = false;
            for _ in 0..worker_count {
                let jobs = &jobs;
                let buckets = &buckets;
                let shared_holes = &shared_holes;
                let pool = &pool;
                let next = &next;
                let failed = &failed;
                let handle = std::thread::Builder::new()
                    .name("pcb-3d-prepare".into())
                    .spawn_scoped(scope, move || {
                        let mut done = Vec::new();
                        loop {
                            if failed.load(Ordering::Relaxed) {
                                break;
                            }
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(&(order, layer, _)) = jobs.get(i) else {
                                break;
                            };
                            let grant = {
                                let mut state = pool.lock().unwrap_or_else(|e| e.into_inner());
                                let idle_slots = worker_count.saturating_sub(state.active).max(1);
                                let remaining_jobs = jobs.len().saturating_sub(i).max(1);
                                let share_div = idle_slots.min(remaining_jobs);
                                let free = allowance.saturating_sub(state.reserved);
                                let grant = free / share_div;
                                state.reserved = state.reserved.saturating_add(grant);
                                state.active += 1;
                                grant
                            };
                            let result = Permit::acquire(cancel).and_then(|_permit| {
                                Self::preview_partition_inner(
                                    board,
                                    preview,
                                    SolidLimits {
                                        max_allocation_bytes: grant,
                                        ..limits
                                    },
                                    cancel,
                                    Some(layer),
                                    included,
                                    Some(shared_holes),
                                    Some(&buckets[order]),
                                    false,
                                )
                            });
                            let actual =
                                result.as_ref().map_or(0, |scene| scene.allocation_bytes());
                            {
                                let mut state = pool.lock().unwrap_or_else(|e| e.into_inner());
                                state.reserved =
                                    state.reserved.saturating_sub(grant).saturating_add(actual);
                                state.active = state.active.saturating_sub(1);
                            }
                            if result.is_err() {
                                failed.store(true, Ordering::Relaxed);
                            }
                            done.push((order, result));
                        }
                        done
                    });
                match handle {
                    Ok(handle) => handles.push(handle),
                    Err(_) => {
                        failed.store(true, Ordering::Relaxed);
                        spawn_failed = true;
                        break;
                    }
                }
            }
            let mut batches = Vec::new();
            let mut panicked = false;
            for handle in handles {
                match handle.join() {
                    Ok(batch) => batches.extend(batch),
                    Err(_) => {
                        failed.store(true, Ordering::Relaxed);
                        panicked = true;
                    }
                }
            }
            if spawn_failed {
                return Err(Builder::error(SolidError::Allocation));
            }
            if panicked {
                return Err(Builder::error(SolidError::Invalid("PREPARATION_WORKER")));
            }
            Ok(batches)
        })?;
        drop(shared_holes);
        drop(buckets);
        cancel.check().map_err(|e| Builder::error(e.into()))?;
        let _merge_permit = Permit::acquire(cancel)?;
        let mut batches = batches;
        batches.sort_by_key(|b| b.0);
        // Resolve every error before merging; partially completed jobs never publish.
        let mut results: Vec<Self> = batches
            .into_iter()
            .map(|(_, r)| r)
            .collect::<Result<_, _>>()?;
        let mut counts = [0usize; 4];
        let mut resident = 0usize;
        for scene in &mut results {
            // Partition indexes are no longer used. Free them before rebuilding.
            scene.source_index = spatial::SpatialIndex3d::default();
            scene.page_index = spatial::SpatialIndex3d::default();
            resident = resident.saturating_add(scene.allocation_bytes());
            for (n, value) in counts.iter_mut().zip([
                scene.meshes.len(),
                scene.pages.len(),
                scene.sources.len(),
                scene.parts.len(),
            ]) {
                *n = n.saturating_add(value);
            }
        }
        let merge_bytes = (128 * size_of::<SolidPrepareError>()
            + jobs.len() * size_of::<LayerId>())
        .saturating_add(counts[0].saturating_mul(size_of::<Mesh3d>()))
        .saturating_add(counts[1].saturating_mul(size_of::<Page3d>()))
        .saturating_add(counts[2].saturating_mul(size_of::<Source3d>()))
        .saturating_add(counts[3].saturating_mul(size_of::<SourcePart3d>()))
        .saturating_add(spatial::SpatialIndex3d::estimate_bytes(counts[2]))
        .saturating_add(spatial::SpatialIndex3d::estimate_bytes(counts[1]));
        if resident.saturating_add(merge_bytes) > limits.max_allocation_bytes {
            return Err(Builder::error(SolidError::Limit {
                resource: "parallel merge bytes",
                actual: resident.saturating_add(merge_bytes),
                limit: limits.max_allocation_bytes,
            }));
        }
        let mut meshes = Vec::new();
        let mut pages = Vec::new();
        let mut sources = Vec::new();
        let mut parts = Vec::new();
        reserve(&mut sources, counts[2])?;
        reserve(&mut parts, counts[3])?;
        let mut warnings = Vec::new();
        reserve(&mut warnings, 128)?;
        let mut warning_count = 0;
        let mut bounds: Option<Bounds3> = None;
        let mut proto_map: HashMap<[u64; 16], usize> = HashMap::new();
        let mut shared_buckets: BTreeMap<usize, Vec<(u32, Instance3d)>> = BTreeMap::new();
        let tile_mm = ((board.bounds.max.x - board.bounds.min.x)
            .max(board.bounds.max.y - board.bounds.min.y)
            / 8.0)
            .clamp(4.0, 64.0);
        for mut scene in results {
            cancel.check().map_err(|e| Builder::error(e.into()))?;
            let source_base = u32::try_from(sources.len())
                .map_err(|_| Builder::error(SolidError::Invalid("MATERIAL_ID_RANGE")))?;
            u32::try_from(sources.len().saturating_add(scene.sources.len()))
                .map_err(|_| Builder::error(SolidError::Invalid("MATERIAL_ID_RANGE")))?;
            let part_base = parts.len();
            let mut mesh_remap = Vec::with_capacity(scene.meshes.len());
            let mut mesh_is_deduped_shared = Vec::with_capacity(scene.meshes.len());
            let shared_keys = std::mem::take(&mut scene.shared_keys);
            for (local_idx, mut mesh) in scene.meshes.into_iter().enumerate() {
                let key = shared_keys.get(local_idx).copied().flatten();
                if let Some(k) = key {
                    if let Some(&existing) = proto_map.get(&k) {
                        mesh_remap.push(existing);
                        mesh_is_deduped_shared.push(true);
                        continue;
                    }
                    let global_idx = meshes.len();
                    proto_map.insert(k, global_idx);
                    meshes.push(mesh);
                    mesh_remap.push(global_idx);
                    mesh_is_deduped_shared.push(true);
                } else {
                    for v in &mut mesh.vertices {
                        if v.owner != 0 {
                            v.owner += source_base;
                        }
                    }
                    let global_idx = meshes.len();
                    meshes.push(mesh);
                    mesh_remap.push(global_idx);
                    mesh_is_deduped_shared.push(false);
                }
            }
            for mut page in scene.pages {
                let local_mesh = page.mesh;
                let global_mesh = mesh_remap[local_mesh];
                for id in &mut page.sources {
                    *id += source_base;
                }
                for instance in &mut page.instances {
                    if instance.owner[0] != 0 {
                        instance.owner[0] += source_base;
                    }
                }
                if mesh_is_deduped_shared[local_mesh] {
                    let bucket = shared_buckets.entry(global_mesh).or_default();
                    bucket
                        .try_reserve(page.instances.len())
                        .map_err(|_| Builder::error(SolidError::Allocation))?;
                    bucket.extend(page.sources.into_iter().zip(page.instances));
                } else {
                    page.mesh = global_mesh;
                    pages
                        .try_reserve(1)
                        .map_err(|_| Builder::error(SolidError::Allocation))?;
                    pages.push(page);
                }
            }
            for source in &mut scene.sources {
                source.parts.start += part_base;
                source.parts.end += part_base;
            }
            for part in &mut scene.parts {
                part.mesh = mesh_remap[part.mesh];
            }
            if !scene.sources.is_empty() {
                if let Some(b) = &mut bounds {
                    for axis in 0..3 {
                        b.min[axis] = b.min[axis].min(scene.bounds.min[axis]);
                        b.max[axis] = b.max[axis].max(scene.bounds.max[axis]);
                    }
                } else {
                    bounds = Some(scene.bounds);
                }
            }
            sources.extend(scene.sources);
            parts.extend(scene.parts);
            warning_count += scene.warning_count;
            warnings.extend(
                scene
                    .warnings
                    .into_iter()
                    .take(128usize.saturating_sub(warnings.len())),
            );
        }
        // Coalesce shared prototype instances across all layers into compact XY-tiled pages.
        for (mesh, items) in shared_buckets {
            cancel.check().map_err(|e| Builder::error(e.into()))?;
            if items.is_empty() {
                continue;
            }
            if items.len() <= 128 {
                let mut page_bounds: Option<Bounds3> = None;
                let mut page_sources = Vec::with_capacity(items.len());
                let mut page_instances = Vec::with_capacity(items.len());
                for (id, instance) in items {
                    let b = sources[id as usize - 1].bounds;
                    if let Some(acc) = &mut page_bounds {
                        for axis in 0..3 {
                            acc.min[axis] = acc.min[axis].min(b.min[axis]);
                            acc.max[axis] = acc.max[axis].max(b.max[axis]);
                        }
                    } else {
                        page_bounds = Some(b);
                    }
                    page_sources.push(id);
                    page_instances.push(instance);
                }
                pages
                    .try_reserve(1)
                    .map_err(|_| Builder::error(SolidError::Allocation))?;
                pages.push(Page3d {
                    mesh,
                    instances: page_instances,
                    sources: page_sources,
                    bounds: page_bounds
                        .ok_or_else(|| Builder::error(SolidError::Invalid("PAGE_BOUNDS")))?,
                });
                continue;
            }
            let mut tiles: BTreeMap<[i64; 2], Vec<(u32, Instance3d)>> = BTreeMap::new();
            for (id, instance) in items {
                let center = sources[id as usize - 1].bounds.center();
                let tile = [
                    (center[0] / tile_mm).floor() as i64,
                    (center[1] / tile_mm).floor() as i64,
                ];
                let bin = tiles.entry(tile).or_default();
                bin.try_reserve(1)
                    .map_err(|_| Builder::error(SolidError::Allocation))?;
                bin.push((id, instance));
            }
            for bin in tiles.into_values() {
                for chunk in bin.chunks(PAGE_INSTANCES) {
                    let mut page_bounds: Option<Bounds3> = None;
                    let mut page_sources = Vec::new();
                    let mut page_instances = Vec::new();
                    reserve(&mut page_sources, chunk.len())?;
                    reserve(&mut page_instances, chunk.len())?;
                    for &(id, instance) in chunk {
                        let b = sources[id as usize - 1].bounds;
                        if let Some(acc) = &mut page_bounds {
                            for axis in 0..3 {
                                acc.min[axis] = acc.min[axis].min(b.min[axis]);
                                acc.max[axis] = acc.max[axis].max(b.max[axis]);
                            }
                        } else {
                            page_bounds = Some(b);
                        }
                        page_sources.push(id);
                        page_instances.push(instance);
                    }
                    pages
                        .try_reserve(1)
                        .map_err(|_| Builder::error(SolidError::Allocation))?;
                    pages.push(Page3d {
                        mesh,
                        instances: page_instances,
                        sources: page_sources,
                        bounds: page_bounds
                            .ok_or_else(|| Builder::error(SolidError::Invalid("PAGE_BOUNDS")))?,
                    });
                }
            }
        }
        meshes.shrink_to_fit();
        pages.shrink_to_fit();
        let source_index =
            spatial::SpatialIndex3d::build(sources.len(), |i| sources[i].bounds, cancel)?;
        let page_index = spatial::SpatialIndex3d::build(pages.len(), |i| pages[i].bounds, cancel)?;
        let scene = Self {
            memory_reservation: None,
            meshes,
            pages,
            parts,
            shared_keys: Vec::new(),
            source_index,
            page_index,
            sources,
            origin: board.bounds.center(),
            bounds: bounds.ok_or(SolidPrepareError::Scene(SolidError::Invalid(
                "EMPTY_3D_BOARD",
            )))?,
            layers: board
                .layers
                .iter()
                .filter(|l| l.id.is_copper() && l.function != LayerFunction::Dielectric)
                .map(|l| l.id)
                .collect(),
            warnings,
            warning_count,
            preview,
        };
        if scene.allocation_bytes() > limits.max_allocation_bytes {
            return Err(SolidPrepareError::Scene(SolidError::Limit {
                resource: "parallel merged bytes",
                actual: scene.allocation_bytes(),
                limit: limits.max_allocation_bytes,
            }));
        }
        Ok(scene)
    }
}
