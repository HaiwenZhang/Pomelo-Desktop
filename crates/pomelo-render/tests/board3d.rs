use pomelo_core::{
    display::BoardDisplay,
    geometry3d::solid::SolidLimits,
    interaction::camera3d::PickRay3d,
    model::{
        BoardScene, Bounds, DrillShape, Layer, LayerFunction, LayerId, NetId, ObjectId, Pad, Pin,
        Point, Segment, Via,
    },
    selection::SelectedObject,
    task::CancellationToken,
};
use pomelo_render::scene::board3d::{MaterialOptions, PreparedBoard3d, PreviewStackup, ZMap};

#[test]
fn solid_via_pads_share_meshes_while_their_body_profiles_remain_distinct() {
    let mut input = source();
    input.segments.clear();
    input.pins.clear();
    input.vias.truncate(2);
    input.vias[1].drill_shape.rectangular = true;
    let solid = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    let meshes = |id| {
        solid
            .sources
            .iter()
            .filter(|s| s.object == SelectedObject::Via(id))
            .map(|s| solid.parts[s.parts.start].mesh)
            .collect::<Vec<_>>()
    };
    let round = meshes(input.vias[0].id);
    let rectangular = meshes(input.vias[1].id);
    assert_eq!(round.len(), 3);
    assert_eq!(rectangular.len(), 3);
    assert_eq!(
        &round[..2],
        &rectangular[..2],
        "via pads no longer contain drill cutouts"
    );
    assert_ne!(
        round[2], rectangular[2],
        "solid bodies retain their source profile"
    );
}

#[test]
fn board_preparation_keeps_its_shared_memory_reservation_until_the_last_owner_drops() {
    let budget = pomelo_core::memory::MemoryBudget::new(0);
    let mut memory = pomelo_render::preparation_memory::PreparationMemory::new(budget.clone());
    let board = std::sync::Arc::new(
        memory
            .prepare_board3d(
                &source(),
                PreviewStackup::default(),
                &CancellationToken::default(),
            )
            .unwrap(),
    );
    assert_eq!(budget.used(), board.allocation_bytes());
    let frame = board.clone();
    drop(board);
    assert_eq!(budget.used(), frame.allocation_bytes());
    drop(frame);
    assert_eq!(budget.used(), 0);
    let cancelled = CancellationToken::default();
    cancelled.cancel();
    assert!(
        memory
            .prepare_board3d(&source(), PreviewStackup::default(), &cancelled)
            .is_err()
    );
    assert_eq!(budget.used(), 0);
}

