//! Synthetic readback coverage: no external board fixtures or screenshot assets.
use super::*;
use crate::backend::{NativeGpuContext, OverlayPass, TraceFrame};
use gpui::{Bounds, GpuPaintTarget, ScaledPixels, point, size};
const SIDE: u64 = 128;
fn target(device: &DeviceRef) -> Texture {
    let desc = TextureDescriptor::new();
    desc.set_width(SIDE);
    desc.set_height(SIDE);
    desc.set_pixel_format(MTLPixelFormat::RGBA8Unorm);
    desc.set_usage(MTLTextureUsage::RenderTarget);
    desc.set_storage_mode(MTLStorageMode::Shared);
    device.new_texture(&desc)
}
fn clear(command: &CommandBufferRef, target: &TextureRef) {
    let pass = RenderPassDescriptor::new();
    let color = pass.color_attachments().object_at(0).unwrap();
    color.set_texture(Some(target));
    color.set_load_action(MTLLoadAction::Clear);
    color.set_store_action(MTLStoreAction::Store);
    color.set_clear_color(MTLClearColor::new(0.0, 1.0, 0.0, 1.0));
    command.new_render_command_encoder(pass).end_encoding();
}
fn pixels(command: &CommandBufferRef, texture: &TextureRef) -> Vec<u8> {
    command.commit();
    command.wait_until_completed();
    assert_eq!(command.status(), MTLCommandBufferStatus::Completed);
    let mut pixels = vec![0u8; (SIDE * SIDE * 4) as usize];
    texture.get_bytes(
        pixels.as_mut_ptr().cast(),
        SIDE * 4,
        MTLRegion::new_2d(0, 0, SIDE, SIDE),
        0,
    );
    pixels
}
fn gpu_target(opacity: f32) -> GpuPaintTarget {
    let bounds = Bounds::new(
        point(ScaledPixels(0.0), ScaledPixels(0.0)),
        size(ScaledPixels(SIDE as f32), ScaledPixels(SIDE as f32)),
    );
    GpuPaintTarget {
        size: [SIDE as u32; 2],
        bounds,
        clip: bounds,
        scale_factor: 1.0,
        sample_count: 1,
        opacity,
    }
}
fn sample(pixels: &[u8], x: usize, y: usize) -> [u8; 4] {
    pixels[(y * SIDE as usize + x) * 4..][..4]
        .try_into()
        .unwrap()
}
#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_trace_preserves_clip_opacity_and_existing_color() {
    trace_draws(1, None);
}
#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_many_batches_complete_in_one_render_pass() {
    trace_draws(4096, None);
}
#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_dynamic_zone_border_remains_visible() {
    trace_draws(1, Some(1));
    trace_draws(1, Some(2));
}
fn trace_draws(draw_count: usize, zone_mode: Option<u32>) {
    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let command = queue.new_command_buffer();
    let color = target(&raw);
    clear(command, &color);
    let mut paint = gpui::MetalPaintContext {
        target: gpu_target(0.5),
        device: &raw,
        command_buffer: command,
        color_target: &color,
        color_format: MTLPixelFormat::RGBA8Unorm,
    };
    paint.target.clip.size.width = ScaledPixels(72.0);
    let device = Device::new(&paint);
    let pipeline = device.pipeline(Shader::Trace).unwrap();
    let trace = crate::tracks::TraceInstance {
        a: [-40.0, 0.0, 0.0, 0.0],
        b: [40.0, 0.0, 0.0, 0.0],
        center: [0.0; 4],
        arc: [0.0; 4],
        bounds_min: [-42.0, -2.0, 0.0, 0.0],
        bounds_max: [42.0, 2.0, 0.0, 0.0],
        ids: [0; 4],
        flags: [
            0,
            0,
            4.0f32.to_bits(),
            if zone_mode.is_some() { 8 | 128 } else { 0 },
        ],
    };
    let buffer = device.buffer(bytemuck::bytes_of(&trace), false).unwrap();
    let mut uniforms: [f32; 32] = [
        128.0, 128.0, 1.0, 1.0, 0.0, 0.0, 128.0, 128.0, 0.0, 0.0, 72.0, 128.0, 0.0, 0.0, 0.0, 0.0,
        1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
    ];
    uniforms[27] = f32::from_bits(zone_mode.unwrap_or(0));
    for _ in 0..draw_count {
        device
            .draw(
                &pipeline,
                Draw {
                    uniforms: bytemuck::cast_slice(&uniforms),
                    brightness: 1.0,
                    pixel_filter: [0.0; 2],
                    pattern_mask: [0xffff; 16],
                    vertices: &buffer,
                    indices: None,
                    start: 0,
                    count: 4,
                    instances: 1,
                    rect: Rect {
                        left: 0,
                        top: 0,
                        right: 72,
                        bottom: 128,
                    },
                    stencil: StencilMode::Inherited,
                    atlas: None,
                },
            )
            .unwrap();
    }
    device.finish();
    let pixels = pixels(command, &color);
    let middle = sample(&pixels, 64, 64);
    let expected_red = match zone_mode {
        Some(_) => 64,
        _ if draw_count == 1 => 127,
        _ => 255,
    };
    let expected_green = 255 - expected_red;
    assert!(middle[0].abs_diff(expected_red) <= 2, "{middle:?}");
    assert!(middle[1].abs_diff(expected_green) <= 2, "{middle:?}");
    assert_eq!(sample(&pixels, 80, 64), [0, 255, 0, 255]);
    assert_eq!(sample(&pixels, 64, 80), [0, 255, 0, 255]);
}
#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_copper_subtracts_holes_and_preserves_background() {
    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let command = queue.new_command_buffer();
    let color = target(&raw);
    clear(command, &color);
    let paint = gpui::MetalPaintContext {
        target: gpu_target(1.0),
        device: &raw,
        command_buffer: command,
        color_target: &color,
        color_format: MTLPixelFormat::RGBA8Unorm,
    };
    let device = Device::new(&paint);
    let pipeline = device.pipeline(Shader::Copper).unwrap();
    let vertices: [[f32; 4]; 8] = [
        [-40.0, -40.0, 0.0, 0.0],
        [40.0, -40.0, 0.0, 0.0],
        [40.0, 40.0, 0.0, 0.0],
        [-40.0, 40.0, 0.0, 0.0],
        [-10.0, -10.0, 0.0, 0.0],
        [10.0, -10.0, 0.0, 0.0],
        [10.0, 10.0, 0.0, 0.0],
        [-10.0, 10.0, 0.0, 0.0],
    ];
    let indices: [u32; 12] = [0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7];
    let vertices = device
        .buffer(bytemuck::cast_slice(&vertices), false)
        .unwrap();
    let indices = device.buffer(bytemuck::cast_slice(&indices), true).unwrap();
    let mut uniforms = vec![0f32; 44];
    uniforms[..4].copy_from_slice(&[128.0, 128.0, 1.0, 1.0]);
    uniforms[4..8].copy_from_slice(&[0.0, 0.0, 128.0, 128.0]);
    uniforms[8..12].copy_from_slice(&[0.0, 0.0, 128.0, 128.0]);
    uniforms[16..20].copy_from_slice(&[1.0, 1.0, 0.0, 0.0]);
    uniforms[20..24].copy_from_slice(&[1.0, 0.0, 0.0, 1.0]);
    uniforms[24..28].copy_from_slice(&[24.0, 24.0, 104.0, 104.0]);
    let _mask = device.stencil_scope([128.0; 2]).unwrap();
    for (mode, range) in [
        (StencilMode::Clear, None),
        (StencilMode::Toggle, Some(0..6)),
        (StencilMode::ApplyOuter, None),
        (StencilMode::ClearScratch, None),
        (StencilMode::Toggle, Some(6..12)),
        (StencilMode::ApplyHole, None),
        (StencilMode::ClearScratch, None),
        (StencilMode::Shade, None),
    ] {
        let (start, count, index) =
            range.map_or((0, 4, None), |r| (r.start, r.end - r.start, Some(&indices)));
        device
            .draw(
                &pipeline,
                Draw {
                    uniforms: bytemuck::cast_slice(&uniforms),
                    brightness: 1.0,
                    pixel_filter: [0.0; 2],
                    pattern_mask: [0xffff; 16],
                    vertices: &vertices,
                    indices: index,
                    start,
                    count,
                    instances: 1,
                    rect: Rect {
                        left: 24,
                        top: 24,
                        right: 104,
                        bottom: 104,
                    },
                    stencil: mode,
                    atlas: None,
                },
            )
            .unwrap();
    }
    device.finish();
    let pixels = pixels(command, &color);
    assert_eq!(sample(&pixels, 40, 40), [255, 0, 0, 255]);
    assert_eq!(sample(&pixels, 64, 64), [0, 255, 0, 255]);
    assert_eq!(sample(&pixels, 10, 10), [0, 255, 0, 255]);
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_empty_curve_override_preserves_background_without_missing_buffers() {
    use crate::backend::common::copper::{CopperDrawOptions, Pipeline, UploadedCopper};
    use pomelo_core::{
        interaction::Camera,
        model::{LayerId, NetId, ObjectId, Point, Zone, ZoneKind},
        task::CancellationToken,
    };
    use std::sync::Arc;
    let raw = metal::Device::system_default().unwrap();
    let queue = raw.new_command_queue();
    let command = queue.new_command_buffer();
    let color = target(&raw);
    clear(command, &color);
    let paint = gpui::MetalPaintContext {
        target: gpu_target(1.0),
        device: &raw,
        command_buffer: command,
        color_target: &color,
        color_format: MTLPixelFormat::RGBA8Unorm,
    };
    let device = Device::new(&paint);
    let context = NativeGpuContext {
        device,
        viewport: [128.0; 2],
        bounds: paint.target.bounds,
        content_mask: gpui::ContentMask {
            bounds: paint.target.clip,
        },
    };
    let device = &context.device;
    let cancel = CancellationToken::default();
    let zone = Zone {
        id: ObjectId(1),
        layer: LayerId(0),
        net: NetId(1),
        kind: ZoneKind::Dynamic,
        paths: vec![],
        mesh: pomelo_core::copper::CopperMesh::build(
            &[vec![
                Point::new(-4.0, -4.0),
                Point::new(4.0, -4.0),
                Point::new(4.0, 4.0),
                Point::new(-4.0, 4.0),
            ]],
            &[],
            &Default::default(),
            &cancel,
        )
        .unwrap(),
    };
    let source = Arc::new(
        crate::copper::PreparedCopper::build(&[zone], Default::default(), &cancel).unwrap(),
    );
    let mut original = UploadedCopper::new(source, device).unwrap();
    original.upload_next(&context).unwrap();
    let mut empty = UploadedCopper::new(
        Arc::new(crate::copper::PreparedCopper {
            memory_reservation: None,
            source: None,
            vertices: vec![],
            indices: vec![],
            batches: vec![],
        }),
        device,
    )
    .unwrap();
    empty.active = true;
    let overrides = BTreeMap::from([(ObjectId(1), empty)]);
    let frame = TraceFrame {
        net_colors: None,
        pattern: None,
        object_filter: Default::default(),
        brightness: 1.0,
        object_colors: None,
        tracks: Arc::new(
            crate::tracks::PreparedTracks::build(&[], Default::default(), &cancel).unwrap(),
        ),
        bounds: pomelo_core::model::Bounds {
            min: Point::new(-6.0, -6.0),
            max: Point::new(6.0, 6.0),
        },
        camera: Some(Camera {
            center: Point::default(),
            pixels_per_mm: 10.0,
            flipped: false,
        }),
        scale_factor: 1.0,
        colors: Arc::new(BTreeMap::new()),
        fallback_color: [1.0, 0.0, 0.0, 1.0],
        material_override: None,
        opacity: 1.0,
        color_mode: Default::default(),
        pass: OverlayPass::Base,
        filled: true,
        hover_selection: None,
        highlighted_objects: None,
        highlighted_net: None,
        highlighted_trace: None,
        highlighted_object: None,
        hovered_object: None,
        highlighted_related_objects: None,
    };
    let mut pipeline = Pipeline::new(device).unwrap();
    let drawn = pipeline
        .draw(
            &context,
            &frame,
            &original,
            CopperDrawOptions {
                opacity: 1.0,
                layer: None,
                visible: None,
                annotations: None,
                annotation_owners: None,
                overrides: Some(&overrides),
                static_shapes_fill_solid: false,
            },
        )
        .unwrap();
    assert_eq!(drawn, (0, 0));
    device.finish();
    assert_eq!(sample(&pixels(command, &color), 64, 64), [0, 255, 0, 255]);
}

