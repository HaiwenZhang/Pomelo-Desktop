use super::*;

fn include(bounds: &mut Option<Bounds3>, other: Bounds3) {
    if let Some(bounds) = bounds {
        for i in 0..3 {
            bounds.min[i] = bounds.min[i].min(other.min[i]);
            bounds.max[i] = bounds.max[i].max(other.max[i]);
        }
    } else {
        *bounds = Some(other);
    }
}

impl Builder<'_> {
    fn tile(&self, point: [f64; 3]) -> [i64; 2] {
        [
            (point[0] / self.tile_mm).floor() as i64,
            (point[1] / self.tile_mm).floor() as i64,
        ]
    }

    fn weld(
        &self,
        solid: &PreparedSolid,
        owner: u32,
        absolute: bool,
    ) -> Result<UnpagedMesh, SolidPrepareError> {
        let scratch = solid
            .mesh
            .vertices
            .len()
            .saturating_mul(4 + 64 / 3)
            .saturating_add(solid.mesh.indices.len().saturating_mul(4));
        let limit = self.remaining()?.max_allocation_bytes;
        if scratch > limit {
            return Err(Self::error(SolidError::Limit {
                resource: "page remap bytes",
                actual: scratch,
                limit,
            }));
        }
        let mut vertices = Vec::new();
        vertices
            .try_reserve(solid.mesh.vertices.len() / 3)
            .map_err(|_| Self::error(SolidError::Allocation))?;
        let mut remap = Vec::new();
        remap
            .try_reserve_exact(solid.mesh.vertices.len())
            .map_err(|_| Self::error(SolidError::Allocation))?;
        let mut unique = HashMap::new();
        unique
            .try_reserve(solid.mesh.vertices.len() / 3)
            .map_err(|_| Self::error(SolidError::Allocation))?;
        for (i, v) in solid.mesh.vertices.iter().enumerate() {
            if i.is_multiple_of(1024) {
                self.cancel.check().map_err(|e| Self::error(e.into()))?;
            }
            let position = [
                (v.position[0] - if absolute { self.origin.x } else { 0.0 }) as f32,
                (v.position[1] - if absolute { self.origin.y } else { 0.0 }) as f32,
                v.position[2] as f32,
            ];
            if !position.into_iter().all(f32::is_finite) {
                return Err(Self::error(SolidError::Invalid("GPU_COORDINATES")));
            }
            let key = [
                position[0].to_bits(),
                position[1].to_bits(),
                position[2].to_bits(),
            ];
            let index = if let Some(&index) = unique.get(&key) {
                index
            } else {
                let index = u32::try_from(vertices.len())
                    .map_err(|_| Self::error(SolidError::Invalid("VERTEX_RANGE")))?;
                vertices.push(Vertex3d {
                    position,
                    owner,
                    normal: Vertex3d::pack_normal([v.normal[0], v.normal[1], v.normal[2], 0.0]),
                });
                unique.insert(key, index);
                index
            };
            remap.push(index);
        }
        let mut indices = Vec::new();
        indices
            .try_reserve_exact(solid.mesh.indices.len())
            .map_err(|_| Self::error(SolidError::Allocation))?;
        indices.extend(solid.mesh.indices.iter().map(|&i| remap[i as usize]));
        Ok(UnpagedMesh { vertices, indices })
    }

    fn triangle_bounds(&self, mesh: &UnpagedMesh, triangle: &[u32], absolute: bool) -> Bounds3 {
        let mut bounds = Bounds3 {
            min: [f64::INFINITY; 3],
            max: [f64::NEG_INFINITY; 3],
        };
        for &index in triangle {
            let p = mesh.vertices[index as usize].position;
            let p = [
                f64::from(p[0]) + if absolute { self.origin.x } else { 0.0 },
                f64::from(p[1]) + if absolute { self.origin.y } else { 0.0 },
                f64::from(p[2]),
            ];
            for (i, v) in p.into_iter().enumerate() {
                bounds.min[i] = bounds.min[i].min(v);
                bounds.max[i] = bounds.max[i].max(v);
            }
        }
        bounds
    }

    fn triangle_fits(&self, group: usize, triangle: &[u32], remap: &HashMap<u32, u16>) -> bool {
        let g = &self.groups[group];
        g.indices.len() + 3 <= PAGE_INDICES.min(self.limits.max_indices)
            && g.vertices.len() + triangle.iter().filter(|i| !remap.contains_key(i)).count()
                <= PAGE_VERTICES.min(self.limits.max_vertices)
    }

    fn triangle(
        &mut self,
        mesh: &UnpagedMesh,
        triangle: &[u32],
        group: usize,
        remap: &mut HashMap<u32, u16>,
        absolute: bool,
    ) -> Result<(), SolidPrepareError> {
        let bounds = self.triangle_bounds(mesh, triangle, absolute);
        let g = &mut self.groups[group];
        let before = g.allocation_bytes();
        g.vertices
            .try_reserve(3)
            .map_err(|_| Self::error(SolidError::Allocation))?;
        g.indices
            .try_reserve(3)
            .map_err(|_| Self::error(SolidError::Allocation))?;
        remap
            .try_reserve(3)
            .map_err(|_| Self::error(SolidError::Allocation))?;
        for &i in triangle {
            let index = if let Some(&index) = remap.get(&i) {
                index
            } else {
                let index = g.vertices.len() as u16;
                g.vertices.push(mesh.vertices[i as usize]);
                remap.insert(i, index);
                index
            };
            g.indices.push(index);
        }
        include(&mut g.bounds, bounds);
        self.group_bytes += g.allocation_bytes() - before;
        Ok(())
    }

    fn part(&mut self, source: u32, group: usize, start: u32) -> Result<(), SolidPrepareError> {
        let end = self.groups[group].indices.len() as u32;
        if start == end {
            return Ok(());
        }
        self.parts
            .try_reserve(1)
            .map_err(|_| Self::error(SolidError::Allocation))?;
        let before = self.groups[group].allocation_bytes();
        self.groups[group]
            .sources
            .try_reserve(1)
            .map_err(|_| Self::error(SolidError::Allocation))?;
        self.parts.push(SourcePart3d {
            mesh: group,
            indices: start..end,
        });
        self.groups[group].sources.push(source);
        self.group_bytes += self.groups[group].allocation_bytes() - before;
        Ok(())
    }

    pub(super) fn add_static(
        &mut self,
        result: Result<PreparedSolid, SolidPrepareError>,
        layer: LayerId,
    ) -> Result<(), SolidPrepareError> {
        let solid = match result {
            Ok(s) => s,
            Err(e) => return self.warning(e),
        };
        let Some(bounds) = solid.world_bounds() else {
            return Ok(());
        };
        let id = self.source(
            Identity {
                object: solid.object,
                layers: solid.layers,
                net: solid.net,
                placement: solid.placement,
                extension: 0.0,
                z_offset: 0.0,
                smooth_round: false,
            },
            bounds,
            [0.0, 0.0, 1.0, 0.0],
        )?;
        let mesh = self.weld(&solid, id, true)?;
        drop(solid);
        // Edges of the whole source, each owned by one triangle that uses it.
        let lines = super::edges::feature_edges(&mesh.vertices, &mesh.indices, false);
        self.add_static_mesh_with_bounds(id, bounds, mesh, &lines, layer)
    }

    /// Pack an already-welded world-space (origin-relative) static mesh with explicit
    /// boundary edge lines, bypassing redundant welding and feature-edge detection.
    pub(super) fn add_prebuilt_static(
        &mut self,
        meta: Identity,
        bounds: Bounds3,
        mut mesh: UnpagedMesh,
        lines: &[u32],
        layer: LayerId,
    ) -> Result<(), SolidPrepareError> {
        if mesh.indices.is_empty() {
            return Ok(());
        }
        let id = self.source(meta, bounds, [0.0, 0.0, 1.0, 0.0])?;
        for vertex in &mut mesh.vertices {
            vertex.owner = id;
        }
        self.add_static_mesh_with_bounds(id, bounds, mesh, lines, layer)
    }

    fn add_static_mesh_with_bounds(
        &mut self,
        id: u32,
        bounds: Bounds3,
        mesh: UnpagedMesh,
        lines: &[u32],
        layer: LayerId,
    ) -> Result<(), SolidPrepareError> {
        let tile_min = self.tile(bounds.min);
        let tile_max = self.tile(bounds.max);
        let v_limit = PAGE_VERTICES.min(self.limits.max_vertices);
        let i_limit = PAGE_INDICES.min(self.limits.max_indices);
        if tile_min == tile_max && mesh.vertices.len() <= v_limit && mesh.indices.len() <= i_limit {
            let mut group = if let Some(&g) = self.static_groups.get(&(layer, tile_min)) {
                g
            } else {
                self.static_group(layer, tile_min)?
            };
            if self.groups[group].vertices.len() + mesh.vertices.len() > v_limit
                || self.groups[group].indices.len() + mesh.indices.len() > i_limit
            {
                group = self.static_group(layer, tile_min)?;
            }
            let start = self.groups[group].indices.len() as u32;
            let g = &mut self.groups[group];
            let before = g.allocation_bytes();
            let base = g.vertices.len() as u16;
            g.vertices
                .try_reserve(mesh.vertices.len())
                .map_err(|_| Self::error(SolidError::Allocation))?;
            g.indices
                .try_reserve(mesh.indices.len())
                .map_err(|_| Self::error(SolidError::Allocation))?;
            g.edge_lines
                .try_reserve(lines.len())
                .map_err(|_| Self::error(SolidError::Allocation))?;
            g.vertices.extend(mesh.vertices);
            g.indices
                .extend(mesh.indices.into_iter().map(|i| base + i as u16));
            g.edge_lines.extend(lines.iter().map(|&i| base + i as u16));
            include(&mut g.bounds, bounds);
            self.group_bytes += g.allocation_bytes() - before;
            self.part(id, group, start)?;
            self.sources[id as usize - 1].parts.end = self.parts.len();
            self.remaining()?;
            return Ok(());
        }
        self.add_static_mesh(id, mesh, lines, layer)
    }

    fn add_static_mesh(
        &mut self,
        id: u32,
        mesh: UnpagedMesh,
        lines: &[u32],
        layer: LayerId,
    ) -> Result<(), SolidPrepareError> {
        let mut owned: Vec<(u32, [u32; 2])> = Vec::new();
        if !lines.is_empty() {
            let tri_count = mesh.indices.len() / 3;
            let mut by_edge: HashMap<(u32, u32), u32> =
                HashMap::with_capacity(tri_count.saturating_mul(2));
            for (t, triangle) in mesh.indices.as_chunks::<3>().0.iter().enumerate() {
                for (a, b) in [
                    (triangle[0], triangle[1]),
                    (triangle[1], triangle[2]),
                    (triangle[2], triangle[0]),
                ] {
                    by_edge.entry((a.min(b), a.max(b))).or_insert(t as u32);
                }
            }
            owned.reserve(lines.len() / 2);
            for line in lines.as_chunks::<2>().0 {
                if let Some(&t) = by_edge.get(&(line[0].min(line[1]), line[0].max(line[1]))) {
                    owned.push((t, *line));
                }
            }
            owned.sort_unstable_by_key(|&(t, _)| t);
        }
        let mut tiles: BTreeMap<[i64; 2], Vec<u32>> = BTreeMap::new();
        for (i, triangle) in mesh.indices.as_chunks::<3>().0.iter().enumerate() {
            if i.is_multiple_of(1024) {
                self.cancel.check().map_err(|e| Self::error(e.into()))?;
            }
            let bounds = self.triangle_bounds(&mesh, triangle, true);
            let bin = tiles.entry(self.tile(bounds.center())).or_default();
            bin.try_reserve(1)
                .map_err(|_| Self::error(SolidError::Allocation))?;
            bin.push(i as u32);
        }
        // Flat O(1) vertex remap table cleared incrementally via `touched`.
        let mut remap = vec![u16::MAX; mesh.vertices.len()];
        let mut touched: Vec<u32> = Vec::new();
        let v_limit = PAGE_VERTICES.min(self.limits.max_vertices);
        let i_limit = PAGE_INDICES.min(self.limits.max_indices);
        for (tile, indices) in tiles {
            for &old in &touched {
                remap[old as usize] = u16::MAX;
            }
            touched.clear();
            let mut group = if let Some(&g) = self.static_groups.get(&(layer, tile)) {
                g
            } else {
                self.static_group(layer, tile)?
            };
            let mut start = self.groups[group].indices.len() as u32;
            for (i, &t) in indices.iter().enumerate() {
                if i.is_multiple_of(1024) {
                    self.cancel.check().map_err(|e| Self::error(e.into()))?;
                }
                let triangle = &mesh.indices[t as usize * 3..t as usize * 3 + 3];
                let fits = |g: &Group, remap: &[u16]| {
                    let mut new_verts = 0usize;
                    let [a, b, c] = [triangle[0], triangle[1], triangle[2]];
                    if remap[a as usize] == u16::MAX {
                        new_verts += 1;
                    }
                    if b != a && remap[b as usize] == u16::MAX {
                        new_verts += 1;
                    }
                    if c != a && c != b && remap[c as usize] == u16::MAX {
                        new_verts += 1;
                    }
                    g.indices.len() + 3 <= i_limit && g.vertices.len() + new_verts <= v_limit
                };
                if !fits(&self.groups[group], &remap) {
                    self.part(id, group, start)?;
                    group = self.static_group(layer, tile)?;
                    start = 0;
                    for &old in &touched {
                        remap[old as usize] = u16::MAX;
                    }
                    touched.clear();
                    if !fits(&self.groups[group], &remap) {
                        return Err(Self::error(SolidError::Invalid("PAGE_TRIANGLE_LIMIT")));
                    }
                }
                let bounds = self.triangle_bounds(&mesh, triangle, true);
                let g = &mut self.groups[group];
                let before = g.allocation_bytes();
                g.vertices
                    .try_reserve(3)
                    .map_err(|_| Self::error(SolidError::Allocation))?;
                g.indices
                    .try_reserve(3)
                    .map_err(|_| Self::error(SolidError::Allocation))?;
                for &old in triangle {
                    let mut mapped = remap[old as usize];
                    if mapped == u16::MAX {
                        mapped = g.vertices.len() as u16;
                        g.vertices.push(mesh.vertices[old as usize]);
                        remap[old as usize] = mapped;
                        touched.push(old);
                    }
                    g.indices.push(mapped);
                }
                include(&mut g.bounds, bounds);
                self.group_bytes += g.allocation_bytes() - before;
                if !owned.is_empty() {
                    let pos = owned.partition_point(|&(tri, _)| tri < t);
                    if pos < owned.len() && owned[pos].0 == t {
                        let mut end = pos + 1;
                        while end < owned.len() && owned[end].0 == t {
                            end += 1;
                        }
                        let g = &mut self.groups[group];
                        g.edge_lines
                            .try_reserve((end - pos) * 2)
                            .map_err(|_| Self::error(SolidError::Allocation))?;
                        for &(_, [a, b]) in &owned[pos..end] {
                            let ra = remap[a as usize];
                            let rb = remap[b as usize];
                            if ra != u16::MAX && rb != u16::MAX {
                                g.edge_lines.extend([ra, rb]);
                            }
                        }
                    }
                }
            }
            self.part(id, group, start)?;
        }
        self.sources[id as usize - 1].parts.end = self.parts.len();
        self.remaining()?;
        Ok(())
    }

    fn static_group(&mut self, layer: LayerId, tile: [i64; 2]) -> Result<usize, SolidPrepareError> {
        let group = self.group()?;
        self.groups[group].instances.push(Instance3d {
            transform: [0.0, 0.0, 1.0, 0.0],
            owner: [0; 4],
        });
        self.group_bytes += self.groups[group].allocation_bytes();
        self.instance_bytes += self.groups[group].instances.capacity() * size_of::<Instance3d>();
        self.static_groups.insert((layer, tile), group);
        Ok(group)
    }

    pub(super) fn add_shared(
        &mut self,
        key: [u64; 16],
        meta: Identity,
        prepare: impl FnOnce(SolidLimits) -> Result<PreparedSolid, SolidPrepareError>,
    ) -> Result<(), SolidPrepareError> {
        let groups = if let Some(groups) = self.cache.get(&key) {
            groups.clone()
        } else {
            let solid = match prepare(self.remaining()?) {
                Ok(s) => s,
                Err(e) => return self.warning(e),
            };
            if solid.mesh.indices.is_empty() {
                return Ok(());
            }
            let bounds = solid
                .mesh
                .bounds
                .ok_or_else(|| Self::error(SolidError::Invalid("MESH_BOUNDS")))?;
            let welded = self.weld(&solid, 0, false)?;
            let mut groups = Vec::new();
            let v_limit = PAGE_VERTICES.min(self.limits.max_vertices);
            let i_limit = PAGE_INDICES.min(self.limits.max_indices);
            if welded.vertices.len() <= v_limit && welded.indices.len() <= i_limit {
                let mut indices = Vec::new();
                indices
                    .try_reserve_exact(welded.indices.len())
                    .map_err(|_| Self::error(SolidError::Allocation))?;
                indices.extend(welded.indices.into_iter().map(|i| i as u16));
                let mut mesh = Mesh3d {
                    vertices: welded.vertices,
                    indices,
                    round_lods: vec![],
                    edges: 0..0,
                };
                if meta.smooth_round
                    && !solid
                        .mesh
                        .surfaces
                        .iter()
                        .any(|s| s.kind == pomelo_core::geometry3d::solid::SurfaceKind::HoleWall)
                {
                    mesh.add_round_lods(
                        self.remaining()?
                            .max_allocation_bytes
                            .saturating_sub(solid.mesh.allocation_bytes()),
                        self.cancel,
                    )?;
                }
                if mesh.indices.len() > i_limit {
                    mesh.indices.truncate(mesh.fine_index_count());
                    mesh.round_lods.clear();
                }
                drop(solid);
                let g = self.group()?;
                groups.push(g);
                self.groups[g].vertices = mesh.vertices;
                self.groups[g].indices = mesh.indices;
                self.groups[g].round_lods = mesh.round_lods;
                self.groups[g].bounds = Some(bounds);
                self.groups[g].shared = true;
                self.groups[g].prototype_key = Some(key);
                self.group_bytes += self.groups[g].allocation_bytes();
            } else {
                drop(solid);
                let mut remap = HashMap::new();
                let mut group = self.group()?;
                groups.push(group);
                self.groups[group].shared = true;
                for (i, triangle) in welded.indices.as_chunks::<3>().0.iter().enumerate() {
                    if i.is_multiple_of(1024) {
                        self.cancel.check().map_err(|e| Self::error(e.into()))?;
                    }
                    if !self.triangle_fits(group, triangle, &remap) {
                        group = self.group()?;
                        groups.push(group);
                        self.groups[group].shared = true;
                        remap.clear();
                        if !self.triangle_fits(group, triangle, &remap) {
                            return Err(Self::error(SolidError::Invalid("PAGE_TRIANGLE_LIMIT")));
                        }
                    }
                    self.triangle(&welded, triangle, group, &mut remap, false)?;
                }
            }
            let groups: std::sync::Arc<[usize]> = groups.into();
            self.cache.insert(key, groups.clone());
            groups
        };
        let mut local = None;
        for &g in groups.iter() {
            if let Some(b) = self.groups[g].bounds {
                include(&mut local, b);
            }
        }
        let mut local = local.ok_or_else(|| Self::error(SolidError::Invalid("MESH_BOUNDS")))?;
        local.min[0] -= f64::from(meta.extension);
        local.max[0] += f64::from(meta.extension);
        let placement = meta.placement;
        let (s, c) = placement.angle.sin_cos();
        let transform = [
            (placement.at.x - self.origin.x) as f32,
            (placement.at.y - self.origin.y) as f32,
            c as f32,
            s as f32,
        ];
        let mut bounds = None;
        for p in local.corners() {
            let xy = Point::new(p[0], p[1]).rotate(placement.angle);
            let p = [
                xy.x + placement.at.x,
                xy.y + placement.at.y,
                p[2] + meta.z_offset,
            ];
            include(&mut bounds, Bounds3 { min: p, max: p });
        }
        let extension = meta.extension;
        let z_offset = meta.z_offset;
        let smooth_round = meta.smooth_round;
        let id = self.source(
            meta,
            bounds.ok_or_else(|| Self::error(SolidError::Invalid("SOURCE_BOUNDS")))?,
            transform,
        )?;
        for &g in groups.iter() {
            let before = self.groups[g].allocation_bytes();
            let instances_before = self.groups[g].instances.capacity() * size_of::<Instance3d>();
            self.parts
                .try_reserve(1)
                .map_err(|_| Self::error(SolidError::Allocation))?;
            self.groups[g]
                .sources
                .try_reserve(1)
                .map_err(|_| Self::error(SolidError::Allocation))?;
            self.groups[g]
                .instances
                .try_reserve(1)
                .map_err(|_| Self::error(SolidError::Allocation))?;
            self.parts.push(SourcePart3d {
                mesh: g,
                indices: 0..self.groups[g]
                    .round_lods
                    .first()
                    .map_or(self.groups[g].indices.len() as u32, |lod| lod.indices.start),
            });
            self.groups[g].sources.push(id);
            let flags = u32::from(extension != 0.0) | (u32::from(smooth_round) << 1);
            self.groups[g].instances.push(Instance3d {
                transform,
                owner: [id, flags, extension.to_bits(), (z_offset as f32).to_bits()],
            });
            self.group_bytes += self.groups[g].allocation_bytes() - before;
            self.instance_bytes +=
                self.groups[g].instances.capacity() * size_of::<Instance3d>() - instances_before;
        }
        self.sources[id as usize - 1].parts.end = self.parts.len();
        self.remaining()?;
        Ok(())
    }

    pub(super) fn finish(
        self,
        layers: Vec<LayerId>,
        preview: PreviewStackup,
        allow_empty: bool,
        build_spatial_index: bool,
    ) -> Result<PreparedBoard3d, SolidPrepareError> {
        self.remaining()?;
        let mut meshes = Vec::new();
        let mut shared_keys = Vec::new();
        let mut pages = Vec::new();
        let mut scene_bounds = None;
        meshes
            .try_reserve_exact(self.groups.len())
            .map_err(|_| Self::error(SolidError::Allocation))?;
        if !build_spatial_index {
            shared_keys
                .try_reserve_exact(self.groups.len())
                .map_err(|_| Self::error(SolidError::Allocation))?;
        }
        for source in &self.sources {
            include(&mut scene_bounds, source.bounds);
        }
        for (mesh, mut group) in self.groups.into_iter().enumerate() {
            group.vertices.shrink_to_fit();
            group.indices.shrink_to_fit();
            self.cancel.check().map_err(|e| Self::error(e.into()))?;
            let mut prepared = Mesh3d {
                vertices: group.vertices,
                indices: group.indices,
                round_lods: group.round_lods,
                edges: 0..0,
            };
            if group.shared {
                // Shared prototypes sit at their origin, so round walls get generators.
                prepared.add_edges(true);
            } else {
                prepared.append_edges(group.edge_lines);
            }
            meshes.push(prepared);
            if !build_spatial_index {
                shared_keys.push(group.prototype_key);
            }
            if !group.shared {
                pages
                    .try_reserve(1)
                    .map_err(|_| Self::error(SolidError::Allocation))?;
                pages.push(Page3d {
                    mesh,
                    instances: group.instances,
                    sources: group.sources,
                    bounds: group
                        .bounds
                        .ok_or_else(|| Self::error(SolidError::Invalid("PAGE_BOUNDS")))?,
                });
                continue;
            }
            if group.instances.len() <= 128 && !group.instances.is_empty() {
                let mut bounds = None;
                for &id in &group.sources {
                    include(&mut bounds, self.sources[id as usize - 1].bounds);
                }
                pages
                    .try_reserve(1)
                    .map_err(|_| Self::error(SolidError::Allocation))?;
                pages.push(Page3d {
                    mesh,
                    instances: group.instances,
                    sources: group.sources,
                    bounds: bounds
                        .ok_or_else(|| Self::error(SolidError::Invalid("PAGE_BOUNDS")))?,
                });
                continue;
            }
            let mut tiles: BTreeMap<[i64; 2], Vec<(u32, Instance3d)>> = BTreeMap::new();
            for (id, instance) in group.sources.into_iter().zip(group.instances) {
                let center = self.sources[id as usize - 1].bounds.center();
                let tile = [
                    (center[0] / self.tile_mm).floor() as i64,
                    (center[1] / self.tile_mm).floor() as i64,
                ];
                let bin = tiles.entry(tile).or_default();
                bin.try_reserve(1)
                    .map_err(|_| Self::error(SolidError::Allocation))?;
                bin.push((id, instance));
            }
            for bin in tiles.into_values() {
                for chunk in bin.chunks(PAGE_INSTANCES) {
                    let mut bounds = None;
                    let mut sources = Vec::new();
                    let mut instances = Vec::new();
                    sources
                        .try_reserve_exact(chunk.len())
                        .map_err(|_| Self::error(SolidError::Allocation))?;
                    instances
                        .try_reserve_exact(chunk.len())
                        .map_err(|_| Self::error(SolidError::Allocation))?;
                    for &(id, instance) in chunk {
                        include(&mut bounds, self.sources[id as usize - 1].bounds);
                        sources.push(id);
                        instances.push(instance);
                    }
                    pages
                        .try_reserve(1)
                        .map_err(|_| Self::error(SolidError::Allocation))?;
                    pages.push(Page3d {
                        mesh,
                        instances,
                        sources,
                        bounds: bounds
                            .ok_or_else(|| Self::error(SolidError::Invalid("PAGE_BOUNDS")))?,
                    });
                }
            }
        }
        let base_bytes = meshes
            .iter()
            .map(|m| {
                m.vertices.capacity() * size_of::<Vertex3d>()
                    + m.indices.capacity() * size_of::<u16>()
                    + m.round_lods.capacity() * size_of::<RoundLod3d>()
            })
            .sum::<usize>()
            + pages
                .iter()
                .map(|p: &Page3d| {
                    p.instances.capacity() * size_of::<Instance3d>() + p.sources.capacity() * 4
                })
                .sum::<usize>()
            + self.sources.capacity() * size_of::<Source3d>()
            + self.parts.capacity() * size_of::<SourcePart3d>();
        let (source_index, page_index) = if build_spatial_index {
            let index_bytes = spatial::SpatialIndex3d::estimate_bytes(self.sources.len())
                .saturating_add(spatial::SpatialIndex3d::estimate_bytes(pages.len()));
            if base_bytes.saturating_add(index_bytes) > self.limits.max_allocation_bytes {
                return Err(Self::error(SolidError::Limit {
                    resource: "spatial index bytes",
                    actual: base_bytes.saturating_add(index_bytes),
                    limit: self.limits.max_allocation_bytes,
                }));
            }
            (
                spatial::SpatialIndex3d::build(
                    self.sources.len(),
                    |i| self.sources[i].bounds,
                    self.cancel,
                )?,
                spatial::SpatialIndex3d::build(pages.len(), |i| pages[i].bounds, self.cancel)?,
            )
        } else {
            (
                spatial::SpatialIndex3d::default(),
                spatial::SpatialIndex3d::default(),
            )
        };
        let scene = PreparedBoard3d {
            source_index,
            page_index,
            memory_reservation: None,
            meshes,
            pages,
            parts: self.parts,
            shared_keys,
            sources: self.sources,
            origin: self.origin,
            bounds: scene_bounds
                .or_else(|| {
                    allow_empty.then_some(Bounds3 {
                        min: [0.0; 3],
                        max: [0.0; 3],
                    })
                })
                .ok_or_else(|| Self::error(SolidError::Invalid("EMPTY_3D_BOARD")))?,
            layers,
            warnings: self.warnings,
            warning_count: self.warning_count,
            preview,
        };
        if !scene.meshes.iter().all(Mesh3d::valid_lods) {
            return Err(Self::error(SolidError::Invalid("ROUND_LOD_RANGE")));
        }
        if scene.allocation_bytes() > self.limits.max_allocation_bytes {
            return Err(Self::error(SolidError::Limit {
                resource: "bytes",
                actual: scene.allocation_bytes(),
                limit: self.limits.max_allocation_bytes,
            }));
        }
        Ok(scene)
    }
}
