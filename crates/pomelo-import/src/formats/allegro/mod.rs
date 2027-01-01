//! Allegro layout detection and bounded binary readers.

pub mod database;
pub mod decoder;
pub mod header;
pub mod index;
pub mod reader;
mod record_scan;
pub mod semantics;

use std::{path::Path, sync::Arc};

use crate::{BoardImporter, FormatProbe, ImportContext, ImportError, ImportOptions, ImportedBoard};

/// Record 0x1a has two 40-byte members. Newer layouts add a word after the key.
fn paired_nets_has_extra_word(version: u16, offset: usize) -> Result<bool, ImportError> {
    match version {
        152 | 157 | 165 | 166 | 172 => Ok(false),
        174 | 175 | 180 | 181 | 251 | 261 => Ok(true),
        _ => Err(ImportError::UnsupportedRecordLayout {
            record_type: 0x1a,
            version,
            offset,
        }),
    }
}

pub struct AllegroImporter;

impl BoardImporter for AllegroImporter {
    fn probe(&self, bytes: &[u8], options: &ImportOptions) -> Result<FormatProbe, ImportError> {
        let header = header::BrdHeader::read(bytes, options.text_encoding)?;
        Ok(FormatProbe {
            format: "allegro".into(),
            layout_version: header.version,
            writer_version: header.writer_version,
            scene_supported: true,
        })
    }

    fn import(
        &self,
        path: &Path,
        options: &ImportOptions,
        context: &ImportContext<'_>,
    ) -> Result<ImportedBoard, ImportError> {
        context.check_cancelled()?;
        let database = database::BrdDatabase::read_path(
            path,
            options,
            &index::IndexLimits::default(),
            decoder::DecodeLimits::default(),
            context,
        )?;
        let identity = pomelo_core::view_state::SourceIdentity {
            sha256: database.content_sha256(context)?,
            format: "allegro".into(),
            encoding: database.encoding().tag().into(),
        };
        let mut limits = semantics::scene::SceneLimits::default();
        // One shared path allocation, including owned OS string capacity and Arc bookkeeping.
        limits.max_output_bytes = limits
            .max_output_bytes
            .saturating_sub(path.as_os_str().len().saturating_mul(2).saturating_add(128));
        let cache = options
            .triangulation_cache_dir
            .clone()
            .map(crate::cache::TriangulationCache::new);
        let mut scene = semantics::scene::SceneBuilder::new(&database, limits)
            .with_triangulation_cache(cache)
            .build(context)?;
        let source_path: Arc<Path> = Arc::from(path);
        for diagnostic in &mut scene.diagnostics {
            context.check_cancelled()?;
            diagnostic.path = Some(Arc::clone(&source_path));
        }
        context.check_cancelled()?;
        Ok(ImportedBoard {
            identity,
            scene: Arc::new(scene),
            source: FormatProbe {
                format: "allegro".into(),
                layout_version: database.header().version,
                writer_version: database.header().writer_version.clone(),
                scene_supported: true,
            },
        })
    }
}
