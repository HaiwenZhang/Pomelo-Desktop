use std::path::Path;

use pomelo_core::{
    model::{NetId, Point},
    task::CancellationToken,
};
use pomelo_import::{
    BoardImporter, ImportContext, ImportError, ImportOptions,
    formats::{BoardFormat, FormatImporter},
};

const KICAD: &str = include_str!("data/basic.kicad_pcb");

#[test]
fn dispatcher_recognizes_extensions_case_insensitively() {
    for (name, expected) in [
        ("B.BRD", BoardFormat::Allegro),
        ("Package.MCM", BoardFormat::Allegro),
        ("B.PcbDoc", BoardFormat::Altium),
        ("B.tar.gz", BoardFormat::Odb),
        ("B.TGZ", BoardFormat::Odb),
        ("B.tar", BoardFormat::Odb),
        ("B.pcb", BoardFormat::Pads),
        ("B.kicad_pcb", BoardFormat::KiCad),
        ("edb.def", BoardFormat::Hfss),
    ] {
        assert_eq!(BoardFormat::from_path(Path::new(name)), Some(expected));
    }
    assert_eq!(BoardFormat::from_path(Path::new("B.zip")), None);
}

#[test]
fn dispatcher_probes_all_supported_source_families() {
    let mut tar = vec![0; 512];
    tar[257..262].copy_from_slice(b"ustar");
    let mut hfss = vec![0; 5];
    hfss.extend_from_slice(b"$begin 'Hdr'");
    for (bytes, expected) in [
        (
            vec![0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1],
            "altium",
        ),
        (vec![0, 0xff, 0x26, 0x20], "pads"),
        (vec![0x1f, 0x8b], "odb"),
        (tar, "odb"),
        (hfss, "hfss"),
        (KICAD.as_bytes().to_vec(), "kicad"),
    ] {
        assert_eq!(
            FormatImporter
                .probe(&bytes, &ImportOptions::default())
                .unwrap()
                .format,
            expected
        );
    }
}

#[test]
fn cancellation_when_decoding_starts_stops_import() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("board.kicad_pcb");
    std::fs::write(&path, KICAD).unwrap();
    let cancel = CancellationToken::default();
    let progress = |update: pomelo_core::task::ImportProgress| {
        if update.stage == pomelo_core::task::ImportStage::Decoding {
            cancel.cancel();
        }
    };
    let result = FormatImporter.import(
        &path,
        &ImportOptions::default(),
        &ImportContext {
            cancellation: &cancel,
            progress: &progress,
        },
    );
    assert!(
        matches!(result, Err(ImportError::Cancelled)),
        "expected cancellation at decoding, got error {:?}",
        result.err()
    );
}

#[test]
fn kicad_tracks_pads_and_fill_share_net_identity_and_component_membership() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("board.kicad_pcb");
    std::fs::write(&path, KICAD).unwrap();
    let cancel = CancellationToken::default();
    let board = FormatImporter
        .import(
            &path,
            &ImportOptions::default(),
            &ImportContext {
                cancellation: &cancel,
                progress: &|_| {},
            },
        )
        .unwrap();
    let scene = &board.scene;
    assert_eq!(board.source.format, "kicad");
    assert_eq!(scene.nets[&NetId(7)], "GND");
    assert_eq!(scene.segments[0].net, scene.pins[0].net);
    assert_eq!(scene.pins[1].net, scene.zones[0].net);
    assert_eq!(scene.components.len(), 1);
    assert_eq!(
        scene.components[0].pins,
        scene.pins.iter().map(|p| p.id).collect::<Vec<_>>()
    );
    assert_eq!(scene.pins[0].owner_id, scene.components[0].id);
    assert_eq!(scene.zones[0].mesh.vertices.len(), 4);
    assert!(
        scene.zones[0]
            .mesh
            .covers_fill(Point::new(0.5, -0.5), &cancel)
            .unwrap()
    );
    assert_eq!(scene.pins[0].at, Point::new(10.0, -20.0));
}