fn clear_rgba(command: &CommandBufferRef, target: &TextureRef, rgba: [f64; 4]) {
    let pass = RenderPassDescriptor::new();
    let color = pass.color_attachments().object_at(0).unwrap();
    color.set_texture(Some(target));
    color.set_load_action(MTLLoadAction::Clear);
    color.set_store_action(MTLStoreAction::Store);
    color.set_clear_color(MTLClearColor::new(rgba[0], rgba[1], rgba[2], rgba[3]));
    command.new_render_command_encoder(pass).end_encoding();
}

fn make_segment(
    id: u32,
    net: u32,
    a: [f64; 2],
    b: [f64; 2],
    width: f64,
) -> pomelo_core::model::Segment {
    pomelo_core::model::Segment {
        id: pomelo_core::model::ObjectId(id),
        track_id: pomelo_core::model::ObjectId(id),
        layer: pomelo_core::model::LayerId(1),
        net: pomelo_core::model::NetId(net),
        a: pomelo_core::model::Point::new(a[0], a[1]),
        b: pomelo_core::model::Point::new(b[0], b[1]),
        width,
        arc: None,
        bond_wire: None,
    }
}

fn render_trace_frame(frame: &TraceFrame) -> Vec<u8> {
    use crate::backend::{NativeGpuRenderer, TraceRenderer, TraceTelemetry};
    use std::sync::Arc;
    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let command = queue.new_command_buffer();
    let color = target(&raw);
    clear_rgba(command, &color, [0.0, 0.0, 0.0, 1.0]);
    let paint = gpui::MetalPaintContext {
        target: gpu_target(1.0),
        device: &raw,
        command_buffer: command,
        color_target: &color,
        color_format: MTLPixelFormat::RGBA8Unorm,
    };
    let context = NativeGpuContext {
        device: Device::new(&paint),
        viewport: [SIDE as f32; 2],
        bounds: paint.target.bounds,
        content_mask: gpui::ContentMask {
            bounds: paint.target.clip,
        },
    };
    let mut renderer = TraceRenderer::new(Arc::new(TraceTelemetry::default()));
    renderer.draw(&context, frame).unwrap();
    context.device.finish();
    pixels(command, &color)
}

