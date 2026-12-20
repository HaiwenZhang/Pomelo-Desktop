//! Offscreen 2D base-board cache with pan-strip shifting, overview zoom warp and hover/selection reuse.

use super::{
    BoardFrame, NativeGpuContext, ObjectColors, TraceFrame,
    common::{
        Rect,
        driver::{BoardBlitPipeline, BoardBlitUniforms, BoardSurface},
    },
};
use anyhow::{Context as _, ensure};
use pomelo_core::{
    display::BoardDisplay,
    interaction::Camera,
    model::{Bounds, LayerId},
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Default)]
pub struct BoardCacheTelemetry {
    base_hits: AtomicU64,
    pan_reuses: AtomicU64,
    overview_warps: AtomicU64,
    full_renders: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct BoardCacheStatistics {
    pub base_hits: u64,
    pub pan_reuses: u64,
    pub overview_warps: u64,
    pub full_renders: u64,
}

impl BoardCacheTelemetry {
    pub fn snapshot(&self) -> BoardCacheStatistics {
        BoardCacheStatistics {
            base_hits: self.base_hits.load(Ordering::Relaxed),
            pan_reuses: self.pan_reuses.load(Ordering::Relaxed),
            overview_warps: self.overview_warps.load(Ordering::Relaxed),
            full_renders: self.full_renders.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone)]
pub(super) struct BaseKey {
    pub target_size: [u32; 2],
    pub bounds_bits: [u32; 4],
    pub rect: Rect,
    pub scale_factor_bits: u32,
    pub display: Arc<BoardDisplay>,
    pub layer_order: Arc<Vec<LayerId>>,
    pub copper_opacity_bits: u32,
    pub drill_color_bits: [u32; 4],
    pub colors: Arc<BTreeMap<LayerId, [f32; 4]>>,
    pub fallback_color_bits: [u32; 4],
    pub object_colors: Option<Arc<ObjectColors>>,
    pub source_ptrs: [usize; 12],
    pub upload_sig: [u64; 17],
}

impl PartialEq for BaseKey {
    fn eq(&self, other: &Self) -> bool {
        self.target_size == other.target_size
            && self.bounds_bits == other.bounds_bits
            && self.rect == other.rect
            && self.scale_factor_bits == other.scale_factor_bits
            && self.copper_opacity_bits == other.copper_opacity_bits
            && self.drill_color_bits == other.drill_color_bits
            && self.fallback_color_bits == other.fallback_color_bits
            && self.source_ptrs == other.source_ptrs
            && self.upload_sig == other.upload_sig
            && (Arc::ptr_eq(&self.layer_order, &other.layer_order)
                || *self.layer_order == *other.layer_order)
            && colors_eq(&self.colors, &other.colors)
            && (Arc::ptr_eq(&self.display, &other.display) || *self.display == *other.display)
            && object_colors_eq(&self.object_colors, &other.object_colors)
    }
}

fn colors_eq(a: &Arc<BTreeMap<LayerId, [f32; 4]>>, b: &Arc<BTreeMap<LayerId, [f32; 4]>>) -> bool {
    Arc::ptr_eq(a, b)
        || (a.len() == b.len()
            && a.iter().zip(b.iter()).all(|((ka, va), (kb, vb))| {
                ka == kb && va.map(f32::to_bits) == vb.map(f32::to_bits)
            }))
}

fn object_colors_eq(a: &Option<Arc<ObjectColors>>, b: &Option<Arc<ObjectColors>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            Arc::ptr_eq(a, b)
                || (a.len() == b.len()
                    && a.iter().zip(b.iter()).all(|((ka, va), (kb, vb))| {
                        ka == kb && va.map(f32::to_bits) == vb.map(f32::to_bits)
                    }))
        }
        _ => false,
    }
}

fn opt_arc_ptr<T>(value: &Option<Arc<T>>) -> usize {
    value.as_ref().map_or(0, |arc| Arc::as_ptr(arc) as usize)
}

