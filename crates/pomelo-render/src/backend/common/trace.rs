//! Portable native pipelines using the common command driver.
pub use super::super::instances::InstanceSource;
use super::super::{TraceFrame, board};
use super::Rect;
use super::color_runs::{ColorOverride, ColorOverrideKey, ColorRuns};
use super::driver::{
    Buffer, Draw, Pipeline as GpuPipeline, StencilMode, TraceBatchDraw, TraceCompositeUniforms,
    TraceScratch, TraceUnionPipeline,
};
use super::net_runs::NetRuns;
use super::pad_overlay::OverlayKey;
use super::pad_ranges::PadRanges;
use super::pad_visibility::Accepted;
use super::{Device, NativeGpuContext};
use crate::split_position;
use crate::tracks::PreparedTracks;
use anyhow::{Context as _, ensure};
use pomelo_core::interaction::Camera;
use std::{cell::RefCell, sync::Arc};
pub(crate) const CHUNK_INSTANCES: usize = 16384;
pub(crate) const CHUNKS_PER_FRAME: usize = 8;
const SPATIAL_CHUNK_INSTANCES: usize = 4096;

struct Chunk {
    start: usize,
    count: usize,
    buffer: Buffer,
    nets: NetRuns,
    ranges: PadRanges,
    color_overrides: RefCell<Option<(ColorOverrideKey, ColorRuns)>>,
}
struct ChunkView<'a> {
    start: usize,
    count: usize,
    buffer: &'a Buffer,
    nets: &'a NetRuns,
    ranges: &'a PadRanges,
    color_overrides: &'a RefCell<Option<(ColorOverrideKey, ColorRuns)>>,
}
struct IndexedBuffer {
    buffer: Buffer,
    nets: NetRuns,
    ranges: PadRanges,
    color_overrides: RefCell<Option<(ColorOverrideKey, ColorRuns)>>,
}
pub(crate) struct UploadedTracks<S: InstanceSource = PreparedTracks> {
    pub source: Arc<S>,
    chunks: Vec<Chunk>,
    uploaded: usize,
    lifetime_bytes: u64,
    spatial: Option<crate::scene::residency::ResidencyCache<IndexedBuffer>>,
    overlays: RefCell<[Option<(OverlayKey, Accepted)>; 2]>,
    filter: RefCell<super::object_filter::SourceFilter>,
    #[cfg(test)]
    pub legacy_overlays: bool,
}
impl<S: InstanceSource> UploadedTracks<S> {
    pub fn new(source: Arc<S>) -> anyhow::Result<Self> {
        ensure!(
            source.instances().len() <= u32::MAX as usize,
            "GPU_TRACE_INSTANCE_LIMIT"
        );
        for batch in source.batches() {
            ensure!(
                (batch.start as usize)
                    .checked_add(batch.count as usize)
                    .is_some_and(|end| end <= source.instances().len()),
                "GPU_TRACE_BATCH_RANGE"
            );
        }
        Ok(Self {
            source,
            chunks: Vec::new(),
            uploaded: 0,
            lifetime_bytes: 0,
            spatial: None,
            overlays: RefCell::new([None, None]),
            filter: RefCell::new(super::object_filter::SourceFilter::default()),
            #[cfg(test)]
            legacy_overlays: false,
        })
    }
    pub fn enable_residency(&mut self, soft_bytes: usize) -> anyhow::Result<()> {
        self.spatial = Some(crate::scene::residency::ResidencyCache::new(
            self.source.instances().len(),
            SPATIAL_CHUNK_INSTANCES,
            size_of::<S::Instance>(),
            soft_bytes,
            |range| {
                let mut bounds: Option<pomelo_core::model::Bounds> = None;
                for index in range {
                    let next = self.source.bounds(index)?;
                    if !next.is_valid() {
                        return None;
                    }
                    if let Some(bounds) = &mut bounds {
                        bounds.include(next.min);
                        bounds.include(next.max);
                    } else {
                        bounds = Some(next);
                    }
                }
                bounds
            },
        )?);
        Ok(())
    }
    pub fn ready(&self) -> bool {
        self.spatial
            .as_ref()
            .map_or(self.uploaded == self.source.instances().len(), |cache| {
                cache.ready()
            })
    }
    pub fn lifetime_bytes(&self) -> u64 {
        self.lifetime_bytes
    }
    fn chunks(&self) -> impl Iterator<Item = ChunkView<'_>> {
        self.chunks
            .iter()
            .map(|chunk| ChunkView {
                start: chunk.start,
                count: chunk.count,
                buffer: &chunk.buffer,
                nets: &chunk.nets,
                ranges: &chunk.ranges,
                color_overrides: &chunk.color_overrides,
            })
            .chain(self.spatial.iter().flat_map(|cache| {
                cache.slots.iter().filter_map(|slot| {
                    slot.payload.as_ref().map(|payload| ChunkView {
                        start: slot.range.start,
                        count: slot.range.len(),
                        buffer: &payload.buffer,
                        nets: &payload.nets,
                        ranges: &payload.ranges,
                        color_overrides: &payload.color_overrides,
                    })
                })
            }))
    }
    pub fn uploaded(&self) -> usize {
        self.spatial.as_ref().map_or(self.uploaded, |cache| {
            cache
                .slots
                .iter()
                .filter(|slot| slot.payload.is_some())
                .map(|slot| slot.range.len())
                .sum()
        })
    }
    #[cfg(all(test, target_os = "windows"))]
    pub fn upload_next(&mut self, device: &Device<'_>) -> anyhow::Result<u64> {
        let mut budget = super::copper::UPLOAD_BYTES_PER_FRAME;
        self.upload_visible(device, None, &mut budget)
    }
    pub fn upload_visible(
        &mut self,
        device: &Device<'_>,
        view: Option<pomelo_core::model::Bounds>,
        budget: &mut usize,
    ) -> anyhow::Result<u64> {
        let mut bytes = 0;
        if let Some(cache) = &mut self.spatial {
            cache.update(view)?;
            let max_chunks = budget
                .checked_div(SPATIAL_CHUNK_INSTANCES * size_of::<S::Instance>())
                .unwrap_or(0)
                .saturating_add(1);
            let mut pending = Vec::new();
            pending.try_reserve_exact(max_chunks.min(cache.slots.len()))?;
            pending.extend(cache.pending(max_chunks));
            for index in pending {
                let range = cache.slots[index].range.clone();
                let data = bytemuck::cast_slice(&self.source.instances()[range.clone()]);
                if data.len() > *budget {
                    break;
                }
                if !cache.can_prefetch(index) {
                    continue;
                }
                let buffer = device.structured_buffer(data, size_of::<S::Instance>())?;
                let nets = NetRuns::build(self.source.as_ref(), range.clone())?;
                let ranges = build_source_ranges(self.source.as_ref(), range)?;
                cache.slots[index].payload = Some(IndexedBuffer {
                    buffer,
                    nets,
                    ranges,
                    color_overrides: RefCell::new(None),
                });
                *budget -= data.len();
                bytes += data.len() as u64;
                self.lifetime_bytes += data.len() as u64;
            }
            return Ok(bytes);
        }
        for _ in 0..CHUNKS_PER_FRAME {
            let start = self.uploaded;
            let count = CHUNK_INSTANCES.min(self.source.instances().len() - start);
            if count == 0 {
                break;
            }
            let data = bytemuck::cast_slice(&self.source.instances()[start..start + count]);
            if data.len() > *budget {
                break;
            }
            let buffer = device.structured_buffer(data, size_of::<S::Instance>())?;
            let nets = NetRuns::build(self.source.as_ref(), start..start + count)?;
            let ranges = build_source_ranges(self.source.as_ref(), start..start + count)?;
            bytes += data.len() as u64;
            self.lifetime_bytes += data.len() as u64;
            *budget -= data.len();
            self.chunks.push(Chunk {
                start,
                count,
                buffer,
                nets,
                ranges,
                color_overrides: RefCell::new(None),
            });
            self.uploaded += count;
        }
        Ok(bytes)
    }
    fn overlay<T: InstanceSource>(
        &self,
        frame: &TraceFrame<T>,
        key: &OverlayKey,
        range: std::ops::Range<usize>,
        emit: impl FnMut(std::ops::Range<usize>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let slot = usize::from(frame.pass != board::OverlayPass::Selection);
        let mut entries = self.overlays.borrow_mut();
        if entries[slot]
            .as_ref()
            .is_none_or(|(cached, _)| cached != key)
        {
            let accepted = Accepted::build((0..self.source.instances().len()).map(|index| {
                let ids = self.source.selection_ids(index);
                frame
                    .object_highlight(
                        self.source.selected_object(index),
                        pomelo_core::model::NetId(ids[3]),
                        Some(pomelo_core::model::ObjectId(ids[1])),
                    )
                    .is_some()
            }))?;
            entries[slot] = Some((key.clone(), accepted));
        }
        entries[slot]
            .as_ref()
            .context("GPU_TRACE_OVERLAY_MISSING")?
            .1
            .visible(range, emit)
    }
}
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct Uniforms {
    viewport: [f32; 4],
    canvas: [f32; 4],
    clip: [f32; 4],
    camera: [f32; 4],
    view: [f32; 4],
    color: [f32; 4],
    batch: [u32; 4],
    highlight: [f32; 4],
}
const _: () = assert!(std::mem::size_of::<Uniforms>() == 128);
const _: () = assert!(std::mem::offset_of!(Uniforms, batch) == 96);