fn synthetic_trace_frame(
    segments: &[pomelo_core::model::Segment],
    layer_color: [f32; 4],
    opacity: f32,
) -> TraceFrame {
    use pomelo_core::{
        interaction::Camera,
        model::{Bounds, LayerId, Point},
        task::CancellationToken,
    };
    use std::sync::Arc;
    let cancel = CancellationToken::default();
    let tracks = Arc::new(
        crate::tracks::PreparedTracks::build(segments, Default::default(), &cancel).unwrap(),
    );
    TraceFrame {
        net_colors: None,
        pattern: None,
        object_filter: Default::default(),
        brightness: 1.0,
        object_colors: None,
        pass: OverlayPass::Base,
        filled: true,
        hover_selection: None,
        color_mode: pomelo_core::display::ColorMode::Layer,
        tracks,
        bounds: Bounds {
            min: Point::new(-6.4, -6.4),
            max: Point::new(6.4, 6.4),
        },
        camera: Some(Camera {
            center: Point::default(),
            pixels_per_mm: 10.0,
            flipped: false,
        }),
        scale_factor: 1.0,
        colors: Arc::new(BTreeMap::from([(LayerId(1), layer_color)])),
        fallback_color: layer_color,
        material_override: None,
        opacity,
        highlighted_objects: None,
        highlighted_net: None,
        highlighted_trace: None,
        highlighted_object: None,
        hovered_object: None,
        highlighted_related_objects: None,
    }
}