impl BaseKey {
    pub(super) fn from_frame(
        context: &NativeGpuContext<'_>,
        frame: &BoardFrame,
        target_size: [u32; 2],
        rect: Rect,
        upload_sig: [u64; 17],
    ) -> Self {
        let bounds = context.bounds;
        Self {
            target_size,
            bounds_bits: [
                bounds.origin.x.0.to_bits(),
                bounds.origin.y.0.to_bits(),
                bounds.size.width.0.to_bits(),
                bounds.size.height.0.to_bits(),
            ],
            rect,
            scale_factor_bits: frame.traces.scale_factor.to_bits(),
            display: Arc::clone(&frame.display),
            layer_order: Arc::clone(&frame.layer_order),
            copper_opacity_bits: frame.copper_opacity.to_bits(),
            drill_color_bits: frame.drill_color.map(f32::to_bits),
            colors: Arc::clone(&frame.traces.colors),
            fallback_color_bits: frame.traces.fallback_color.map(f32::to_bits),
            object_colors: frame.traces.object_colors.clone(),
            source_ptrs: [
                Arc::as_ptr(&frame.traces.tracks) as usize,
                Arc::as_ptr(&frame.copper) as usize,
                opt_arc_ptr(&frame.pads),
                opt_arc_ptr(&frame.drills),
                opt_arc_ptr(&frame.zone_outlines),
                opt_arc_ptr(&frame.drawings),
                opt_arc_ptr(&frame.texts),
                opt_arc_ptr(&frame.glyphs),
                opt_arc_ptr(&frame.labels),
                opt_arc_ptr(&frame.placements),
                opt_arc_ptr(&frame.placement_outlines),
                opt_arc_ptr(&frame.curves),
            ],
            upload_sig,
        }
    }
}

struct CachedImage {
    surface: BoardSurface,
    key: BaseKey,
    camera: Camera,
    canvas: [f32; 4],
    rect: Rect,
}

pub(super) struct BoardCache {
    blit: Option<BoardBlitPipeline>,
    base: Option<CachedImage>,
    spare: Option<BoardSurface>,
    overview: Option<CachedImage>,
    pub(super) telemetry: Arc<BoardCacheTelemetry>,
}

impl BoardCache {
    pub(super) fn new(telemetry: Arc<BoardCacheTelemetry>) -> Self {
        Self {
            blit: None,
            base: None,
            spare: None,
            overview: None,
            telemetry,
        }
    }

    pub(super) fn reset(&mut self) {
        self.blit = None;
        self.base = None;
        self.spare = None;
        self.overview = None;
    }

