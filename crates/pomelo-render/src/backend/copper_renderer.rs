//! Copper resource lifecycle and telemetry, independent of the generic GPUI patch.

use super::{NativeGpuContext, NativeGpuRenderer};
use super::{
    TraceFrame, TraceRenderer, TraceTelemetry,
    copper_pipeline::{Pipeline, UploadedCopper},
};
use crate::copper::PreparedCopper;
use anyhow::Context as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

#[derive(Default)]
pub struct CopperTelemetry {
    pipeline_builds: AtomicU64,
    cache_builds: AtomicU64,
    visible_ready: AtomicBool,
    uploaded_bytes: AtomicU64,
    lifetime_uploaded_bytes: AtomicU64,
    draw_calls: AtomicU64,
    visible_zones: AtomicU64,
    resets: AtomicU64,
    curve_cache_builds: AtomicU64,
    curve_uploaded_bytes: AtomicU64,
    curve_required_bytes: AtomicU64,
    curve_cached_bytes: AtomicU64,
    curve_lifetime_uploaded_bytes: AtomicU64,
    curve_revision: AtomicU64,
    residency_revision: AtomicU64,
}
#[derive(Debug, serde::Serialize)]
pub struct CopperStatistics {
    pub pipeline_builds: u64,
    pub cache_builds: u64,
    pub visible_ready: bool,
    pub uploaded_bytes: u64,
    pub lifetime_uploaded_bytes: u64,
    pub draw_calls: u64,
    pub visible_zones: u64,
    pub resets: u64,
    pub curve_cache_builds: u64,
    pub curve_uploaded_bytes: u64,
    pub curve_required_bytes: u64,
    pub curve_cached_bytes: u64,
    pub curve_lifetime_uploaded_bytes: u64,
    pub curve_revision: u64,
}
impl CopperTelemetry {
    pub fn snapshot(&self) -> CopperStatistics {
        CopperStatistics {
            pipeline_builds: self.pipeline_builds.load(Ordering::Relaxed),
            cache_builds: self.cache_builds.load(Ordering::Relaxed),
            visible_ready: self.visible_ready.load(Ordering::Acquire),
            uploaded_bytes: self.uploaded_bytes.load(Ordering::Acquire),
            lifetime_uploaded_bytes: self.lifetime_uploaded_bytes.load(Ordering::Relaxed),
            draw_calls: self.draw_calls.load(Ordering::Relaxed),
            visible_zones: self.visible_zones.load(Ordering::Relaxed),
            resets: self.resets.load(Ordering::Relaxed),
            curve_cache_builds: self.curve_cache_builds.load(Ordering::Relaxed),
            curve_uploaded_bytes: self.curve_uploaded_bytes.load(Ordering::Acquire),
            curve_required_bytes: self.curve_required_bytes.load(Ordering::Relaxed),
            curve_cached_bytes: self.curve_cached_bytes.load(Ordering::Relaxed),
            curve_lifetime_uploaded_bytes: self
                .curve_lifetime_uploaded_bytes
                .load(Ordering::Relaxed),
            curve_revision: self.curve_revision.load(Ordering::Acquire),
        }
    }
}

pub struct CopperRenderer {
    pipeline: Option<Pipeline>,
    uploaded: Option<UploadedCopper>,
    curves: BTreeMap<pomelo_core::model::ObjectId, UploadedCopper>,
    telemetry: Arc<CopperTelemetry>,
    static_shapes_fill_solid: bool,
    lazy_layers: bool,
    frame_seq: u64,
    max_resident_gpu_bytes: usize,
}
impl CopperRenderer {
    fn is_uploaded(&self, source: &Arc<PreparedCopper>) -> bool {
        self.is_uploaded_for_layers(source, None)
    }
    fn is_uploaded_for_layers(
        &self,
        source: &Arc<PreparedCopper>,
        visible_layers: Option<&BTreeSet<pomelo_core::model::LayerId>>,
    ) -> bool {
        self.uploaded.as_ref().is_some_and(|cache| {
            Arc::ptr_eq(&cache.source, source) && cache.is_uploaded_for_layers(visible_layers)
        })
    }
    pub fn new(telemetry: Arc<CopperTelemetry>) -> Self {
        Self {
            pipeline: None,
            uploaded: None,
            curves: BTreeMap::new(),
            telemetry,
            // Standalone geometry callers and custom pad meshes retain solid fill.
            static_shapes_fill_solid: true,
            lazy_layers: false,
            frame_seq: 0,
            max_resident_gpu_bytes: usize::MAX,
        }
    }
    pub(super) fn new_lazy(telemetry: Arc<CopperTelemetry>, max_resident_gpu_bytes: usize) -> Self {
        Self {
            lazy_layers: true,
            max_resident_gpu_bytes,
            ..Self::new(telemetry)
        }
    }

    pub fn draw(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &TraceFrame,
        source: &Arc<PreparedCopper>,
        opacity: f32,
        allow_upload: bool,
    ) -> anyhow::Result<()> {
        if !self.prepare(context, source, allow_upload)? {
            return Ok(());
        }
        self.draw_prepared(context, frame, opacity, None)
    }

    pub(super) fn prepare(
        &mut self,
        context: &NativeGpuContext<'_>,
        source: &Arc<PreparedCopper>,
        allow_upload: bool,
    ) -> anyhow::Result<bool> {
        let mut budget = super::copper_pipeline::UPLOAD_BYTES_PER_FRAME;
        self.prepare_with_budget(context, source, allow_upload, &mut budget)
    }
    fn prepare_with_budget(
        &mut self,
        context: &NativeGpuContext<'_>,
        source: &Arc<PreparedCopper>,
        allow_upload: bool,
        budget: &mut usize,
    ) -> anyhow::Result<bool> {
        self.prepare_with_budget_for_layers(context, source, allow_upload, budget, None)
    }