fn near_rgb(actual: [u8; 4], expected: [u8; 3]) -> bool {
    actual[0].abs_diff(expected[0]) <= 2
        && actual[1].abs_diff(expected[1]) <= 2
        && actual[2].abs_diff(expected[2]) <= 2
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_translucent_connected_traces_never_double_darken_and_preserve_1x_aa() {
    let segments = [
        make_segment(1, 1, [-4.0, 0.0], [0.0, 0.0], 2.0),
        make_segment(2, 1, [0.0, 0.0], [4.0, 0.0], 2.0),
    ];
    let frame = synthetic_trace_frame(&segments, [1.0, 0.0, 0.0, 1.0], 0.5);
    let pixels = render_trace_frame(&frame);
    let left = sample(&pixels, 40, 64);
    let joint = sample(&pixels, 64, 64);
    let right = sample(&pixels, 88, 64);
    assert!(near_rgb(left, [128, 0, 0]), "left body: {left:?}");
    assert!(near_rgb(right, [128, 0, 0]), "right body: {right:?}");
    assert!(
        near_rgb(joint, [128, 0, 0]),
        "connected round-cap joint must blend once at 50%, never double-darken: {joint:?}"
    );
    let aa_strip: Vec<u8> = (48..=80).map(|y| sample(&pixels, 40, y)[0]).collect();
    assert!(
        aa_strip
            .iter()
            .any(|&v| v > 0 && v < left[0].saturating_sub(5)),
        "1x analytical SDF anti-aliasing must remain smooth: {aa_strip:?}"
    );
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_mixed_net_color_and_default_color_traces_blend_once_at_joint() {
    use pomelo_core::{
        appearance::{ColorTarget, RgbColor, net::NetColorKind},
        display::BoardDisplay,
        model::NetId,
    };
    use std::sync::Arc;
    let segments = [
        make_segment(1, 1, [-4.0, 0.0], [0.0, 0.0], 2.0),
        make_segment(2, 1, [0.0, 0.0], [4.0, 0.0], 2.0),
        make_segment(3, 2, [0.0, -4.0], [0.0, 4.0], 2.0),
    ];
    let mut display = BoardDisplay::default();
    display.appearance.set_color(
        ColorTarget::Net(NetId(1), NetColorKind::All),
        Some(RgbColor([255, 0, 0])),
    );
    let mut frame = synthetic_trace_frame(&segments, [0.0, 0.0, 1.0, 1.0], 0.5);
    frame.net_colors = Some(Arc::new(display));
    let pixels = render_trace_frame(&frame);
    let left_red = sample(&pixels, 40, 64);
    let right_red = sample(&pixels, 88, 64);
    let top_blue = sample(&pixels, 64, 40);
    let joint = sample(&pixels, 64, 64);
    assert!(near_rgb(left_red, [128, 0, 0]), "left red: {left_red:?}");
    assert!(near_rgb(right_red, [128, 0, 0]), "right red: {right_red:?}");
    assert!(near_rgb(top_blue, [0, 0, 128]), "top blue: {top_blue:?}");
    assert!(
        near_rgb(joint, [128, 0, 0]) || near_rgb(joint, [0, 0, 128]),
        "mixed net/default joint must blend once at 50%: {joint:?}"
    );
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_highlighted_trace_joint_stays_bright_over_following_dimmed_trace() {
    let segments = [
        make_segment(1, 1, [-4.0, 0.0], [0.0, 0.0], 2.0),
        make_segment(2, 2, [0.0, 0.0], [4.0, 0.0], 2.0),
    ];
    let mut frame = synthetic_trace_frame(&segments, [0.0, 1.0, 0.0, 1.0], 0.5);
    frame.highlighted_net = Some((pomelo_core::model::NetId(1), [1.0, 0.0, 0.0, 1.0]));
    let pixels = render_trace_frame(&frame);
    let lit_body = sample(&pixels, 40, 64);
    let joint = sample(&pixels, 64, 64);
    let dim_body = sample(&pixels, 88, 64);
    assert!(near_rgb(lit_body, [255, 0, 0]), "lit body: {lit_body:?}");
    assert!(near_rgb(dim_body, [0, 128, 0]), "dim body: {dim_body:?}");
    assert!(
        near_rgb(joint, [255, 0, 0]),
        "following dimmed round cap must not overwrite highlighted joint: {joint:?}"
    );
    let dim_edge: Vec<u8> = (48..=80).map(|y| sample(&pixels, 88, y)[1]).collect();
    assert!(
        dim_edge
            .iter()
            .any(|&v| v > 0 && v < dim_body[1].saturating_sub(5)),
        "stencil paint gate must preserve smooth anti-aliased edge pixels: {dim_edge:?}"
    );
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_trace_outline_and_hover_union_eliminate_inner_junction_circles() {
    let segments = [
        make_segment(1, 1, [-4.0, 0.0], [0.0, 0.0], 2.0),
        make_segment(2, 1, [0.0, 0.0], [4.0, 0.0], 2.0),
    ];
    let mut outline = synthetic_trace_frame(&segments, [1.0, 0.0, 0.0, 1.0], 1.0);
    outline.filled = false;
    let pixels = render_trace_frame(&outline);
    let top_edge = sample(&pixels, 64, 54);
    let bottom_edge = sample(&pixels, 64, 73);
    let inner_joint = sample(&pixels, 64, 64);
    let inner_cap_left = sample(&pixels, 55, 64);
    let inner_cap_right = sample(&pixels, 73, 64);
    assert!(
        top_edge[0] > 180,
        "top union outline should be lit: {top_edge:?}"
    );
    assert!(
        bottom_edge[0] > 180,
        "bottom union outline should be lit: {bottom_edge:?}"
    );
    assert_eq!(inner_joint, [0, 0, 0, 255], "joint interior must be hollow");
    assert_eq!(
        inner_cap_left,
        [0, 0, 0, 255],
        "no inner left round-cap circle inside connected outline"
    );
    assert_eq!(
        inner_cap_right,
        [0, 0, 0, 255],
        "no inner right round-cap circle inside connected outline"
    );

    let mut hover = synthetic_trace_frame(&segments, [1.0, 0.0, 0.0, 1.0], 1.0);
    hover.pass = OverlayPass::Hover;
    hover.hover_selection = Some((
        pomelo_core::selection::SelectionTarget::Net(pomelo_core::model::NetId(1)),
        std::sync::Arc::new(std::collections::BTreeSet::new()),
    ));
    let hover_pixels = render_trace_frame(&hover);
    let hover_edge = sample(&hover_pixels, 64, 54);
    assert!(
        hover_edge[1] > 160 && hover_edge[2] > 120,
        "hover union outline should be mint: {hover_edge:?}"
    );
    assert_eq!(
        sample(&hover_pixels, 64, 64),
        [0, 0, 0, 255],
        "hover overlay must have no inner junction circle"
    );
    assert_eq!(
        sample(&hover_pixels, 55, 64),
        [0, 0, 0, 255],
        "hover overlay must have no inner cap arc"
    );
}

fn synthetic_board_frame(
    segments: &[pomelo_core::model::Segment],
    camera: pomelo_core::interaction::Camera,
    navigating: bool,
) -> crate::backend::BoardFrame {
    use pomelo_core::{
        display::BoardDisplay,
        model::{LayerId, NetId, ObjectId, Point, Zone, ZoneKind},
        task::CancellationToken,
    };
    use std::sync::Arc;
    let cancel = CancellationToken::default();
    let mut trace_frame = synthetic_trace_frame(segments, [1.0, 0.0, 0.0, 1.0], 1.0);
    trace_frame.camera = Some(camera);
    let zone = Zone {
        id: ObjectId(100),
        layer: LayerId(1),
        net: NetId(1),
        kind: ZoneKind::Dynamic,
        paths: vec![],
        mesh: pomelo_core::copper::CopperMesh::build(
            &[vec![
                Point::new(-5.0, -5.0),
                Point::new(-2.0, -5.0),
                Point::new(-2.0, -2.0),
                Point::new(-5.0, -2.0),
            ]],
            &[],
            &Default::default(),
            &cancel,
        )
        .unwrap(),
    };
    let copper = Arc::new(
        crate::copper::PreparedCopper::build(&[zone], Default::default(), &cancel).unwrap(),
    );
    let display = BoardDisplay {
        global_opacity: 0.5,
        ..BoardDisplay::default()
    };
    crate::backend::BoardFrame {
        placement_outlines: None,
        placements: None,
        curves: None,
        glyphs: None,
        labels: None,
        zone_outlines: None,
        traces: trace_frame,
        drawings: None,
        texts: None,
        display: Arc::new(display),
        pads: None,
        drills: None,
        drill_color: [0.5, 0.5, 0.5, 1.0],
        copper,
        copper_opacity: 0.4,
        layer_order: Arc::new(vec![LayerId(1)]),
        navigating,
    }
}

fn make_board_renderer() -> crate::backend::BoardRenderer {
    use crate::backend::{BoardRenderer, CopperTelemetry, TraceTelemetry};
    use std::sync::Arc;
    BoardRenderer::new(
        Arc::new(TraceTelemetry::default()),
        Arc::new(CopperTelemetry::default()),
        Arc::new(TraceTelemetry::default()),
        Arc::new(CopperTelemetry::default()),
        Arc::new(TraceTelemetry::default()),
        Arc::new(TraceTelemetry::default()),
        Arc::new(TraceTelemetry::default()),
    )
}

fn draw_board_frame(
    raw: &DeviceRef,
    queue: &CommandQueueRef,
    renderer: &mut crate::backend::BoardRenderer,
    frame: &crate::backend::BoardFrame,
) -> Vec<u8> {
    use crate::backend::NativeGpuRenderer;
    let command = queue.new_command_buffer();
    let color = target(raw);
    clear_rgba(command, &color, [0.0, 0.0, 0.0, 1.0]);
    let paint = gpui::MetalPaintContext {
        target: gpu_target(1.0),
        device: raw,
        command_buffer: command,
        color_target: &color,
        color_format: MTLPixelFormat::RGBA8Unorm,
    };
    let context = NativeGpuContext {
        device: Device::new(&paint),
        viewport: [SIDE as f32; 2],
        bounds: paint.target.bounds,
        content_mask: gpui::ContentMask {
            bounds: paint.target.clip,
        },
    };
    renderer.draw(&context, frame).unwrap();
    context.device.finish();
    pixels(command, &color)
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_board_cache_reuses_base_on_hover_and_selection_without_redraw() {
    use pomelo_core::{
        interaction::Camera,
        model::{NetId, ObjectId, Point},
        selection::SelectedObject,
    };
    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let segments = [
        make_segment(1, 1, [-4.0, 0.0], [0.0, 0.0], 2.0),
        make_segment(2, 1, [0.0, 0.0], [4.0, 0.0], 2.0),
    ];
    let camera = Camera {
        center: Point::default(),
        pixels_per_mm: 10.0,
        flipped: false,
    };
    let mut renderer = make_board_renderer();
    let mut frame = synthetic_board_frame(&segments, camera, false);
    // Warm up progressive uploads (small board completes in a single frame with rollover).
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    let base_pixels = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    let stats_after_upload = renderer.cache_statistics();
    let full_after_upload = stats_after_upload.full_renders;
    let hits_after_upload = stats_after_upload.base_hits;
    assert_eq!(full_after_upload, 1);
    assert!(
        near_rgb(sample(&base_pixels, 64, 64), [128, 0, 0]),
        "base trace joint: {:?}",
        sample(&base_pixels, 64, 64)
    );

    // Hovering must reuse the cached base image without re-rendering base layers.
    frame.traces.hovered_object =
        Some((SelectedObject::Segment(ObjectId(1)), [0.63, 1.0, 0.85, 0.9]));
    let hover_pixels = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    assert_eq!(renderer.cache_statistics().full_renders, full_after_upload);
    assert_eq!(renderer.cache_statistics().base_hits, hits_after_upload + 1);
    assert!(
        sample(&hover_pixels, 40, 54)[1] > 140,
        "hover outline drawn on top of cached base: {:?}",
        sample(&hover_pixels, 40, 54)
    );
    assert!(
        near_rgb(sample(&hover_pixels, 88, 64), [128, 0, 0]),
        "unhovered trace preserved from cached base: {:?}",
        sample(&hover_pixels, 88, 64)
    );

    // Selecting a net must also hit the base cache.
    frame.traces.hovered_object = None;
    frame.traces.highlighted_net = Some((NetId(1), [1.0, 1.0, 1.0, 0.9]));
    let select_pixels = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    assert_eq!(renderer.cache_statistics().full_renders, full_after_upload);
    assert_eq!(renderer.cache_statistics().base_hits, hits_after_upload + 2);
    assert!(
        sample(&select_pixels, 64, 54)[0] > 200
            && sample(&select_pixels, 64, 54)[1] > 180
            && sample(&select_pixels, 64, 54)[2] > 180,
        "selection outline drawn on top of cached base: {:?}",
        sample(&select_pixels, 64, 54)
    );
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_board_cache_pan_shift_matches_full_render_pixel_for_pixel() {
    use pomelo_core::{interaction::Camera, model::Point};
    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let segments = [
        make_segment(1, 1, [-5.0, 0.0], [5.0, 0.0], 1.6),
        make_segment(2, 1, [-3.0, -4.0], [-3.0, 4.0], 1.2),
        make_segment(3, 1, [3.0, -4.0], [3.0, 4.0], 1.2),
        make_segment(4, 1, [6.5, -3.0], [6.5, 3.0], 1.2),
    ];
    let start_cam = Camera {
        center: Point::new(0.0, 0.0),
        pixels_per_mm: 10.0,
        flipped: false,
    };
    let panned_cam = Camera {
        center: Point::new(1.5, -1.0),
        pixels_per_mm: 10.0,
        flipped: false,
    };
    let mut cached_renderer = make_board_renderer();
    let frame1 = synthetic_board_frame(&segments, start_cam, false);
    let _ = draw_board_frame(&raw, &queue, &mut cached_renderer, &frame1);
    let _ = draw_board_frame(&raw, &queue, &mut cached_renderer, &frame1);
    let full_before = cached_renderer.cache_statistics().full_renders;

    let mut frame2 = synthetic_board_frame(&segments, panned_cam, false);
    frame2.traces.tracks = std::sync::Arc::clone(&frame1.traces.tracks);
    frame2.copper = std::sync::Arc::clone(&frame1.copper);
    frame2.display = std::sync::Arc::clone(&frame1.display);
    let panned_pixels = draw_board_frame(&raw, &queue, &mut cached_renderer, &frame2);
    assert_eq!(cached_renderer.cache_statistics().pan_reuses, 1);
    assert_eq!(cached_renderer.cache_statistics().full_renders, full_before);

    let mut fresh_renderer = make_board_renderer();
    let _ = draw_board_frame(&raw, &queue, &mut fresh_renderer, &frame2);
    let expected_pixels = draw_board_frame(&raw, &queue, &mut fresh_renderer, &frame2);
    let mut max_diff = 0u8;
    for (a, b) in panned_pixels.iter().zip(expected_pixels.iter()) {
        max_diff = max_diff.max(a.abs_diff(*b));
    }
    assert!(
        max_diff <= 1,
        "pan-shifted base + exposed L-strips must match full render pixel-for-pixel (max_diff={max_diff})"
    );
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_board_cache_zoom_warps_during_motion_and_settles_exact() {
    use pomelo_core::{interaction::Camera, model::Point};
    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let segments = [make_segment(1, 1, [-4.0, 0.0], [4.0, 0.0], 2.0)];
    let fit_cam = Camera {
        center: Point::new(0.0, 0.0),
        pixels_per_mm: 10.0,
        flipped: false,
    };
    let zoomed_cam = Camera {
        center: Point::new(0.0, 0.0),
        pixels_per_mm: 20.0,
        flipped: false,
    };
    let wide_cam = Camera {
        center: Point::new(0.0, 0.0),
        pixels_per_mm: 5.0,
        flipped: false,
    };
    let mut renderer = make_board_renderer();
    let mut frame = synthetic_board_frame(&segments, fit_cam, false);
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    let full_after_fit = renderer.cache_statistics().full_renders;

    // Active zoom in: warps cached base in 1 draw call.
    frame.traces.camera = Some(zoomed_cam);
    frame.navigating = true;
    let warped_in = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    assert_eq!(renderer.cache_statistics().overview_warps, 1);
    assert_eq!(renderer.cache_statistics().full_renders, full_after_fit);
    assert!(
        near_rgb(sample(&warped_in, 64, 64), [128, 0, 0]),
        "warped zoom-in preserves trace center: {:?}",
        sample(&warped_in, 64, 64)
    );

    // Active zoom out: warps cached base + overview fallback.
    frame.traces.camera = Some(wide_cam);
    frame.navigating = true;
    let warped_out = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    assert_eq!(renderer.cache_statistics().overview_warps, 2);
    assert_eq!(renderer.cache_statistics().full_renders, full_after_fit);
    assert!(
        near_rgb(sample(&warped_out, 64, 64), [128, 0, 0]),
        "warped zoom-out preserves trace center: {:?}",
        sample(&warped_out, 64, 64)
    );

    // Settled zoom in: performs exact vector redraw matching a fresh renderer.
    frame.traces.camera = Some(zoomed_cam);
    frame.navigating = false;
    let settled = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    assert_eq!(renderer.cache_statistics().full_renders, full_after_fit + 1);
    let mut fresh = make_board_renderer();
    let _ = draw_board_frame(&raw, &queue, &mut fresh, &frame);
    let expected = draw_board_frame(&raw, &queue, &mut fresh, &frame);
    assert_eq!(settled, expected);
}

#[test]
#[ignore = "requires a GPU adapter; synthetic lazy layer residency verification"]
fn metal_lazy_layer_copper_residency_uploads_visible_layers_and_evicts_lru_hidden_layers() {
    use pomelo_core::{
        copper::{CopperMesh, MeshLimits},
        model::{LayerId, NetId, ObjectId, Point, Zone, ZoneKind},
        task::CancellationToken,
    };
    use std::collections::BTreeSet;

    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let square = |x: f64| {
        vec![
            Point::new(x, 0.0),
            Point::new(x + 10.0, 0.0),
            Point::new(x + 10.0, 10.0),
            Point::new(x, 10.0),
        ]
    };
    let zones: Vec<Zone> = [0u32, 1, 2]
        .into_iter()
        .map(|layer| Zone {
            id: ObjectId(layer + 1),
            layer: LayerId(layer),
            net: NetId(1),
            kind: ZoneKind::Static,
            paths: vec![],
            mesh: CopperMesh::build(
                &[square(f64::from(layer) * 15.0)],
                &[],
                &MeshLimits::default(),
                &CancellationToken::default(),
            )
            .unwrap(),
        })
        .collect();
    let prepared = std::sync::Arc::new(
        crate::copper::PreparedCopper::build(
            &zones,
            crate::copper::CopperLimits::default(),
            &CancellationToken::default(),
        )
        .unwrap(),
    );
    let per_layer_bytes = prepared.upload_bytes() / 3;
    assert!(per_layer_bytes > 0);

    let command = queue.new_command_buffer();
    let color = target(&raw);
    let paint = gpui::MetalPaintContext {
        target: gpu_target(1.0),
        device: &raw,
        command_buffer: command,
        color_target: &color,
        color_format: MTLPixelFormat::RGBA8Unorm,
    };
    let context = NativeGpuContext {
        device: Device::new(&paint),
        viewport: [SIDE as f32; 2],
        bounds: paint.target.bounds,
        content_mask: gpui::ContentMask {
            bounds: paint.target.clip,
        },
    };

    let mut uploaded = crate::backend::copper_pipeline::UploadedCopper::new_lazy(
        prepared.clone(),
        &context.device,
    )
    .unwrap();
    assert_eq!(uploaded.resident_bytes(), 0);
    assert_eq!(uploaded.uploaded_bytes(), 0);

    // Frame 1: only Layer 0 is visible -> only Layer 0 allocates and uploads.
    let layer0: BTreeSet<LayerId> = [LayerId(0)].into_iter().collect();
    // The viewport must finish loading without waiting for hidden layers.
    let telemetry = std::sync::Arc::new(crate::backend::CopperTelemetry::default());
    let mut renderer = crate::backend::CopperRenderer::new_lazy(telemetry.clone(), per_layer_bytes);
    for (mut budget, ready) in [(0, false), (1024 * 1024, true)] {
        renderer
            .prepare_with_budget_for_layers(&context, &prepared, true, &mut budget, Some(&layer0))
            .unwrap();
        assert_eq!(telemetry.snapshot().visible_ready, ready);
    }
    assert_eq!(telemetry.snapshot().uploaded_bytes, per_layer_bytes as u64);
    renderer.reset();
    assert!(!telemetry.snapshot().visible_ready);

    let mut budget = 1024 * 1024;
    let (bytes1, changed1) = uploaded
        .upload_with_budget_for_layers(&context, &mut budget, Some(&layer0), 1, per_layer_bytes)
        .unwrap();
    assert!(changed1);
    assert_eq!(bytes1, per_layer_bytes);
    assert_eq!(uploaded.resident_bytes(), per_layer_bytes);
    assert!(uploaded.is_uploaded_for_layers(Some(&layer0)));
    let layer1: BTreeSet<LayerId> = [LayerId(1)].into_iter().collect();
    assert!(!uploaded.is_uploaded_for_layers(Some(&layer1)));

    // Frame 2: switch to Layer 1 with budget = 1 layer -> Layer 1 uploads and Layer 0 is LRU-evicted.
    let mut budget = 1024 * 1024;
    let (bytes2, changed2) = uploaded
        .upload_with_budget_for_layers(&context, &mut budget, Some(&layer1), 2, per_layer_bytes)
        .unwrap();
    assert!(changed2);
    assert_eq!(bytes2, per_layer_bytes);
    assert_eq!(uploaded.resident_bytes(), per_layer_bytes);
    assert!(uploaded.is_uploaded_for_layers(Some(&layer1)));
    assert!(
        !uploaded.is_uploaded_for_layers(Some(&layer0)),
        "hidden Layer 0 should be evicted once resident VRAM exceeds cap"
    );

    // Frame 3: switch back to Layer 0 -> re-uploads cleanly and evicts Layer 1.
    let mut budget = 1024 * 1024;
    let (bytes3, changed3) = uploaded
        .upload_with_budget_for_layers(&context, &mut budget, Some(&layer0), 3, per_layer_bytes)
        .unwrap();
    assert!(changed3);
    assert_eq!(bytes3, per_layer_bytes);
    assert!(uploaded.is_uploaded_for_layers(Some(&layer0)));
    assert!(!uploaded.is_uploaded_for_layers(Some(&layer1)));
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_diagonal_obb_trace_renders_smooth_and_culls_offscreen_diagonals() {
    // 1) 45-degree diagonal trace spanning beyond viewport (tests Liang-Barsky OBB clip).
    // 2) Offscreen diagonal trace in top-left corner whose AABB overlaps viewport, but trace itself misses.
    let segments = [
        make_segment(1, 1, [-20.0, -20.0], [20.0, 20.0], 1.6),
        make_segment(2, 2, [-12.0, 4.0], [-4.0, 12.0], 1.0),
    ];
    let frame = synthetic_trace_frame(&segments, [1.0, 0.0, 0.0, 1.0], 1.0);
    let pixels = render_trace_frame(&frame);
    // Center (0, 0) lies directly on the diagonal trace.
    assert!(
        near_rgb(sample(&pixels, 64, 64), [255, 0, 0]),
        "diagonal center must be solid red: {:?}",
        sample(&pixels, 64, 64)
    );
    // Point (2, 2) -> screen (84, 44) lies on y = x diagonal.
    assert!(
        near_rgb(sample(&pixels, 84, 44), [255, 0, 0]),
        "diagonal upper-right point must be solid red: {:?}",
        sample(&pixels, 84, 44)
    );
    // Point (-4, 4) -> screen (24, 24) is far off the diagonal (empty AABB corner).
    assert_eq!(
        sample(&pixels, 24, 24),
        [0, 0, 0, 255],
        "off-diagonal AABB corner must stay background"
    );
    // Top-left corner (-6.0, 6.0) -> screen (4, 4) is inside segment 2's AABB [-12,-4]x[4,12],
    // but well off segment 2's line (y - x = 16 vs 12, distance = 2*sqrt(2) mm).
    assert_eq!(
        sample(&pixels, 4, 4),
        [0, 0, 0, 255],
        "culled offscreen diagonal must not bleed into viewport"
    );
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_opaque_trace_bypasses_union_scratch_and_preserves_color_and_joints() {
    use crate::backend::{NativeGpuRenderer, TraceRenderer, TraceTelemetry};
    use std::sync::Arc;
    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let command = queue.new_command_buffer();
    let color = target(&raw);
    clear_rgba(command, &color, [0.0, 0.0, 0.0, 1.0]);
    let paint = gpui::MetalPaintContext {
        target: gpu_target(1.0),
        device: &raw,
        command_buffer: command,
        color_target: &color,
        color_format: MTLPixelFormat::RGBA8Unorm,
    };
    let context = NativeGpuContext {
        device: Device::new(&paint),
        viewport: [SIDE as f32; 2],
        bounds: paint.target.bounds,
        content_mask: gpui::ContentMask {
            bounds: paint.target.clip,
        },
    };
    let segments = [
        make_segment(1, 1, [-4.0, 0.0], [0.0, 0.0], 2.0),
        make_segment(2, 1, [0.0, 0.0], [4.0, 0.0], 2.0),
    ];
    let frame = synthetic_trace_frame(&segments, [1.0, 0.0, 0.0, 1.0], 1.0);
    let mut renderer = TraceRenderer::new(Arc::new(TraceTelemetry::default()));
    renderer.draw(&context, &frame).unwrap();
    assert!(
        !renderer.has_union_scratch(),
        "opaque filled base traces should bypass TraceUnion scratch passes"
    );
    context.device.finish();
    let pixels = pixels(command, &color);
    assert!(near_rgb(sample(&pixels, 40, 64), [255, 0, 0]));
    assert!(near_rgb(sample(&pixels, 64, 64), [255, 0, 0]));
    assert!(near_rgb(sample(&pixels, 88, 64), [255, 0, 0]));
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_copper_disjoint_holed_zones_and_subpixel_voids_match_exact_pixels() {
    use crate::backend::common::copper::{CopperDrawOptions, Pipeline, UploadedCopper};
    use pomelo_core::{
        copper::{CopperMesh, MeshLimits},
        interaction::Camera,
        model::{LayerId, NetId, ObjectId, Point, Zone, ZoneKind},
        task::CancellationToken,
    };
    use std::sync::Arc;

    let cancel = CancellationToken::default();
    let rect_ring = |x0: f64, y0: f64, x1: f64, y1: f64| {
        vec![
            Point::new(x0, y0),
            Point::new(x1, y0),
            Point::new(x1, y1),
            Point::new(x0, y1),
        ]
    };
    // Zone 1 (left) with visible 1.6mm hole -> 16px at 10 px/mm.
    let z1 = Zone {
        id: ObjectId(1),
        layer: LayerId(1),
        net: NetId(1),
        kind: ZoneKind::Dynamic,
        paths: vec![],
        mesh: CopperMesh::build(
            &[
                rect_ring(-5.5, -2.5, -1.5, 2.5),
                rect_ring(-4.3, -0.8, -2.7, 0.8),
            ],
            &[],
            &MeshLimits::default(),
            &cancel,
        )
        .unwrap(),
    };
    // Zone 2 (right, disjoint from Zone 1) with visible 1.6mm hole -> skips StencilMode::Clear!
    let z2 = Zone {
        id: ObjectId(2),
        layer: LayerId(1),
        net: NetId(1),
        kind: ZoneKind::Dynamic,
        paths: vec![],
        mesh: CopperMesh::build(
            &[
                rect_ring(1.5, -2.5, 5.5, 2.5),
                rect_ring(2.7, -0.8, 4.3, 0.8),
            ],
            &[],
            &MeshLimits::default(),
            &cancel,
        )
        .unwrap(),
    };
    // Zone 3 (bottom, disjoint) with a tiny 0.02mm sub-pixel hole (0.2px at 10 px/mm -> auto-culled to DirectRun).
    let z3 = Zone {
        id: ObjectId(3),
        layer: LayerId(1),
        net: NetId(1),
        kind: ZoneKind::Dynamic,
        paths: vec![],
        mesh: CopperMesh::build(
            &[
                rect_ring(-2.0, -5.5, 2.0, -3.5),
                rect_ring(-0.01, -4.51, 0.01, -4.49),
            ],
            &[],
            &MeshLimits::default(),
            &cancel,
        )
        .unwrap(),
    };
    let prepared = Arc::new(
        crate::copper::PreparedCopper::build(&[z1, z2, z3], Default::default(), &cancel).unwrap(),
    );

    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let command = queue.new_command_buffer();
    let color = target(&raw);
    clear_rgba(command, &color, [0.0, 0.0, 0.0, 1.0]);
    let paint = gpui::MetalPaintContext {
        target: gpu_target(1.0),
        device: &raw,
        command_buffer: command,
        color_target: &color,
        color_format: MTLPixelFormat::RGBA8Unorm,
    };
    let context = NativeGpuContext {
        device: Device::new(&paint),
        viewport: [SIDE as f32; 2],
        bounds: paint.target.bounds,
        content_mask: gpui::ContentMask {
            bounds: paint.target.clip,
        },
    };
    let mut uploaded = UploadedCopper::new(prepared, &context.device).unwrap();
    uploaded.upload_next(&context).unwrap();
    let mut frame = synthetic_trace_frame(&[], [1.0, 0.0, 0.0, 1.0], 1.0);
    frame.camera = Some(Camera {
        center: Point::default(),
        pixels_per_mm: 10.0,
        flipped: false,
    });
    let mut pipeline = Pipeline::new(&context.device).unwrap();
    let (draws, zones) = pipeline
        .draw(
            &context,
            &frame,
            &uploaded,
            CopperDrawOptions {
                opacity: 1.0,
                layer: Some(LayerId(1)),
                visible: None,
                annotations: None,
                annotation_owners: None,
                overrides: None,
                static_shapes_fill_solid: true,
            },
        )
        .unwrap();
    context.device.finish();
    let pixels = pixels(command, &color);
    assert_eq!(zones, 3);
    // Disjoint z1 & z2 both skip StencilMode::Clear (3 draws each: Exterior+Holes+Shade),
    // and z3 with 0.2px hole promotes to DirectRun (1 draw) => 7 draws total instead of 12!
    assert_eq!(
        draws, 7,
        "expected clear elision + sub-pixel void promotion"
    );
    // Zone 1 body (x=-5.0 -> 14, y=0 -> 64) is red; hole center (x=-3.5 -> 29, y=0 -> 64) is black.
    assert!(near_rgb(sample(&pixels, 14, 64), [255, 0, 0]));
    assert_eq!(sample(&pixels, 29, 64), [0, 0, 0, 255]);
    // Zone 2 body (x=5.0 -> 114, y=0 -> 64) is red; hole center (x=3.5 -> 99, y=0 -> 64) is black.
    assert!(near_rgb(sample(&pixels, 114, 64), [255, 0, 0]));
    assert_eq!(sample(&pixels, 99, 64), [0, 0, 0, 255]);
    // Zone 3 body (x=0 -> 64, y=-4.5 -> 109) is solid red.
    assert!(near_rgb(sample(&pixels, 64, 109), [255, 0, 0]));
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_color_runs_cache_handles_custom_net_colors_and_hidden_nets() {
    use pomelo_core::{
        appearance::{ColorTarget, RgbColor, net::NetColorKind},
        display::BoardDisplay,
        model::NetId,
    };
    use std::sync::Arc;

    let segments = [
        make_segment(1, 1, [-5.0, 2.0], [5.0, 2.0], 1.5),
        make_segment(2, 2, [-5.0, 0.0], [5.0, 0.0], 1.5),
        make_segment(3, 3, [-5.0, -2.0], [5.0, -2.0], 1.5),
    ];
    let mut display = BoardDisplay::default();
    display.appearance.set_color(
        ColorTarget::Net(NetId(1), NetColorKind::All),
        Some(RgbColor([0, 255, 0])),
    );
    display.hidden_nets.insert(NetId(2));

    let mut frame = synthetic_trace_frame(&segments, [0.0, 0.0, 1.0, 1.0], 1.0);
    frame.net_colors = Some(Arc::new(display));
    let pixels = render_trace_frame(&frame);

    // Net 1 (y=+2.0 -> screen y=44): custom green.
    assert!(near_rgb(sample(&pixels, 64, 44), [0, 255, 0]));
    // Net 2 (y=0.0 -> screen y=64): hidden -> background black.
    assert_eq!(sample(&pixels, 64, 64), [0, 0, 0, 255]);
    // Net 3 (y=-2.0 -> screen y=84): default layer blue.
    assert!(near_rgb(sample(&pixels, 64, 84), [0, 0, 255]));
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_board_cache_prefix_checkpoint_reuses_lower_layers_pixel_exact() {
    use pomelo_core::{
        display::BoardDisplay,
        interaction::Camera,
        model::{LayerId, Point},
    };
    use std::sync::Arc;

    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let mut seg_l1 = make_segment(1, 1, [-4.0, 2.0], [4.0, 2.0], 1.6);
    seg_l1.layer = LayerId(1);
    let mut seg_l2 = make_segment(2, 2, [-4.0, -2.0], [4.0, -2.0], 1.6);
    seg_l2.layer = LayerId(2);
    let camera = Camera {
        center: Point::default(),
        pixels_per_mm: 10.0,
        flipped: false,
    };

    let mut frame = synthetic_board_frame(&[seg_l1, seg_l2], camera, false);
    frame.layer_order = Arc::new(vec![LayerId(1), LayerId(2)]);
    frame.traces.colors = Arc::new(BTreeMap::from([
        (LayerId(1), [1.0, 0.0, 0.0, 1.0]),
        (LayerId(2), [0.0, 0.0, 1.0, 1.0]),
    ]));
    let mut display = BoardDisplay {
        active_layer: Some(LayerId(2)),
        global_opacity: 1.0,
        ..BoardDisplay::default()
    };
    display.shadow.enabled = true;
    display.shadow.brightness = 0.5;
    display.shadow.dim_active = false;
    frame.display = Arc::new(display.clone());

    let mut renderer = make_board_renderer();
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    let full_after_first = renderer.cache_statistics().full_renders;
    assert_eq!(full_after_first, 1);

    // Toggle `shadow.dim_active` (only affects Layer 2, which is after the checkpoint split!).
    display.shadow.dim_active = true;
    frame.display = Arc::new(display);
    let checkpoint_pixels = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    let stats = renderer.cache_statistics();
    assert_eq!(
        stats.prefix_hits, 1,
        "toggling active-layer dim must hit prefix checkpoint: {stats:?}"
    );
    assert_eq!(stats.full_renders, full_after_first);

    // Verify bit-for-bit pixel equality with a fresh full render.
    let mut fresh = make_board_renderer();
    let expected = draw_board_frame(&raw, &queue, &mut fresh, &frame);
    assert_eq!(
        checkpoint_pixels, expected,
        "prefix checkpoint redraw must be bit-for-bit identical to full render"
    );
}

#[test]
#[ignore = "requires a GPU adapter; synthetic pixel readback"]
fn metal_board_cache_progressive_refinement_cancels_and_completes_pixel_exact() {
    use pomelo_core::{
        interaction::Camera,
        model::{LayerId, Point},
    };
    use std::{sync::Arc, time::Duration};

    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let mut seg_l1 = make_segment(1, 1, [-4.0, 1.5], [4.0, 1.5], 1.4);
    seg_l1.layer = LayerId(1);
    let mut seg_l2 = make_segment(2, 2, [-4.0, -1.5], [4.0, -1.5], 1.4);
    seg_l2.layer = LayerId(2);
    let cam1 = Camera {
        center: Point::default(),
        pixels_per_mm: 10.0,
        flipped: false,
    };
    let cam2 = Camera {
        center: Point::new(0.5, 0.0),
        pixels_per_mm: 18.0,
        flipped: false,
    };
    let cam3 = Camera {
        center: Point::new(-0.5, 0.0),
        pixels_per_mm: 16.0,
        flipped: false,
    };

    let mut frame = synthetic_board_frame(&[seg_l1, seg_l2], cam1, false);
    frame.layer_order = Arc::new(vec![LayerId(1), LayerId(2)]);
    frame.traces.colors = Arc::new(BTreeMap::from([
        (LayerId(1), [1.0, 0.0, 0.0, 1.0]),
        (LayerId(2), [0.0, 1.0, 0.0, 1.0]),
    ]));

    let mut renderer = make_board_renderer();
    // Initial base render completes in 1 frame (no prior fallback yet).
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    assert!(!renderer.cache_statistics().refining);

    // Force 0-ns slice budget so settled zoom slices across frames.
    renderer.set_progressive_budget(Duration::ZERO);
    frame.traces.camera = Some(cam2);
    frame.navigating = false;
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    let mid = renderer.cache_statistics();
    assert!(
        mid.refining && mid.progressive_slices >= 1,
        "zero slice budget must pause progressive refinement mid-way: {mid:?}"
    );

    // New camera input arrives mid-refinement -> must immediately cancel stale pending work.
    frame.traces.camera = Some(cam3);
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    let after_cancel = renderer.cache_statistics();
    assert_eq!(
        after_cancel.progressive_cancels, 1,
        "camera change mid-refinement must cancel stale render: {after_cancel:?}"
    );

    // Continue pumping frames until progressive refinement finishes.
    let mut final_pixels = Vec::new();
    for _ in 0..64 {
        final_pixels = draw_board_frame(&raw, &queue, &mut renderer, &frame);
        if !renderer.cache_statistics().refining {
            break;
        }
    }
    assert!(
        !renderer.cache_statistics().refining,
        "progressive refinement must finish"
    );

    let mut fresh = make_board_renderer();
    let expected = draw_board_frame(&raw, &queue, &mut fresh, &frame);
    assert_eq!(
        final_pixels, expected,
        "completed progressive refinement must match full render pixel-for-pixel"
    );
}

#[test]
#[ignore = "requires a GPU adapter; synthetic large-board 2D acceleration benchmark"]
fn metal_large_board_2d_acceleration_benchmark() {
    use pomelo_core::{
        appearance::{ColorTarget, RgbColor, net::NetColorKind},
        copper::{CopperMesh, MeshLimits},
        display::BoardDisplay,
        interaction::Camera,
        model::{Bounds, LayerId, NetId, ObjectId, Point, Zone, ZoneKind},
        task::CancellationToken,
    };
    use std::{sync::Arc, time::Instant};

    let cancel = CancellationToken::default();
    let layer_count = 16u32;
    let traces_per_layer = 4000u32; // 64,000 diagonal traces across 16 layers
    let mut segments = Vec::with_capacity((layer_count * traces_per_layer) as usize);
    let mut id = 1u32;
    for layer in 1..=layer_count {
        for i in 0..traces_per_layer {
            let x = -50.0 + f64::from(i % 100) * 1.0;
            let y = -50.0 + f64::from(i / 100) * 2.5;
            let mut seg = make_segment(id, (i % 64) + 1, [x, y], [x + 0.8, y + 0.8], 0.15);
            seg.layer = LayerId(layer);
            segments.push(seg);
            id += 1;
        }
    }
    let rect_ring = |x0: f64, y0: f64, x1: f64, y1: f64| {
        vec![
            Point::new(x0, y0),
            Point::new(x1, y0),
            Point::new(x1, y1),
            Point::new(x0, y1),
        ]
    };
    // 16 layers * 16 zones = 256 holed zones, each with 16 small voids (4,096 voids total).
    let mut zones = Vec::with_capacity((layer_count * 16) as usize);
    for layer in 1..=layer_count {
        for zi in 0..16u32 {
            let bx = -48.0 + f64::from(zi % 4) * 24.0;
            let by = -48.0 + f64::from(zi / 4) * 24.0;
            let mut rings = Vec::with_capacity(17);
            rings.push(rect_ring(bx, by, bx + 20.0, by + 20.0));
            for hi in 0..16u32 {
                let hx = bx + 2.0 + f64::from(hi % 4) * 4.5;
                let hy = by + 2.0 + f64::from(hi / 4) * 4.5;
                rings.push(rect_ring(hx, hy, hx + 0.25, hy + 0.25));
            }
            zones.push(Zone {
                id: ObjectId(id),
                layer: LayerId(layer),
                net: NetId((zi % 8) + 1),
                kind: ZoneKind::Dynamic,
                paths: vec![],
                mesh: CopperMesh::build(&rings, &[], &MeshLimits::default(), &cancel).unwrap(),
            });
            id += 1;
        }
    }

    let tracks = Arc::new(
        crate::tracks::PreparedTracks::build(&segments, Default::default(), &cancel).unwrap(),
    );
    let copper = Arc::new(
        crate::copper::PreparedCopper::build(&zones, Default::default(), &cancel).unwrap(),
    );
    let layer_order: Vec<LayerId> = (1..=layer_count).map(LayerId).collect();
    let colors: BTreeMap<LayerId, [f32; 4]> = layer_order
        .iter()
        .enumerate()
        .map(|(i, &l)| {
            let t = i as f32 / layer_count as f32;
            (
                l,
                [0.2 + 0.7 * t, 0.8 - 0.5 * t, 0.3 + 0.5 * (1.0 - t), 1.0],
            )
        })
        .collect();
    let mut display = BoardDisplay {
        active_layer: Some(LayerId(layer_count)),
        global_opacity: 1.0,
        ..BoardDisplay::default()
    };
    display.appearance.set_color(
        ColorTarget::Net(NetId(1), NetColorKind::All),
        Some(RgbColor([255, 220, 40])),
    );
    display.hidden_nets.insert(NetId(2));

    let camera = Camera {
        center: Point::default(),
        pixels_per_mm: 1.2,
        flipped: false,
    };
    let trace_frame = TraceFrame {
        net_colors: None,
        pattern: None,
        object_filter: Default::default(),
        brightness: 1.0,
        object_colors: None,
        pass: OverlayPass::Base,
        filled: true,
        hover_selection: None,
        color_mode: pomelo_core::display::ColorMode::Layer,
        tracks,
        bounds: Bounds {
            min: Point::new(-52.0, -52.0),
            max: Point::new(52.0, 52.0),
        },
        camera: Some(camera),
        scale_factor: 1.0,
        colors: Arc::new(colors),
        fallback_color: [0.6, 0.68, 0.73, 1.0],
        material_override: None,
        opacity: 1.0,
        highlighted_objects: None,
        highlighted_net: None,
        highlighted_trace: None,
        highlighted_object: None,
        hovered_object: None,
        highlighted_related_objects: None,
    };
    let mut frame = crate::backend::BoardFrame {
        placement_outlines: None,
        placements: None,
        curves: None,
        glyphs: None,
        labels: None,
        zone_outlines: None,
        traces: trace_frame,
        drawings: None,
        texts: None,
        display: Arc::new(display.clone()),
        pads: None,
        drills: None,
        drill_color: [0.5, 0.5, 0.5, 1.0],
        copper,
        copper_opacity: 0.35,
        layer_order: Arc::new(layer_order),
        navigating: false,
    };

    let raw = metal::Device::system_default().expect("Metal device");
    let queue = raw.new_command_queue();
    let mut renderer = make_board_renderer();
    // Warm up uploads to completion.
    for _ in 0..8 {
        let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    }

    // 1) Measure full opaque + net-color-override frame (after ColorRuns warm-up).
    let mut cam_zoom = camera;
    cam_zoom.pixels_per_mm = 1.4;
    frame.traces.camera = Some(cam_zoom);
    let t_full = Instant::now();
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    while renderer.cache_statistics().refining {
        let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    }
    let full_ms = t_full.elapsed().as_secs_f64() * 1000.0;

    // 2) Measure hover/idle cache hit.
    let t_hit = Instant::now();
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    let hit_ms = t_hit.elapsed().as_secs_f64() * 1000.0;

    // 3) Measure active-layer toggle via prefix checkpoint.
    display.shadow.enabled = true;
    display.shadow.brightness = 1.0;
    display.shadow.dim_active = true;
    frame.display = Arc::new(display);
    let t_prefix = Instant::now();
    let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    while renderer.cache_statistics().refining {
        let _ = draw_board_frame(&raw, &queue, &mut renderer, &frame);
    }
    let prefix_ms = t_prefix.elapsed().as_secs_f64() * 1000.0;

    let stats = renderer.cache_statistics();
    eprintln!(
        "[2D Benchmark: 16 layers, 64k diagonal traces, 256 holed zones / 4096 voids] full={full_ms:.2}ms, prefix_checkpoint={prefix_ms:.2}ms, base_hit={hit_ms:.2}ms, stats={stats:?}"
    );
    assert!(stats.base_hits >= 1);
    assert!(stats.prefix_hits >= 1);
}
