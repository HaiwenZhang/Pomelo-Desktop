//! Metal resources and command encoders on GPUI's borrowed command buffer.
mod solid;
use super::super::Shader;
use super::super::common::Rect;
use super::super::common::driver::{
    BoardBlitUniforms, Draw, MaterialUniforms, StencilDirtyGrid, StencilMode, StencilScope,
    TraceBatchDraw, TraceCompositeUniforms, TracePaintPass,
};
use super::super::wgsl as shaders;
use anyhow::{Context as _, ensure};
use metal::foreign_types::ForeignType;
use metal::objc::{msg_send, sel, sel_impl};
use metal::*;
pub(crate) use solid::SolidPipeline;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

#[inline]
fn stencil_mode_index(mode: StencilMode) -> usize {
    match mode {
        StencilMode::Inherited => 0,
        StencilMode::Clear => 1,
        StencilMode::Exterior => 2,
        StencilMode::Holes => 3,
        StencilMode::Toggle => 4,
        StencilMode::ApplyOuter => 5,
        StencilMode::ApplyHole => 6,
        StencilMode::ClearScratch => 7,
        StencilMode::Shade => 8,
    }
}

#[derive(Clone, Copy, Default)]
struct EncoderState {
    pipeline_ptr: usize,
    depth_stencil_ptr: usize,
    stencil_ref: Option<u32>,
    cull_set: bool,
    scissor: Option<[u64; 4]>,
    vertex_buf_ptr: usize,
    vertex_size: Option<u32>,
    atlas_tex_ptr: usize,
}
pub(crate) struct Buffer {
    raw: metal::Buffer,
    size: usize,
}
// ptr must be nil or a +1-owned resource of the requested Metal type.
unsafe fn owned_gpu_resource<T: metal::foreign_types::ForeignType>(
    ptr: *mut T::CType,
) -> anyhow::Result<T> {
    ensure!(!ptr.is_null(), "METAL_RESOURCE_ALLOCATION_FAILED");
    Ok(unsafe { T::from_ptr(ptr) })
}
pub(crate) struct Atlas {
    texture: Texture,
    sampler: SamplerState,
}
pub(crate) struct Pipeline {
    strip: [RenderPipelineState; 2],
    triangles: [RenderPipelineState; 2],
    states: [[DepthStencilState; 2]; 9],
}
pub(crate) struct TraceScratch {
    pub(crate) size: [u32; 2],
    coverage: Texture,
    paint: Texture,
    stencil: Texture,
}
pub(crate) struct TraceUnionPipeline {
    coverage: RenderPipelineState,
    paint: RenderPipelineState,
    paint_states: BTreeMap<TracePaintPass, DepthStencilState>,
    composite: RenderPipelineState,
    composite_stencil: DepthStencilState,
}
pub(crate) struct BoardSurface {
    pub(crate) size: [u32; 2],
    format: MTLPixelFormat,
    texture: Texture,
    stencil: Texture,
}
pub(crate) struct BoardBlitPipeline {
    pipeline: RenderPipelineState,
    stencil: DepthStencilState,
    sampler: SamplerState,
}
struct OffscreenTarget {
    color: Texture,
    stencil: Texture,
    clear: bool,
}
pub(crate) struct Device<'a> {
    raw: &'a DeviceRef,
    command_buffer: &'a CommandBufferRef,
    color: &'a TextureRef,
    format: MTLPixelFormat,
    opacity: f32,
    stencil: RefCell<Option<Texture>>,
    encoder: RefCell<Option<RenderCommandEncoder>>,
    encoder_state: Cell<EncoderState>,
    active: Cell<bool>,
    offscreen: RefCell<Option<OffscreenTarget>>,
    override_opacity: Cell<Option<f32>>,
    clip_override: Cell<Option<Rect>>,
    stencil_dirty: Cell<StencilDirtyGrid>,
}
impl<'a> Device<'a> {
    pub fn new(context: &gpui::MetalPaintContext<'a>) -> Self {
        Self {
            raw: context.device,
            command_buffer: context.command_buffer,
            color: context.color_target,
            format: context.color_format,
            opacity: context.target.opacity,
            stencil: RefCell::new(None),
            encoder: RefCell::new(None),
            encoder_state: Cell::new(EncoderState::default()),
            active: Cell::new(false),
            offscreen: RefCell::new(None),
            override_opacity: Cell::new(None),
            clip_override: Cell::new(None),
            stencil_dirty: Cell::new(StencilDirtyGrid::all_dirty()),
        }
    }
    pub fn supports_board_cache(&self) -> bool {
        self.color.sample_count() == 1
    }
    pub fn target_size(&self) -> [u32; 2] {
        [self.color.width() as u32, self.color.height() as u32]
    }
    pub fn in_stencil_scope(&self) -> bool {
        self.active.get()
    }
    pub fn clip_override(&self) -> Option<Rect> {
        self.clip_override.get()
    }
    pub fn with_clip_override<R>(
        &self,
        rect: Option<Rect>,
        f: impl FnOnce() -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        struct Guard<'b> {
            slot: &'b Cell<Option<Rect>>,
            previous: Option<Rect>,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.slot.set(self.previous);
            }
        }
        let previous = self.clip_override.replace(rect);
        let _guard = Guard {
            slot: &self.clip_override,
            previous,
        };
        f()
    }
    pub(crate) fn effective_opacity(&self) -> f32 {
        self.override_opacity.get().unwrap_or(self.opacity)
    }
    pub(crate) fn stencil_rect_needs_clear(&self, rect: Rect, viewport: [f32; 2]) -> bool {
        if self.encoder.borrow().is_none() && self.ensure_encoder().is_err() {
            return true;
        }
        let mut grid = self.stencil_dirty.get();
        let dirty = grid.check_and_mark(rect, viewport);
        self.stencil_dirty.set(grid);
        dirty
    }
    fn compile_library(&self, shader: Shader) -> anyhow::Result<Library> {
        let source = shaders::msl(shader)?;
        let options = CompileOptions::new();
        options.set_fast_math_enabled(false);
        self.raw
            .new_library_with_source(&source, &options)
            .map_err(|e| anyhow::anyhow!("Metal {shader:?}: {e}"))
    }
    pub fn structured_buffer(&self, data: &[u8], _: usize) -> anyhow::Result<Buffer> {
        self.buffer(data, false)
    }
    #[allow(
        unexpected_cfgs,
        reason = "objc 0.2 selector macros contain a legacy cargo-clippy cfg"
    )]
    pub fn buffer(&self, data: &[u8], _: bool) -> anyhow::Result<Buffer> {
        ensure!(!data.is_empty(), "GPU_BUFFER_EMPTY");
        let raw: *mut metal::MTLBuffer = unsafe {
            msg_send![self.raw,newBufferWithBytes:data.as_ptr().cast::<std::ffi::c_void>() length:data.len() as u64 options:MTLResourceOptions::StorageModeShared]
        };
        Ok(Buffer {
            raw: unsafe { owned_gpu_resource(raw) }?,
            size: data.len(),
        })
    }
    /// Maximum geometry buffer allocation supported by the Metal device.
    pub fn buffer_limit(&self, _: bool) -> usize {
        self.raw.max_buffer_length() as usize
    }
    pub fn buffer_empty(&self, size: usize, _: bool) -> anyhow::Result<Buffer> {
        ensure!(size != 0, "GPU_BUFFER_EMPTY");
        Ok(Buffer {
            raw: self
                .raw
                .new_buffer(size as u64, MTLResourceOptions::StorageModeShared),
            size,
        })
    }
    pub fn write_buffer(&self, buffer: &Buffer, offset: usize, data: &[u8]) -> anyhow::Result<()> {
        ensure!(
            offset
                .checked_add(data.len())
                .is_some_and(|end| end <= buffer.size),
            "GPU_UPLOAD_RANGE"
        );
        // SAFETY: bounds checked shared storage. Each staged upload writes only previously
        // unused bytes, before encoding any draw that references those bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                buffer.raw.contents().cast::<u8>().add(offset),
                data.len(),
            );
        }
        Ok(())
    }
    pub fn atlas(&self, width: u32, height: u32, data: &[u8]) -> anyhow::Result<Atlas> {
        ensure!(
            data.len() == width as usize * height as usize * 4,
            "GPU_ATLAS_SIZE"
        );
        let desc = TextureDescriptor::new();
        desc.set_pixel_format(MTLPixelFormat::RGBA8Unorm);
        desc.set_width(width as u64);
        desc.set_height(height as u64);
        desc.set_usage(MTLTextureUsage::ShaderRead);
        desc.set_storage_mode(MTLStorageMode::Shared);
        let texture = self.raw.new_texture(&desc);
        texture.replace_region(
            MTLRegion::new_2d(0, 0, width as u64, height as u64),
            0,
            data.as_ptr().cast(),
            width as u64 * 4,
        );
        let desc = SamplerDescriptor::new();
        desc.set_min_filter(MTLSamplerMinMagFilter::Linear);
        desc.set_mag_filter(MTLSamplerMinMagFilter::Linear);
        desc.set_address_mode_s(MTLSamplerAddressMode::ClampToEdge);
        desc.set_address_mode_t(MTLSamplerAddressMode::ClampToEdge);
        Ok(Atlas {
            texture,
            sampler: self.raw.new_sampler(&desc),
        })
    }
    pub fn pipeline(&self, shader: Shader) -> anyhow::Result<Pipeline> {
        let source = shaders::msl(shader)?;
        let options = CompileOptions::new();
        options.set_fast_math_enabled(false);
        let library = self
            .raw
            .new_library_with_source(&source, &options)
            .map_err(|e| anyhow::anyhow!("Metal {shader:?}: {e}"))?;
        let function = |entry: &str| -> anyhow::Result<Function> {
            library
                .get_function(entry, None)
                .map_err(|e| anyhow::anyhow!(e))
        };
        let vertex = function("vertex_main")?;
        let fragment = function("fragment_main")?;
        let clear = if shader == Shader::Copper {
            Some(function("clear_main")?)
        } else {
            None
        };
        let make_pipeline =
            |color_write: bool, use_clear: bool| -> anyhow::Result<RenderPipelineState> {
                let desc = RenderPipelineDescriptor::new();
                desc.set_vertex_function(Some(if use_clear {
                    clear.as_ref().unwrap_or(&vertex)
                } else {
                    &vertex
                }));
                desc.set_fragment_function(Some(&fragment));
                desc.set_stencil_attachment_pixel_format(MTLPixelFormat::Stencil8);
                desc.set_raster_sample_count(self.color.sample_count());
                let color = desc
                    .color_attachments()
                    .object_at(0)
                    .context("GPU_COLOR_DESCRIPTOR")?;
                color.set_pixel_format(self.format);
                color.set_write_mask(if color_write {
                    MTLColorWriteMask::All
                } else {
                    MTLColorWriteMask::empty()
                });
                color.set_blending_enabled(true);
                color.set_source_rgb_blend_factor(MTLBlendFactor::SourceAlpha);
                color.set_destination_rgb_blend_factor(MTLBlendFactor::OneMinusSourceAlpha);
                color.set_source_alpha_blend_factor(MTLBlendFactor::One);
                color.set_destination_alpha_blend_factor(MTLBlendFactor::OneMinusSourceAlpha);
                self.raw
                    .new_render_pipeline_state(&desc)
                    .map_err(|e| anyhow::anyhow!(e))
            };
        let triangles = [make_pipeline(false, false)?, make_pipeline(true, false)?];
        let strip = [make_pipeline(false, true)?, make_pipeline(true, true)?];
        let modes = [
            StencilMode::Inherited,
            StencilMode::Clear,
            StencilMode::Exterior,
            StencilMode::Holes,
            StencilMode::Toggle,
            StencilMode::ApplyOuter,
            StencilMode::ApplyHole,
            StencilMode::ClearScratch,
            StencilMode::Shade,
        ];
        let make_state = |mode: StencilMode, inherited: bool| {
            let (read, write, _, equal, invert, zero) = mode.state(inherited);
            let stencil = StencilDescriptor::new();
            stencil.set_read_mask(read);
            stencil.set_write_mask(write);
            stencil.set_stencil_compare_function(if equal {
                MTLCompareFunction::Equal
            } else {
                MTLCompareFunction::Always
            });
            stencil.set_stencil_failure_operation(MTLStencilOperation::Keep);
            stencil.set_depth_failure_operation(MTLStencilOperation::Keep);
            stencil.set_depth_stencil_pass_operation(if invert {
                MTLStencilOperation::Invert
            } else if zero {
                MTLStencilOperation::Zero
            } else if write != 0 {
                MTLStencilOperation::Replace
            } else {
                MTLStencilOperation::Keep
            });
            let depth = DepthStencilDescriptor::new();
            depth.set_depth_compare_function(MTLCompareFunction::Always);
            depth.set_depth_write_enabled(false);
            depth.set_front_face_stencil(Some(&stencil));
            depth.set_back_face_stencil(Some(&stencil));
            self.raw.new_depth_stencil_state(&depth)
        };
        let states = std::array::from_fn(|i| {
            let mode = modes[i];
            [make_state(mode, false), make_state(mode, true)]
        });
        Ok(Pipeline {
            strip,
            triangles,
            states,
        })
    }
    fn ensure_stencil(&self) {
        if self.stencil.borrow().is_some() {
            return;
        }
        let desc = TextureDescriptor::new();
        desc.set_width(self.color.width());
        desc.set_height(self.color.height());
        desc.set_pixel_format(MTLPixelFormat::Stencil8);
        desc.set_storage_mode(MTLStorageMode::Private);
        desc.set_usage(MTLTextureUsage::RenderTarget);
        desc.set_sample_count(self.color.sample_count());
        if self.color.sample_count() > 1 {
            desc.set_texture_type(MTLTextureType::D2Multisample);
        }
        *self.stencil.borrow_mut() = Some(self.raw.new_texture(&desc));
    }
    pub fn stencil_scope(&self, _: [f32; 2]) -> anyhow::Result<StencilScope<'_>> {
        self.ensure_stencil();
        let previous = self.active.replace(true);
        Ok(StencilScope {
            active: &self.active,
            previous,
        })
    }
    // Keep all PCB batches in one render pass. Creating a render encoder per
    // batch can exhaust Metal's per-command-buffer encoder resources on large boards.
    fn ensure_encoder(&self) -> anyhow::Result<()> {
        if self.encoder.borrow().is_some() {
            return Ok(());
        }
        let mut offscreen = self.offscreen.borrow_mut();
        if let Some(target) = offscreen.as_mut() {
            let pass = RenderPassDescriptor::new();
            let color = pass
                .color_attachments()
                .object_at(0)
                .context("GPU_COLOR_DESCRIPTOR")?;
            color.set_texture(Some(&target.color));
            if target.clear {
                color.set_load_action(MTLLoadAction::Clear);
                color.set_clear_color(MTLClearColor::new(0.0, 0.0, 0.0, 0.0));
                target.clear = false;
            } else {
                color.set_load_action(MTLLoadAction::Load);
            }
            color.set_store_action(MTLStoreAction::Store);
            let mask = pass
                .stencil_attachment()
                .context("GPU_STENCIL_DESCRIPTOR")?;
            mask.set_texture(Some(&target.stencil));
            mask.set_clear_stencil(0);
            mask.set_load_action(MTLLoadAction::Clear);
            mask.set_store_action(MTLStoreAction::Store);
            *self.encoder.borrow_mut() = Some(
                self.command_buffer
                    .new_render_command_encoder(pass)
                    .to_owned(),
            );
            self.stencil_dirty.set(StencilDirtyGrid::clean());
            return Ok(());
        }
        drop(offscreen);
        self.ensure_stencil();
        let stencil = self.stencil.borrow();
        let stencil = stencil.as_ref().context("GPU_STENCIL_MISSING")?;
        let pass = RenderPassDescriptor::new();
        let color = pass
            .color_attachments()
            .object_at(0)
            .context("GPU_COLOR_DESCRIPTOR")?;
        color.set_texture(Some(self.color));
        color.set_load_action(MTLLoadAction::Load);
        color.set_store_action(MTLStoreAction::Store);
        let mask = pass
            .stencil_attachment()
            .context("GPU_STENCIL_DESCRIPTOR")?;
        mask.set_texture(Some(stencil));
        mask.set_clear_stencil(0);
        mask.set_load_action(MTLLoadAction::Clear);
        mask.set_store_action(MTLStoreAction::Store);
        *self.encoder.borrow_mut() = Some(
            self.command_buffer
                .new_render_command_encoder(pass)
                .to_owned(),
        );
        self.stencil_dirty.set(StencilDirtyGrid::clean());
        Ok(())
    }
    fn finish(&self) {
        if let Some(encoder) = self.encoder.borrow_mut().take() {
            encoder.end_encoding();
        }
        self.encoder_state.set(EncoderState::default());
        self.stencil_dirty.set(StencilDirtyGrid::all_dirty());
    }
    pub fn trace_union_pipeline(&self) -> anyhow::Result<TraceUnionPipeline> {
        let cov_lib = self.compile_library(Shader::TraceCoverage)?;
        let cov_vs = cov_lib
            .get_function("vertex_main", None)
            .map_err(|e| anyhow::anyhow!(e))?;
        let cov_fs = cov_lib
            .get_function("fragment_main", None)
            .map_err(|e| anyhow::anyhow!(e))?;
        let cov_desc = RenderPipelineDescriptor::new();
        cov_desc.set_vertex_function(Some(&cov_vs));
        cov_desc.set_fragment_function(Some(&cov_fs));
        cov_desc.set_raster_sample_count(1);
        let cov_color = cov_desc
            .color_attachments()
            .object_at(0)
            .context("GPU_COLOR_DESCRIPTOR")?;
        cov_color.set_pixel_format(MTLPixelFormat::R8Unorm);
        cov_color.set_write_mask(MTLColorWriteMask::Red);
        cov_color.set_blending_enabled(true);
        cov_color.set_rgb_blend_operation(MTLBlendOperation::Max);
        cov_color.set_alpha_blend_operation(MTLBlendOperation::Max);
        cov_color.set_source_rgb_blend_factor(MTLBlendFactor::One);
        cov_color.set_destination_rgb_blend_factor(MTLBlendFactor::One);
        cov_color.set_source_alpha_blend_factor(MTLBlendFactor::One);
        cov_color.set_destination_alpha_blend_factor(MTLBlendFactor::One);
        let coverage = self
            .raw
            .new_render_pipeline_state(&cov_desc)
            .map_err(|e| anyhow::anyhow!(e))?;

        let paint_lib = self.compile_library(Shader::TracePaint)?;
        let paint_vs = paint_lib
            .get_function("vertex_main", None)
            .map_err(|e| anyhow::anyhow!(e))?;
        let paint_fs = paint_lib
            .get_function("fragment_main", None)
            .map_err(|e| anyhow::anyhow!(e))?;
        let paint_desc = RenderPipelineDescriptor::new();
        paint_desc.set_vertex_function(Some(&paint_vs));
        paint_desc.set_fragment_function(Some(&paint_fs));
        paint_desc.set_raster_sample_count(1);
        paint_desc.set_stencil_attachment_pixel_format(MTLPixelFormat::Stencil8);
        let paint_color = paint_desc
            .color_attachments()
            .object_at(0)
            .context("GPU_COLOR_DESCRIPTOR")?;
        paint_color.set_pixel_format(MTLPixelFormat::RGBA8Unorm);
        paint_color.set_write_mask(MTLColorWriteMask::All);
        paint_color.set_blending_enabled(false);
        let paint = self
            .raw
            .new_render_pipeline_state(&paint_desc)
            .map_err(|e| anyhow::anyhow!(e))?;

        let mut paint_states = BTreeMap::new();
        for pass in TracePaintPass::ALL {
            let (read, write, _, equal, replace, _) = pass.state();
            let stencil = StencilDescriptor::new();
            stencil.set_read_mask(read);
            stencil.set_write_mask(write);
            stencil.set_stencil_compare_function(if equal {
                MTLCompareFunction::Equal
            } else {
                MTLCompareFunction::Always
            });
            stencil.set_stencil_failure_operation(MTLStencilOperation::Keep);
            stencil.set_depth_failure_operation(MTLStencilOperation::Keep);
            stencil.set_depth_stencil_pass_operation(if replace {
                MTLStencilOperation::Replace
            } else {
                MTLStencilOperation::Keep
            });
            let depth = DepthStencilDescriptor::new();
            depth.set_depth_compare_function(MTLCompareFunction::Always);
            depth.set_depth_write_enabled(false);
            depth.set_front_face_stencil(Some(&stencil));
            depth.set_back_face_stencil(Some(&stencil));
            paint_states.insert(pass, self.raw.new_depth_stencil_state(&depth));
        }

        let comp_lib = self.compile_library(Shader::TraceComposite)?;
        let comp_vs = comp_lib
            .get_function("vertex_main", None)
            .map_err(|e| anyhow::anyhow!(e))?;
        let comp_fs = comp_lib
            .get_function("fragment_main", None)
            .map_err(|e| anyhow::anyhow!(e))?;
        let comp_desc = RenderPipelineDescriptor::new();
        comp_desc.set_vertex_function(Some(&comp_vs));
        comp_desc.set_fragment_function(Some(&comp_fs));
        comp_desc.set_stencil_attachment_pixel_format(MTLPixelFormat::Stencil8);
        comp_desc.set_raster_sample_count(self.color.sample_count());
        let comp_color = comp_desc
            .color_attachments()
            .object_at(0)
            .context("GPU_COLOR_DESCRIPTOR")?;
        comp_color.set_pixel_format(self.format);
        comp_color.set_write_mask(MTLColorWriteMask::All);
        comp_color.set_blending_enabled(true);
        comp_color.set_source_rgb_blend_factor(MTLBlendFactor::SourceAlpha);
        comp_color.set_destination_rgb_blend_factor(MTLBlendFactor::OneMinusSourceAlpha);
        comp_color.set_source_alpha_blend_factor(MTLBlendFactor::One);
        comp_color.set_destination_alpha_blend_factor(MTLBlendFactor::OneMinusSourceAlpha);
        let composite = self
            .raw
            .new_render_pipeline_state(&comp_desc)
            .map_err(|e| anyhow::anyhow!(e))?;

        let ignore = StencilDescriptor::new();
        ignore.set_read_mask(0);
        ignore.set_write_mask(0);
        ignore.set_stencil_compare_function(MTLCompareFunction::Always);
        ignore.set_stencil_failure_operation(MTLStencilOperation::Keep);
        ignore.set_depth_failure_operation(MTLStencilOperation::Keep);
        ignore.set_depth_stencil_pass_operation(MTLStencilOperation::Keep);
        let depth = DepthStencilDescriptor::new();
        depth.set_depth_compare_function(MTLCompareFunction::Always);
        depth.set_depth_write_enabled(false);
        depth.set_front_face_stencil(Some(&ignore));
        depth.set_back_face_stencil(Some(&ignore));
        let composite_stencil = self.raw.new_depth_stencil_state(&depth);

        Ok(TraceUnionPipeline {
            coverage,
            paint,
            paint_states,
            composite,
            composite_stencil,
        })
    }
    pub fn ensure_trace_scratch(
        &self,
        slot: &mut Option<TraceScratch>,
        size: [u32; 2],
    ) -> anyhow::Result<()> {
        ensure!(
            size[0] > 0 && size[1] > 0 && size[0] <= 16384 && size[1] <= 16384,
            "GPU_TRACE_SCRATCH_SIZE"
        );
        ensure!(
            u64::from(size[0]) * u64::from(size[1]) * 6 <= 256 * 1024 * 1024,
            "GPU_TRACE_SCRATCH_BUDGET"
        );
        if slot.as_ref().is_some_and(|s| s.size == size) {
            return Ok(());
        }
        let make = |format, usage| {
            let desc = TextureDescriptor::new();
            desc.set_width(u64::from(size[0]));
            desc.set_height(u64::from(size[1]));
            desc.set_pixel_format(format);
            desc.set_storage_mode(MTLStorageMode::Private);
            desc.set_usage(usage);
            desc.set_sample_count(1);
            self.raw.new_texture(&desc)
        };
        let usage = MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead;
        *slot = Some(TraceScratch {
            size,
            coverage: make(MTLPixelFormat::R8Unorm, usage),
            paint: make(MTLPixelFormat::RGBA8Unorm, usage),
            stencil: make(MTLPixelFormat::Stencil8, MTLTextureUsage::RenderTarget),
        });
        Ok(())
    }
    pub fn draw_trace_union_coverage(
        &self,
        pipeline: &TraceUnionPipeline,
        scratch: &TraceScratch,
        rect: Rect,
        draws: &[TraceBatchDraw<'_, Buffer>],
    ) -> anyhow::Result<()> {
        let rect = match self.clip_override.get() {
            Some(limit) => match rect.intersect(limit) {
                Some(clipped) => clipped,
                None => return Ok(()),
            },
            None => rect,
        };
        ensure!(
            rect.right > rect.left && rect.bottom > rect.top && rect.left >= 0 && rect.top >= 0,
            "GPU_SCISSOR_INVALID"
        );
        self.finish();
        let pass = RenderPassDescriptor::new();
        let color = pass
            .color_attachments()
            .object_at(0)
            .context("GPU_COLOR_DESCRIPTOR")?;
        color.set_texture(Some(&scratch.coverage));
        color.set_load_action(MTLLoadAction::Clear);
        color.set_clear_color(MTLClearColor::new(0.0, 0.0, 0.0, 0.0));
        color.set_store_action(MTLStoreAction::Store);
        let encoder = self.command_buffer.new_render_command_encoder(pass);
        encoder.set_render_pipeline_state(&pipeline.coverage);
        encoder.set_cull_mode(MTLCullMode::None);
        encoder.set_scissor_rect(MTLScissorRect {
            x: rect.left as u64,
            y: rect.top as u64,
            width: (rect.right - rect.left) as u64,
            height: (rect.bottom - rect.top) as u64,
        });
        let material = MaterialUniforms::identity();
        let mut uniforms = [0u8; 128 + size_of::<MaterialUniforms>()];
        uniforms[128..].copy_from_slice(bytemuck::bytes_of(&material));
        let mut bound_buf: usize = 0;
        for draw in draws {
            uniforms[..128].copy_from_slice(&draw.uniforms);
            encoder.set_vertex_bytes(0, uniforms.len() as u64, uniforms.as_ptr().cast());
            encoder.set_fragment_bytes(0, uniforms.len() as u64, uniforms.as_ptr().cast());
            let buf_ptr = draw.vertices.raw.as_ptr() as usize;
            if bound_buf != buf_ptr {
                encoder.set_vertex_buffer(1, Some(&draw.vertices.raw), 0);
                let sizes = [draw.vertices.size as u32];
                encoder.set_vertex_bytes(2, 4, sizes.as_ptr().cast());
                bound_buf = buf_ptr;
            }
            encoder.draw_primitives_instanced(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                u64::from(draw.instances),
            );
        }
        encoder.end_encoding();
        Ok(())
    }
    pub fn draw_trace_union_paint(
        &self,
        pipeline: &TraceUnionPipeline,
        scratch: &TraceScratch,
        rect: Rect,
        has_priority: bool,
        draws: &[TraceBatchDraw<'_, Buffer>],
    ) -> anyhow::Result<()> {
        let rect = match self.clip_override.get() {
            Some(limit) => match rect.intersect(limit) {
                Some(clipped) => clipped,
                None => return Ok(()),
            },
            None => rect,
        };
        ensure!(
            rect.right > rect.left && rect.bottom > rect.top && rect.left >= 0 && rect.top >= 0,
            "GPU_SCISSOR_INVALID"
        );
        self.finish();
        let pass = RenderPassDescriptor::new();
        let color = pass
            .color_attachments()
            .object_at(0)
            .context("GPU_COLOR_DESCRIPTOR")?;
        color.set_texture(Some(&scratch.paint));
        color.set_load_action(MTLLoadAction::Clear);
        color.set_clear_color(MTLClearColor::new(0.0, 0.0, 0.0, 0.0));
        color.set_store_action(MTLStoreAction::Store);
        let mask = pass
            .stencil_attachment()
            .context("GPU_STENCIL_DESCRIPTOR")?;
        mask.set_texture(Some(&scratch.stencil));
        mask.set_clear_stencil(0);
        mask.set_load_action(MTLLoadAction::Clear);
        mask.set_store_action(MTLStoreAction::DontCare);
        let encoder = self.command_buffer.new_render_command_encoder(pass);
        encoder.set_render_pipeline_state(&pipeline.paint);
        encoder.set_cull_mode(MTLCullMode::None);
        encoder.set_scissor_rect(MTLScissorRect {
            x: rect.left as u64,
            y: rect.top as u64,
            width: (rect.right - rect.left) as u64,
            height: (rect.bottom - rect.top) as u64,
        });
        let material = MaterialUniforms::identity();
        let mut uniforms = [0u8; 128 + size_of::<MaterialUniforms>()];
        uniforms[128..].copy_from_slice(bytemuck::bytes_of(&material));
        let passes: &[TracePaintPass] = if has_priority {
            &TracePaintPass::ALL
        } else {
            &TracePaintPass::BASE
        };
        let mut bound_buf: usize = 0;
        for &stage in passes {
            let (_, _, reference, _, _, flags) = stage.state();
            encoder.set_depth_stencil_state(&pipeline.paint_states[&stage]);
            encoder.set_stencil_reference_value(reference);
            for draw in draws {
                let packed = draw.with_batch_flags(flags);
                uniforms[..128].copy_from_slice(&packed);
                encoder.set_vertex_bytes(0, uniforms.len() as u64, uniforms.as_ptr().cast());
                encoder.set_fragment_bytes(0, uniforms.len() as u64, uniforms.as_ptr().cast());
                let buf_ptr = draw.vertices.raw.as_ptr() as usize;
                if bound_buf != buf_ptr {
                    encoder.set_vertex_buffer(1, Some(&draw.vertices.raw), 0);
                    let sizes = [draw.vertices.size as u32];
                    encoder.set_vertex_bytes(2, 4, sizes.as_ptr().cast());
                    bound_buf = buf_ptr;
                }
                encoder.draw_primitives_instanced(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                    u64::from(draw.instances),
                );
            }
        }
        encoder.end_encoding();
        Ok(())
    }
    pub fn draw_trace_union_composite(
        &self,
        pipeline: &TraceUnionPipeline,
        scratch: &TraceScratch,
        uniforms: &TraceCompositeUniforms,
        brightness: f32,
        pattern_mask: [u32; 16],
        rect: Rect,
    ) -> anyhow::Result<()> {
        let rect = match self.clip_override.get() {
            Some(limit) => match rect.intersect(limit) {
                Some(clipped) => clipped,
                None => return Ok(()),
            },
            None => rect,
        };
        ensure!(
            rect.right > rect.left && rect.bottom > rect.top && rect.left >= 0 && rect.top >= 0,
            "GPU_SCISSOR_INVALID"
        );
        self.ensure_encoder()?;
        let encoder = self.encoder.borrow();
        let encoder = encoder.as_ref().context("GPU_ENCODER_MISSING")?;
        encoder.set_render_pipeline_state(&pipeline.composite);
        encoder.set_depth_stencil_state(&pipeline.composite_stencil);
        encoder.set_stencil_reference_value(0);
        encoder.set_cull_mode(MTLCullMode::None);
        encoder.set_scissor_rect(MTLScissorRect {
            x: rect.left as u64,
            y: rect.top as u64,
            width: (rect.right - rect.left) as u64,
            height: (rect.bottom - rect.top) as u64,
        });
        let material = MaterialUniforms {
            inherited: [self.effective_opacity(), brightness, 0.0, 0.0],
            pattern_mask,
        };
        let mut bytes = [0u8; size_of::<TraceCompositeUniforms>() + size_of::<MaterialUniforms>()];
        bytes[..size_of::<TraceCompositeUniforms>()].copy_from_slice(bytemuck::bytes_of(uniforms));
        bytes[size_of::<TraceCompositeUniforms>()..].copy_from_slice(bytemuck::bytes_of(&material));
        encoder.set_vertex_bytes(0, bytes.len() as u64, bytes.as_ptr().cast());
        encoder.set_fragment_bytes(0, bytes.len() as u64, bytes.as_ptr().cast());
        encoder.set_fragment_texture(0, Some(&scratch.coverage));
        encoder.set_fragment_texture(1, Some(&scratch.paint));
        encoder.draw_primitives(MTLPrimitiveType::TriangleStrip, 0, 4);
        self.encoder_state.set(EncoderState::default());
        Ok(())
    }
    pub fn board_blit_pipeline(&self) -> anyhow::Result<BoardBlitPipeline> {
        let lib = self.compile_library(Shader::BoardBlit)?;
        let vs = lib
            .get_function("vertex_main", None)
            .map_err(|e| anyhow::anyhow!(e))?;
        let fs = lib
            .get_function("fragment_main", None)
            .map_err(|e| anyhow::anyhow!(e))?;
        let desc = RenderPipelineDescriptor::new();
        desc.set_vertex_function(Some(&vs));
        desc.set_fragment_function(Some(&fs));
        desc.set_stencil_attachment_pixel_format(MTLPixelFormat::Stencil8);
        desc.set_raster_sample_count(self.color.sample_count());
        let color = desc
            .color_attachments()
            .object_at(0)
            .context("GPU_COLOR_DESCRIPTOR")?;
        color.set_pixel_format(self.format);
        color.set_write_mask(MTLColorWriteMask::All);
        color.set_blending_enabled(true);
        color.set_source_rgb_blend_factor(MTLBlendFactor::One);
        color.set_destination_rgb_blend_factor(MTLBlendFactor::OneMinusSourceAlpha);
        color.set_source_alpha_blend_factor(MTLBlendFactor::One);
        color.set_destination_alpha_blend_factor(MTLBlendFactor::OneMinusSourceAlpha);
        let pipeline = self
            .raw
            .new_render_pipeline_state(&desc)
            .map_err(|e| anyhow::anyhow!(e))?;

        let ignore = StencilDescriptor::new();
        ignore.set_read_mask(0);
        ignore.set_write_mask(0);
        ignore.set_stencil_compare_function(MTLCompareFunction::Always);
        ignore.set_stencil_failure_operation(MTLStencilOperation::Keep);
        ignore.set_depth_failure_operation(MTLStencilOperation::Keep);
        ignore.set_depth_stencil_pass_operation(MTLStencilOperation::Keep);
        let depth = DepthStencilDescriptor::new();
        depth.set_depth_compare_function(MTLCompareFunction::Always);
        depth.set_depth_write_enabled(false);
        depth.set_front_face_stencil(Some(&ignore));
        depth.set_back_face_stencil(Some(&ignore));
        let stencil = self.raw.new_depth_stencil_state(&depth);

        let sampler_desc = SamplerDescriptor::new();
        sampler_desc.set_min_filter(MTLSamplerMinMagFilter::Linear);
        sampler_desc.set_mag_filter(MTLSamplerMinMagFilter::Linear);
        sampler_desc.set_address_mode_s(MTLSamplerAddressMode::ClampToEdge);
        sampler_desc.set_address_mode_t(MTLSamplerAddressMode::ClampToEdge);
        let sampler = self.raw.new_sampler(&sampler_desc);
        Ok(BoardBlitPipeline {
            pipeline,
            stencil,
            sampler,
        })
    }
    pub fn board_surface_matches(&self, surface: &BoardSurface, size: [u32; 2]) -> bool {
        surface.size == size && surface.format == self.format
    }
    pub fn create_board_surface(&self, size: [u32; 2]) -> anyhow::Result<BoardSurface> {
        ensure!(
            size[0] > 0 && size[1] > 0 && size[0] <= 16384 && size[1] <= 16384,
            "GPU_BOARD_SURFACE_SIZE"
        );
        ensure!(
            u64::from(size[0]) * u64::from(size[1]) * 5 <= 256 * 1024 * 1024,
            "GPU_BOARD_SURFACE_BUDGET"
        );
        let color_desc = TextureDescriptor::new();
        color_desc.set_width(u64::from(size[0]));
        color_desc.set_height(u64::from(size[1]));
        color_desc.set_pixel_format(self.format);
        color_desc.set_storage_mode(MTLStorageMode::Private);
        color_desc.set_usage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        color_desc.set_sample_count(1);
        let texture = self.raw.new_texture(&color_desc);

        let stencil_desc = TextureDescriptor::new();
        stencil_desc.set_width(u64::from(size[0]));
        stencil_desc.set_height(u64::from(size[1]));
        stencil_desc.set_pixel_format(MTLPixelFormat::Stencil8);
        stencil_desc.set_storage_mode(MTLStorageMode::Private);
        stencil_desc.set_usage(MTLTextureUsage::RenderTarget);
        stencil_desc.set_sample_count(1);
        let stencil = self.raw.new_texture(&stencil_desc);
        Ok(BoardSurface {
            size,
            format: self.format,
            texture,
            stencil,
        })
    }
    pub fn clear_surface(&self, surface: &BoardSurface) -> anyhow::Result<()> {
        self.finish();
        let pass = RenderPassDescriptor::new();
        let color = pass
            .color_attachments()
            .object_at(0)
            .context("GPU_COLOR_DESCRIPTOR")?;
        color.set_texture(Some(&surface.texture));
        color.set_load_action(MTLLoadAction::Clear);
        color.set_clear_color(MTLClearColor::new(0.0, 0.0, 0.0, 0.0));
        color.set_store_action(MTLStoreAction::Store);
        self.command_buffer
            .new_render_command_encoder(pass)
            .end_encoding();
        Ok(())
    }
    pub fn copy_surface_region(
        &self,
        src: &BoardSurface,
        src_origin: [u32; 2],
        dst: &BoardSurface,
        dst_origin: [u32; 2],
        size: [u32; 2],
    ) -> anyhow::Result<()> {
        if size[0] == 0 || size[1] == 0 {
            return Ok(());
        }
        ensure!(
            src_origin[0] + size[0] <= src.size[0]
                && src_origin[1] + size[1] <= src.size[1]
                && dst_origin[0] + size[0] <= dst.size[0]
                && dst_origin[1] + size[1] <= dst.size[1],
            "GPU_SURFACE_COPY_BOUNDS"
        );
        self.finish();
        let blit = self.command_buffer.new_blit_command_encoder();
        blit.copy_from_texture(
            &src.texture,
            0,
            0,
            MTLOrigin {
                x: u64::from(src_origin[0]),
                y: u64::from(src_origin[1]),
                z: 0,
            },
            MTLSize {
                width: u64::from(size[0]),
                height: u64::from(size[1]),
                depth: 1,
            },
            &dst.texture,
            0,
            0,
            MTLOrigin {
                x: u64::from(dst_origin[0]),
                y: u64::from(dst_origin[1]),
                z: 0,
            },
        );
        blit.end_encoding();
        Ok(())
    }
    pub fn with_offscreen<R>(
        &self,
        surface: &BoardSurface,
        clear: bool,
        f: impl FnOnce() -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        struct Guard<'b, 'a> {
            device: &'b Device<'a>,
            previous_offscreen: Option<OffscreenTarget>,
            previous_opacity: Option<f32>,
        }
        impl Drop for Guard<'_, '_> {
            fn drop(&mut self) {
                self.device.finish();
                *self.device.offscreen.borrow_mut() = self.previous_offscreen.take();
                self.device.override_opacity.set(self.previous_opacity);
            }
        }
        self.finish();
        let previous_offscreen = self.offscreen.borrow_mut().replace(OffscreenTarget {
            color: surface.texture.to_owned(),
            stencil: surface.stencil.to_owned(),
            clear,
        });
        let previous_opacity = self.override_opacity.replace(Some(1.0));
        let _guard = Guard {
            device: self,
            previous_offscreen,
            previous_opacity,
        };
        f()
    }
    pub fn draw_board_blit(
        &self,
        pipeline: &BoardBlitPipeline,
        base: &BoardSurface,
        overview: Option<&BoardSurface>,
        uniforms: &BoardBlitUniforms,
        rect: Rect,
    ) -> anyhow::Result<()> {
        let rect = match self.clip_override.get() {
            Some(limit) => match rect.intersect(limit) {
                Some(clipped) => clipped,
                None => return Ok(()),
            },
            None => rect,
        };
        ensure!(
            rect.right > rect.left && rect.bottom > rect.top && rect.left >= 0 && rect.top >= 0,
            "GPU_SCISSOR_INVALID"
        );
        self.ensure_encoder()?;
        let encoder = self.encoder.borrow();
        let encoder = encoder.as_ref().context("GPU_ENCODER_MISSING")?;
        encoder.set_render_pipeline_state(&pipeline.pipeline);
        encoder.set_depth_stencil_state(&pipeline.stencil);
        encoder.set_stencil_reference_value(0);
        encoder.set_cull_mode(MTLCullMode::None);
        encoder.set_scissor_rect(MTLScissorRect {
            x: rect.left as u64,
            y: rect.top as u64,
            width: (rect.right - rect.left) as u64,
            height: (rect.bottom - rect.top) as u64,
        });
        let material = MaterialUniforms {
            inherited: [self.effective_opacity(), 1.0, 0.0, 0.0],
            pattern_mask: [0xffff; 16],
        };
        let mut bytes = [0u8; size_of::<BoardBlitUniforms>() + size_of::<MaterialUniforms>()];
        bytes[..size_of::<BoardBlitUniforms>()].copy_from_slice(bytemuck::bytes_of(uniforms));
        bytes[size_of::<BoardBlitUniforms>()..].copy_from_slice(bytemuck::bytes_of(&material));
        encoder.set_vertex_bytes(0, bytes.len() as u64, bytes.as_ptr().cast());
        encoder.set_fragment_bytes(0, bytes.len() as u64, bytes.as_ptr().cast());
        encoder.set_fragment_texture(0, Some(&base.texture));
        encoder.set_fragment_texture(1, Some(&overview.unwrap_or(base).texture));
        encoder.set_fragment_sampler_state(0, Some(&pipeline.sampler));
        encoder.draw_primitives(MTLPrimitiveType::TriangleStrip, 0, 4);
        self.encoder_state.set(EncoderState::default());
        Ok(())
    }
    pub fn draw(&self, pipeline: &Pipeline, draw: Draw<'_>) -> anyhow::Result<()> {
        let Rect {
            left,
            top,
            right,
            bottom,
        } = match self.clip_override.get() {
            Some(limit) => match draw.rect.intersect(limit) {
                Some(clipped) => clipped,
                None => return Ok(()),
            },
            None => draw.rect,
        };
        ensure!(
            right > left && bottom > top && left >= 0 && top >= 0,
            "GPU_SCISSOR_INVALID"
        );
        self.ensure_encoder()?;
        let encoder = self.encoder.borrow();
        let encoder = encoder.as_ref().context("GPU_ENCODER_MISSING")?;
        let mut state = self.encoder_state.get();
        let color_slot = usize::from(draw.stencil.color());
        let pso = if draw.indices.is_some() {
            &pipeline.triangles[color_slot]
        } else {
            &pipeline.strip[color_slot]
        };
        let pso_ptr = pso.as_ptr() as usize;
        if state.pipeline_ptr != pso_ptr {
            encoder.set_render_pipeline_state(pso);
            state.pipeline_ptr = pso_ptr;
        }
        let active = self.active.get();
        let dss = &pipeline.states[stencil_mode_index(draw.stencil)][usize::from(active)];
        let dss_ptr = dss.as_ptr() as usize;
        if state.depth_stencil_ptr != dss_ptr {
            encoder.set_depth_stencil_state(dss);
            state.depth_stencil_ptr = dss_ptr;
        }
        let stencil_ref = draw.stencil.state(active).2;
        if state.stencil_ref != Some(stencil_ref) {
            encoder.set_stencil_reference_value(stencil_ref);
            state.stencil_ref = Some(stencil_ref);
        }
        if !state.cull_set {
            encoder.set_cull_mode(MTLCullMode::None);
            state.cull_set = true;
        }
        let scissor = [
            left as u64,
            top as u64,
            (right - left) as u64,
            (bottom - top) as u64,
        ];
        if state.scissor != Some(scissor) {
            encoder.set_scissor_rect(MTLScissorRect {
                x: scissor[0],
                y: scissor[1],
                width: scissor[2],
                height: scissor[3],
            });
            state.scissor = Some(scissor);
        }
        let material = draw.material_uniforms(self.effective_opacity());
        let mat_bytes = bytemuck::bytes_of(&material);
        let total_len = draw.uniforms.len() + mat_bytes.len();
        const STACK_UNIFORM_CAP: usize = 256;
        if total_len <= STACK_UNIFORM_CAP {
            let mut stack = [0u8; STACK_UNIFORM_CAP];
            stack[..draw.uniforms.len()].copy_from_slice(draw.uniforms);
            stack[draw.uniforms.len()..total_len].copy_from_slice(mat_bytes);
            encoder.set_vertex_bytes(0, total_len as u64, stack.as_ptr().cast());
            encoder.set_fragment_bytes(0, total_len as u64, stack.as_ptr().cast());
        } else {
            let mut uniforms = Vec::with_capacity(total_len);
            uniforms.extend_from_slice(draw.uniforms);
            uniforms.extend_from_slice(mat_bytes);
            encoder.set_vertex_bytes(0, total_len as u64, uniforms.as_ptr().cast());
            encoder.set_fragment_bytes(0, total_len as u64, uniforms.as_ptr().cast());
        }
        let vbuf_ptr = draw.vertices.raw.as_ptr() as usize;
        if state.vertex_buf_ptr != vbuf_ptr {
            encoder.set_vertex_buffer(1, Some(&draw.vertices.raw), 0);
            state.vertex_buf_ptr = vbuf_ptr;
        }
        let vsize = draw.vertices.size as u32;
        if state.vertex_size != Some(vsize) {
            encoder.set_vertex_bytes(2, 4, (&vsize as *const u32).cast());
            state.vertex_size = Some(vsize);
        }
        if let Some(atlas) = draw.atlas {
            let tex_ptr = atlas.texture.as_ptr() as usize;
            if state.atlas_tex_ptr != tex_ptr {
                encoder.set_fragment_texture(0, Some(&atlas.texture));
                encoder.set_fragment_sampler_state(0, Some(&atlas.sampler));
                state.atlas_tex_ptr = tex_ptr;
            }
        }
        self.encoder_state.set(state);
        if let Some(indices) = draw.indices {
            encoder.draw_indexed_primitives(
                MTLPrimitiveType::Triangle,
                draw.count as u64,
                MTLIndexType::UInt32,
                &indices.raw,
                draw.start as u64 * 4,
            );
        } else {
            encoder.draw_primitives_instanced(
                MTLPrimitiveType::TriangleStrip,
                draw.start as u64,
                draw.count as u64,
                draw.instances as u64,
            );
        }
        Ok(())
    }
}

impl Drop for Device<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/backend/metal/pixels.rs"]
mod tests;