#[test]
fn kicad_closed_board_outline_controls_fit_without_discarding_distant_graphics() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outline.kicad_pcb");
    let cancel = CancellationToken::default();
    for closed in [true, false] {
        let finish = if closed {
            "(gr_line (start 0 10) (end 0 0) (layer \"Edge.Cuts\"))"
        } else {
            ""
        };
        let text = format!(
            "(kicad_pcb (version 20260206) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))
            (gr_line (start 0 0) (end 10 0) (layer \"Edge.Cuts\"))
            (gr_line (start 10 0) (end 10 10) (layer \"Edge.Cuts\"))
            (gr_line (start 10 10) (end 0 10) (layer \"Edge.Cuts\")) {finish}
            (gr_circle (center 2147 -2147) (end -2108 -2147) (layer \"User.34\")))"
        );
        std::fs::write(&path, text).unwrap();
        let board = FormatImporter
            .import(
                &path,
                &ImportOptions::default(),
                &ImportContext {
                    cancellation: &cancel,
                    progress: &|_| {},
                },
            )
            .unwrap();
        assert_eq!(
            board.scene.drawings.len(),
            1,
            "the auxiliary circle is retained"
        );
        assert_eq!(board.scene.drawings[0].segments.len(), 4);
        if closed {
            assert_eq!(board.scene.bounds.min, Point::new(0.0, -10.0));
            assert_eq!(board.scene.bounds.max, Point::new(10.0, 0.0));
        } else {
            assert!(
                board.scene.bounds.max.x > 6000.0,
                "incomplete outlines retain the previous geometry fallback"
            );
        }
    }
}

#[test]
fn malformed_sources_return_format_specific_diagnostics() {
    let directory = tempfile::tempdir().unwrap();
    for extension in ["pcbdoc", "pcb", "def", "tar", "kicad_pcb"] {
        let path = directory.path().join(format!("bad.{extension}"));
        std::fs::write(&path, b"not a board").unwrap();
        let cancel = CancellationToken::default();
        let result = FormatImporter.import(
            &path,
            &ImportOptions::default(),
            &ImportContext {
                cancellation: &cancel,
                progress: &|_| {},
            },
        );
        assert!(
            matches!(result, Err(ImportError::Format { .. })),
            "{extension}"
        );
    }
}

#[test]
fn cancellation_and_input_budgets_apply_before_parsing() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("board.kicad_pcb");
    std::fs::write(&path, KICAD).unwrap();
    let cancel = CancellationToken::default();
    let options = ImportOptions {
        max_file_bytes: 1,
        ..Default::default()
    };
    let context = ImportContext {
        cancellation: &cancel,
        progress: &|_| {},
    };
    assert!(matches!(
        FormatImporter.import(&path, &options, &context),
        Err(ImportError::ResourceLimit { .. })
    ));
    cancel.cancel();
    assert!(matches!(
        FormatImporter.import(&path, &ImportOptions::default(), &context),
        Err(ImportError::Cancelled)
    ));
}

#[test]
fn format_importer_persists_and_reuses_triangulation_cache() {
    let directory = tempfile::tempdir().unwrap();
    let cache_dir = directory.path().join("tri-cache");
    let path = directory.path().join("board.kicad_pcb");
    // Build a 160-vertex polygon so selective caching persists it into a .ptri2 shard.
    let mut pts = String::new();
    for i in 0..160 {
        let angle = f64::from(i) * std::f64::consts::TAU / 160.0;
        let radius = if i % 2 == 0 { 10.0 } else { 9.5 };
        pts.push_str(&format!(
            " (xy {:.4} {:.4})",
            radius * angle.cos(),
            radius * angle.sin()
        ));
    }
    let board = format!(
        "(kicad_pcb\n  (version 20260206)\n  (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))\n  (net 1 \"GND\")\n  (zone (net \"GND\")\n    (filled_polygon (layer \"F.Cu\") (pts{pts}))))\n"
    );
    std::fs::write(&path, board).unwrap();
    let cancel = CancellationToken::default();
    let options = ImportOptions {
        triangulation_cache_dir: Some(cache_dir.clone()),
        ..Default::default()
    };
    let context = ImportContext {
        cancellation: &cancel,
        progress: &|_| {},
    };
    let first = FormatImporter.import(&path, &options, &context).unwrap();
    assert!(!first.scene.zones.is_empty());
    let cached_files: Vec<_> = std::fs::read_dir(&cache_dir)
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("ptri2"))
        .collect();
    assert_eq!(
        cached_files.len(),
        1,
        "first import should write one .ptri2 shard"
    );

    let second = FormatImporter.import(&path, &options, &context).unwrap();
    assert_eq!(first.scene.zones.len(), second.scene.zones.len());
    for (a, b) in first.scene.zones.iter().zip(&second.scene.zones) {
        assert_eq!(a.mesh.indices, b.mesh.indices);
        assert_eq!(a.mesh.outer_count, b.mesh.outer_count);
        assert_eq!(a.mesh.vertices, b.mesh.vertices);
    }
}