    pub(super) fn prepare_with_budget_for_layers(
        &mut self,
        context: &NativeGpuContext<'_>,
        source: &Arc<PreparedCopper>,
        allow_upload: bool,
        budget: &mut usize,
        visible_layers: Option<&BTreeSet<pomelo_core::model::LayerId>>,
    ) -> anyhow::Result<bool> {
        let changed = self
            .uploaded
            .as_ref()
            .is_none_or(|cache| !Arc::ptr_eq(&cache.source, source));
        if changed {
            self.curves.clear();
            self.telemetry.curve_revision.store(0, Ordering::Release);
            self.telemetry
                .curve_uploaded_bytes
                .store(0, Ordering::Release);
            self.telemetry
                .curve_required_bytes
                .store(0, Ordering::Relaxed);
            self.telemetry
                .curve_cached_bytes
                .store(0, Ordering::Relaxed);
            self.telemetry.visible_ready.store(false, Ordering::Release);
            self.telemetry.uploaded_bytes.store(0, Ordering::Release);
            self.telemetry.visible_zones.store(0, Ordering::Relaxed);
            self.telemetry
                .residency_revision
                .fetch_add(1, Ordering::AcqRel);
            if !allow_upload {
                return Ok(false);
            }
            let uploaded = if self.lazy_layers && visible_layers.is_some() {
                UploadedCopper::new_lazy(Arc::clone(source), &context.device)?
            } else {
                UploadedCopper::new(Arc::clone(source), &context.device)?
            };
            self.uploaded = Some(uploaded);
            self.telemetry.cache_builds.fetch_add(1, Ordering::Relaxed);
        }
        let cache = self.uploaded.as_mut().context("GPU_COPPER_CACHE_MISSING")?;
        if allow_upload {
            self.frame_seq = self.frame_seq.wrapping_add(1);
            let (uploaded_now, residency_changed) = cache.upload_with_budget_for_layers(
                context,
                budget,
                if self.lazy_layers {
                    visible_layers
                } else {
                    None
                },
                self.frame_seq,
                self.max_resident_gpu_bytes,
            )?;
            if uploaded_now > 0 {
                self.telemetry
                    .lifetime_uploaded_bytes
                    .fetch_add(uploaded_now as u64, Ordering::Relaxed);
            }
            self.telemetry
                .uploaded_bytes
                .store(cache.uploaded_bytes() as u64, Ordering::Release);
            if residency_changed {
                self.telemetry
                    .residency_revision
                    .fetch_add(1, Ordering::AcqRel);
            }
        }
        // Hidden pages may never be resident, or may have been evicted.
        self.telemetry.visible_ready.store(
            cache.is_uploaded_for_layers(visible_layers),
            Ordering::Release,
        );
        if source.index_count() == 0 {
            return Ok(false);
        }
        if self.pipeline.is_none() {
            self.pipeline = Some(Pipeline::new(&context.device)?);
            self.telemetry
                .pipeline_builds
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(true)
    }

    pub(super) fn draw_prepared(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &TraceFrame,
        opacity: f32,
        layer: Option<pomelo_core::model::LayerId>,
    ) -> anyhow::Result<()> {
        self.draw_filtered(context, frame, opacity, layer, None)
    }
    #[cfg(all(test, target_os = "windows"))]
    pub(super) fn prepare_curves(
        &mut self,
        context: &NativeGpuContext<'_>,
        source: Option<&crate::scene::curves::CurveFillCache>,
        allow_upload: bool,
    ) -> anyhow::Result<()> {
        let mut budget = super::copper_pipeline::UPLOAD_BYTES_PER_FRAME;
        self.prepare_curves_with_budget(context, source, allow_upload, &mut budget)
    }
    pub(super) fn prepare_curves_with_budget(
        &mut self,
        context: &NativeGpuContext<'_>,
        source: Option<&crate::scene::curves::CurveFillCache>,
        allow_upload: bool,
        budget: &mut usize,
    ) -> anyhow::Result<()> {
        for entry in self.curves.values_mut() {
            entry.active = false;
        }
        if let Some(source) = source {
            self.curves.retain(|id, gpu| {
                source
                    .entries
                    .get(id)
                    .is_some_and(|cpu| Arc::ptr_eq(&gpu.source, &cpu.source))
            });
            for id in &source.active {
                let cpu = source.entries.get(id).context("GPU_CURVE_ENTRY_MISSING")?;
                if !self.curves.contains_key(id) && allow_upload {
                    self.curves.insert(
                        *id,
                        UploadedCopper::new(Arc::clone(&cpu.source), &context.device)?,
                    );
                    self.telemetry
                        .curve_cache_builds
                        .fetch_add(1, Ordering::Relaxed);
                }
                if let Some(gpu) = self.curves.get_mut(id) {
                    gpu.active = true;
                    if allow_upload {
                        let before = gpu.uploaded_bytes();
                        gpu.upload_with_budget(context, budget)?;
                        self.telemetry
                            .curve_lifetime_uploaded_bytes
                            .fetch_add((gpu.uploaded_bytes() - before) as u64, Ordering::Relaxed);
                    }
                }
            }
        }
        self.telemetry.curve_required_bytes.store(
            source.map_or(0, |s| {
                s.active
                    .iter()
                    .filter_map(|id| s.entries.get(id))
                    .map(|e| e.source.upload_bytes() as u64)
                    .sum()
            }),
            Ordering::Relaxed,
        );
        self.telemetry.curve_uploaded_bytes.store(
            self.curves
                .values()
                .filter(|e| e.active)
                .map(|e| e.uploaded_bytes() as u64)
                .sum(),
            Ordering::Release,
        );
        self.telemetry.curve_cached_bytes.store(
            self.curves
                .values()
                .map(|e| e.source.upload_bytes() as u64)
                .sum(),
            Ordering::Relaxed,
        );
        self.telemetry.curve_revision.store(
            source.map_or(0, crate::scene::curves::CurveFillCache::revision),
            Ordering::Release,
        );
        Ok(())
    }
    fn draw_filtered(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &TraceFrame,
        opacity: f32,
        layer: Option<pomelo_core::model::LayerId>,
        visible: Option<&dyn Fn(&crate::copper::CopperBatch) -> bool>,
    ) -> anyhow::Result<()> {
        let cache = self.uploaded.as_ref().context("GPU_COPPER_CACHE_MISSING")?;
        let (draws, zones) = self
            .pipeline
            .as_mut()
            .context("GPU_COPPER_PIPELINE_MISSING")?
            .draw(
                context,
                frame,
                cache,
                super::copper_pipeline::CopperDrawOptions {
                    opacity,
                    layer,
                    visible,
                    annotations: None,
                    annotation_owners: None,
                    overrides: Some(&self.curves),
                    static_shapes_fill_solid: self.static_shapes_fill_solid,
                },
            )?;
        self.telemetry
            .draw_calls
            .fetch_add(draws, Ordering::Relaxed);
        self.telemetry.visible_zones.store(zones, Ordering::Relaxed);
        Ok(())
    }
    pub fn reset(&mut self) {
        self.pipeline = None;
        self.uploaded = None;
        self.curves.clear();
        self.telemetry.curve_revision.store(0, Ordering::Release);
        self.telemetry
            .curve_uploaded_bytes
            .store(0, Ordering::Release);
        self.telemetry
            .curve_required_bytes
            .store(0, Ordering::Relaxed);
        self.telemetry
            .curve_cached_bytes
            .store(0, Ordering::Relaxed);
        self.telemetry.visible_ready.store(false, Ordering::Release);
        self.telemetry.uploaded_bytes.store(0, Ordering::Release);
        self.telemetry.visible_zones.store(0, Ordering::Relaxed);
        self.telemetry.resets.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn draw_annotated(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &TraceFrame,
        opacity: f32,
        layer: pomelo_core::model::LayerId,
        annotation_owners: Option<&BTreeSet<pomelo_core::model::ObjectId>>,
        annotations: &mut dyn FnMut(&crate::copper::CopperBatch) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let cache = self.uploaded.as_ref().context("GPU_COPPER_CACHE_MISSING")?;
        let (draws, zones) = self
            .pipeline
            .as_mut()
            .context("GPU_COPPER_PIPELINE_MISSING")?
            .draw(
                context,
                frame,
                cache,
                super::copper_pipeline::CopperDrawOptions {
                    opacity,
                    layer: Some(layer),
                    visible: None,
                    annotations: Some(annotations),
                    annotation_owners,
                    overrides: Some(&self.curves),
                    static_shapes_fill_solid: self.static_shapes_fill_solid,
                },
            )?;
        self.telemetry
            .draw_calls
            .fetch_add(draws, Ordering::Relaxed);
        self.telemetry.visible_zones.store(zones, Ordering::Relaxed);
        Ok(())
    }
}

pub struct BoardFrame {
    pub placement_outlines: Option<Arc<crate::tracks::PreparedTracks>>,
    pub placements: Option<Arc<PreparedCopper>>,
    pub curves: Option<Arc<crate::scene::curves::CurveFillCache>>,
    pub glyphs: Option<Arc<crate::text::msdf::PreparedGlyphs>>,
    pub labels: Option<Arc<crate::text::msdf::PreparedGlyphs>>,
    pub zone_outlines: Option<Arc<crate::tracks::PreparedTracks>>,
    pub traces: TraceFrame,
    pub drawings: Option<Arc<crate::tracks::PreparedTracks>>,
    pub texts: Option<Arc<crate::text_instances::PreparedTextInstances>>,
    pub display: Arc<pomelo_core::display::BoardDisplay>,
    pub pads: Option<Arc<crate::pads::PreparedPads>>,
    pub drills: Option<Arc<crate::pads::PreparedPads>>,
    pub drill_color: [f32; 4],
    pub copper: Arc<PreparedCopper>,
    pub copper_opacity: f32,
    /// Back-to-front ordering. Unknown source layers are appended deterministically.
    pub layer_order: Arc<Vec<pomelo_core::model::LayerId>>,
    /// True during active camera motion; allows pan-strip shifting and overview zoom warp.
    pub navigating: bool,
}
struct CachedCommands {
    display: Arc<pomelo_core::display::BoardDisplay>,
    layer_order: Arc<Vec<pomelo_core::model::LayerId>>,
    source_ptrs: [usize; 8],
    commands: Arc<
        Vec<(
            pomelo_core::model::LayerId,
            pomelo_core::display::DisplayCategory,
        )>,
    >,
}

struct CachedLabelOwners {
    source: std::sync::Weak<crate::text::msdf::PreparedGlyphs>,
    placements: Arc<BTreeSet<pomelo_core::model::ObjectId>>,
    zones: Arc<BTreeSet<pomelo_core::model::ObjectId>>,
}

pub struct BoardRenderer {
    placement_outlines: TraceRenderer,
    placements: CopperRenderer,
    glyphs: TraceRenderer<crate::text::msdf::PreparedGlyphs>,
    labels: TraceRenderer<crate::text::msdf::PreparedGlyphs>,
    zone_outlines: TraceRenderer,
    traces: TraceRenderer,
    drawings: TraceRenderer,
    texts: TraceRenderer<crate::text_instances::PreparedTextInstances>,
    copper: CopperRenderer,
    pads: super::PadRenderer,
    custom_pads: CopperRenderer,
    custom_outlines: TraceRenderer,
    drills: super::PadRenderer,
    custom_drills: CopperRenderer,
    cache_telemetry: Arc<super::board_cache::BoardCacheTelemetry>,
    cache: Option<super::board_cache::BoardCache>,
    cached_zones: u64,
    cached_custom_zones: u64,
    copper_layers_cache: Option<(
        std::sync::Weak<PreparedCopper>,
        Vec<pomelo_core::model::LayerId>,
    )>,
    label_owners_cache: Option<CachedLabelOwners>,
    commands_cache: Option<CachedCommands>,
}
impl BoardRenderer {
    // Only sampled by the opt-in profiler. Labels, custom pads and outlines have
    // separate counters and are excluded from these four primary renderers.
    fn primary_draw_calls(&self) -> [u64; 4] {
        [
            self.traces.statistics().draw_calls,
            self.pads.statistics().draw_calls,
            self.drills.statistics().draw_calls,
            self.copper.telemetry.draw_calls.load(Ordering::Relaxed),
        ]
    }

    /// Bound offscreen trace/text caching while keeping visible chunks pinned.
    pub fn with_trace_residency(mut self, soft_bytes_per_source: usize) -> Self {
        self.traces = self.traces.with_residency(soft_bytes_per_source);
        self.zone_outlines = self.zone_outlines.with_residency(soft_bytes_per_source);
        self.drawings = self.drawings.with_residency(soft_bytes_per_source);
        self.texts = self.texts.with_residency(soft_bytes_per_source);
        self.glyphs = self.glyphs.with_residency(soft_bytes_per_source);
        self.labels = self.labels.with_residency(soft_bytes_per_source);
        self.custom_outlines = self.custom_outlines.with_residency(soft_bytes_per_source);
        self
    }
    pub fn new(
        traces: Arc<TraceTelemetry>,
        copper: Arc<CopperTelemetry>,
        pads: Arc<TraceTelemetry>,
        custom_pads: Arc<CopperTelemetry>,
        drills: Arc<TraceTelemetry>,
        drawings: Arc<TraceTelemetry>,
        texts: Arc<TraceTelemetry>,
    ) -> Self {
        let cache_telemetry = Arc::new(super::board_cache::BoardCacheTelemetry::default());
        Self {
            placements: CopperRenderer::new(Arc::new(CopperTelemetry::default())),
            placement_outlines: TraceRenderer::new(Arc::new(TraceTelemetry::default())),
            glyphs: TraceRenderer::new(Arc::clone(&texts)),
            labels: TraceRenderer::new(Arc::new(TraceTelemetry::default())),
            zone_outlines: TraceRenderer::new(Arc::new(TraceTelemetry::default())),
            traces: TraceRenderer::new(traces),
            drawings: TraceRenderer::new(drawings),
            texts: TraceRenderer::new(texts),
            copper: CopperRenderer::new_lazy(
                copper,
                super::copper_pipeline::DEFAULT_MAX_RESIDENT_COPPER_GPU_BYTES,
            ),
            pads: super::PadRenderer::new(pads),
            custom_pads: CopperRenderer::new(custom_pads),
            custom_outlines: TraceRenderer::new(Arc::new(TraceTelemetry::default())),
            drills: super::PadRenderer::new(drills),
            custom_drills: CopperRenderer::new(Arc::new(CopperTelemetry::default())),
            cache: Some(super::board_cache::BoardCache::new(Arc::clone(
                &cache_telemetry,
            ))),
            cache_telemetry,
            cached_zones: 0,
            cached_custom_zones: 0,
            copper_layers_cache: None,
            label_owners_cache: None,
            commands_cache: None,
        }
    }
    pub fn cache_statistics(&self) -> super::board_cache::BoardCacheStatistics {
        self.cache_telemetry.snapshot()
    }
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn set_progressive_budget(&mut self, budget: std::time::Duration) {
        if let Some(cache) = self.cache.as_mut() {
            cache.set_progressive_budget(budget);
        }
    }
    pub fn with_cache_telemetry(
        mut self,
        telemetry: Arc<super::board_cache::BoardCacheTelemetry>,
    ) -> Self {
        self.cache = Some(super::board_cache::BoardCache::new(Arc::clone(&telemetry)));
        self.cache_telemetry = telemetry;
        self
    }
    pub fn with_source_stroke_telemetry(mut self, telemetry: Arc<TraceTelemetry>) -> Self {
        self.texts.set_telemetry(telemetry);
        self
    }
    pub fn with_label_telemetry(mut self, telemetry: Arc<TraceTelemetry>) -> Self {
        self.labels.set_telemetry(telemetry);
        self
    }
    pub fn with_placement_telemetry(mut self, telemetry: Arc<CopperTelemetry>) -> Self {
        self.placements.telemetry = telemetry;
        self
    }
    pub fn with_placement_outline_telemetry(mut self, telemetry: Arc<TraceTelemetry>) -> Self {
        self.placement_outlines.set_telemetry(telemetry);
        self
    }
    pub fn with_custom_outline_telemetry(mut self, telemetry: Arc<TraceTelemetry>) -> Self {
        self.custom_outlines.set_telemetry(telemetry);
        self
    }
    pub fn with_zone_outline_telemetry(mut self, telemetry: Arc<TraceTelemetry>) -> Self {
        self.zone_outlines.set_telemetry(telemetry);
        self
    }

    /// Test-only aggregate of production readiness checks for geometric slots.
    /// Text, labels and optional curve-LOD caches are intentionally outside this proof.
    #[cfg(all(test, target_os = "windows"))]
    pub(super) fn geometry_is_uploaded(&self, frame: &BoardFrame) -> bool {
        let visible_copper_layers: BTreeSet<pomelo_core::model::LayerId> = frame
            .copper
            .batches
            .iter()
            .map(|batch| batch.layer)
            .filter(|&layer| {
                frame
                    .display
                    .category_visible(layer, pomelo_core::display::DisplayCategory::Zone)
            })
            .collect();
        self.traces.is_uploaded(&frame.traces.tracks)
            && self
                .copper
                .is_uploaded_for_layers(&frame.copper, Some(&visible_copper_layers))
            && frame.pads.as_ref().is_none_or(|source| {
                self.pads.is_uploaded(source)
                    && source
                        .custom_mesh
                        .as_ref()
                        .is_none_or(|mesh| self.custom_pads.is_uploaded(mesh))
                    && source
                        .custom_outlines
                        .as_ref()
                        .is_none_or(|edges| self.custom_outlines.is_uploaded(edges))
            })
            && frame
                .drills
                .as_ref()
                .is_none_or(|source| self.drills.is_uploaded(source))
            && frame
                .drills
                .as_ref()
                .and_then(|s| s.custom_mesh.as_ref())
                .is_none_or(|source| self.custom_drills.is_uploaded(source))
            && frame
                .zone_outlines
                .as_ref()
                .is_none_or(|source| self.zone_outlines.is_uploaded(source))
            && frame
                .drawings
                .as_ref()
                .filter(|source| !source.instances.is_empty())
                .is_none_or(|source| self.drawings.is_uploaded(source))
    }
}
impl NativeGpuRenderer for BoardRenderer {
    type Snapshot = BoardFrame;

    fn draw(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &Self::Snapshot,
    ) -> anyhow::Result<()> {
        let timing = crate::frame_timing::begin();
        let mut category_us = [[0u64; 11]; 3];
        let mut category_primary_draw_calls = [[[0u64; 4]; 11]; 3];
        self.copper.static_shapes_fill_solid = frame.display.static_shapes_fill_solid;
        let copper_layers = match &self.copper_layers_cache {
            Some((weak, layers))
                if weak
                    .upgrade()
                    .is_some_and(|cached| Arc::ptr_eq(&cached, &frame.copper)) =>
            {
                layers.as_slice()
            }
            _ => {
                let mut unique = BTreeSet::new();
                for batch in &frame.copper.batches {
                    unique.insert(batch.layer);
                }
                let layers: Vec<_> = unique.into_iter().collect();
                self.copper_layers_cache = Some((Arc::downgrade(&frame.copper), layers));
                self.copper_layers_cache
                    .as_ref()
                    .map_or(&[][..], |(_, layers)| layers.as_slice())
            }
        };
        let visible_copper_layers: BTreeSet<pomelo_core::model::LayerId> = copper_layers
            .iter()
            .copied()
            .filter(|&layer| frame.display.category_visible(layer, Category::Zone))
            .collect();
        let custom_outline_frame = frame
            .pads
            .as_ref()
            .and_then(|pads| pads.custom_outlines.as_ref())
            .map(|tracks| frame.traces.with_source(Arc::clone(tracks)));
        let outline_frame = frame.zone_outlines.as_ref().map(|tracks| {
            let mut traces = frame.traces.clone();
            traces.tracks = Arc::clone(tracks);
            traces
        });
        let drawing_frame = frame
            .drawings
            .as_ref()
            .filter(|tracks| !tracks.instances.is_empty())
            .map(|tracks| {
                let mut drawing = frame.traces.with_source(Arc::clone(tracks));
                drawing.color_mode = pomelo_core::display::ColorMode::Layer;
                drawing
            });
        if drawing_frame.is_none() {
            self.drawings.clear_if_cached();
        }
        let text_frame = frame
            .texts
            .as_ref()
            .filter(|tracks| !tracks.instances.is_empty())
            .map(|tracks| {
                let mut text = frame.traces.with_source(Arc::clone(tracks));
                text.filled = true;
                text.color_mode = pomelo_core::display::ColorMode::Layer;
                text
            });
        if text_frame.is_none() {
            self.texts.clear_if_cached();
        }
        let glyph_frame = frame
            .glyphs
            .as_ref()
            .map(|source| frame.traces.with_source(Arc::clone(source)));
        let label_frame = frame.labels.as_ref().map(|source| {
            let mut labels = frame.traces.base().with_source(Arc::clone(source));
            labels.opacity = frame.display.global_opacity;
            labels.object_filter = frame.display.object_filter;
            labels
        });
        // Most zones have no embedded labels. Cache owners per label snapshot
        // rather than rescanning all glyphs on every hover/pan frame.
        let (placement_label_owners, zone_label_owners) = if let Some(label_src) = &frame.labels {
            let hit = self.label_owners_cache.as_ref().is_some_and(|cached| {
                cached
                    .source
                    .upgrade()
                    .is_some_and(|arc| Arc::ptr_eq(&arc, label_src))
            });
            if !hit {
                let mut placements = BTreeSet::new();
                let mut zones = BTreeSet::new();
                for glyph in &label_src.instances {
                    if glyph.ids[1] == pomelo_core::display::DisplayCategory::Placement as u32 {
                        placements.insert(pomelo_core::model::ObjectId(glyph.ids[0]));
                    } else if glyph.ids[1] == Category::Zone as u32 {
                        zones.insert(pomelo_core::model::ObjectId(glyph.ids[0]));
                    }
                }
                self.label_owners_cache = Some(CachedLabelOwners {
                    source: Arc::downgrade(label_src),
                    placements: Arc::new(placements),
                    zones: Arc::new(zones),
                });
            }
            let cached = self
                .label_owners_cache
                .as_ref()
                .expect("label owners cache populated");
            (Arc::clone(&cached.placements), Arc::clone(&cached.zones))
        } else {
            self.label_owners_cache = None;
            (Arc::new(BTreeSet::new()), Arc::new(BTreeSet::new()))
        };
        // Roll remaining per-frame upload budget across stages within the same frame so
        // small/medium boards finish uploading in 1 frame and large boards avoid multi-frame pop-in.
        let mut upload_budget = super::copper_pipeline::BOARD_UPLOAD_BYTES_PER_FRAME;
        self.traces
            .prepare_with_budget(context, &frame.traces, &mut upload_budget)?;
        let allow_copper_upload = self.traces.is_uploaded(&frame.traces.tracks);
        let copper_ready = self.copper.prepare_with_budget_for_layers(
            context,
            &frame.copper,
            allow_copper_upload,
            &mut upload_budget,
            Some(&visible_copper_layers),
        )?;
        let allow_pad_upload = allow_copper_upload
            && self
                .copper
                .is_uploaded_for_layers(&frame.copper, Some(&visible_copper_layers));
        if allow_pad_upload && let Some(pads) = &frame.pads {
            self.pads
                .prepare_with_budget(context, pads, &mut upload_budget)?;
        }
        let pads_ready = frame
            .pads
            .as_ref()
            .is_some_and(|source| self.pads.has_source(source));
        let allow_custom_upload = allow_pad_upload
            && frame
                .pads
                .as_ref()
                .is_none_or(|source| self.pads.is_uploaded(source));
        let custom_source = frame
            .pads
            .as_ref()
            .and_then(|pads| pads.custom_mesh.as_ref());
        let custom_ready = if let Some(source) = custom_source {
            self.custom_pads.prepare_with_budget(
                context,
                source,
                allow_custom_upload,
                &mut upload_budget,
            )?
        } else {
            false
        };
        let allow_custom_outline_upload = allow_custom_upload
            && custom_source.is_none_or(|source| self.custom_pads.is_uploaded(source));
        if allow_custom_outline_upload && let Some(source) = &custom_outline_frame {
            self.custom_outlines
                .prepare_with_budget(context, source, &mut upload_budget)?;
        }
        if custom_outline_frame.is_none() {
            self.custom_outlines.clear_if_cached();
        }
        let allow_drill_upload = allow_custom_outline_upload
            && custom_outline_frame
                .as_ref()
                .is_none_or(|source| self.custom_outlines.is_uploaded(&source.tracks));
        if allow_drill_upload && let Some(drills) = &frame.drills {
            self.drills
                .prepare_with_budget(context, drills, &mut upload_budget)?;
        }
        let custom_drill_ready =
            if let Some(source) = frame.drills.as_ref().and_then(|s| s.custom_mesh.as_ref()) {
                self.custom_drills.prepare_with_budget(
                    context,
                    source,
                    allow_drill_upload,
                    &mut upload_budget,
                )?
            } else {
                self.custom_drills.reset();
                false
            };
        let allow_outline_upload = allow_drill_upload
            && frame
                .drills
                .as_ref()
                .is_none_or(|source| self.drills.is_uploaded(source))
            && frame
                .drills
                .as_ref()
                .and_then(|s| s.custom_mesh.as_ref())
                .is_none_or(|source| self.custom_drills.is_uploaded(source));
        if allow_outline_upload && let Some(outline_frame) = &outline_frame {
            self.zone_outlines
                .prepare_with_budget(context, outline_frame, &mut upload_budget)?;
        }
        if outline_frame.is_none() {
            self.zone_outlines.clear_if_cached();
        }
        let allow_drawing_upload = allow_outline_upload
            && outline_frame
                .as_ref()
                .is_none_or(|outline| self.zone_outlines.is_uploaded(&outline.tracks));
        if allow_drawing_upload && let Some(drawing_frame) = &drawing_frame {
            self.drawings
                .prepare_with_budget(context, drawing_frame, &mut upload_budget)?;
        }
        let allow_text_upload = allow_drawing_upload
            && drawing_frame
                .as_ref()
                .is_none_or(|source| self.drawings.is_uploaded(&source.tracks));
        if allow_text_upload && let Some(text_frame) = &text_frame {
            self.texts
                .prepare_with_budget(context, text_frame, &mut upload_budget)?;
        }
        let allow_glyph_upload = allow_text_upload
            && text_frame
                .as_ref()
                .is_none_or(|text| self.texts.is_uploaded(&text.tracks));
        if allow_glyph_upload && let Some(glyph) = &glyph_frame {
            self.glyphs
                .prepare_with_budget(context, glyph, &mut upload_budget)?;
        }
        let allow_label_upload = allow_glyph_upload
            && glyph_frame
                .as_ref()
                .is_none_or(|glyph| self.glyphs.is_uploaded(&glyph.tracks));
        if allow_label_upload && let Some(label) = &label_frame {
            self.labels
                .prepare_with_budget(context, label, &mut upload_budget)?;
        }
        if glyph_frame.is_none() {
            self.glyphs.clear_if_cached();
        }
        if label_frame.is_none() {
            self.labels.clear_if_cached();
        }
        let allow_curve_upload = allow_label_upload
            && label_frame
                .as_ref()
                .is_none_or(|label| self.labels.is_uploaded(&label.tracks));
        self.copper.prepare_curves_with_budget(
            context,
            frame.curves.as_deref(),
            allow_curve_upload,
            &mut upload_budget,
        )?;
        let placement_ready = if frame.display.quickview.is_some()
            && let Some(source) = &frame.placements
        {
            self.placements.prepare_with_budget(
                context,
                source,
                allow_label_upload,
                &mut upload_budget,
            )?
        } else {
            false
        };
        if frame.display.quickview.is_some()
            && placement_ready
            && let Some(source) = &frame.placement_outlines
        {
            self.placement_outlines.prepare_with_budget(
                context,
                &frame.traces.with_source(Arc::clone(source)),
                &mut upload_budget,
            )?;
        }
        let source_ptrs = [
            Arc::as_ptr(&frame.traces.tracks) as usize,
            Arc::as_ptr(&frame.copper) as usize,
            frame.glyphs.as_ref().map_or(0, |a| Arc::as_ptr(a) as usize),
            frame.texts.as_ref().map_or(0, |a| Arc::as_ptr(a) as usize),
            frame
                .drawings
                .as_ref()
                .map_or(0, |a| Arc::as_ptr(a) as usize),
            frame.pads.as_ref().map_or(0, |a| Arc::as_ptr(a) as usize),
            custom_source.map_or(0, |a| Arc::as_ptr(a) as usize),
            custom_outline_frame
                .as_ref()
                .map_or(0, |f| Arc::as_ptr(&f.tracks) as usize),
        ];
        let commands = if let Some(cached) = self.commands_cache.as_ref().filter(|c| {
            c.source_ptrs == source_ptrs
                && Arc::ptr_eq(&c.layer_order, &frame.layer_order)
                && Arc::ptr_eq(&c.display, &frame.display)
        }) {
            Arc::clone(&cached.commands)
        } else {
            let mut layers = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for layer in frame
                .layer_order
                .iter()
                .copied()
                .chain(
                    frame
                        .traces
                        .tracks
                        .batches
                        .iter()
                        .filter(|batch| !batch.outline)
                        .map(|batch| batch.layer),
                )
                .chain(frame.copper.batches.iter().map(|batch| batch.layer))
                .chain(
                    frame
                        .glyphs
                        .iter()
                        .flat_map(|source| source.batches.iter().map(|batch| batch.layer)),
                )
                .chain(
                    frame
                        .texts
                        .iter()
                        .flat_map(|source| source.batches.iter().map(|batch| batch.layer)),
                )
                .chain(
                    frame
                        .drawings
                        .iter()
                        .flat_map(|source| source.batches.iter().map(|batch| batch.layer)),
                )
                .chain(
                    frame
                        .pads
                        .iter()
                        .flat_map(|pads| pads.batches.iter().map(|batch| batch.layer)),
                )
                .chain(
                    custom_source
                        .into_iter()
                        .flat_map(|source| source.batches.iter().map(|batch| batch.layer)),
                )
                .chain(
                    custom_outline_frame
                        .iter()
                        .flat_map(|frame| frame.tracks.batches.iter().map(|batch| batch.layer)),
                )
            {
                if seen.insert(layer) {
                    layers.push(layer);
                }
            }
            let mut commands: Vec<_> = layers
                .iter()
                .copied()
                .flat_map(|layer| {
                    [
                        Category::Drawing,
                        Category::Zone,
                        Category::ZoneOutline,
                        Category::Trace,
                        Category::Text,
                        Category::Placement,
                        Category::Pin,
                        Category::Via,
                    ]
                    .map(|category| (layer, category))
                })
                .collect();
            commands.push((pomelo_core::model::LayerId::UNASSIGNED, Category::Drill));
            commands.sort_by_key(|&(layer, category)| frame.display.display_rank(layer, category));
            let commands = Arc::new(commands);
            self.commands_cache = Some(CachedCommands {
                display: Arc::clone(&frame.display),
                layer_order: Arc::clone(&frame.layer_order),
                source_ptrs,
                commands: Arc::clone(&commands),
            });
            commands
        };
        let upload_sig = [
            self.traces.statistics().uploaded_instances,
            self.copper.telemetry.uploaded_bytes.load(Ordering::Acquire),
            self.copper
                .telemetry
                .residency_revision
                .load(Ordering::Acquire),
            self.copper
                .telemetry
                .curve_uploaded_bytes
                .load(Ordering::Acquire),
            self.copper.telemetry.curve_revision.load(Ordering::Acquire),
            self.pads.statistics().uploaded_instances,
            self.custom_pads
                .telemetry
                .uploaded_bytes
                .load(Ordering::Acquire),
            self.custom_outlines.statistics().uploaded_instances,
            self.drills.statistics().uploaded_instances,
            self.custom_drills
                .telemetry
                .uploaded_bytes
                .load(Ordering::Acquire),
            self.zone_outlines.statistics().uploaded_instances,
            self.drawings.statistics().uploaded_instances,
            self.texts.statistics().uploaded_instances,
            self.glyphs.statistics().uploaded_instances,
            self.labels.statistics().uploaded_instances,
            self.placements
                .telemetry
                .uploaded_bytes
                .load(Ordering::Acquire),
            self.placement_outlines.statistics().uploaded_instances,
        ];
        use super::board::{OverlayPass, TraceScope};
        use pomelo_core::display::{CellMode, DisplayCategory as Category, LayerPrimitive};
        let mut base = frame.traces.base();
        base.net_colors = ((!frame.display.appearance.hide_net_colors
            && !frame.display.appearance.nets.is_empty())
            || !frame.display.hidden_nets.is_empty())
        .then(|| Arc::clone(&frame.display));
        base.opacity = frame.display.global_opacity;
        base.object_filter = frame.display.object_filter;
        let mut zones = self.cached_zones;
        let mut custom_zones = self.cached_custom_zones;
        let mut run_pass = |this: &mut Self,
                            pass: OverlayPass,
                            camera_override: Option<pomelo_core::interaction::Camera>,
                            slice: super::board_cache::CommandSlice,
                            zones: &mut u64,
                            custom_zones: &mut u64|
         -> anyhow::Result<()> {
            if pass == OverlayPass::Base && slice.include_outline {
                let mut base_outline = base.clone();
                if let Some(cam) = camera_override {
                    base_outline.camera = Some(cam);
                }
                let outline_calls = timing.map(|_| this.primary_draw_calls());
                let outline_started = timing.map(|_| std::time::Instant::now());
                this.traces
                    .draw_prepared(context, &base_outline, TraceScope::Outline)?;
                if let (Some(started), Some(before)) = (outline_started, outline_calls) {
                    category_us[0][Category::Outline as usize] +=
                        started.elapsed().as_micros() as u64;
                    let after = this.primary_draw_calls();
                    for index in 0..4 {
                        category_primary_draw_calls[0][Category::Outline as usize][index] +=
                            after[index].saturating_sub(before[index]);
                    }
                }
                if camera_override.is_none() {
                    *zones = 0;
                    *custom_zones = 0;
                }
            }
            let mut traces = if pass == OverlayPass::Base {
                base.clone()
            } else {
                frame.traces.clone()
            };
            if let Some(cam) = camera_override {
                traces.camera = Some(cam);
            }
            traces.filled = frame.display.filled;
            traces.object_filter = frame.display.object_filter;
            traces.pass = if pass == OverlayPass::Hover
                && traces.hover_selection.as_ref().is_some_and(|(target, _)| {
                    !matches!(target, pomelo_core::selection::SelectionTarget::Object(_))
                }) {
                OverlayPass::GroupHover
            } else {
                pass
            };
            for &(layer, category) in &commands[slice.start..slice.end] {
                if category != Category::Drill && !frame.display.category_visible(layer, category) {
                    continue;
                }
                traces.material_override = frame.display.appearance.material(layer, category);
                traces.pattern = if pass == OverlayPass::Base
                    && (frame.display.filled || !matches!(category, Category::Pin | Category::Via))
                {
                    frame.display.appearance.material_pattern(layer, category)
                } else {
                    None
                };
                traces.brightness = if pass == OverlayPass::Base {
                    frame.display.layer_brightness(layer)
                } else {
                    1.0
                };
                let command_calls = timing.map(|_| this.primary_draw_calls());
                let command_started = timing.map(|_| std::time::Instant::now());
                // Allegro's shapes slider overrides global alpha for shape fill;
                // ordinary geometry and labels use the independent global value.
                traces.opacity = if pass != OverlayPass::Base
                    || matches!(category, Category::Zone | Category::ZoneOutline)
                {
                    1.0
                } else {
                    frame.display.global_opacity * frame.display.layer_alpha(layer)
                };
                // Pads and vias drawn as outlines on this layer reuse the unfilled style;
                // traces use screen-space union outlines only when their layer cell is outlined.
                traces.filled = match category {
                    Category::Trace => {
                        frame.display.cell_mode(layer, LayerPrimitive::Traces) != CellMode::Outline
                    }
                    Category::Pin => {
                        frame.display.filled
                            && frame.display.cell_mode(layer, LayerPrimitive::Pads)
                                != CellMode::Outline
                    }
                    Category::Via => {
                        frame.display.filled
                            && frame.display.cell_mode(layer, LayerPrimitive::Vias)
                                != CellMode::Outline
                    }
                    _ => frame.display.filled,
                };
                let zone_opacity = frame.copper_opacity
                    * if pass == OverlayPass::Base {
                        frame.display.layer_alpha(layer)
                    } else {
                        1.0
                    };
                match category {
                    Category::Placement
                        if pass == OverlayPass::Base
                            && placement_ready
                            && frame.display.cell_mode(layer, LayerPrimitive::Components)
                                == CellMode::Outline =>
                    {
                        if let Some(source) = &frame.placement_outlines
                            && this.placement_outlines.is_uploaded(source)
                        {
                            let mut outline = traces.with_source(Arc::clone(source));
                            outline.net_colors = None;
                            outline.object_colors = None;
                            outline.pattern = None;
                            outline.object_filter = Default::default();
                            outline.material_override = Some([0.85, 0.87, 0.89, 0.6]);
                            this.placement_outlines.draw_prepared(
                                context,
                                &outline,
                                TraceScope::Layer(layer),
                            )?;
                        }
                    }
                    Category::Placement if pass == OverlayPass::Base && placement_ready => {
                        let mut placement = traces.clone();
                        placement.net_colors = None;
                        placement.object_colors = None;
                        // Placement coverage clips labels without adding a material fill.
                        placement.material_override = Some([0.55, 0.58, 0.62, 0.0]);
                        placement.object_filter = Default::default();
                        placement.pattern = None;
                        placement.color_mode = pomelo_core::display::ColorMode::Layer;
                        if let Some(label) = &label_frame
                            && this.labels.is_uploaded(&label.tracks)
                        {
                            let mut label = label.clone();
                            if let Some(cam) = camera_override {
                                label.camera = Some(cam);
                            }
                            this.placements.draw_annotated(
                                context,
                                &placement,
                                1.0,
                                layer,
                                Some(&placement_label_owners),
                                &mut |batch| {
                                    this.labels.draw_prepared(
                                        context,
                                        &label,
                                        TraceScope::Labels(
                                            layer,
                                            Category::Placement,
                                            Some(batch.object),
                                        ),
                                    )
                                },
                            )?;
                        } else {
                            this.placements
                                .draw_prepared(context, &placement, 1.0, Some(layer))?;
                        }
                        if let Some(source) = &frame.placement_outlines
                            && this.placement_outlines.is_uploaded(source)
                        {
                            let mut outline = placement.with_source(Arc::clone(source));
                            outline.material_override = Some([0.85, 0.87, 0.89, 0.3]);
                            this.placement_outlines.draw_prepared(
                                context,
                                &outline,
                                TraceScope::Layer(layer),
                            )?;
                        }
                    }
                    Category::Placement if pass != OverlayPass::Base && placement_ready => {
                        if let Some(source) = &frame.placement_outlines
                            && this.placement_outlines.is_uploaded(source)
                        {
                            let mut outline = traces.with_source(Arc::clone(source));
                            outline.pattern = None;
                            outline.object_filter = Default::default();
                            this.placement_outlines.draw_prepared(
                                context,
                                &outline,
                                TraceScope::Layer(layer),
                            )?;
                        }
                    }
                    Category::Zone
                        if copper_ready
                            && frame.display.show_copper
                            && frame.display.cell_mode(layer, LayerPrimitive::Copper)
                                == CellMode::Fill
                            && (zone_opacity > 0.0 || pass != OverlayPass::Base) =>
                    {
                        if pass == OverlayPass::Base
                            && let Some(label) = &label_frame
                            && this.labels.is_uploaded(&label.tracks)
                        {
                            let mut label = label.clone();
                            label.brightness = traces.brightness;
                            if let Some(cam) = camera_override {
                                label.camera = Some(cam);
                            }
                            this.copper.draw_annotated(
                                context,
                                &traces,
                                zone_opacity,
                                layer,
                                Some(&zone_label_owners),
                                &mut |batch| {
                                    this.labels.draw_prepared(
                                        context,
                                        &label,
                                        TraceScope::Labels(
                                            layer,
                                            Category::Zone,
                                            Some(batch.object),
                                        ),
                                    )
                                },
                            )?;
                        } else {
                            this.copper.draw_prepared(
                                context,
                                &traces,
                                zone_opacity,
                                Some(layer),
                            )?;
                        }
                        if pass == OverlayPass::Base && camera_override.is_none() {
                            *zones += this.copper.telemetry.visible_zones.load(Ordering::Relaxed);
                        }
                    }
                    Category::ZoneOutline if frame.display.show_copper => {
                        if let Some(source) = &outline_frame
                            && this.zone_outlines.is_uploaded(&source.tracks)
                        {
                            let mut outline = traces.clone();
                            outline.tracks = Arc::clone(&source.tracks);
                            let scope = if pass == OverlayPass::Base {
                                TraceScope::ZoneOutlines(layer)
                            } else {
                                TraceScope::Layer(layer)
                            };
                            this.zone_outlines.draw_prepared(context, &outline, scope)?;
                        }
                    }
                    Category::Trace
                        if layer != pomelo_core::model::LayerId::BOND_TOP
                            && frame
                                .display
                                .primitive_visible(layer, LayerPrimitive::Traces) =>
                    {
                        this.traces
                            .draw_prepared(context, &traces, TraceScope::Layer(layer))?;
                    }
                    Category::Pin | Category::Via | Category::Trace => {
                        // The importer maps die pads to BOND_TOP. Web submits their pin
                        // geometry with etch, including custom fills and unfilled outlines.
                        let die_layer = layer == pomelo_core::model::LayerId::BOND_TOP;
                        if (category == Category::Trace && !die_layer)
                            || (category == Category::Pin && die_layer)
                        {
                            continue;
                        }
                        let kind = match category {
                            Category::Trace => LayerPrimitive::Traces,
                            Category::Via => LayerPrimitive::Vias,
                            _ => LayerPrimitive::Pads,
                        };
                        if !frame.display.primitive_visible(layer, kind) {
                            continue;
                        }
                        if category == Category::Trace {
                            this.traces.draw_prepared(
                                context,
                                &traces,
                                TraceScope::Layer(layer),
                            )?;
                        }
                        let pin = category != Category::Via;
                        if pads_ready {
                            this.pads.draw_scoped(
                                context,
                                &traces,
                                Some(layer),
                                super::pad_pipeline::Visibility::Pads {
                                    pin,
                                    show_backdrills: frame.display.show_backdrills,
                                },
                            )?;
                        }
                        if custom_ready && traces.filled {
                            let visible = |batch: &crate::copper::CopperBatch| {
                                matches!(
                                    batch.selected_object,
                                    pomelo_core::selection::SelectedObject::Pin(_)
                                ) == pin
                            };
                            this.custom_pads.draw_filtered(
                                context,
                                &traces,
                                1.0,
                                Some(layer),
                                Some(&visible),
                            )?;
                            if pass == OverlayPass::Base && camera_override.is_none() {
                                *custom_zones += this
                                    .custom_pads
                                    .telemetry
                                    .visible_zones
                                    .load(Ordering::Relaxed);
                            }
                        }
                        if (!traces.filled || pass != OverlayPass::Base)
                            && let Some(source) = &custom_outline_frame
                            && this.custom_outlines.is_uploaded(&source.tracks)
                        {
                            this.custom_outlines.draw_prepared(
                                context,
                                &traces.with_source(Arc::clone(&source.tracks)),
                                TraceScope::Pads(layer, pin),
                            )?;
                        }
                    }
                    Category::Drawing if frame.display.show_drawings => {
                        if let Some(drawing) = &drawing_frame
                            && this.drawings.is_uploaded(&drawing.tracks)
                        {
                            this.drawings.draw_prepared(
                                context,
                                &{
                                    let mut drawing = drawing.clone();
                                    drawing.pass = pass;
                                    drawing.material_override = traces.material_override;
                                    drawing.opacity = traces.opacity;
                                    drawing.brightness = traces.brightness;
                                    drawing.pattern = traces.pattern;
                                    drawing.object_filter = traces.object_filter;
                                    if let Some(cam) = camera_override {
                                        drawing.camera = Some(cam);
                                    }
                                    drawing
                                },
                                TraceScope::Layer(layer),
                            )?;
                        }
                    }
                    Category::Text if frame.display.show_texts => {
                        if let Some(glyph) = &glyph_frame
                            && this.glyphs.is_uploaded(&glyph.tracks)
                        {
                            this.glyphs.draw_prepared(
                                context,
                                &{
                                    let mut glyph = glyph.clone();
                                    glyph.pass = pass;
                                    glyph.material_override = traces.material_override;
                                    glyph.opacity = traces.opacity;
                                    glyph.brightness = traces.brightness;
                                    glyph.pattern = traces.pattern;
                                    glyph.object_filter = traces.object_filter;
                                    if let Some(cam) = camera_override {
                                        glyph.camera = Some(cam);
                                    }
                                    glyph
                                },
                                TraceScope::Layer(layer),
                            )?;
                        }
                        if let Some(text) = &text_frame
                            && this.texts.is_uploaded(&text.tracks)
                        {
                            this.texts.draw_prepared(
                                context,
                                &{
                                    let mut text = text.clone();
                                    text.pass = traces.pass;
                                    text.material_override = traces.material_override;
                                    text.opacity = traces.opacity;
                                    text.brightness = traces.brightness;
                                    text.pattern = traces.pattern;
                                    text.object_filter = traces.object_filter;
                                    if let Some(cam) = camera_override {
                                        text.camera = Some(cam);
                                    }
                                    text
                                },
                                TraceScope::Layer(layer),
                            )?;
                        }
                    }
                    Category::Drill => {
                        if let Some(source) = &frame.drills
                            && (frame.display.show_drills || frame.display.show_backdrills)
                            && this.drills.has_source(source)
                        {
                            let mut drill_frame = traces.clone();
                            drill_frame.net_colors = None;
                            drill_frame.color_mode = pomelo_core::display::ColorMode::Layer;
                            drill_frame.material_override =
                                Some(traces.material_override.unwrap_or(frame.drill_color));
                            drill_frame.filled = true;
                            this.drills.draw_scoped(
                                context,
                                &drill_frame,
                                None,
                                super::pad_pipeline::Visibility::Drills(&frame.display),
                            )?;
                        }
                        if custom_drill_ready
                            && frame.display.show_drills
                            && let Some(source) = &frame.drills
                        {
                            let visible = |batch: &crate::copper::CopperBatch| {
                                source
                                    .custom
                                    .get(batch.source_index as usize)
                                    .is_some_and(|hole| {
                                        let scope = (hole.source[0] != 0).then(|| {
                                            source
                                                .drill_scopes
                                                .as_ref()
                                                .and_then(|scopes| {
                                                    scopes.get(hole.source[1] as usize)
                                                })
                                                .map_or(&[][..], Vec::as_slice)
                                        });
                                        frame.display.drill_visible(scope)
                                    })
                            };
                            let mut drill_frame = traces.clone();
                            drill_frame.net_colors = None;
                            drill_frame.color_mode = pomelo_core::display::ColorMode::Layer;
                            drill_frame.material_override =
                                Some(traces.material_override.unwrap_or(frame.drill_color));
                            drill_frame.filled = true;
                            drill_frame.pattern = None;
                            drill_frame.object_filter = Default::default();
                            this.custom_drills.draw_filtered(
                                context,
                                &drill_frame,
                                1.0,
                                None,
                                Some(&visible),
                            )?;
                        }
                        if pass == OverlayPass::Base
                            && let Some(label) = &label_frame
                            && this.labels.is_uploaded(&label.tracks)
                        {
                            this.labels.draw_prepared(
                                context,
                                &{
                                    let mut label = label.clone();
                                    label.brightness = traces.brightness;
                                    if let Some(cam) = camera_override {
                                        label.camera = Some(cam);
                                    }
                                    label
                                },
                                TraceScope::Labels(layer, Category::Drill, None),
                            )?;
                        }
                    }
                    _ => {}
                }
                if pass == OverlayPass::Base
                    && matches!(category, Category::Trace | Category::Pin)
                    && let Some(label) = &label_frame
                    && this.labels.is_uploaded(&label.tracks)
                {
                    let primitive = if category == Category::Trace {
                        LayerPrimitive::Traces
                    } else {
                        LayerPrimitive::Pads
                    };
                    if frame.display.primitive_visible(layer, primitive) {
                        this.labels.draw_prepared(
                            context,
                            &{
                                let mut label = label.clone();
                                label.brightness = traces.brightness;
                                if let Some(cam) = camera_override {
                                    label.camera = Some(cam);
                                }
                                label
                            },
                            TraceScope::Labels(layer, category, None),
                        )?;
                    }
                }
                if let Some(started) = command_started {
                    category_us[pass as usize][category as usize] +=
                        started.elapsed().as_micros() as u64;
                    if let Some(before) = command_calls {
                        let after = this.primary_draw_calls();
                        for index in 0..4 {
                            category_primary_draw_calls[pass as usize][category as usize][index] +=
                                after[index].saturating_sub(before[index]);
                        }
                    }
                }
            }
            Ok(())
        };

        let mut cache = self.cache.take().unwrap_or_else(|| {
            super::board_cache::BoardCache::new(Arc::clone(&self.cache_telemetry))
        });
        let base_result = cache.draw_base(
            context,
            frame,
            upload_sig,
            commands.as_slice(),
            |camera_override, slice| {
                run_pass(
                    self,
                    OverlayPass::Base,
                    camera_override,
                    slice,
                    &mut zones,
                    &mut custom_zones,
                )
            },
        );
        self.cache = Some(cache);
        base_result?;
        let full_overlay_slice = super::board_cache::CommandSlice {
            include_outline: false,
            start: 0,
            end: commands.len(),
        };
        for pass in [OverlayPass::Selection, OverlayPass::Hover] {
            if !frame.traces.has_overlay(pass) {
                continue;
            }
            run_pass(
                self,
                pass,
                None,
                full_overlay_slice,
                &mut zones,
                &mut custom_zones,
            )?;
        }
        self.cached_zones = zones;
        self.cached_custom_zones = custom_zones;
        self.copper
            .telemetry
            .visible_zones
            .store(zones, Ordering::Relaxed);
        self.custom_pads
            .telemetry
            .visible_zones
            .store(custom_zones, Ordering::Relaxed);
        crate::frame_timing::record("native_board", timing, || {
            serde_json::json!({
                "camera": frame.traces.camera,
                "viewport": context.viewport,
                "segments": frame.traces.tracks.instances.len(),
                "zones": frame.copper.batches.len(),
                "net": frame.traces.highlighted_net.map(|(id, _)|id.0),
                "visible_layers": frame.layer_order.iter().filter(|&&id|frame.display.layer_visible(id)).map(|id|id.0).collect::<Vec<_>>(),
                "category_order":["outline","drawing","zone","zone_outline","trace","bond_wire","text","pin","via","drill","placement"],
                "category_us": category_us,
                "pass_order": ["base", "selection", "hover"],
                "primary_renderer_order": ["trace", "pad", "drill", "copper"],
                "category_primary_draw_calls": category_primary_draw_calls,
                "trace_stats":self.traces.statistics(),
                "pad_stats":self.pads.statistics(),
                "drill_stats":self.drills.statistics(),
                "label_stats":self.labels.statistics(),
                "copper_stats":self.copper.telemetry.snapshot(),
                "cache_stats":self.cache_telemetry.snapshot(),
                "labels": frame.labels.as_ref().map_or(0, |source|source.instances.len()),
            })
        });
        Ok(())
    }
    fn reset(&mut self) {
        self.placement_outlines.reset();
        self.placements.reset();
        self.glyphs.clear_if_cached();
        self.labels.reset();
        self.zone_outlines.reset();
        self.traces.reset();
        self.drawings.reset();
        self.texts.clear_if_cached();
        self.copper.reset();
        self.pads.reset();
        self.custom_pads.reset();
        self.custom_outlines.clear_if_cached();
        self.drills.reset();
        self.custom_drills.reset();
        if let Some(cache) = self.cache.as_mut() {
            cache.reset();
        }
        self.cached_zones = 0;
        self.cached_custom_zones = 0;
        self.copper_layers_cache = None;
        self.label_owners_cache = None;
        self.commands_cache = None;
    }
}
