//! CPU import-to-shared-mesh measurement; all heights here are explicit preview assumptions.
use pomelo_core::{geometry3d::solid::SolidLimits, task::CancellationToken};
use pomelo_import::{BoardImporter, ImportContext, ImportOptions, formats::FormatImporter};
use pomelo_render::{
    preparation_memory::PreparationMemory,
    scene::board3d::{PreparedBoard3d, PreviewStackup},
};
use std::{path::PathBuf, time::Instant};
fn main() -> anyhow::Result<()> {
    let path = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("usage: solid_profile <board> [max-workers]"))?,
    );
    let cancel = CancellationToken::default();
    let started = Instant::now();
    let imported = FormatImporter.import(
        &path,
        &ImportOptions::default(),
        &ImportContext {
            cancellation: &cancel,
            progress: &|_| {},
        },
    )?;
    let import_ms = started.elapsed().as_millis();
    let started = Instant::now();
    let arg2 = std::env::args().nth(2);
    let outer_only = arg2.as_deref() == Some("--outer");
    let workers = if outer_only {
        None
    } else {
        arg2.map(|v| v.parse::<usize>()).transpose()?
    };
    let board = if outer_only {
        let all: std::collections::BTreeSet<_> = imported
            .scene
            .layers
            .iter()
            .filter(|l| {
                l.id.is_copper() && l.function != pomelo_core::model::LayerFunction::Dielectric
            })
            .map(|l| l.id)
            .collect();
        let outer =
            pomelo_render::scene::board3d::Detail3d::OuterOnly.layers(&imported.scene, &all);
        PreparationMemory::new(pomelo_core::memory::MemoryBudget::new(0)).prepare_board3d_layers(
            &imported.scene,
            pomelo_render::scene::board3d::Detail3d::OuterOnly.stackup(PreviewStackup::default()),
            Some(&outer),
            &cancel,
        )?
    } else if let Some(workers) = workers {
        PreparedBoard3d::preview_with_workers(
            &imported.scene,
            PreviewStackup::default(),
            SolidLimits {
                max_allocation_bytes: 8 * 1024 * 1024 * 1024usize,
                ..Default::default()
            },
            &cancel,
            workers,
        )?
    } else {
        PreparationMemory::new(pomelo_core::memory::MemoryBudget::new(0)).prepare_board3d(
            &imported.scene,
            PreviewStackup::default(),
            &cancel,
        )?
    };
    let prepare_ms = started.elapsed().as_millis();
    let display = pomelo_core::display::BoardDisplay::default();
    let mat_start = Instant::now();
    let mats = board.materials(
        &imported.scene,
        &display,
        &pomelo_render::scene::board3d::MaterialOptions::plain(),
    );
    let materials_ms = mat_start.elapsed().as_millis();
    let hover_obj = board.sources.first().map(|s| s.object);
    let hover_start = Instant::now();
    let mut hover_opts = pomelo_render::scene::board3d::MaterialOptions::plain();
    hover_opts.hovered = hover_obj;
    let _patched = board.patch_hover_materials(&imported.scene, &display, &hover_opts, None, &mats);
    let hover_patch_ms = hover_start.elapsed().as_millis();
    let report = serde_json::json!({"path":path,"outer_only":outer_only,"max_workers":workers,"available_parallelism":std::thread::available_parallelism().map_or(1,usize::from),"preview_stackup":true,"gpu_validated":false,"import_ms":import_ms,"prepare_ms":prepare_ms,"materials_ms":materials_ms,"hover_patch_ms":hover_patch_ms,
        "vertices":board.vertex_count(),"indices":board.index_count(),"triangles":board.index_count()/3,"instances":board.instance_count(),
        "batches":board.pages.len(),"pages":board.pages.len(),"meshes":board.meshes.len(),"max_page_vertices":board.meshes.iter().map(|m|m.vertices.len()).max(),"max_page_indices":board.meshes.iter().map(|m|m.indices.len()).max(),"max_instance_count":board.pages.iter().map(|p|p.instances.len()).max(),"sources":board.sources.len(),"upload_bytes":board.upload_bytes(),"allocation_bytes":board.allocation_bytes(),"warnings":board.warning_count,
        "warning_samples":board.warnings.iter().take(8).map(ToString::to_string).collect::<Vec<_>>()});
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