#[test]
fn solid_gpu_mesh_reuses_cap_and_wall_positions() {
    let board = PreparedBoard3d::preview(
        &source(),
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    for batch in &board.pages {
        let mesh = &board.meshes[batch.mesh];
        let mut unique = std::collections::BTreeSet::new();
        let mut used = std::collections::BTreeSet::new();
        for &i in &mesh.indices {
            used.insert(i);
            unique.insert(mesh.vertices[i as usize].position.map(f32::to_bits));
        }
        assert_eq!(
            used.len(),
            unique.len(),
            "cap/wall copies must share GPU vertices"
        );
    }
}

fn source() -> BoardScene {
    let layers = (0..2)
        .map(|i| Layer {
            id: LayerId(i),
            name: format!("L{i}"),
            function: LayerFunction::Conductor,
            color: "#cc8800".into(),
            source_flags: None,
        })
        .collect();
    let pins = (0..100)
        .map(|i| Pin {
            id: ObjectId(i + 2),
            owner_id: ObjectId(1000),
            net: NetId(1),
            name: String::new(),
            reference: String::new(),
            at: Point::new(i as f64 * 0.1, 2.0),
            angle: 0.0,
            mirrored: false,
            drill: 0.0,
            drill_shape: DrillShape {
                custom: None,
                rectangular: false,
                width: 0.0,
                height: 0.0,
                plated: false,
            },
            pads: vec![Pad::circle(LayerId(0), 0.5)],
            stackup_region: None,
            die: None,
        })
        .collect();
    let pads: std::sync::Arc<[Pad]> =
        vec![Pad::circle(LayerId(0), 0.5), Pad::circle(LayerId(1), 0.5)].into();
    let vias = (0..10)
        .map(|i| Via {
            id: ObjectId(200 + i),
            net: NetId(1),
            at: Point::new(i as f64, 5.0),
            drill: 0.2,
            drill_shape: DrillShape {
                custom: None,
                rectangular: false,
                width: 0.2,
                height: 0.2,
                plated: true,
            },
            padstack: ObjectId(900),
            padstack_name: String::new(),
            start_layer: Some(LayerId(0)),
            end_layer: Some(LayerId(1)),
            pads: pads.clone(),
            backdrill: None,
            stackup_region: None,
            angle: 0.0,
            mirrored: false,
            finger: None,
        })
        .collect();
    BoardScene {
        layers,
        special_layers: vec![],
        nets: Default::default(),
        segments: vec![Segment {
            id: ObjectId(1),
            track_id: ObjectId(1),
            layer: LayerId(0),
            net: NetId(1),
            a: Point::default(),
            b: Point::new(5.0, 0.0),
            width: 0.2,
            arc: None,
            bond_wire: None,
        }],
        pins,
        components: vec![],
        vias,
        zones: vec![],
        outline: vec![],
        texts: vec![],
        drawing_layers: vec![],
        drawings: vec![],
        bounds: Bounds {
            min: Point::new(-1.0, -1.0),
            max: Point::new(11.0, 6.0),
        },
        diagnostics: vec![],
    }
}

fn square_zone(id: u32, x: f64, size: f64, hole: bool) -> pomelo_core::model::Zone {
    let ring = |x: f64, y: f64, s: f64| {
        vec![
            Point::new(x, y),
            Point::new(x + s, y),
            Point::new(x + s, y + s),
            Point::new(x, y + s),
        ]
    };
    let mut rings = vec![ring(x, 0.0, size)];
    if hole {
        rings.push(ring(x + size * 0.25, size * 0.25, size * 0.5));
    }
    pomelo_core::model::Zone {
        id: ObjectId(id),
        layer: LayerId(0),
        net: NetId(1),
        kind: pomelo_core::model::ZoneKind::Static,
        paths: vec![],
        mesh: pomelo_core::copper::CopperMesh::build(
            &rings,
            &[],
            &pomelo_core::copper::MeshLimits::default(),
            &CancellationToken::default(),
        )
        .unwrap(),
    }
}

#[test]
fn all_via_profiles_are_solid_and_do_not_cut_zones_or_traces() {
    for profile in 0..4 {
        let rectangular = profile == 1;
        let mut input = source();
        input.pins.clear();
        input.vias.truncate(1);
        input.vias[0].at = Point::new(1.5, 1.5);
        input.vias[0].drill_shape = DrillShape {
            custom: None,
            width: 0.4,
            height: if profile == 2 { 0.2 } else { 0.4 },
            plated: true,
            rectangular,
        };
        if profile == 3 {
            input.vias[0].drill_shape.custom =
                Some(std::sync::Arc::new(pomelo_core::model::CustomPadGeometry {
                    contours: vec![vec![
                        Point::new(-0.1, 0.2),
                        Point::new(0.1, 0.2),
                        Point::new(0.2, 0.1),
                        Point::new(0.2, -0.1),
                        Point::new(0.1, -0.2),
                        Point::new(-0.1, -0.2),
                        Point::new(-0.2, -0.1),
                        Point::new(-0.2, 0.1),
                    ]],
                    paths: vec![],
                }));
        }
        input.segments[0].a = Point::new(0.0, 1.5);
        input.segments[0].b = Point::new(3.0, 1.5);
        input.zones = vec![
            square_zone(501, 0.0, 3.0, false),
            square_zone(502, 0.0, 3.0, false),
        ];
        input.zones[1].layer = LayerId(1);
        let solid = PreparedBoard3d::preview(
            &input,
            PreviewStackup::default(),
            SolidLimits::default(),
            &CancellationToken::default(),
        )
        .unwrap();
        let materials =
            solid.materials(&input, &BoardDisplay::default(), &MaterialOptions::plain());
        let ray = |x, y| PickRay3d {
            origin: [x, y, 10.0],
            direction: [0.0, 0.0, -1.0],
            length: 20.0,
        };
        let mut zones_only = materials.clone();
        let mut traces_only = materials.clone();
        for (i, source) in solid.sources.iter().enumerate() {
            if !matches!(source.object, SelectedObject::Zone(_)) {
                zones_only[i + 1][3] = 0.0;
            }
            if !matches!(source.object, SelectedObject::Segment(_)) {
                traces_only[i + 1][3] = 0.0;
            }
        }
        assert!(
            solid
                .pick(ray(1.5, 1.5), &zones_only, Default::default())
                .is_some(),
            "via holes must not cut copper zones"
        );
        assert_eq!(
            solid.pick(ray(1.5, 1.5), &traces_only, Default::default()),
            Some(SelectedObject::Segment(ObjectId(1))),
            "via holes must not cut traces"
        );
        assert!(
            solid
                .pick(ray(1.5, 1.5), &materials, Default::default())
                .is_some(),
            "every via must have a solid center in the preview"
        );
        assert_eq!(
            solid.pick(
                PickRay3d {
                    origin: [2.0, 1.5, 0.0],
                    direction: [-1.0, 0.0, 0.0],
                    length: 1.0
                },
                &materials,
                Default::default()
            ),
            Some(SelectedObject::Via(input.vias[0].id))
        );
        if rectangular {
            assert!(
                solid
                    .pick(ray(1.68, 1.68), &materials, Default::default())
                    .is_some(),
                "rectangular vias must also have a solid center"
            );
        }
        input.vias[0].end_layer = Some(LayerId(0));
        let blind = PreparedBoard3d::preview(
            &input,
            PreviewStackup::default(),
            SolidLimits::default(),
            &CancellationToken::default(),
        )
        .unwrap();
        let materials =
            blind.materials(&input, &BoardDisplay::default(), &MaterialOptions::plain());
        assert_eq!(
            blind.pick(ray(1.5, 1.5), &materials, Default::default()),
            Some(SelectedObject::Segment(ObjectId(1))),
            "blind vias must also leave the trace intact"
        );
    }
}

#[test]
fn pin_holes_remain_cut_out_of_the_3d_preview() {
    let mut input = source();
    input.vias.clear();
    input.pins.truncate(1);
    input.pins[0].at = Point::new(1.5, 1.5);
    input.pins[0].pads.clear();
    input.pins[0].drill_shape.width = 0.4;
    input.pins[0].drill_shape.height = 0.4;
    input.segments.clear();
    input.zones = vec![square_zone(501, 0.0, 3.0, false)];
    let solid = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    let materials = solid.materials(&input, &BoardDisplay::default(), &MaterialOptions::plain());
    assert!(
        solid
            .pick(
                PickRay3d {
                    origin: [1.5, 1.5, 10.0],
                    direction: [0.0, 0.0, -1.0],
                    length: 20.0
                },
                &materials,
                Default::default()
            )
            .is_none()
    );
}

#[test]
fn whole_board_can_exceed_page_limits_and_zone_parts_preserve_triangles_and_holes() {
    use pomelo_render::scene::solid::PreparedSolid;
    let mut input = source();
    input.pins.clear();
    input.vias.clear();
    input.segments.clear();
    input.zones = (0..200)
        .map(|i| square_zone(i + 1, f64::from(i) * 2.0, 1.0, false))
        .collect();
    input.bounds.max = Point::new(401.0, 21.0);
    let limits = SolidLimits {
        max_vertices: 24,
        max_indices: 36,
        ..Default::default()
    };
    let paged = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        limits,
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(paged.sources.len(), 200);
    assert!(paged.vertex_count() > limits.max_vertices && paged.index_count() > limits.max_indices);
    assert!(
        paged
            .meshes
            .iter()
            .all(|m| m.vertices.len() <= 24 && m.triangle_index_count() <= 36)
    );
    input.zones = vec![square_zone(999, 0.0, 20.0, true)];
    input.bounds.max = Point::new(20.0, 20.0);
    let original = PreparedSolid::prepare_zone(
        &input.zones[0],
        [0.765, 0.8],
        0.005,
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert!(board.meshes.len() > 1);
    let source = &board.sources[0];
    let triangles = board.parts[source.parts.clone()]
        .iter()
        .map(|p| (p.indices.end - p.indices.start) as usize)
        .sum::<usize>();
    assert_eq!(
        triangles,
        original.mesh.indices.len(),
        "paging must not add boundary walls or drop triangles"
    );
    let colors = board.materials(&input, &BoardDisplay::default(), &MaterialOptions::plain());
    let ray = |x, y| PickRay3d {
        origin: [x, y, 10.0],
        direction: [0.0, 0.0, -1.0],
        length: 20.0,
    };
    assert_eq!(
        board.pick(ray(10.0, 10.0), &colors, Default::default()),
        None
    );
    assert_eq!(
        board.pick(ray(2.0, 2.0), &colors, Default::default()),
        Some(SelectedObject::Zone(ObjectId(999)))
    );
}

#[test]
fn repeated_pads_and_vias_use_shared_geometry_and_keep_source_identity() {
    let source = source();
    let board = PreparedBoard3d::preview(
        &source,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(board.warning_count, 0);
    assert_eq!(board.sources.len(), 131);
    assert_eq!(board.instance_count(), 131);
    assert!(
        board.meshes.len() <= 5 && board.pages.len() < board.instance_count() / 2,
        "shared shapes must not create one batch per object"
    );
    assert_eq!(
        board
            .sources
            .iter()
            .filter(|s| matches!(s.object, SelectedObject::Pin(_)))
            .count(),
        100
    );
    assert!((board.bounds.max[2] - 0.8).abs() < 1e-9 && (board.bounds.min[2] + 0.8).abs() < 1e-9);
    let materials = board.materials(&source, &BoardDisplay::default(), &MaterialOptions::plain());
    let ray = PickRay3d {
        origin: [2.0, 0.0, 10.0],
        direction: [0.0, 0.0, -1.0],
        length: 20.0,
    };
    assert_eq!(
        board.pick(ray, &materials, Default::default()),
        Some(SelectedObject::Segment(ObjectId(1)))
    );
    let mut display = BoardDisplay::default();
    display.hidden_layers.insert(LayerId(0));
    assert_eq!(
        board.pick(
            ray,
            &board.materials(&source, &display, &MaterialOptions::plain()),
            Default::default()
        ),
        None
    );
    assert_eq!(
        board.pick(ray, &materials, pomelo_core::picking::PickFilter::none()),
        None
    );
    display.global_opacity = 0.0;
    assert_eq!(
        board.pick(
            ray,
            &board.materials(
                &source,
                &display,
                &MaterialOptions {
                    selected: Some(SelectedObject::Segment(ObjectId(1))),
                    ..MaterialOptions::plain()
                }
            ),
            Default::default()
        ),
        None
    );
}

#[test]
fn straight_traces_share_capsules_under_a_bounded_budget_and_pick_stretched_ends() {
    let mut input = source();
    input.pins.clear();
    input.vias.clear();
    input.bounds = Bounds {
        min: Point::new(-1.0, -1.0),
        max: Point::new(2000.0, 1000.0),
    };
    input.segments = (0..5000)
        .map(|i| {
            let a = Point::new((i % 100) as f64 * 20.0, (i / 100) as f64 * 20.0);
            let length = [0.03, 0.75, 8.0][i % 3];
            let angle = (i % 4) as f64 * std::f64::consts::FRAC_PI_4;
            Segment {
                id: ObjectId(i as u32 + 1),
                track_id: ObjectId(i as u32 + 1),
                layer: LayerId(0),
                net: NetId(1),
                a,
                b: Point::new(a.x + length * angle.cos(), a.y + length * angle.sin()),
                width: 0.2,
                arc: None,
                bond_wire: None,
            }
        })
        .collect();
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits {
            max_allocation_bytes: 8 * 1024 * 1024,
            ..Default::default()
        },
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(board.warning_count, 0);
    assert_eq!(board.sources.len(), 5000);
    assert_eq!(board.instance_count(), 5000);
    assert!(
        board
            .pages
            .iter()
            .all(|p| p.instances.len() <= pomelo_render::scene::board3d::PAGE_INSTANCES)
    );
    assert_eq!(board.meshes.len(), 1);
    assert!(board.vertex_count() < 256);
    assert!(board.upload_bytes() < 1024 * 1024);
    let materials = board.materials(&input, &BoardDisplay::default(), &MaterialOptions::plain());
    for (i, segment) in input.segments.iter().enumerate().take(3) {
        let delta = Point::new(segment.b.x - segment.a.x, segment.b.y - segment.a.y);
        let length = segment.a.distance(segment.b);
        for (extra, expected) in [
            (0.04, Some(SelectedObject::Segment(segment.id))),
            (0.15, None),
        ] {
            let p = Point::new(
                segment.b.x + delta.x / length * extra,
                segment.b.y + delta.y / length * extra,
            );
            assert_eq!(
                board.pick(
                    PickRay3d {
                        origin: [p.x, p.y, 10.0],
                        direction: [0.0, 0.0, -1.0],
                        length: 20.0
                    },
                    &materials,
                    Default::default()
                ),
                expected,
                "trace {i}, extension {extra}"
            );
        }
    }
}

#[test]
fn paged_frustum_results_match_bruteforce_and_reduce_local_work() {
    use pomelo_core::interaction::camera3d::{Camera3d, CameraView3d};
    let mut input = source();
    input.bounds.max = Point::new(401.0, 21.0);
    input.pins.clear();
    input.vias.clear();
    input.segments.clear();
    input.zones = (0..200)
        .map(|i| square_zone(i + 1, f64::from(i) * 2.0, 1.0, false))
        .collect();
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    let mut visible = Vec::new();
    for direction in [
        CameraView3d::Top,
        CameraView3d::Bottom,
        CameraView3d::Isometric,
    ] {
        let mut camera = Camera3d::new([10.0, 0.5, 0.0], [0.0, 0.0, 0.0, 1.0], 10.0).unwrap();
        camera.set_view(direction);
        board
            .visible_pages(camera, [100.0; 2], ZMap::linear(5.0), &mut visible)
            .unwrap();
        assert!(visible.len() < board.pages.len() / 2);
        let expected: std::collections::BTreeSet<_> = board
            .pages
            .iter()
            .enumerate()
            .filter_map(|(i, page)| {
                let mut b = page.bounds;
                b.min[2] *= 5.0;
                b.max[2] *= 5.0;
                camera.intersects(b, [100.0; 2]).then_some(i)
            })
            .collect();
        assert_eq!(
            visible
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            expected
        );
    }
}

#[test]
#[ignore = "large synthetic 1x/2x/4x source-count and paged allocation stress"]
fn synthetic_1x_2x_4x_boards_cross_the_old_million_source_ceiling() {
    for count in [300_000, 600_000, 1_200_000] {
        let mut input = source();
        input.pins.clear();
        input.vias.clear();
        input.bounds.max = Point::new(1200.0, 1200.0);
        input.segments = (0..count)
            .map(|i| {
                let a = Point::new((i % 1200) as f64, (i / 1200) as f64);
                Segment {
                    id: ObjectId(i + 1),
                    track_id: ObjectId(i + 1),
                    layer: LayerId(0),
                    net: NetId(1),
                    a,
                    b: Point::new(a.x + 0.5, a.y),
                    width: 0.1,
                    arc: None,
                    bond_wire: None,
                }
            })
            .collect();
        let board = PreparedBoard3d::preview(
            &input,
            PreviewStackup::default(),
            SolidLimits {
                max_allocation_bytes: 512 * 1024 * 1024,
                ..Default::default()
            },
            &CancellationToken::default(),
        )
        .unwrap();
        assert_eq!(board.sources.len(), count as usize);
        assert_eq!(board.instance_count(), count as usize);
        assert_eq!(board.meshes.len(), 1);
        assert!(
            board
                .pages
                .iter()
                .all(|p| p.instances.len() <= pomelo_render::scene::board3d::PAGE_INSTANCES)
        );
        assert!(board.allocation_bytes() <= 512 * 1024 * 1024);
        assert_eq!(
            board.sources.last().unwrap().object,
            SelectedObject::Segment(ObjectId(count))
        );
    }
}

#[test]
fn invalid_preview_and_exhausted_budget_do_not_publish_partial_boards() {
    let source = source();
    let cancel = CancellationToken::default();
    assert!(
        PreparedBoard3d::preview(
            &source,
            PreviewStackup {
                board_mm: 0.01,
                ..Default::default()
            },
            SolidLimits::default(),
            &cancel
        )
        .is_err()
    );
    assert!(
        PreparedBoard3d::preview(
            &source,
            PreviewStackup::default(),
            SolidLimits {
                max_vertices: 1,
                ..Default::default()
            },
            &cancel
        )
        .is_err()
    );
    cancel.cancel();
    assert!(
        PreparedBoard3d::preview(
            &source,
            PreviewStackup::default(),
            SolidLimits::default(),
            &cancel
        )
        .is_err()
    );
}

#[test]
fn parallel_preparation_preserves_geometry_ownership_and_empty_layer_warnings() {
    let mut input = source();
    input.pins.clear();
    input.layers.insert(
        0,
        Layer {
            id: LayerId(2),
            name: "empty".into(),
            function: LayerFunction::Conductor,
            color: "#cc8800".into(),
            source_flags: None,
        },
    );
    let template = input.segments[0].clone();
    input.segments = (0..10_100)
        .map(|i| Segment {
            id: ObjectId(10_000 + i),
            layer: LayerId(i % 2),
            ..template.clone()
        })
        .collect();
    // An invalid span must produce exactly one warning, including in a partition
    // with no valid geometry (the first copper layer owns invalid-span warnings).
    input.vias[0].start_layer = None;
    input.zones = vec![square_zone(99_000, 0., 4., true)];
    let cancel = CancellationToken::default();
    let serial = PreparedBoard3d::preview_with_workers(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &cancel,
        1,
    )
    .unwrap();
    let parallel = PreparedBoard3d::preview_with_workers(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &cancel,
        4,
    )
    .unwrap();
    let signature = |scene: &PreparedBoard3d| {
        let mut result = scene
            .sources
            .iter()
            .map(|s| {
                format!(
                    "{:?}:{:?}:{:?}:{:?}:{:?}",
                    s.object, s.layers, s.bounds, s.transform, s.extension
                )
            })
            .collect::<Vec<_>>();
        result.sort_unstable();
        result
    };
    assert_eq!(signature(&serial), signature(&parallel));
    assert_eq!(serial.bounds, parallel.bounds);
    assert_eq!(serial.index_count(), parallel.index_count());
    assert_eq!(serial.warning_count, parallel.warning_count);
    assert_eq!(parallel.warning_count, 1);
    if std::thread::available_parallelism().map_or(1, usize::from) >= 4 {
        // Confirm this exercised the layer merge instead of silently retrying serial.
        assert_ne!(serial.sources[1].object, parallel.sources[1].object);
    }
    let materials = |scene: &PreparedBoard3d| {
        scene.materials(&input, &BoardDisplay::default(), &MaterialOptions::plain())
    };
    for [x, y] in [
        [0.1, 0.1],
        [2., 2.],
        [3.9, 3.9],
        [0., 5.],
        [9., 5.],
        [20., 20.],
    ] {
        let ray = PickRay3d {
            origin: [x, y, 10.],
            direction: [0., 0., -1.],
            length: 20.,
        };
        assert_eq!(
            serial.pick(
                ray,
                &materials(&serial),
                pomelo_core::picking::PickFilter::default()
            ),
            parallel.pick(
                ray,
                &materials(&parallel),
                pomelo_core::picking::PickFilter::default()
            )
        );
    }

    for page in &parallel.pages {
        let mesh = &parallel.meshes[page.mesh];
        assert!(
            page.sources
                .iter()
                .all(|&id| id > 0 && id as usize <= parallel.sources.len())
        );
        for instance in &page.instances {
            assert!(instance.owner[0] as usize <= parallel.sources.len());
        }
        for vertex in &mesh.vertices {
            assert!(vertex.owner as usize <= parallel.sources.len());
        }
        for &id in &page.sources {
            let source = &parallel.sources[id as usize - 1];
            assert!(
                parallel.parts[source.parts.clone()]
                    .iter()
                    .any(|p| p.mesh == page.mesh)
            );
        }
    }
    // Tight budgets must still produce identical geometry within the limit (falling
    // back to serial when per-worker shares cannot fit).
    let budget = serial.allocation_bytes() * 5 / 4 + 128 * 1024;
    for workers in [2usize, 4] {
        let constrained = PreparedBoard3d::preview_with_workers(
            &input,
            PreviewStackup::default(),
            SolidLimits {
                max_allocation_bytes: budget,
                ..Default::default()
            },
            &cancel,
            workers,
        )
        .unwrap();
        assert!(constrained.allocation_bytes() <= budget);
        assert_eq!(signature(&serial), signature(&constrained));
        assert_eq!(constrained.warning_count, serial.warning_count);
    }
    cancel.cancel();
    assert!(
        PreparedBoard3d::preview_with_workers(
            &input,
            PreviewStackup::default(),
            SolidLimits::default(),
            &cancel,
            4
        )
        .is_err()
    );
}

#[test]
fn round_instance_shading_does_not_smooth_rectangular_or_custom_vias() {
    let mut board = source();
    board.segments.clear();
    board.pins.clear();
    board.vias.truncate(3);
    board.vias[1].drill_shape.rectangular = true;
    board.vias[2].drill_shape.custom =
        Some(std::sync::Arc::new(pomelo_core::model::CustomPadGeometry {
            contours: vec![vec![
                Point::new(-0.1, -0.1),
                Point::new(0.1, -0.1),
                Point::new(0.1, 0.1),
                Point::new(-0.1, 0.1),
            ]],
            paths: vec![],
        }));
    let scene = PreparedBoard3d::preview(
        &board,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    let mut round = 0;
    let mut flat = 0;
    for page in &scene.pages {
        for instance in &page.instances {
            let source = &scene.sources[instance.owner[0] as usize - 1];
            if matches!(
                source.layers,
                pomelo_core::selection::MemberLayers::Span(_, _)
            ) {
                if source.object == SelectedObject::Via(board.vias[0].id) {
                    assert!(instance.is_smooth_round());
                    round += 1;
                } else {
                    assert!(!instance.is_smooth_round());
                    flat += 1;
                }
            }
        }
    }
    assert!(round > 0 && flat > 0);
    assert_eq!(size_of::<pomelo_render::scene::board3d::Instance3d>(), 32);
}

#[test]
fn circle_lod_uses_subpixel_error_and_preserves_full_precision_picking() {
    let mut board = source();
    board.pins.clear();
    board.segments.clear();
    board.vias.truncate(1);
    let scene = PreparedBoard3d::preview(
        &board,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    let mut circles = 0;
    for mesh in &scene.meshes {
        if mesh.round_lods.is_empty() {
            continue;
        }
        circles += 1;
        assert!(mesh.vertices.len() >= 256);
        assert_eq!(mesh.draw_indices(1.).len(), 84);
        assert!(mesh.draw_indices(1000.).len() > mesh.draw_indices(1.).len());
        assert_eq!(
            mesh.draw_indices(f32::INFINITY),
            0..mesh.fine_index_count() as u32
        );
        for lod in &mesh.round_lods {
            assert!(lod.indices.start >= mesh.fine_index_count() as u32);
            assert!(
                mesh.indices[lod.indices.start as usize..lod.indices.end as usize]
                    .iter()
                    .all(|i| (*i as usize) < mesh.vertices.len())
            );
        }
    }
    assert!(circles > 0);
    for part in &scene.parts {
        assert!((part.indices.end as usize) <= scene.meshes[part.mesh].fine_index_count());
    }
}

#[test]
fn dielectric_slabs_fill_each_gap_and_are_never_picked() {
    let input = source();
    let cancel = CancellationToken::default();
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup {
            dielectric: true,
            ..Default::default()
        },
        SolidLimits::default(),
        &cancel,
    )
    .unwrap();
    let slabs: Vec<_> = board.sources.iter().filter(|s| s.dielectric).collect();
    assert_eq!(slabs.len(), board.layers.len() - 1);
    let options = MaterialOptions {
        show_dielectric: true,
        ..MaterialOptions::plain()
    };
    let materials = board.materials(&input, &BoardDisplay::default(), &options);
    for (i, source) in board.sources.iter().enumerate() {
        if source.dielectric {
            assert!(materials[i + 1][3] > 0.0 && materials[i + 1][3] < 1.0);
        }
    }
    // Rays through the middle of the stack hit copper or nothing, never a slab.
    let center = input.bounds.center();
    let ray = PickRay3d {
        origin: [center.x, center.y, 10.0],
        direction: [0.0, 0.0, -1.0],
        length: 20.0,
    };
    let hit = board.pick(ray, &materials, Default::default());
    assert!(hit.is_none_or(|object| {
        !board
            .sources
            .iter()
            .any(|s| s.dielectric && s.object == object)
    }));
    let hidden = board.materials(&input, &BoardDisplay::default(), &MaterialOptions::plain());
    for (i, source) in board.sources.iter().enumerate() {
        if source.dielectric {
            assert_eq!(hidden[i + 1][3], 0.0);
        }
    }
}

#[test]
fn cpu_raster_draws_visible_copper_and_leaves_hidden_scenes_as_background() {
    use pomelo_core::interaction::camera3d::{Camera3d, CameraView3d};
    use pomelo_render::scene::board3d::raster::{RasterRequest, rasterize};
    let input = source();
    let cancel = CancellationToken::default();
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &cancel,
    )
    .unwrap();
    let mut camera = Camera3d::default();
    camera.set_view(CameraView3d::Top);
    let z_map = ZMap::linear(5.0);
    assert!(camera.fit(z_map.bounds(board.bounds), [64.0, 64.0], 2.0));
    let materials = board.materials(&input, &BoardDisplay::default(), &MaterialOptions::plain());
    let background = [0.0, 0.0, 0.0, 1.0];
    fn request(
        camera: Camera3d,
        z_map: ZMap,
        materials: &[[f32; 4]],
        background: [f32; 4],
    ) -> RasterRequest<'_> {
        RasterRequest {
            camera,
            z_map,
            materials,
            size: [64, 64],
            background,
        }
    }
    let image = rasterize(
        &board,
        &request(camera, z_map, &materials, background),
        &cancel,
    )
    .unwrap()
    .unwrap();
    assert_eq!(image.len(), 64 * 64 * 4);
    let drawn = image
        .chunks(4)
        .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
        .count();
    assert!(drawn > 0, "copper must cover some pixels");
    let hidden = vec![[0.0; 4]; materials.len()];
    let empty = rasterize(
        &board,
        &request(camera, z_map, &hidden, background),
        &cancel,
    )
    .unwrap()
    .unwrap();
    assert!(empty.chunks(4).all(|px| px == [0, 0, 0, 255]));
}

#[test]
fn large_zones_split_into_tiles_outline_only_their_boundary() {
    // A zone with a grid of holes triangulates into many triangles across tiles.
    let square = |x: f64, y: f64, s: f64| {
        vec![
            Point::new(x, y),
            Point::new(x + s, y),
            Point::new(x + s, y + s),
            Point::new(x, y + s),
        ]
    };
    let mut rings = vec![square(-60.0, -60.0, 120.0)];
    let holes: Vec<(f64, f64)> = (0..6)
        .flat_map(|i| (0..6).map(move |j| (-50.0 + 18.0 * i as f64, -50.0 + 18.0 * j as f64)))
        .collect();
    rings.extend(holes.iter().map(|(x, y)| square(*x, *y, 4.0)));
    let mut input = source();
    input.segments.clear();
    input.pins.clear();
    input.vias.clear();
    input.zones = vec![pomelo_core::model::Zone {
        id: ObjectId(900),
        layer: LayerId(0),
        net: NetId(1),
        kind: pomelo_core::model::ZoneKind::Static,
        paths: vec![],
        mesh: pomelo_core::copper::CopperMesh::build(
            &rings,
            &[],
            &pomelo_core::copper::MeshLimits::default(),
            &CancellationToken::default(),
        )
        .unwrap(),
    }];
    input.bounds = pomelo_core::model::Bounds {
        min: Point::new(-70.0, -70.0),
        max: Point::new(70.0, 70.0),
    };
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert!(board.meshes.len() > 1, "the zone must be split into tiles");
    let on_ring = |x: f64, y: f64| {
        let near = |a: f64, b: f64| (a - b).abs() < 1e-3;
        let on_square = |sx: f64, sy: f64, s: f64| {
            ((near(x, sx) || near(x, sx + s)) && y >= sy - 1e-3 && y <= sy + s + 1e-3)
                || ((near(y, sy) || near(y, sy + s)) && x >= sx - 1e-3 && x <= sx + s + 1e-3)
        };
        on_square(-60.0, -60.0, 120.0) || holes.iter().any(|(hx, hy)| on_square(*hx, *hy, 4.0))
    };
    let mut lines = 0;
    for mesh in &board.meshes {
        let edges = &mesh.indices[mesh.edges.start as usize..mesh.edges.end as usize];
        for line in edges.chunks(2) {
            // Ring vertices are shared by interior diagonals; test the middle of the edge.
            let a = mesh.vertices[line[0] as usize].position;
            let b = mesh.vertices[line[1] as usize].position;
            let (x, y) = (
                f64::from(a[0] + b[0]) * 0.5 + board.origin.x,
                f64::from(a[1] + b[1]) * 0.5 + board.origin.y,
            );
            assert!(on_ring(x, y), "interior edge through ({x}, {y})");
            lines += 1;
        }
    }
    assert!(lines > 0);
}

fn top_face_area_2d(board: &PreparedBoard3d) -> f64 {
    let z_top = board.bounds.max[2] as f32;
    let mut area = 0.0_f64;
    for page in &board.pages {
        let mesh = &board.meshes[page.mesh];
        let tri_end = mesh.fine_index_count();
        for inst in &page.instances {
            let [tx, ty, c, s] = inst.transform.map(f64::from);
            let ext = if inst.is_capsule() {
                f64::from(f32::from_bits(inst.owner[2]))
            } else {
                0.0
            };
            let world_xy = |v: [f32; 3]| {
                let mut x = f64::from(v[0]);
                if ext != 0.0 {
                    x += x.signum() * ext;
                }
                let y = f64::from(v[1]);
                (c * x - s * y + tx, s * x + c * y + ty)
            };
            for tri in mesh.indices[..tri_end].as_chunks::<3>().0 {
                let a = mesh.vertices[tri[0] as usize].position;
                let b = mesh.vertices[tri[1] as usize].position;
                let d = mesh.vertices[tri[2] as usize].position;
                if (a[2] - z_top).abs() < 1e-4
                    && (b[2] - z_top).abs() < 1e-4
                    && (d[2] - z_top).abs() < 1e-4
                {
                    let (ax, ay) = world_xy(a);
                    let (bx, by) = world_xy(b);
                    let (dx, dy) = world_xy(d);
                    area += 0.5 * ((bx - ax) * (dy - ay) - (by - ay) * (dx - ax)).abs();
                }
            }
        }
    }
    area
}

#[test]
fn chained_same_width_traces_eliminate_joint_overlap_and_preserve_per_segment_picking() {
    let mut input = source();
    input.pins.clear();
    input.vias.clear();
    input.zones.clear();
    input.bounds = Bounds {
        min: Point::new(-2.0, -2.0),
        max: Point::new(14.0, 10.0),
    };
    let make_seg = |id: u32, a: (f64, f64), b: (f64, f64)| Segment {
        id: ObjectId(id),
        track_id: ObjectId(100),
        layer: LayerId(0),
        net: NetId(1),
        a: Point::new(a.0, a.1),
        b: Point::new(b.0, b.1),
        width: 1.0,
        arc: None,
        bond_wire: None,
    };
    // 4-segment chain: collinear at (4,0), 90 deg left at (8,0), 45 deg right at (8,4).
    input.segments = vec![
        make_seg(1, (0.0, 0.0), (4.0, 0.0)),
        make_seg(2, (4.0, 0.0), (8.0, 0.0)),
        make_seg(3, (8.0, 0.0), (8.0, 4.0)),
        make_seg(4, (8.0, 4.0), (11.0, 7.0)),
    ];
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(board.warning_count, 0);
    assert_eq!(board.sources.len(), 4);

    // Exact analytical union area (w = 1.0, r = 0.5):
    // seg1(4) + seg2(4) + seg3(4) + seg4(3*sqrt(2)) = 16.24264 mm of centerline
    // Minus inner miter overlap at 90 deg (-r^2 * tan(45°) + outer quarter arc r^2*pi/4 = r^2*(pi/4 - 1))
    // Minus inner miter overlap at 45 deg (r^2*(pi/8 - tan(22.5°)))
    // Plus two free semicircle caps (+pi*r^2)
    let r = 0.5_f64;
    let total_len = 4.0 + 4.0 + 4.0 + (3.0_f64).hypot(3.0);
    let corner_90 = r * r * (std::f64::consts::FRAC_PI_4 - 1.0);
    let corner_45 = r * r * (std::f64::consts::FRAC_PI_8 - (std::f64::consts::FRAC_PI_8).tan());
    let caps = std::f64::consts::PI * r * r;
    let expected_union_area = total_len * 1.0 + corner_90 + corner_45 + caps;
    let actual_area = top_face_area_2d(&board);
    // Overlapping capsules would add ~3 * pi * r^2 = +2.356 mm^2 of extra area.
    assert!(
        (actual_area - expected_union_area).abs() < 0.03,
        "actual top area {actual_area:.4} != exact union area {expected_union_area:.4} (would be {:.4} with capsule discs)",
        total_len + 4.0 * caps
    );

    // No outline edge may cross through the interior of any joint (4,0), (8,0), (8,4).
    let joints = [(4.0_f64, 0.0_f64), (8.0, 0.0), (8.0, 4.0)];
    let mut edge_count = 0usize;
    for mesh in &board.meshes {
        let edges = &mesh.indices[mesh.edges.start as usize..mesh.edges.end as usize];
        for line in edges.as_chunks::<2>().0 {
            let a = mesh.vertices[line[0] as usize].position;
            let b = mesh.vertices[line[1] as usize].position;
            let mx = f64::from(a[0] + b[0]) * 0.5 + board.origin.x;
            let my = f64::from(a[1] + b[1]) * 0.5 + board.origin.y;
            for &(jx, jy) in &joints {
                let dist = (mx - jx).hypot(my - jy);
                assert!(
                    dist > 0.35,
                    "unexpected interior seam/disc edge with midpoint ({mx:.3}, {my:.3}) near joint ({jx}, {jy})"
                );
            }
            edge_count += 1;
        }
    }
    assert!(edge_count > 0);

    // Every original segment keeps its own pickable identity.
    let display = BoardDisplay::default();
    let materials = board.materials(&input, &display, &MaterialOptions::plain());
    for (x, y, expected_id) in [(2.0, 0.0, 1), (6.0, 0.0, 2), (8.0, 2.0, 3), (9.5, 5.5, 4)] {
        let ray = PickRay3d {
            origin: [x, y, 5.0],
            direction: [0.0, 0.0, -1.0],
            length: 10.0,
        };
        assert_eq!(
            board.pick(ray, &materials, pomelo_core::picking::PickFilter::default()),
            Some(SelectedObject::Segment(ObjectId(expected_id))),
            "ray at ({x}, {y}) must pick Segment({expected_id})"
        );
    }
}

#[test]
fn closed_loop_traces_and_different_net_or_width_joints_behave_correctly() {
    let mut input = source();
    input.pins.clear();
    input.vias.clear();
    input.zones.clear();
    input.bounds = Bounds {
        min: Point::new(-2.0, -2.0),
        max: Point::new(20.0, 10.0),
    };
    let make_seg = |id: u32, net: u32, width: f64, a: (f64, f64), b: (f64, f64)| Segment {
        id: ObjectId(id),
        track_id: ObjectId(id),
        layer: LayerId(0),
        net: NetId(net),
        a: Point::new(a.0, a.1),
        b: Point::new(b.0, b.1),
        width,
        arc: None,
        bond_wire: None,
    };

    // Closed 4x4 square loop of width 1.0 mm (r = 0.5).
    input.segments = vec![
        make_seg(1, 1, 1.0, (0.0, 0.0), (4.0, 0.0)),
        make_seg(2, 1, 1.0, (4.0, 0.0), (4.0, 4.0)),
        make_seg(3, 1, 1.0, (4.0, 4.0), (0.0, 4.0)),
        make_seg(4, 1, 1.0, (0.0, 4.0), (0.0, 0.0)),
    ];
    let loop_board = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(loop_board.warning_count, 0);
    assert_eq!(loop_board.sources.len(), 4);
    // Exact area of 4x4 centerline rounded-outer square of width 1.0:
    // 4 * 4.0 * 1.0 + 4 * 0.25 * (pi/4 - 1) = 16 + pi/4 - 1 = 15.7854 mm^2.
    let expected_loop_area = 16.0 + std::f64::consts::FRAC_PI_4 - 1.0;
    let actual_loop_area = top_face_area_2d(&loop_board);
    assert!(
        (actual_loop_area - expected_loop_area).abs() < 0.03,
        "closed loop area {actual_loop_area:.4} != {expected_loop_area:.4}"
    );

    // Touching segments with different widths or different nets remain separate capsules.
    input.segments = vec![
        make_seg(10, 1, 0.2, (10.0, 0.0), (14.0, 0.0)),
        make_seg(11, 1, 0.4, (14.0, 0.0), (18.0, 0.0)),
        make_seg(12, 2, 0.4, (18.0, 0.0), (18.0, 4.0)),
    ];
    let diff_board = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(diff_board.warning_count, 0);
    assert_eq!(diff_board.sources.len(), 3);
    assert_eq!(diff_board.instance_count(), 3);
}

#[test]
fn arc_line_and_arc_arc_chains_eliminate_joint_discs_and_preserve_picking() {
    use pomelo_core::model::Arc;
    let mut input = source();
    input.pins.clear();
    input.vias.clear();
    input.zones.clear();
    input.bounds = Bounds {
        min: Point::new(-2.0, -2.0),
        max: Point::new(16.0, 12.0),
    };
    let w = 1.0_f64;
    let r = w * 0.5;
    let arc_r = 2.0_f64;
    // Line (0,0)->(4,0) -> tangent 90° CCW arc centered at (4,2) to (6,2)
    // -> tangent 90° CW arc centered at (8,2) from (6,2) to (8,4) -> tangent line (8,4)->(12,4).
    input.segments = vec![
        Segment {
            id: ObjectId(1),
            track_id: ObjectId(10),
            layer: LayerId(0),
            net: NetId(1),
            a: Point::new(0.0, 0.0),
            b: Point::new(4.0, 0.0),
            width: w,
            arc: None,
            bond_wire: None,
        },
        Segment {
            id: ObjectId(2),
            track_id: ObjectId(10),
            layer: LayerId(0),
            net: NetId(1),
            a: Point::new(4.0, 0.0),
            b: Point::new(6.0, 2.0),
            width: w,
            arc: Some(Arc {
                center: Point::new(4.0, 2.0),
                radius: arc_r,
                start: -std::f64::consts::FRAC_PI_2,
                sweep: std::f64::consts::FRAC_PI_2,
            }),
            bond_wire: None,
        },
        // Store reversed orientation in source to verify chain reversal works for arcs too!
        Segment {
            id: ObjectId(3),
            track_id: ObjectId(10),
            layer: LayerId(0),
            net: NetId(1),
            a: Point::new(8.0, 4.0),
            b: Point::new(6.0, 2.0),
            width: w,
            arc: Some(Arc {
                center: Point::new(8.0, 2.0),
                radius: arc_r,
                start: std::f64::consts::FRAC_PI_2,
                sweep: std::f64::consts::FRAC_PI_2,
            }),
            bond_wire: None,
        },
        Segment {
            id: ObjectId(4),
            track_id: ObjectId(10),
            layer: LayerId(0),
            net: NetId(1),
            a: Point::new(8.0, 4.0),
            b: Point::new(12.0, 4.0),
            width: w,
            arc: None,
            bond_wire: None,
        },
    ];
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(),
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(board.warning_count, 0);
    assert_eq!(board.sources.len(), 4);

    // Exact analytical union area:
    // Line 1 (4*1) + 90° arc (pi/2 * 2 * 1) + 90° arc (pi/2 * 2 * 1) + Line 4 (4*1) + 2 free caps (pi*r^2)
    // = 8 + 2*pi + 0.25*pi = 8 + 2.25*pi = 15.0686 mm^2.
    // With unchained round-capped arcs/lines, 3 overlapping joint discs would add +3*pi*r^2 = +2.356 mm^2!
    let expected_area = 8.0 + 2.0 * std::f64::consts::PI * 1.0 + std::f64::consts::PI * r * r;
    let actual_area = top_face_area_2d(&board);
    assert!(
        (actual_area - expected_area).abs() < 0.05,
        "arc-line/arc-arc top area {actual_area:.4} != exact union {expected_area:.4} (discs would give {:.4})",
        expected_area + 3.0 * std::f64::consts::PI * r * r
    );

    // Zero interior seam edges near the 3 joints: (4,0) line-arc, (6,2) arc-arc, (8,4) arc-line.
    let joints = [(4.0_f64, 0.0_f64), (6.0, 2.0), (8.0, 4.0)];
    for mesh in &board.meshes {
        let edges = &mesh.indices[mesh.edges.start as usize..mesh.edges.end as usize];
        for line in edges.as_chunks::<2>().0 {
            let a = mesh.vertices[line[0] as usize].position;
            let b = mesh.vertices[line[1] as usize].position;
            let mx = f64::from(a[0] + b[0]) * 0.5 + board.origin.x;
            let my = f64::from(a[1] + b[1]) * 0.5 + board.origin.y;
            for &(jx, jy) in &joints {
                let dist = (mx - jx).hypot(my - jy);
                assert!(
                    dist > 0.35,
                    "unexpected interior seam/disc edge with midpoint ({mx:.3}, {my:.3}) near joint ({jx}, {jy})"
                );
            }
        }
    }

    // Per-segment picking hits each original segment (line 1, arc 2, reversed arc 3, line 4).
    let display = BoardDisplay::default();
    let materials = board.materials(&input, &display, &MaterialOptions::plain());
    let arc2_mid = (
        4.0 + arc_r * (-std::f64::consts::FRAC_PI_4).cos(),
        2.0 + arc_r * (-std::f64::consts::FRAC_PI_4).sin(),
    );
    let arc3_mid = (
        8.0 + arc_r * (3.0 * std::f64::consts::FRAC_PI_4).cos(),
        2.0 + arc_r * (3.0 * std::f64::consts::FRAC_PI_4).sin(),
    );
    for (x, y, expected_id) in [
        (2.0, 0.0, 1),
        (arc2_mid.0, arc2_mid.1, 2),
        (arc3_mid.0, arc3_mid.1, 3),
        (10.0, 4.0, 4),
    ] {
        let ray = PickRay3d {
            origin: [x, y, 5.0],
            direction: [0.0, 0.0, -1.0],
            length: 10.0,
        };
        assert_eq!(
            board.pick(ray, &materials, pomelo_core::picking::PickFilter::default()),
            Some(SelectedObject::Segment(ObjectId(expected_id))),
            "ray at ({x:.3}, {y:.3}) must pick Segment({expected_id})"
        );
    }
}

#[test]
fn small_radius_arcs_enforce_angular_subdivision_and_encode_smooth_wall_normals() {
    use pomelo_core::model::Arc;
    let mut input = source();
    input.pins.clear();
    input.vias.clear();
    input.zones.clear();
    input.bounds = Bounds {
        min: Point::new(-1.0, -1.0),
        max: Point::new(4.0, 4.0),
    };
    let w = 0.1_f64;
    let arc_r = 0.2_f64;
    // Small-radius 45 deg bend connecting two straight traces: previously only 2 steps!
    let end_ang = -std::f64::consts::FRAC_PI_2 + std::f64::consts::FRAC_PI_4;
    let arc_end = Point::new(1.0 + arc_r * end_ang.cos(), arc_r + arc_r * end_ang.sin());
    let out_dir = Point::new(-end_ang.sin(), end_ang.cos());
    input.segments = vec![
        Segment {
            id: ObjectId(1),
            track_id: ObjectId(1),
            layer: LayerId(0),
            net: NetId(1),
            a: Point::new(0.0, 0.0),
            b: Point::new(1.0, 0.0),
            width: w,
            arc: None,
            bond_wire: None,
        },
        Segment {
            id: ObjectId(2),
            track_id: ObjectId(1),
            layer: LayerId(0),
            net: NetId(1),
            a: Point::new(1.0, 0.0),
            b: arc_end,
            width: w,
            arc: Some(Arc {
                center: Point::new(1.0, arc_r),
                radius: arc_r,
                start: -std::f64::consts::FRAC_PI_2,
                sweep: std::f64::consts::FRAC_PI_4,
            }),
            bond_wire: None,
        },
        Segment {
            id: ObjectId(3),
            track_id: ObjectId(1),
            layer: LayerId(0),
            net: NetId(1),
            a: arc_end,
            b: Point::new(arc_end.x + out_dir.x, arc_end.y + out_dir.y),
            width: w,
            arc: None,
            bond_wire: None,
        },
    ];

    let fine = PreparedBoard3d::preview(
        &input,
        PreviewStackup::default(), // chord_mm = 0.005 -> <= 7.5 deg step (6 steps for 45 deg)
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    let coarse = PreparedBoard3d::preview(
        &input,
        PreviewStackup {
            chord_mm: 0.02,
            ..PreviewStackup::default()
        },
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(fine.warning_count, 0);
    assert_eq!(coarse.warning_count, 0);
    // Fine mode must have strictly more vertices than coarse mode and >= 6 steps on the 45° arc.
    assert!(
        fine.vertex_count() > coarse.vertex_count(),
        "fine ({}) should be more subdivided than coarse ({})",
        fine.vertex_count(),
        coarse.vertex_count()
    );
    // Arc segment (source id 2) should have >= 6 steps -> at least 7 stations * 4 verts = 28 verts
    // and every curved vertex must carry a unit-length horizontal smooth normal (w == 1.0).
    let arc_source = fine
        .sources
        .iter()
        .find(|s| s.object == SelectedObject::Segment(ObjectId(2)))
        .expect("arc source");
    let mut smooth_verts = 0usize;
    for part in &fine.parts[arc_source.parts.clone()] {
        let mesh = &fine.meshes[part.mesh];
        for &idx in &mesh.indices[part.indices.start as usize..part.indices.end as usize] {
            let n = mesh.vertices[idx as usize].unpack_normal();
            if n[3] > 0.99 {
                let len = n[0].hypot(n[1]);
                assert!(
                    (len - 1.0).abs() < 1e-4 && n[2].abs() < 1e-6,
                    "smooth arc normal must be unit horizontal: {n:?}"
                );
                smooth_verts += 1;
            }
        }
    }
    assert!(
        smooth_verts >= 6 * 12,
        "expected >= 6 subdivided steps with smooth normals on 45° arc, got {smooth_verts} refs"
    );
}

#[test]
fn patch_hover_materials_matches_full_materials_across_transitions() {
    let input = source();
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup {
            dielectric: true,
            ..PreviewStackup::default()
        },
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    let display = BoardDisplay::default();
    let mut related = std::collections::BTreeSet::new();
    let secondary = std::collections::BTreeSet::new();
    let seg = SelectedObject::Segment(ObjectId(1));
    let pin = SelectedObject::Pin(ObjectId(2));
    let via = SelectedObject::Via(ObjectId(3));
    related.insert(pin);

    for mode in [
        pomelo_core::display3d::RenderMode3d::Default,
        pomelo_core::display3d::RenderMode3d::Wireframe,
        pomelo_core::display3d::RenderMode3d::Solid,
    ] {
        let mut prev_hover = None;
        let base_opts = MaterialOptions {
            mode,
            selected: Some(pin),
            selected_net: None,
            related: &related,
            secondary: &secondary,
            hovered: None,
            unselected_opacity: 0.35,
            selected_solid: true,
            show_dielectric: true,
            group_colors: None,
        };
        let mut current = board.materials(&input, &display, &base_opts);
        for next_hover in [Some(seg), Some(via), Some(pin), None] {
            let next_opts = MaterialOptions {
                hovered: next_hover,
                ..base_opts
            };
            let patched =
                board.patch_hover_materials(&input, &display, &next_opts, prev_hover, &current);
            let full = board.materials(&input, &display, &next_opts);
            assert_eq!(
                patched, full,
                "hover patch mismatch for mode={mode:?} {prev_hover:?} -> {next_hover:?}"
            );
            current = patched;
            prev_hover = next_hover;
        }
    }
}

#[test]
fn all_3d_solids_and_lods_have_positive_outward_ccw_signed_volume() {
    let mut input = source();
    // Add an arc trace and chained trace corner as well.
    let arc_end = Point::new(4.0, 2.0);
    input.segments.push(Segment {
        id: ObjectId(90),
        track_id: ObjectId(90),
        layer: LayerId(0),
        net: NetId(1),
        a: Point::new(2.0, 0.0),
        b: arc_end,
        width: 0.4,
        arc: Some(pomelo_core::model::Arc {
            center: Point::new(2.0, 2.0),
            radius: 2.0,
            start: -std::f64::consts::FRAC_PI_2,
            sweep: std::f64::consts::FRAC_PI_2,
        }),
        bond_wire: None,
    });
    input.segments.push(Segment {
        id: ObjectId(91),
        track_id: ObjectId(90),
        layer: LayerId(0),
        net: NetId(1),
        a: arc_end,
        b: Point::new(4.0, 4.0),
        width: 0.4,
        arc: None,
        bond_wire: None,
    });
    let board = PreparedBoard3d::preview(
        &input,
        PreviewStackup {
            dielectric: true,
            ..PreviewStackup::default()
        },
        SolidLimits::default(),
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(board.warning_count, 0);
    let signed_volume = |verts: &[pomelo_render::scene::board3d::Vertex3d], tris: &[u16]| -> f64 {
        let mut vol6 = 0.0_f64;
        for t in tris.as_chunks::<3>().0 {
            let a = verts[t[0] as usize].position.map(f64::from);
            let b = verts[t[1] as usize].position.map(f64::from);
            let c = verts[t[2] as usize].position.map(f64::from);
            vol6 += a[0] * (b[1] * c[2] - b[2] * c[1])
                + a[1] * (b[2] * c[0] - b[0] * c[2])
                + a[2] * (b[0] * c[1] - b[1] * c[0]);
        }
        vol6 / 6.0
    };
    for (mesh_idx, mesh) in board.meshes.iter().enumerate() {
        let fine = mesh.fine_index_count();
        let vol = signed_volume(&mesh.vertices, &mesh.indices[..fine]);
        assert!(
            vol > 0.0,
            "mesh {mesh_idx} fine triangles must be outward-CCW (signed volume > 0), got {vol}"
        );
        for (lod_idx, lod) in mesh.round_lods.iter().enumerate() {
            let lod_vol = signed_volume(
                &mesh.vertices,
                &mesh.indices[lod.indices.start as usize..lod.indices.end as usize],
            );
            assert!(
                lod_vol > 0.0,
                "mesh {mesh_idx} LOD {lod_idx} must be outward-CCW (signed volume > 0), got {lod_vol}"
            );
        }
    }
}

#[test]
fn preview_layers_zero_copy_subset_preserves_stackup_heights_and_matches_layer_subset() {
    let mut input = source();
    // Add an inner layer L2 between L0 and L1.
    input.layers.insert(
        1,
        Layer {
            id: LayerId(2),
            name: "Inner".into(),
            function: LayerFunction::Conductor,
            color: "#33aa33".into(),
            source_flags: None,
        },
    );
    input.segments.push(Segment {
        id: ObjectId(77),
        track_id: ObjectId(77),
        layer: LayerId(2),
        net: NetId(1),
        a: Point::new(0.0, 2.0),
        b: Point::new(4.0, 2.0),
        width: 0.25,
        arc: None,
        bond_wire: None,
    });
    for via in &mut input.vias {
        let mut pads = via.pads.to_vec();
        pads.push(Pad::circle(LayerId(2), 0.7));
        via.pads = pads.into();
    }
    let outer: std::collections::BTreeSet<LayerId> = [LayerId(0), LayerId(1)].into_iter().collect();
    let cancel = CancellationToken::default();
    let stackup = PreviewStackup::default();
    let zero_copy =
        PreparedBoard3d::preview_layers(&input, stackup, &outer, SolidLimits::default(), &cancel)
            .unwrap();
    let cloned = PreparedBoard3d::preview(
        &pomelo_render::scene::board3d::layer_subset(&input, &outer),
        stackup,
        SolidLimits::default(),
        &cancel,
    )
    .unwrap();
    assert_eq!(zero_copy.warning_count, 0);
    assert_eq!(zero_copy.bounds, cloned.bounds);
    assert_eq!(zero_copy.sources.len(), cloned.sources.len());
    assert_eq!(zero_copy.index_count(), cloned.index_count());
    assert_eq!(zero_copy.layers, vec![LayerId(0), LayerId(2), LayerId(1)]);
    // Inner layer segment must not be present, while outer layers keep full board thickness [-0.8, 0.8].
    assert!(
        !zero_copy
            .sources
            .iter()
            .any(|s| s.object == SelectedObject::Segment(ObjectId(77)))
    );
    assert!((zero_copy.bounds.max[2] - 0.8).abs() < 1e-9);
    assert!((zero_copy.bounds.min[2] + 0.8).abs() < 1e-9);
}