pub(crate) struct Pipeline {
    pipeline: GpuPipeline,
    union: Option<TraceUnionPipeline>,
    scratch: RefCell<Option<TraceScratch>>,
    atlas: Option<std::collections::BTreeMap<u16, super::driver::Atlas>>,
}
impl Pipeline {
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn has_scratch(&self) -> bool {
        self.scratch.borrow().is_some()
    }
    pub fn new(device: &Device<'_>) -> anyhow::Result<Self> {
        Ok(Self {
            pipeline: device.pipeline(super::Shader::Trace)?,
            union: Some(device.trace_union_pipeline()?),
            scratch: RefCell::new(None),
            atlas: None,
        })
    }
    pub fn new_text(device: &Device<'_>) -> anyhow::Result<Self> {
        Ok(Self {
            pipeline: device.pipeline(super::Shader::Text)?,
            union: None,
            scratch: RefCell::new(None),
            atlas: None,
        })
    }
    pub fn new_msdf(
        device: &Device<'_>,
        font: &crate::text::msdf::MsdfFont,
    ) -> anyhow::Result<Self> {
        let mut atlas = std::collections::BTreeMap::new();
        for page in &font.pages {
            atlas.insert(
                page.page,
                device.atlas(page.width, page.height, &page.rgba)?,
            );
        }
        Ok(Self {
            pipeline: device.pipeline(super::Shader::Label)?,
            union: None,
            scratch: RefCell::new(None),
            atlas: Some(atlas),
        })
    }
    pub fn draw<S: InstanceSource, T: InstanceSource>(
        &self,
        context: &NativeGpuContext<'_>,
        frame: &TraceFrame<T>,
        cache: &UploadedTracks<S>,
        scope: board::TraceScope,
    ) -> anyhow::Result<u64> {
        let bounds = context.bounds;
        let width = bounds.size.width.0;
        let height = bounds.size.height.0;
        if width <= 0.0 || height <= 0.0 {
            return Ok(0);
        }
        let camera = if let Some(mut camera) = frame.camera {
            camera.pixels_per_mm *= f64::from(frame.scale_factor);
            camera
        } else {
            let mut camera = Camera::default();
            ensure!(
                camera.fit(
                    frame.bounds,
                    f64::from(width),
                    f64::from(height),
                    f64::from(width.min(height)) * 0.04
                ),
                "GPU_TRACE_CAMERA_FIT"
            );
            camera
        };
        ensure!(
            camera.pixels_per_mm.is_finite()
                && camera.pixels_per_mm > 0.0
                && (camera.pixels_per_mm as f32).is_finite(),
            "GPU_TRACE_CAMERA_SCALE"
        );
        let [x, dx] = split_position(camera.center.x);
        let [y, dy] = split_position(camera.center.y);
        ensure!(
            [x, dx, y, dy].into_iter().all(f32::is_finite),
            "GPU_TRACE_CAMERA_CENTER"
        );
        let clip = context.clip_bounds();
        let rect = Rect {
            left: clip.origin.x.0.floor().max(0.0) as i32,
            top: clip.origin.y.0.floor().max(0.0) as i32,
            right: (clip.origin.x.0 + clip.size.width.0)
                .ceil()
                .min(context.viewport[0]) as i32,
            bottom: (clip.origin.y.0 + clip.size.height.0)
                .ceil()
                .min(context.viewport[1]) as i32,
        };
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return Ok(0);
        }
        let cull_rect = match context.device.clip_override() {
            Some(limit) => match rect.intersect(limit) {
                Some(clipped) => clipped,
                None => return Ok(0),
            },
            None => rect,
        };
        let view_min_corner = camera.view_to_board(
            pomelo_core::model::Point::new(
                f64::from(cull_rect.left) - f64::from(bounds.origin.x.0),
                f64::from(cull_rect.top) - f64::from(bounds.origin.y.0),
            ),
            f64::from(width),
            f64::from(height),
        );
        let view_max_corner = camera.view_to_board(
            pomelo_core::model::Point::new(
                f64::from(cull_rect.right) - f64::from(bounds.origin.x.0),
                f64::from(cull_rect.bottom) - f64::from(bounds.origin.y.0),
            ),
            f64::from(width),
            f64::from(height),
        );
        let base_view_bounds = [
            view_min_corner.x.min(view_max_corner.x),
            view_min_corner.y.min(view_max_corner.y),
            view_min_corner.x.max(view_max_corner.x),
            view_min_corner.y.max(view_max_corner.y),
        ];
        let base_view_span = (base_view_bounds[2] - base_view_bounds[0])
            .max(base_view_bounds[3] - base_view_bounds[1]);
        let covers_board = frame.bounds.is_valid()
            && context.device.clip_override().is_none()
            && base_view_bounds[0] <= frame.bounds.min.x
            && base_view_bounds[2] >= frame.bounds.max.x
            && base_view_bounds[1] <= frame.bounds.min.y
            && base_view_bounds[3] >= frame.bounds.max.y;
        let (selection_id, selection_kind, highlight) = match frame.highlighted_trace {
            Some((board::TraceSelection::Segment(id), color)) => (id.0, 2, color),
            Some((board::TraceSelection::Track(id), color)) => (id.0, 3, color),
            None => frame
                .highlighted_net
                .map_or((0, 0, [0.0; 4]), |(net, color)| {
                    (net.0, u32::from(net.0 != 0), color)
                }),
        };
        let base_batch_flags = match scope {
            board::TraceScope::ZoneOutlines(_) => 1,
            _ => 0,
        };
        let mut uniforms = Uniforms {
            viewport: [
                context.viewport[0],
                context.viewport[1],
                frame.scale_factor,
                f32::from(u8::from(frame.filled)),
            ],
            canvas: [bounds.origin.x.0, bounds.origin.y.0, width, height],
            clip: [
                clip.origin.x.0,
                clip.origin.y.0,
                clip.size.width.0,
                clip.size.height.0,
            ],
            camera: [x, y, dx, dy],
            view: [
                camera.pixels_per_mm as f32,
                if camera.flipped { -1.0 } else { 1.0 },
                frame.opacity,
                frame.pass as u8 as f32,
            ],
            color: frame.fallback_color,
            batch: [0, selection_id, selection_kind, base_batch_flags],
            highlight,
        };
        let use_union = self.union.is_some()
            && !context.device.in_stencil_scope()
            && matches!(scope, board::TraceScope::All | board::TraceScope::Layer(_));
        let mut union_draws: Vec<TraceBatchDraw<'_, Buffer>> = Vec::new();
        let mut union_bounds = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        let mut has_priority = false;
        let mut multi_color = false;
        let mut all_opaque = true;
        let mut total_union_instances = 0u64;
        let mut first_color: Option<[f32; 4]> = None;
        let mut draws = 0;
        #[cfg(not(test))]
        let legacy = false;
        #[cfg(test)]
        let legacy = cache.legacy_overlays;
        let overlay_key =
            (!legacy && frame.pass != board::OverlayPass::Base).then(|| OverlayKey::new(frame));
        let net_overlay = (!legacy).then(|| super::pad::overlay_net(frame)).flatten();
        for batch in cache.source.batches() {
            let selected = match scope {
                board::TraceScope::All => true,
                board::TraceScope::Layer(layer) | board::TraceScope::ZoneOutlines(layer) => {
                    !batch.outline && batch.layer == layer
                }
                board::TraceScope::Outline => batch.outline,
                board::TraceScope::Labels(layer, _, _) => batch.layer == layer,
                board::TraceScope::Pads(layer, _) => batch.layer == layer,
            };
            if !selected {
                continue;
            }
            if batch.outline && overlay_key.is_some() {
                continue;
            }
            uniforms.color = if batch.outline {
                let mut color = frame.fallback_color;
                color[3] *= frame.opacity;
                color
            } else {
                frame.layer_color(batch.layer)
            };
            let base_color = uniforms.color;
            for chunk in cache.chunks() {
                let start = (batch.start as usize).max(chunk.start);
                let end = ((batch.start + batch.count) as usize).min(chunk.start + chunk.count);
                if start >= end {
                    continue;
                }
                let use_color_runs = !legacy
                    && frame.pass == board::OverlayPass::Base
                    && !S::MSDF
                    && !batch.outline
                    && !matches!(
                        scope,
                        board::TraceScope::Pads(_, _) | board::TraceScope::Labels(_, _, _)
                    )
                    && frame.highlighted_related_objects.is_none()
                    && frame.highlighted_object.is_none()
                    && frame.hovered_object.is_none()
                    && frame
                        .highlighted_objects
                        .as_ref()
                        .is_none_or(|(ids, _)| ids.is_empty())
                    && frame.highlighted_net.is_none()
                    && frame.highlighted_trace.is_none()
                    && frame.has_color_overrides();
                let mut draw_range = |range: std::ops::Range<usize>| -> anyhow::Result<()> {
                    let mut emit_span = |span_start: usize,
                                         span_end: usize,
                                         color: Option<[f32; 4]>,
                                         priority: bool,
                                         page: u16|
                     -> anyhow::Result<()> {
                        if frame.pass != board::OverlayPass::Base && color.is_none() {
                            return Ok(());
                        }
                        uniforms.color = color.unwrap_or(base_color);
                        if frame.pass == board::OverlayPass::Base && uniforms.color[3] <= 0.0 {
                            return Ok(());
                        }
                        // Copper boundaries stay white for selection and hover alike.
                        uniforms.view[3] = if frame.pass != board::OverlayPass::Base
                            && color.is_some()
                            && matches!(
                                cache.source.selected_object(span_start),
                                pomelo_core::selection::SelectedObject::Zone(_)
                            ) {
                            board::OverlayPass::Selection as u8 as f32
                        } else {
                            frame.pass as u8 as f32
                        };
                        // Network colors are computed per instance; object overrides still win.
                        uniforms.view[2] = if S::MSDF {
                            frame.opacity
                        } else {
                            f32::from(u8::from(
                                frame.color_mode == pomelo_core::display::ColorMode::Net
                                    && !batch.outline
                                    && !S::COMPACT_TEXT
                                    && color.is_none(),
                            ))
                        };
                        uniforms.batch[2] = if color.is_some() { 0 } else { selection_kind };
                        uniforms.batch[0] = (span_start - chunk.start) as u32;
                        uniforms.batch[3] = base_batch_flags | if priority { 16 } else { 0 };
                        if use_union {
                            if uniforms.color[3] < 0.999 {
                                all_opaque = false;
                            }
                            if priority || uniforms.batch[2] != 0 {
                                has_priority = true;
                                multi_color = true;
                            }
                            if uniforms.view[2] != 0.0 {
                                multi_color = true;
                            }
                            match first_color {
                                None => first_color = Some(uniforms.color),
                                Some(first) if first != uniforms.color => multi_color = true,
                                _ => {}
                            }
                            let mut packed = [0u8; 128];
                            packed.copy_from_slice(bytemuck::bytes_of(&uniforms));
                            let instances = (span_end - span_start) as u32;
                            total_union_instances += u64::from(instances);
                            union_draws.push(TraceBatchDraw {
                                uniforms: packed,
                                vertices: chunk.buffer,
                                instances,
                            });
                            let span_len = span_end - span_start;
                            if span_len <= 16 {
                                for idx in span_start..span_end {
                                    if let Some(b) = cache.source.bounds(idx) {
                                        union_bounds[0] = union_bounds[0].min(b.min.x);
                                        union_bounds[1] = union_bounds[1].min(b.min.y);
                                        union_bounds[2] = union_bounds[2].max(b.max.x);
                                        union_bounds[3] = union_bounds[3].max(b.max.y);
                                    } else {
                                        union_bounds = [
                                            f64::NEG_INFINITY,
                                            f64::NEG_INFINITY,
                                            f64::INFINITY,
                                            f64::INFINITY,
                                        ];
                                    }
                                }
                            } else {
                                let b = chunk.ranges.range_bounds(
                                    (span_start - chunk.start)..(span_end - chunk.start),
                                );
                                union_bounds[0] = union_bounds[0].min(b[0]);
                                union_bounds[1] = union_bounds[1].min(b[1]);
                                union_bounds[2] = union_bounds[2].max(b[2]);
                                union_bounds[3] = union_bounds[3].max(b[3]);
                            }
                            draws += 1;
                            return Ok(());
                        }
                        context.device.draw(
                            &self.pipeline,
                            Draw {
                                pattern_mask: frame
                                    .pattern
                                    .map_or([0xffff; 16], |pattern| pattern.rows()),
                                pixel_filter: [0.0; 2],
                                brightness: frame.brightness,
                                uniforms: bytemuck::bytes_of(&uniforms),
                                vertices: chunk.buffer,
                                indices: None,
                                start: 0,
                                count: 4,
                                instances: (span_end - span_start) as u32,
                                rect,
                                stencil: StencilMode::Inherited,
                                atlas: self
                                    .atlas
                                    .as_ref()
                                    .map(|atlas| atlas.get(&page).context("GPU_MSDF_PAGE_MISSING"))
                                    .transpose()?,
                            },
                        )?;
                        draws += 1;
                        Ok(())
                    };
                    if use_color_runs {
                        {
                            let mut slot = chunk.color_overrides.borrow_mut();
                            if slot.as_ref().is_none_or(|(key, _)| {
                                !key.matches(&frame.net_colors, &frame.object_colors)
                            }) {
                                let display = frame.net_colors.as_deref();
                                let obj_colors = frame.object_colors.as_deref();
                                let runs = ColorRuns::build(chunk.count, |local| {
                                    let idx = chunk.start + local;
                                    ColorOverride::resolve(
                                        display,
                                        obj_colors,
                                        cache.source.selected_object(idx),
                                        pomelo_core::model::NetId(
                                            cache.source.selection_ids(idx)[3],
                                        ),
                                    )
                                })?;
                                *slot = Some((
                                    ColorOverrideKey::new(&frame.net_colors, &frame.object_colors),
                                    runs,
                                ));
                            }
                        }
                        let slot = chunk.color_overrides.borrow();
                        let (_, runs) = slot.as_ref().context("GPU_TRACE_COLOR_RUNS_MISSING")?;
                        let local = (range.start - chunk.start)..(range.end - chunk.start);
                        return runs.visit(local, |sub, ov| {
                            if ov == ColorOverride::Hidden {
                                return Ok(());
                            }
                            emit_span(
                                sub.start + chunk.start,
                                sub.end + chunk.start,
                                ov.rgba(frame.opacity),
                                false,
                                0,
                            )
                        });
                    }
                    let mut cursor = range.start;
                    let end = range.end;
                    while cursor < end {
                        let span_start = cursor;
                        let accepted = |index: usize| match scope {
                            board::TraceScope::Pads(_, pin) => {
                                matches!(
                                    cache.source.selected_object(index),
                                    pomelo_core::selection::SelectedObject::Pin(_)
                                ) == pin
                            }
                            board::TraceScope::Labels(_, category, owner) => {
                                cache.source.label_category(index) == category as u32
                                    && owner.is_none_or(|id| {
                                        cache.source.selection_ids(index)[0] == id.0
                                    })
                            }
                            _ => true,
                        };
                        let accept = accepted(cursor);
                        let page = cache.source.atlas_page(cursor);
                        let selected = |index: usize| {
                            if batch.outline {
                                return None;
                            }
                            frame.object_highlight(
                                cache.source.selected_object(index),
                                pomelo_core::model::NetId(cache.source.selection_ids(index)[3]),
                                Some(pomelo_core::model::ObjectId(
                                    cache.source.selection_ids(index)[1],
                                )),
                            )
                        };
                        let span_is_priority = |index: usize| {
                            frame.pass == board::OverlayPass::Base
                                && !batch.outline
                                && frame.selected(
                                    cache.source.selected_object(index),
                                    pomelo_core::model::NetId(cache.source.selection_ids(index)[3]),
                                    Some(pomelo_core::model::ObjectId(
                                        cache.source.selection_ids(index)[1],
                                    )),
                                )
                        };
                        let color = if overlay_key.is_some() {
                            Some(if frame.pass == board::OverlayPass::Selection {
                                [1.0, 1.0, 1.0, 0.9]
                            } else {
                                [0.63, 1.0, 0.85, 0.9]
                            })
                        } else {
                            selected(cursor)
                        };
                        let priority = color.is_some() && span_is_priority(cursor);
                        cursor += 1;
                        if (overlay_key.is_some()
                            && !S::MSDF
                            && !matches!(
                                scope,
                                board::TraceScope::Pads(_, _) | board::TraceScope::Labels(_, _, _)
                            ))
                            || (frame.pass == board::OverlayPass::Base
                                && !S::MSDF
                                && !matches!(scope, board::TraceScope::Pads(_, _))
                                && frame.highlighted_related_objects.is_none()
                                && frame.highlighted_object.is_none()
                                && frame.hovered_object.is_none()
                                && !frame.has_color_overrides())
                        {
                            cursor = end;
                        } else {
                            while cursor < end
                                && (overlay_key.is_some()
                                    || (selected(cursor) == color
                                        && (color.is_some() && span_is_priority(cursor))
                                            == priority))
                                && accepted(cursor) == accept
                                && cache.source.atlas_page(cursor) == page
                            {
                                cursor += 1;
                            }
                        }
                        if !accept {
                            continue;
                        }
                        emit_span(span_start, cursor, color, priority, page)?;
                    }
                    Ok(())
                };
                let mut filtered = |range: std::ops::Range<usize>| {
                    if frame.object_filter.minimum_pixels == 0 {
                        draw_range(range)
                    } else {
                        cache.filter.borrow_mut().visible(
                            &*cache.source,
                            frame.object_filter,
                            camera.pixels_per_mm / f64::from(frame.scale_factor),
                            range,
                            &mut draw_range,
                        )
                    }
                };
                let mut culled = |range: std::ops::Range<usize>| {
                    if covers_board || range.is_empty() {
                        return filtered(range);
                    }
                    let magnitude = chunk
                        .ranges
                        .coordinate_magnitude()
                        .max(camera.center.x.abs())
                        .max(camera.center.y.abs());
                    let padding = 6.0 * f64::from(frame.scale_factor) / camera.pixels_per_mm
                        + magnitude * f64::from(f32::EPSILON).powi(2) * 8.0
                        + base_view_span * f64::from(f32::EPSILON) * 8.0;
                    let view = [
                        base_view_bounds[0] - padding,
                        base_view_bounds[1] - padding,
                        base_view_bounds[2] + padding,
                        base_view_bounds[3] + padding,
                    ];
                    let local = (range.start - chunk.start)..(range.end - chunk.start);
                    chunk.ranges.visible(view, local, |sub| {
                        filtered((sub.start + chunk.start)..(sub.end + chunk.start))
                    })
                };
                if let Some((net, pointer)) = net_overlay
                    && pointer.is_none_or(|object| !chunk.nets.may_contain(object))
                {
                    chunk.nets.visible(net.0, start..end, culled)?;
                } else if let Some(key) = overlay_key.as_ref() {
                    cache.overlay(frame, key, start..end, culled)?;
                } else {
                    culled(start..end)?;
                }
            }
        }
        if use_union && !union_draws.is_empty() {
            // Opaque filled base layers (and single-segment layers) cannot double-darken at
            // round-cap joints and do not need morphological outline extraction. Draw them
            // directly in the active render pass to avoid offscreen scratch passes and TBDR
            // tile-memory flushes.
            let bypass_union = frame.pass == board::OverlayPass::Base
                && frame.filled
                && ((all_opaque && !has_priority && context.device.effective_opacity() >= 0.999)
                    || total_union_instances <= 1);
            if bypass_union {
                let pattern_mask = frame.pattern.map_or([0xffff; 16], |pattern| pattern.rows());
                for draw in &union_draws {
                    context.device.draw(
                        &self.pipeline,
                        Draw {
                            pattern_mask,
                            pixel_filter: [0.0; 2],
                            brightness: frame.brightness,
                            uniforms: &draw.uniforms,
                            vertices: draw.vertices,
                            indices: None,
                            start: 0,
                            count: 4,
                            instances: draw.instances,
                            rect,
                            stencil: StencilMode::Inherited,
                            atlas: None,
                        },
                    )?;
                }
                return Ok(draws);
            }
            let union_rect = if union_bounds.into_iter().all(f64::is_finite)
                && union_bounds[0] <= union_bounds[2]
                && union_bounds[1] <= union_bounds[3]
            {
                let a = camera.board_to_view(
                    pomelo_core::model::Point::new(union_bounds[0], union_bounds[1]),
                    f64::from(width),
                    f64::from(height),
                );
                let b = camera.board_to_view(
                    pomelo_core::model::Point::new(union_bounds[2], union_bounds[3]),
                    f64::from(width),
                    f64::from(height),
                );
                let pad = (6.0 * f64::from(frame.scale_factor)).ceil();
                let tight = Rect {
                    left: ((a.x.min(b.x) + f64::from(bounds.origin.x.0) - pad).floor() as i32)
                        .max(rect.left),
                    top: ((a.y.min(b.y) + f64::from(bounds.origin.y.0) - pad).floor() as i32)
                        .max(rect.top),
                    right: ((a.x.max(b.x) + f64::from(bounds.origin.x.0) + pad).ceil() as i32)
                        .min(rect.right),
                    bottom: ((a.y.max(b.y) + f64::from(bounds.origin.y.0) + pad).ceil() as i32)
                        .min(rect.bottom),
                };
                if tight.right <= tight.left || tight.bottom <= tight.top {
                    return Ok(draws);
                }
                tight
            } else {
                rect
            };
            let union = self
                .union
                .as_ref()
                .context("GPU_TRACE_UNION_PIPELINE_MISSING")?;
            let tex_size = {
                let size = context.device.target_size();
                if size[0] > 0 && size[1] > 0 {
                    size
                } else {
                    [
                        context.viewport[0].ceil().max(1.0) as u32,
                        context.viewport[1].ceil().max(1.0) as u32,
                    ]
                }
            };
            let mut scratch_slot = self.scratch.borrow_mut();
            context
                .device
                .ensure_trace_scratch(&mut scratch_slot, tex_size)?;
            let scratch = scratch_slot.as_ref().context("GPU_TRACE_SCRATCH_MISSING")?;
            let use_paint = frame.pass == board::OverlayPass::Base && multi_color;
            context
                .device
                .draw_trace_union_coverage(union, scratch, union_rect, &union_draws)?;
            if use_paint {
                context.device.draw_trace_union_paint(
                    union,
                    scratch,
                    union_rect,
                    has_priority,
                    &union_draws,
                )?;
            }
            let mode = match frame.pass {
                board::OverlayPass::Base => u32::from(!frame.filled),
                board::OverlayPass::Selection => 2,
                board::OverlayPass::Hover => 3,
                board::OverlayPass::GroupHover => 4,
            };
            let composite = TraceCompositeUniforms {
                viewport: [
                    context.viewport[0],
                    context.viewport[1],
                    frame.scale_factor,
                    0.0,
                ],
                canvas: [bounds.origin.x.0, bounds.origin.y.0, width, height],
                rect: [
                    union_rect.left as f32,
                    union_rect.top as f32,
                    union_rect.right as f32,
                    union_rect.bottom as f32,
                ],
                color: first_color.unwrap_or(frame.fallback_color),
                params: [mode, u32::from(use_paint), tex_size[0], tex_size[1]],
            };
            context.device.draw_trace_union_composite(
                union,
                scratch,
                &composite,
                frame.brightness,
                frame.pattern.map_or([0xffff; 16], |pattern| pattern.rows()),
                union_rect,
            )?;
        }
        Ok(draws)
    }
}

fn build_source_ranges<S: InstanceSource>(
    source: &S,
    range: std::ops::Range<usize>,
) -> anyhow::Result<PadRanges> {
    PadRanges::build(range.map(|index| {
        source.bounds(index).map_or(
            [
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::INFINITY,
            ],
            |b| [b.min.x, b.min.y, b.max.x, b.max.y],
        )
    }))
}
