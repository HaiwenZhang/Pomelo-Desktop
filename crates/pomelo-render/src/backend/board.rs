//! Real scene trace renderer with typed GPUI frame snapshots.

use super::trace_pipeline::{InstanceSource, Pipeline, UploadedTracks};
use super::{NativeGpuContext, NativeGpuRenderer};
use crate::tracks::PreparedTracks;
use anyhow::Context as _;
use pomelo_core::{
    interaction::Camera,
    model::{Bounds, LayerId},
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

#[derive(Clone, Copy)]
pub(super) enum TraceScope {
    All,
    Layer(LayerId),
    /// Base zone boundaries retain a physical hairline at every shape opacity.
    ZoneOutlines(LayerId),
    Outline,
    /// Custom pad edges filtered by owner category (pin=true / via=false).
    Pads(LayerId, bool),
    Labels(
        LayerId,
        pomelo_core::display::DisplayCategory,
        Option<pomelo_core::model::ObjectId>,
    ),
}

pub type ObjectColors = BTreeMap<pomelo_core::selection::SelectedObject, [f32; 3]>;

pub struct TraceFrame<S: InstanceSource = PreparedTracks> {
    /// Borrow the document snapshot for net colors; no source geometry expansion.
    pub net_colors: Option<Arc<pomelo_core::display::BoardDisplay>>,
    /// RGB modulation of this command; overlays use full brightness.
    pub pattern: Option<pomelo_core::appearance::pattern::FillPattern>,
    pub object_filter: pomelo_core::display::filter::ObjectFilter,
    pub brightness: f32,
    pub object_colors: Option<Arc<ObjectColors>>,
    pub pass: OverlayPass,
    pub filled: bool,
    pub hover_selection: Option<(
        pomelo_core::selection::SelectionTarget,
        Arc<std::collections::BTreeSet<pomelo_core::selection::SelectedObject>>,
    )>,
    pub color_mode: pomelo_core::display::ColorMode,
    pub tracks: Arc<S>,
    pub bounds: Bounds,
    /// Optional camera in viewport-local logical pixels; None fits the complete board.
    pub camera: Option<Camera>,
    pub scale_factor: f32,
    pub colors: Arc<BTreeMap<LayerId, [f32; 4]>>,
    pub fallback_color: [f32; 4],
    /// Optional category color selected by the board compositor.
    pub material_override: Option<[f32; 4]>,
    /// Base material alpha; selection and hover remain independently readable.
    pub opacity: f32,
    pub highlighted_objects: Option<(
        Arc<std::collections::BTreeSet<pomelo_core::model::ObjectId>>,
        [f32; 4],
    )>,
    pub highlighted_net: Option<(pomelo_core::model::NetId, [f32; 4])>,
    pub highlighted_trace: Option<(TraceSelection, [f32; 4])>,
    pub highlighted_object: Option<(pomelo_core::selection::SelectedObject, [f32; 4])>,
    pub hovered_object: Option<(pomelo_core::selection::SelectedObject, [f32; 4])>,
    pub highlighted_related_objects: Option<(
        Arc<std::collections::BTreeSet<pomelo_core::selection::SelectedObject>>,
        [f32; 4],
    )>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OverlayPass {
    #[default]
    Base = 0,
    Selection = 1,
    Hover = 2,
    GroupHover = 3,
}

impl<S: InstanceSource> Clone for TraceFrame<S> {
    fn clone(&self) -> Self {
        Self {
            net_colors: self.net_colors.clone(),
            pattern: self.pattern,
            object_filter: self.object_filter,
            brightness: self.brightness,
            object_colors: self.object_colors.clone(),
            pass: self.pass,
            filled: self.filled,
            hover_selection: self.hover_selection.clone(),
            color_mode: self.color_mode,
            tracks: Arc::clone(&self.tracks),
            bounds: self.bounds,
            camera: self.camera,
            scale_factor: self.scale_factor,
            colors: Arc::clone(&self.colors),
            fallback_color: self.fallback_color,
            material_override: self.material_override,
            opacity: self.opacity,
            highlighted_objects: self.highlighted_objects.clone(),
            highlighted_net: self.highlighted_net,
            highlighted_trace: self.highlighted_trace,
            highlighted_object: self.highlighted_object,
            hovered_object: self.hovered_object,
            highlighted_related_objects: self.highlighted_related_objects.clone(),
        }
    }
}

impl<S: InstanceSource> TraceFrame<S> {
    /// A single selected net can be tested per instance by the pad vertex shader.
    pub(super) fn selected_net_only(&self) -> Option<pomelo_core::model::NetId> {
        (self.pass == OverlayPass::Selection)
            .then(|| self.sole_selected_net())
            .flatten()
    }

    /// The sole selection predicate is a connected network, independent of overlay pass.
    pub(super) fn sole_selected_net(&self) -> Option<pomelo_core::model::NetId> {
        if self.highlighted_object.is_some()
            || self.highlighted_trace.is_some()
            || self
                .highlighted_objects
                .as_ref()
                .is_some_and(|(ids, _)| !ids.is_empty())
            || self
                .highlighted_related_objects
                .as_ref()
                .is_some_and(|(ids, _)| !ids.is_empty())
        {
            return None;
        }
        self.highlighted_net
            .map(|(net, _)| net)
            .filter(|net| net.0 != 0)
    }

    /// Empty overlays cannot produce fragments; avoid scanning every source for them.
    pub(super) fn has_overlay(&self, pass: OverlayPass) -> bool {
        match pass {
            OverlayPass::Base => true,
            OverlayPass::Selection => {
                self.highlighted_object.is_some()
                    || self.highlighted_trace.is_some()
                    || self.highlighted_net.is_some_and(|(id, _)| id.0 != 0)
                    || self
                        .highlighted_objects
                        .as_ref()
                        .is_some_and(|(ids, _)| !ids.is_empty())
                    || self
                        .highlighted_related_objects
                        .as_ref()
                        .is_some_and(|(ids, _)| !ids.is_empty())
            }
            OverlayPass::Hover | OverlayPass::GroupHover => {
                self.hovered_object.is_some() || self.hover_selection.is_some()
            }
        }
    }

    pub(super) fn with_source<T: InstanceSource>(&self, tracks: Arc<T>) -> TraceFrame<T> {
        TraceFrame {
            net_colors: self.net_colors.clone(),
            tracks,
            pattern: self.pattern,
            object_filter: self.object_filter,
            brightness: self.brightness,
            object_colors: self.object_colors.clone(),
            pass: self.pass,
            filled: self.filled,
            hover_selection: self.hover_selection.clone(),
            color_mode: self.color_mode,
            bounds: self.bounds,
            camera: self.camera,
            scale_factor: self.scale_factor,
            colors: Arc::clone(&self.colors),
            fallback_color: self.fallback_color,
            material_override: self.material_override,
            opacity: self.opacity,
            highlighted_objects: self.highlighted_objects.clone(),
            highlighted_net: self.highlighted_net,
            highlighted_trace: self.highlighted_trace,
            highlighted_object: self.highlighted_object,
            hovered_object: self.hovered_object,
            highlighted_related_objects: self.highlighted_related_objects.clone(),
        }
    }
    pub(super) fn selected(
        &self,
        object: pomelo_core::selection::SelectedObject,
        net: pomelo_core::model::NetId,
        track: Option<pomelo_core::model::ObjectId>,
    ) -> bool {
        use pomelo_core::selection::SelectedObject;
        self.highlighted_object.is_some_and(|(id, _)| id == object)
            || self
                .highlighted_related_objects
                .as_ref()
                .is_some_and(|(ids, _)| ids.contains(&object))
            || matches!(object, SelectedObject::Pin(id) if self.highlighted_objects.as_ref().is_some_and(|(ids, _)| ids.contains(&id)))
            || self
                .highlighted_net
                .is_some_and(|(id, _)| id.0 != 0 && id == net)
            || self.highlighted_trace.is_some_and(|(id, _)| match id {
                TraceSelection::Segment(id) => object == SelectedObject::Segment(id),
                TraceSelection::Track(id) => track == Some(id),
            })
    }

    pub(super) fn base(&self) -> Self {
        let mut base = self.clone();
        base.pass = OverlayPass::Base;
        base.highlighted_objects = None;
        base.highlighted_related_objects = None;
        base.highlighted_net = None;
        base.highlighted_trace = None;
        base.highlighted_object = None;
        base.hovered_object = None;
        base.hover_selection = None;
        base
    }
    pub(super) fn layer_color(&self, layer: LayerId) -> [f32; 4] {
        let mut color = self.material_override.unwrap_or_else(|| {
            self.colors
                .get(&layer)
                .copied()
                .unwrap_or(self.fallback_color)
        });
        color[3] *= self.opacity;
        color
    }
    pub(super) fn material_color(
        &self,
        layer: LayerId,
        net: pomelo_core::model::NetId,
    ) -> [f32; 4] {
        crate::scene::colors::copper_color(self.color_mode, self.layer_color(layer), net)
    }

    pub(super) fn has_color_overrides(&self) -> bool {
        self.object_colors
            .as_ref()
            .is_some_and(|colors| !colors.is_empty())
            || self.net_colors.as_ref().is_some_and(|display| {
                (!display.appearance.hide_net_colors && !display.appearance.nets.is_empty())
                    || !display.hidden_nets.is_empty()
            })
    }

    pub(super) fn object_highlight(
        &self,
        object: pomelo_core::selection::SelectedObject,
        net: pomelo_core::model::NetId,
        track: Option<pomelo_core::model::ObjectId>,
    ) -> Option<[f32; 4]> {
        use pomelo_core::selection::SelectedObject;
        if self.pass == OverlayPass::Selection {
            return self
                .selected(object, net, track)
                .then_some([1.0, 1.0, 1.0, 0.9]);
        }
        if matches!(self.pass, OverlayPass::Hover | OverlayPass::GroupHover) {
            use pomelo_core::selection::SelectionTarget;
            let hovered = self
                .hover_selection
                .as_ref()
                .is_some_and(|(target, members)| match *target {
                    SelectionTarget::Net(id) => id.0 != 0 && id == net,
                    SelectionTarget::Track(id) => track == Some(id),
                    SelectionTarget::Component(_) | SelectionTarget::ComponentGroup(_) => {
                        members.contains(&object)
                    }
                    SelectionTarget::Object(id) => id == object,
                })
                || self.hovered_object.is_some_and(|(id, _)| id == object);
            return (hovered && !self.selected(object, net, track))
                .then_some([0.63, 1.0, 0.85, 0.9]);
        }
        // Hidden nets keep their instances but draw nothing in every pass.
        if self
            .net_colors
            .as_ref()
            .is_some_and(|display| !display.net_visible(net))
        {
            return Some([0.0; 4]);
        }
        if self.pass == OverlayPass::Base
            && let Some([r, g, b]) = self
                .object_colors
                .as_ref()
                .and_then(|colors| colors.get(&object).copied())
        {
            return Some([r, g, b, self.opacity]);
        }
        if self.pass == OverlayPass::Base {
            use pomelo_core::display::DisplayCategory as Category;
            let category = match object {
                SelectedObject::Segment(_) => Category::Trace,
                SelectedObject::Pin(_) => Category::Pin,
                SelectedObject::Via(_) => Category::Via,
                SelectedObject::Zone(_) => Category::Zone,
                SelectedObject::Drawing(_) => Category::Drawing,
                SelectedObject::Placement(_) => Category::Placement,
            };
            if let Some(color) = self
                .net_colors
                .as_ref()
                .and_then(|display| display.appearance.net_material(net, category))
            {
                let mut rgba = color.rgba();
                rgba[3] = self.opacity;
                return Some(rgba);
            }
        }
        if let Some((selected, color)) = self.highlighted_object
            && selected == object
        {
            return Some(color);
        }
        if let Some((objects, color)) = &self.highlighted_related_objects
            && objects.contains(&object)
        {
            return Some(*color);
        }
        if let SelectedObject::Pin(id) = object
            && let Some(color) = self
                .highlighted_objects
                .as_ref()
                .and_then(|(objects, color)| objects.contains(&id).then_some(*color))
        {
            return Some(color);
        }
        let selected_trace = self
            .highlighted_trace
            .is_some_and(|(selected, _)| match selected {
                TraceSelection::Segment(id) => object == SelectedObject::Segment(id),
                TraceSelection::Track(id) => track == Some(id),
            });
        if selected_trace
            || self
                .highlighted_net
                .is_some_and(|(selected, _)| selected.0 != 0 && selected == net)
        {
            return None;
        }
        self.hovered_object
            .and_then(|(hovered, color)| (hovered == object).then_some(color))
    }
}

#[derive(Debug, Clone, Copy)]
pub enum TraceSelection {
    Segment(pomelo_core::model::ObjectId),
    Track(pomelo_core::model::ObjectId),
}

#[derive(Default)]
pub struct TraceTelemetry {
    visible_ready: AtomicBool,
    pub(super) pipeline_builds: AtomicU64,
    pub(super) cache_builds: AtomicU64,
    pub(super) uploaded_instances: AtomicU64,
    pub(super) uploaded_bytes: AtomicU64,
    pub(super) draw_calls: AtomicU64,
    pub(super) resets: AtomicU64,
}

#[derive(Debug, serde::Serialize)]
pub struct TraceStatistics {
    pub visible_ready: bool,
    pub pipeline_builds: u64,
    pub cache_builds: u64,
    pub uploaded_instances: u64,
    /// Lifetime upload traffic, including any device recovery.
    pub uploaded_bytes: u64,
    pub draw_calls: u64,
    pub resets: u64,
}

impl TraceTelemetry {
    pub fn snapshot(&self) -> TraceStatistics {
        TraceStatistics {
            visible_ready: self.visible_ready.load(Ordering::Acquire),
            pipeline_builds: self.pipeline_builds.load(Ordering::Relaxed),
            cache_builds: self.cache_builds.load(Ordering::Relaxed),
            uploaded_instances: self.uploaded_instances.load(Ordering::Acquire),
            uploaded_bytes: self.uploaded_bytes.load(Ordering::Relaxed),
            draw_calls: self.draw_calls.load(Ordering::Relaxed),
            resets: self.resets.load(Ordering::Relaxed),
        }
    }
}

pub struct TraceRenderer<S: InstanceSource = PreparedTracks> {
    residency_bytes: Option<usize>,
    pipeline: Option<Pipeline>,
    uploaded: Option<UploadedTracks<S>>,
    telemetry: Arc<TraceTelemetry>,
}

impl<S: InstanceSource> TraceRenderer<S> {
    pub(super) fn statistics(&self) -> TraceStatistics {
        self.telemetry.snapshot()
    }
    pub(super) fn clear_if_cached(&mut self) {
        if self.pipeline.is_some() || self.uploaded.is_some() {
            self.reset();
        }
    }

    pub(super) fn is_uploaded(&self, source: &Arc<S>) -> bool {
        self.uploaded
            .as_ref()
            .is_some_and(|cache| Arc::ptr_eq(&cache.source, source) && cache.ready())
    }
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn has_union_scratch(&self) -> bool {
        self.pipeline
            .as_ref()
            .is_some_and(super::trace_pipeline::Pipeline::has_scratch)
    }
    pub fn new(telemetry: Arc<TraceTelemetry>) -> Self {
        Self {
            residency_bytes: None,
            pipeline: None,
            uploaded: None,
            telemetry,
        }
    }
    pub fn with_residency(mut self, soft_bytes: usize) -> Self {
        self.residency_bytes = Some(soft_bytes);
        self
    }
    pub(super) fn set_telemetry(&mut self, telemetry: Arc<TraceTelemetry>) {
        self.telemetry = telemetry;
    }
}

impl<S: InstanceSource> TraceRenderer<S> {
    /// Prepare resources once per application frame, independently of draw ordering.
    pub(super) fn prepare(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &TraceFrame<S>,
    ) -> anyhow::Result<()> {
        let mut budget = super::copper_pipeline::UPLOAD_BYTES_PER_FRAME;
        self.prepare_with_budget(context, frame, &mut budget)
    }
    pub(super) fn prepare_with_budget(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &TraceFrame<S>,
        budget: &mut usize,
    ) -> anyhow::Result<()> {
        if self.pipeline.is_none() {
            self.pipeline = Some(if S::MSDF {
                Pipeline::new_msdf(
                    &context.device,
                    frame.tracks.font().context("GPU_MSDF_FONT_MISSING")?,
                )?
            } else if S::COMPACT_TEXT {
                Pipeline::new_text(&context.device)?
            } else {
                Pipeline::new(&context.device)?
            });
            self.telemetry
                .pipeline_builds
                .fetch_add(1, Ordering::Relaxed);
        }
        if self
            .uploaded
            .as_ref()
            .is_none_or(|cache| !Arc::ptr_eq(&cache.source, &frame.tracks))
        {
            self.uploaded = Some(UploadedTracks::new(Arc::clone(&frame.tracks))?);
            if let Some(bytes) = self.residency_bytes {
                self.uploaded
                    .as_mut()
                    .context("GPU_TRACE_CACHE_MISSING")?
                    .enable_residency(bytes)?;
            }
            self.telemetry.cache_builds.fetch_add(1, Ordering::Relaxed);
            self.telemetry
                .uploaded_instances
                .store(0, Ordering::Release);
        }
        let cache = self.uploaded.as_mut().context("GPU_TRACE_CACHE_MISSING")?;
        let before = cache.lifetime_bytes();
        let view = frame.camera.and_then(|mut camera| {
            camera.pixels_per_mm *= f64::from(frame.scale_factor);
            let width = f64::from(context.bounds.size.width.0);
            let height = f64::from(context.bounds.size.height.0);
            let a = camera.view_to_board(pomelo_core::model::Point::new(-8.0, -8.0), width, height);
            let b = camera.view_to_board(
                pomelo_core::model::Point::new(width + 8.0, height + 8.0),
                width,
                height,
            );
            let bounds = Bounds {
                min: pomelo_core::model::Point::new(a.x.min(b.x), a.y.min(b.y)),
                max: pomelo_core::model::Point::new(a.x.max(b.x), a.y.max(b.y)),
            };
            bounds.is_valid().then_some(bounds)
        });
        let upload = cache.upload_visible(&context.device, view, budget);
        // Record successful chunks even if a later chunk fails in the same frame.
        let bytes = cache.lifetime_bytes() - before;
        self.telemetry
            .uploaded_bytes
            .fetch_add(bytes, Ordering::Relaxed);
        self.telemetry
            .uploaded_instances
            .store(cache.uploaded() as u64, Ordering::Release);
        self.telemetry
            .visible_ready
            .store(cache.ready(), Ordering::Release);
        upload?;
        Ok(())
    }

    pub(super) fn draw_prepared(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &TraceFrame<S>,
        scope: TraceScope,
    ) -> anyhow::Result<()> {
        let cache = self.uploaded.as_ref().context("GPU_TRACE_CACHE_MISSING")?;
        let draws = self
            .pipeline
            .as_ref()
            .context("GPU_TRACE_PIPELINE_MISSING")?
            .draw(context, frame, cache, scope)?;
        self.telemetry
            .draw_calls
            .fetch_add(draws, Ordering::Relaxed);
        Ok(())
    }
}

impl<S: InstanceSource> NativeGpuRenderer for TraceRenderer<S> {
    type Snapshot = TraceFrame<S>;

    fn draw(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &Self::Snapshot,
    ) -> anyhow::Result<()> {
        self.prepare(context, frame)?;
        self.draw_prepared(context, frame, TraceScope::All)
    }

    fn reset(&mut self) {
        self.pipeline = None;
        self.uploaded = None;
        self.telemetry.visible_ready.store(false, Ordering::Release);
        self.telemetry
            .uploaded_instances
            .store(0, Ordering::Release);
        self.telemetry.resets.fetch_add(1, Ordering::Relaxed);
    }
}