    pub(super) fn draw_base(
        &mut self,
        context: &NativeGpuContext<'_>,
        frame: &BoardFrame,
        upload_sig: [u64; 17],
        mut render_base: impl FnMut(Option<Camera>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if !context.device.supports_board_cache() {
            return render_base(None);
        }
        let bounds = context.bounds;
        let width = bounds.size.width.0;
        let height = bounds.size.height.0;
        if width <= 0.0 || height <= 0.0 {
            return Ok(());
        }
        let target_size = context.device.target_size();
        if target_size[0] == 0 || target_size[1] == 0 {
            return render_base(None);
        }
        let clip = context.clip_bounds();
        let rect = Rect {
            left: clip.origin.x.0.floor().max(0.0) as i32,
            top: clip.origin.y.0.floor().max(0.0) as i32,
            right: (clip.origin.x.0 + clip.size.width.0)
                .ceil()
                .min(target_size[0] as f32) as i32,
            bottom: (clip.origin.y.0 + clip.size.height.0)
                .ceil()
                .min(target_size[1] as f32) as i32,
        };
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return Ok(());
        }
        let camera = resolve_camera(&frame.traces, width, height)?;
        let canvas = [bounds.origin.x.0, bounds.origin.y.0, width, height];
        let key = BaseKey::from_frame(context, frame, target_size, rect, upload_sig);
        if self.blit.is_none() {
            self.blit = Some(context.device.board_blit_pipeline()?);
        }
        let blit = self.blit.as_ref().context("GPU_BOARD_BLIT_MISSING")?;

        // Path 1: Exact base-board cache hit (hover / selection / idle).
        if let Some(cached) = self.base.as_ref()
            && context
                .device
                .board_surface_matches(&cached.surface, target_size)
            && cached.key == key
            && same_camera(cached.camera, camera)
        {
            let uniforms = identity_blit_uniforms(context.viewport, rect, target_size);
            context
                .device
                .draw_board_blit(blit, &cached.surface, None, &uniforms, rect)?;
            self.telemetry.base_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }

        // Path 2: Pan-shift pixel reuse with L-strip redraws.
        if let Some(cached) = self.base.as_ref()
            && context
                .device
                .board_surface_matches(&cached.surface, target_size)
            && cached.key == key
            && cached.camera.pixels_per_mm == camera.pixels_per_mm
            && cached.camera.flipped == camera.flipped
            && !has_stipple_patterns(&frame.display)
        {
            let scale = camera.pixels_per_mm * f64::from(frame.traces.scale_factor);
            let flip = if camera.flipped { -1.0 } else { 1.0 };
            let dx_f = -(camera.center.x - cached.camera.center.x) * flip * scale;
            let dy_f = (camera.center.y - cached.camera.center.y) * scale;
            let shift_x = dx_f.round() as i32;
            let shift_y = dy_f.round() as i32;
            let residual_ok = (dx_f - f64::from(shift_x)).abs() <= 1e-3
                && (dy_f - f64::from(shift_y)).abs() <= 1e-3;
            let rect_w = (rect.right - rect.left) as u32;
            let rect_h = (rect.bottom - rect.top) as u32;
            if (shift_x != 0 || shift_y != 0)
                && shift_x.unsigned_abs() < rect_w
                && shift_y.unsigned_abs() < rect_h
                && (frame.navigating || residual_ok)
            {
                let (strips, copy) = pan_strips(rect, [shift_x, shift_y]);
                if let Some(copy) = copy {
                    let spare = match self.spare.take() {
                        Some(surface)
                            if context.device.board_surface_matches(&surface, target_size) =>
                        {
                            surface
                        }
                        _ => context.device.create_board_surface(target_size)?,
                    };
                    let mut cached = self.base.take().context("GPU_BOARD_BASE_MISSING")?;
                    context.device.clear_surface(&spare)?;
                    context.device.copy_surface_region(
                        &cached.surface,
                        copy.src_origin,
                        &spare,
                        copy.dst_origin,
                        copy.size,
                    )?;
                    let mut snapped = cached.camera;
                    snapped.center.x -= f64::from(shift_x) / (flip * scale);
                    snapped.center.y += f64::from(shift_y) / scale;
                    context.device.with_offscreen(&spare, false, || {
                        for strip in strips.into_iter().flatten() {
                            context
                                .device
                                .with_clip_override(Some(strip), || render_base(Some(snapped)))?;
                        }
                        Ok(())
                    })?;
                    let old_surface = std::mem::replace(&mut cached.surface, spare);
                    self.spare = Some(old_surface);
                    cached.camera = snapped;
                    cached.canvas = canvas;
                    cached.rect = rect;
                    let uniforms = if same_camera(snapped, camera) {
                        identity_blit_uniforms(context.viewport, rect, target_size)
                    } else {
                        warped_blit_uniforms(
                            context.viewport,
                            rect,
                            camera,
                            canvas,
                            frame.traces.scale_factor,
                            &cached,
                            None,
                        )
                    };
                    context
                        .device
                        .draw_board_blit(blit, &cached.surface, None, &uniforms, rect)?;
                    self.base = Some(cached);
                    self.telemetry.pan_reuses.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
            }
        }

        // Path 3: Active navigation zoom/warp preview from base + overview cache.
        if frame.navigating
            && let Some(cached) = self.base.as_ref()
            && context
                .device
                .board_surface_matches(&cached.surface, target_size)
            && cached.key == key
            && cached.camera.flipped == camera.flipped
        {
            let overview = self.overview.as_ref().filter(|ov| {
                context
                    .device
                    .board_surface_matches(&ov.surface, ov.surface.size)
                    && ov.key == key
                    && ov.camera.flipped == camera.flipped
            });
            let uniforms = warped_blit_uniforms(
                context.viewport,
                rect,
                camera,
                canvas,
                frame.traces.scale_factor,
                cached,
                overview,
            );
            context.device.draw_board_blit(
                blit,
                &cached.surface,
                overview.map(|ov| &ov.surface),
                &uniforms,
                rect,
            )?;
            self.telemetry
                .overview_warps
                .fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }

        // Path 4: Full exact base render into offscreen cache, then 1:1 blit.
        let surface = match self.base.take() {
            Some(cached)
                if context
                    .device
                    .board_surface_matches(&cached.surface, target_size) =>
            {
                cached.surface
            }
            _ => context.device.create_board_surface(target_size)?,
        };
        context
            .device
            .with_offscreen(&surface, true, || render_base(None))?;

        let keep_overview = covers_bounds(
            camera,
            frame.traces.scale_factor,
            width,
            height,
            frame.traces.bounds,
        ) || self.overview.as_ref().is_none_or(|ov| {
            ov.key != key
                || ov.camera.flipped != camera.flipped
                || camera.pixels_per_mm <= ov.camera.pixels_per_mm
        });
        if keep_overview {
            let ov_surface = match self.overview.take() {
                Some(ov)
                    if context
                        .device
                        .board_surface_matches(&ov.surface, target_size) =>
                {
                    ov.surface
                }
                _ => context.device.create_board_surface(target_size)?,
            };
            context.device.copy_surface_region(
                &surface,
                [0, 0],
                &ov_surface,
                [0, 0],
                target_size,
            )?;
            self.overview = Some(CachedImage {
                surface: ov_surface,
                key: key.clone(),
                camera,
                canvas,
                rect,
            });
        }

        let uniforms = identity_blit_uniforms(context.viewport, rect, target_size);
        context
            .device
            .draw_board_blit(blit, &surface, None, &uniforms, rect)?;
        self.base = Some(CachedImage {
            surface,
            key,
            camera,
            canvas,
            rect,
        });
        self.telemetry.full_renders.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn same_camera(a: Camera, b: Camera) -> bool {
    a.center == b.center && a.pixels_per_mm == b.pixels_per_mm && a.flipped == b.flipped
}

fn has_stipple_patterns(display: &BoardDisplay) -> bool {
    display.appearance.layers.values().any(|layer| {
        layer.etch_pattern.is_some() || layer.pin_pattern.is_some() || layer.via_pattern.is_some()
    })
}

fn resolve_camera(frame: &TraceFrame, width: f32, height: f32) -> anyhow::Result<Camera> {
    let camera = if let Some(camera) = frame.camera {
        camera
    } else {
        let mut camera = Camera::default();
        ensure!(
            camera.fit(
                frame.bounds,
                f64::from(width),
                f64::from(height),
                f64::from(width.min(height)) * 0.04,
            ),
            "GPU_BOARD_CAMERA_FIT"
        );
        camera.pixels_per_mm /= f64::from(frame.scale_factor.max(1e-6));
        camera
    };
    ensure!(
        camera.pixels_per_mm.is_finite() && camera.pixels_per_mm > 0.0,
        "GPU_BOARD_CAMERA_SCALE"
    );
    Ok(camera)
}

fn covers_bounds(
    camera: Camera,
    scale_factor: f32,
    width: f32,
    height: f32,
    bounds: Bounds,
) -> bool {
    if !bounds.is_valid() {
        return false;
    }
    let scale = camera.pixels_per_mm * f64::from(scale_factor);
    let half_w = f64::from(width) * 0.5 / scale;
    let half_h = f64::from(height) * 0.5 / scale;
    bounds.min.x >= camera.center.x - half_w
        && bounds.max.x <= camera.center.x + half_w
        && bounds.min.y >= camera.center.y - half_h
        && bounds.max.y <= camera.center.y + half_h
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanCopy {
    pub src_origin: [u32; 2],
    pub dst_origin: [u32; 2],
    pub size: [u32; 2],
}

/// Computes the non-overlapping L-shaped border strips newly exposed by shifting `rect`
/// by `shift = [dx, dy]` pixels, along with the overlapping region copy descriptor.
pub(crate) fn pan_strips(rect: Rect, shift: [i32; 2]) -> ([Option<Rect>; 2], Option<PanCopy>) {
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return ([None, None], None);
    }
    let [dx, dy] = shift;
    if dx.abs() >= width || dy.abs() >= height {
        return ([Some(rect), None], None);
    }
    let copy_w = (width - dx.abs()) as u32;
    let copy_h = (height - dy.abs()) as u32;
    let src_origin = [
        (rect.left + (-dx).max(0)) as u32,
        (rect.top + (-dy).max(0)) as u32,
    ];
    let dst_origin = [
        (rect.left + dx.max(0)) as u32,
        (rect.top + dy.max(0)) as u32,
    ];
    let horizontal = if dy > 0 {
        Some(Rect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.top + dy,
        })
    } else if dy < 0 {
        Some(Rect {
            left: rect.left,
            top: rect.bottom + dy,
            right: rect.right,
            bottom: rect.bottom,
        })
    } else {
        None
    };
    let v_top = if dy > 0 { rect.top + dy } else { rect.top };
    let v_bottom = if dy < 0 {
        rect.bottom + dy
    } else {
        rect.bottom
    };
    let vertical = if dx > 0 && v_bottom > v_top {
        Some(Rect {
            left: rect.left,
            top: v_top,
            right: rect.left + dx,
            bottom: v_bottom,
        })
    } else if dx < 0 && v_bottom > v_top {
        Some(Rect {
            left: rect.right + dx,
            top: v_top,
            right: rect.right,
            bottom: v_bottom,
        })
    } else {
        None
    };
    (
        [horizontal, vertical],
        Some(PanCopy {
            src_origin,
            dst_origin,
            size: [copy_w, copy_h],
        }),
    )
}

/// Computes `[scale_x, scale_y, offset_x, offset_y]` mapping destination pixel coordinates
/// under `dst_cam` to texture UVs in a surface captured under `src_cam`.
pub(crate) fn uv_transform(
    dst_cam: Camera,
    dst_canvas: [f32; 4],
    src_cam: Camera,
    src_canvas: [f32; 4],
    scale_factor: f32,
    tex_size: [u32; 2],
) -> [f32; 4] {
    let dst_scale = dst_cam.pixels_per_mm * f64::from(scale_factor);
    let src_scale = src_cam.pixels_per_mm * f64::from(scale_factor);
    let k = src_scale / dst_scale;
    let flip = if dst_cam.flipped { -1.0 } else { 1.0 };
    let dst_cx = f64::from(dst_canvas[0]) + f64::from(dst_canvas[2]) * 0.5;
    let dst_cy = f64::from(dst_canvas[1]) + f64::from(dst_canvas[3]) * 0.5;
    let src_cx = f64::from(src_canvas[0]) + f64::from(src_canvas[2]) * 0.5;
    let src_cy = f64::from(src_canvas[1]) + f64::from(src_canvas[3]) * 0.5;
    let off_x = src_cx - dst_cx * k + (dst_cam.center.x - src_cam.center.x) * flip * src_scale;
    let off_y = src_cy - dst_cy * k - (dst_cam.center.y - src_cam.center.y) * src_scale;
    let inv_w = 1.0 / f64::from(tex_size[0].max(1));
    let inv_h = 1.0 / f64::from(tex_size[1].max(1));
    [
        (k * inv_w) as f32,
        (k * inv_h) as f32,
        (off_x * inv_w) as f32,
        (off_y * inv_h) as f32,
    ]
}

fn uv_bounds(rect: Rect, tex_size: [u32; 2]) -> [f32; 4] {
    let w = tex_size[0].max(1) as f32;
    let h = tex_size[1].max(1) as f32;
    let min_u = (rect.left as f32 + 0.5) / w;
    let min_v = (rect.top as f32 + 0.5) / h;
    let max_u = (rect.right as f32 - 0.5).max(rect.left as f32 + 0.5) / w;
    let max_v = (rect.bottom as f32 - 0.5).max(rect.top as f32 + 0.5) / h;
    [min_u, min_v, max_u, max_v]
}

fn identity_blit_uniforms(viewport: [f32; 2], rect: Rect, tex_size: [u32; 2]) -> BoardBlitUniforms {
    let inv_w = 1.0 / tex_size[0].max(1) as f32;
    let inv_h = 1.0 / tex_size[1].max(1) as f32;
    let bounds = uv_bounds(rect, tex_size);
    BoardBlitUniforms {
        viewport: [viewport[0], viewport[1], 0.0, 0.0],
        rect: [
            rect.left as f32,
            rect.top as f32,
            rect.right as f32,
            rect.bottom as f32,
        ],
        base_uv: [inv_w, inv_h, 0.0, 0.0],
        overview_uv: [inv_w, inv_h, 0.0, 0.0],
        base_bounds: bounds,
        overview_bounds: bounds,
        flags: [0; 4],
    }
}

fn warped_blit_uniforms(
    viewport: [f32; 2],
    rect: Rect,
    camera: Camera,
    canvas: [f32; 4],
    scale_factor: f32,
    base: &CachedImage,
    overview: Option<&CachedImage>,
) -> BoardBlitUniforms {
    let base_uv = uv_transform(
        camera,
        canvas,
        base.camera,
        base.canvas,
        scale_factor,
        base.surface.size,
    );
    let base_bounds = uv_bounds(base.rect, base.surface.size);
    let (overview_uv, overview_bounds, has_overview) = match overview {
        Some(ov) => (
            uv_transform(
                camera,
                canvas,
                ov.camera,
                ov.canvas,
                scale_factor,
                ov.surface.size,
            ),
            uv_bounds(ov.rect, ov.surface.size),
            1u32,
        ),
        None => (base_uv, base_bounds, 0u32),
    };
    BoardBlitUniforms {
        viewport: [viewport[0], viewport[1], 0.0, 0.0],
        rect: [
            rect.left as f32,
            rect.top as f32,
            rect.right as f32,
            rect.bottom as f32,
        ],
        base_uv,
        overview_uv,
        base_bounds,
        overview_bounds,
        flags: [has_overview, 0, 0, 0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pomelo_core::model::Point;

    #[test]
    fn pan_strips_partition_exposed_area_without_overlap() {
        let rect = Rect {
            left: 10,
            top: 20,
            right: 110,
            bottom: 100,
        };
        let ([h, v], copy) = pan_strips(rect, [15, -10]);
        let copy = copy.expect("overlapping copy");
        assert_eq!(copy.src_origin, [10, 30]);
        assert_eq!(copy.dst_origin, [25, 20]);
        assert_eq!(copy.size, [85, 70]);
        let h = h.expect("bottom exposed strip");
        let v = v.expect("left exposed strip");
        assert_eq!(
            h,
            Rect {
                left: 10,
                top: 90,
                right: 110,
                bottom: 100,
            }
        );
        assert_eq!(
            v,
            Rect {
                left: 10,
                top: 20,
                right: 25,
                bottom: 90,
            }
        );
        // Copy area + horizontal strip + vertical strip must exactly equal total rect area.
        let total = (rect.right - rect.left) * (rect.bottom - rect.top);
        let covered = (copy.size[0] * copy.size[1]) as i32
            + (h.right - h.left) * (h.bottom - h.top)
            + (v.right - v.left) * (v.bottom - v.top);
        assert_eq!(covered, total);
        assert!(h.intersect(v).is_none());
    }

    #[test]
    fn uv_transform_maps_zoom_and_pan_to_exact_source_pixel() {
        let src = Camera {
            center: Point::new(0.0, 0.0),
            pixels_per_mm: 10.0,
            flipped: false,
        };
        let dst = Camera {
            center: Point::new(1.0, 2.0),
            pixels_per_mm: 20.0,
            flipped: false,
        };
        let canvas = [0.0, 0.0, 100.0, 100.0];
        let uv = uv_transform(dst, canvas, src, canvas, 1.0, [100, 100]);
        // At dst screen center (50, 50), board point is (1.0, 2.0).
        // Under src camera, board point (1.0, 2.0) was at screen (50 + 10, 50 - 20) = (60, 30) -> UV (0.6, 0.3).
        let u = 50.0 * uv[0] + uv[2];
        let v = 50.0 * uv[1] + uv[3];
        assert!((u - 0.6).abs() < 1e-5, "u={u}");
        assert!((v - 0.3).abs() < 1e-5, "v={v}");
    }
}
