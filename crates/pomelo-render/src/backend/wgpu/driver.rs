//! wgpu command encoding on GPUI's device; uploads use staging copies without a queue.
mod solid;
use super::super::Shader;
use super::super::common::Rect;
use super::super::common::driver::{
    BoardBlitUniforms, Draw, MaterialUniforms, StencilDirtyGrid, StencilMode, StencilScope,
    TraceBatchDraw, TraceCompositeUniforms, TracePaintPass,
};
use super::super::wgsl as shaders;
use anyhow::{Context as _, ensure};
use gpui_wgpu::wgpu::*;
pub(crate) use solid::SolidDriver;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};
pub(crate) struct Buffer {
    raw: gpui_wgpu::wgpu::Buffer,
    size: usize,
}
pub(crate) struct Atlas {
    view: TextureView,
    sampler: Sampler,
}
pub(crate) struct Pipeline {
    layout: BindGroupLayout,
    variants: BTreeMap<(StencilMode, bool, bool), RenderPipeline>,
}
pub(crate) struct TraceScratch {
    pub(crate) size: [u32; 2],
    coverage_view: TextureView,
    paint_view: TextureView,
    stencil_view: TextureView,
}
pub(crate) struct TraceUnionPipeline {
    trace_layout: BindGroupLayout,
    coverage: RenderPipeline,
    paint: BTreeMap<TracePaintPass, RenderPipeline>,
    composite_layout: BindGroupLayout,
    composite: RenderPipeline,
}
pub(crate) struct BoardSurface {
    pub(crate) size: [u32; 2],
    format: TextureFormat,
    texture: Texture,
    view: TextureView,
    stencil_view: TextureView,
}
pub(crate) struct BoardBlitPipeline {
    layout: BindGroupLayout,
    pipeline: RenderPipeline,
    sampler: Sampler,
}
struct OffscreenTarget {
    color: TextureView,
    stencil: TextureView,
    clear: bool,
    stencil_initialized: bool,
}
pub(crate) struct Device<'a> {
    raw: &'a gpui_wgpu::wgpu::Device,
    encoder: RefCell<&'a mut CommandEncoder>,
    color: &'a TextureView,
    format: TextureFormat,
    sample_count: u32,
    size: [u32; 2],
    opacity: f32,
    stencil: RefCell<Option<TextureView>>,
    initialized: Cell<bool>,
    active: Cell<bool>,
    offscreen: RefCell<Option<OffscreenTarget>>,
    override_opacity: Cell<Option<f32>>,
    clip_override: Cell<Option<Rect>>,
    stencil_dirty: Cell<StencilDirtyGrid>,
}
impl<'a> Device<'a> {
    pub fn new(context: &'a mut gpui::WgpuPaintContext<'_>) -> Self {
        Self {
            raw: context.device,
            encoder: RefCell::new(context.encoder),
            color: context.color_target,
            format: context.color_format,
            sample_count: context.target.sample_count,
            size: context.target.size,
            opacity: context.target.opacity,
            stencil: RefCell::new(None),
            initialized: Cell::new(false),
            active: Cell::new(false),
            offscreen: RefCell::new(None),
            override_opacity: Cell::new(None),
            clip_override: Cell::new(None),
            stencil_dirty: Cell::new(StencilDirtyGrid::clean()),
        }
    }
    pub fn supports_board_cache(&self) -> bool {
        self.sample_count == 1
    }
    pub fn target_size(&self) -> [u32; 2] {
        self.size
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
        let mut grid = self.stencil_dirty.get();
        let dirty = grid.check_and_mark(rect, viewport);
        self.stencil_dirty.set(grid);
        dirty
    }
    fn uniform_buffer(&self, label: &str, bytes: &[u8]) -> anyhow::Result<gpui_wgpu::wgpu::Buffer> {
        let buffer = self.raw.create_buffer(&BufferDescriptor {
            label: Some(label),
            size: bytes.len() as u64,
            usage: BufferUsages::UNIFORM,
            mapped_at_creation: true,
        });
        buffer
            .slice(..)
            .get_mapped_range_mut()?
            .copy_from_slice(bytes);
        buffer.unmap();
        Ok(buffer)
    }
    /// Maximum geometry allocation that can also be bound for drawing.
    pub fn buffer_limit(&self, indices: bool) -> usize {
        let limits = self.raw.limits();
        let limit = if indices {
            limits.max_buffer_size
        } else {
            limits
                .max_buffer_size
                .min(limits.max_storage_buffer_binding_size)
        };
        usize::try_from(limit).unwrap_or(usize::MAX)
    }
    pub fn buffer_empty(&self, size: usize, indices: bool) -> anyhow::Result<Buffer> {
        ensure!(
            size > 0 && size <= self.buffer_limit(indices),
            "GPU_BUFFER_SIZE: requested {size} bytes, limit {} bytes (indices={indices})",
            self.buffer_limit(indices)
        );
        let raw = self.raw.create_buffer(&BufferDescriptor {
            label: Some("PCB geometry"),
            size: size as u64,
            usage: BufferUsages::COPY_DST
                | if indices {
                    BufferUsages::INDEX
                } else {
                    BufferUsages::STORAGE
                },
            mapped_at_creation: false,
        });
        Ok(Buffer { raw, size })
    }
    pub fn structured_buffer(&self, data: &[u8], _: usize) -> anyhow::Result<Buffer> {
        self.buffer(data, false)
    }
    pub fn buffer(&self, data: &[u8], indices: bool) -> anyhow::Result<Buffer> {
        ensure!(!data.is_empty(), "GPU_BUFFER_EMPTY");
        ensure!(
            data.len() <= self.buffer_limit(indices),
            "GPU_BUFFER_SIZE: requested {} bytes, limit {} bytes (indices={indices})",
            data.len(),
            self.buffer_limit(indices)
        );
        let raw = self.raw.create_buffer(&BufferDescriptor {
            label: Some("PCB immutable geometry"),
            size: data.len() as u64,
            usage: if indices {
                BufferUsages::INDEX
            } else {
                BufferUsages::STORAGE
            },
            mapped_at_creation: true,
        });
        raw.slice(..).get_mapped_range_mut()?.copy_from_slice(data);
        raw.unmap();
        Ok(Buffer {
            raw,
            size: data.len(),
        })
    }
    pub fn write_buffer(&self, buffer: &Buffer, offset: usize, data: &[u8]) -> anyhow::Result<()> {
        ensure!(
            offset
                .checked_add(data.len())
                .is_some_and(|end| end <= buffer.size)
                && offset.is_multiple_of(4)
                && data.len().is_multiple_of(4),
            "GPU_UPLOAD_RANGE"
        );
        let staging = self.raw.create_buffer(&BufferDescriptor {
            label: Some("PCB upload staging"),
            size: data.len() as u64,
            usage: BufferUsages::COPY_SRC,
            mapped_at_creation: true,
        });
        staging
            .slice(..)
            .get_mapped_range_mut()?
            .copy_from_slice(data);
        staging.unmap();
        self.encoder.borrow_mut().copy_buffer_to_buffer(
            &staging,
            0,
            &buffer.raw,
            offset as u64,
            data.len() as u64,
        );
        Ok(())
    }
    pub fn atlas(&self, width: u32, height: u32, data: &[u8]) -> anyhow::Result<Atlas> {
        ensure!(
            width > 0 && height > 0 && data.len() == width as usize * height as usize * 4,
            "GPU_ATLAS_SIZE"
        );
        let size = Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = self.raw.create_texture(&TextureDescriptor {
            label: Some("PCB MSDF atlas"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let stride = (width as usize * 4).div_ceil(256) * 256;
        let mut padded = vec![0; stride * height as usize];
        for (dst, src) in padded
            .chunks_exact_mut(stride)
            .zip(data.chunks_exact(width as usize * 4))
        {
            dst[..src.len()].copy_from_slice(src);
        }
        let staging = self.raw.create_buffer(&BufferDescriptor {
            label: Some("PCB atlas staging"),
            size: padded.len() as u64,
            usage: BufferUsages::COPY_SRC,
            mapped_at_creation: true,
        });
        staging
            .slice(..)
            .get_mapped_range_mut()?
            .copy_from_slice(&padded);
        staging.unmap();
        self.encoder.borrow_mut().copy_buffer_to_texture(
            TexelCopyBufferInfo {
                buffer: &staging,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride as u32),
                    rows_per_image: Some(height),
                },
            },
            TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: Origin3d::ZERO,
                aspect: TextureAspect::All,
            },
            size,
        );
        let view = texture.create_view(&TextureViewDescriptor::default());
        let sampler = self.raw.create_sampler(&SamplerDescriptor {
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            ..Default::default()
        });
        Ok(Atlas { view, sampler })
    }
    pub fn pipeline(&self, shader: Shader) -> anyhow::Result<Pipeline> {
        let module = self.raw.create_shader_module(ShaderModuleDescriptor {
            label: Some("PCB native shader"),
            source: ShaderSource::Wgsl(shaders::source(shader).into()),
        });
        let mut entries = vec![
            BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::VERTEX_FRAGMENT,
                ty: BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            BindGroupLayoutEntry {
                binding: 1,
                visibility: ShaderStages::VERTEX,
                ty: BindingType::Buffer {
                    ty: BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ];
        if shader == Shader::Label {
            entries.extend([
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: true },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                    count: None,
                },
            ]);
        }
        let layout = self
            .raw
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some("PCB bindings"),
                entries: &entries,
            });
        let pipeline_layout = self.raw.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("PCB pipeline layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let mut variants = BTreeMap::new();
        for mode in [
            StencilMode::Inherited,
            StencilMode::Clear,
            StencilMode::Exterior,
            StencilMode::Holes,
            StencilMode::Toggle,
            StencilMode::ApplyOuter,
            StencilMode::ApplyHole,
            StencilMode::ClearScratch,
            StencilMode::Shade,
        ] {
            for inherited in [false, true] {
                for indexed in [false, true] {
                    if shader != Shader::Copper && (mode != StencilMode::Inherited || indexed) {
                        continue;
                    }
                    let (read, write, _, equal, invert, zero) = mode.state(inherited);
                    let face = StencilFaceState {
                        compare: if equal {
                            CompareFunction::Equal
                        } else {
                            CompareFunction::Always
                        },
                        fail_op: StencilOperation::Keep,
                        depth_fail_op: StencilOperation::Keep,
                        pass_op: if invert {
                            StencilOperation::Invert
                        } else if zero {
                            StencilOperation::Zero
                        } else if write != 0 {
                            StencilOperation::Replace
                        } else {
                            StencilOperation::Keep
                        },
                    };
                    let pipeline = self.raw.create_render_pipeline(&RenderPipelineDescriptor {
                        label: Some("PCB pipeline"),
                        layout: Some(&pipeline_layout),
                        vertex: VertexState {
                            module: &module,
                            entry_point: Some(if shader == Shader::Copper && !indexed {
                                "clear_main"
                            } else {
                                "vertex_main"
                            }),
                            compilation_options: Default::default(),
                            buffers: &[],
                        },
                        fragment: Some(FragmentState {
                            module: &module,
                            entry_point: Some("fragment_main"),
                            compilation_options: Default::default(),
                            targets: &[Some(ColorTargetState {
                                format: self.format,
                                blend: Some(BlendState::ALPHA_BLENDING),
                                write_mask: if mode.color() {
                                    ColorWrites::ALL
                                } else {
                                    ColorWrites::empty()
                                },
                            })],
                        }),
                        primitive: PrimitiveState {
                            topology: if indexed {
                                PrimitiveTopology::TriangleList
                            } else {
                                PrimitiveTopology::TriangleStrip
                            },
                            cull_mode: None,
                            ..Default::default()
                        },
                        depth_stencil: Some(DepthStencilState {
                            format: TextureFormat::Depth24PlusStencil8,
                            depth_write_enabled: Some(false),
                            depth_compare: Some(CompareFunction::Always),
                            stencil: StencilState {
                                front: face,
                                back: face,
                                read_mask: read,
                                write_mask: write,
                            },
                            bias: Default::default(),
                        }),
                        multisample: MultisampleState {
                            count: self.sample_count,
                            ..Default::default()
                        },
                        multiview_mask: None,
                        cache: None,
                    });
                    variants.insert((mode, inherited, indexed), pipeline);
                }
            }
        }
        Ok(Pipeline { layout, variants })
    }
    fn ensure_stencil(&self) {
        if self.stencil.borrow().is_some() {
            return;
        }
        let texture = self.raw.create_texture(&TextureDescriptor {
            label: Some("PCB private stencil"),
            size: Extent3d {
                width: self.size[0],
                height: self.size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: self.sample_count,
            dimension: TextureDimension::D2,
            format: TextureFormat::Depth24PlusStencil8,
            usage: TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        *self.stencil.borrow_mut() = Some(texture.create_view(&Default::default()));
    }
    pub fn stencil_scope(&self, _: [f32; 2]) -> anyhow::Result<StencilScope<'_>> {
        self.ensure_stencil();
        let previous = self.active.replace(true);
        Ok(StencilScope {
            active: &self.active,
            previous,
        })
    }
    pub fn trace_union_pipeline(&self) -> anyhow::Result<TraceUnionPipeline> {
        let trace_layout = self
            .raw
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some("PCB trace union bindings"),
                entries: &[
                    BindGroupLayoutEntry {
                        binding: 0,
                        visibility: ShaderStages::VERTEX_FRAGMENT,
                        ty: BindingType::Buffer {
                            ty: BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 1,
                        visibility: ShaderStages::VERTEX,
                        ty: BindingType::Buffer {
                            ty: BufferBindingType::Storage { read_only: true },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });
        let trace_pl = self.raw.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("PCB trace union layout"),
            bind_group_layouts: &[Some(&trace_layout)],
            immediate_size: 0,
        });
        let cov_mod = self.raw.create_shader_module(ShaderModuleDescriptor {
            label: Some("PCB trace coverage"),
            source: ShaderSource::Wgsl(shaders::source(Shader::TraceCoverage).into()),
        });
        let max_comp = BlendComponent {
            src_factor: BlendFactor::One,
            dst_factor: BlendFactor::One,
            operation: BlendOperation::Max,
        };
        let coverage = self.raw.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("PCB trace coverage pipeline"),
            layout: Some(&trace_pl),
            vertex: VertexState {
                module: &cov_mod,
                entry_point: Some("vertex_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(FragmentState {
                module: &cov_mod,
                entry_point: Some("fragment_main"),
                compilation_options: Default::default(),
                targets: &[Some(ColorTargetState {
                    format: TextureFormat::R8Unorm,
                    blend: Some(BlendState {
                        color: max_comp,
                        alpha: max_comp,
                    }),
                    write_mask: ColorWrites::RED,
                })],
            }),
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleStrip,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let paint_mod = self.raw.create_shader_module(ShaderModuleDescriptor {
            label: Some("PCB trace paint"),
            source: ShaderSource::Wgsl(shaders::source(Shader::TracePaint).into()),
        });
        let mut paint = BTreeMap::new();
        for stage in TracePaintPass::ALL {
            let (read, write, _, equal, replace, _) = stage.state();
            let face = StencilFaceState {
                compare: if equal {
                    CompareFunction::Equal
                } else {
                    CompareFunction::Always
                },
                fail_op: StencilOperation::Keep,
                depth_fail_op: StencilOperation::Keep,
                pass_op: if replace {
                    StencilOperation::Replace
                } else {
                    StencilOperation::Keep
                },
            };
            let pipeline = self.raw.create_render_pipeline(&RenderPipelineDescriptor {
                label: Some("PCB trace paint pipeline"),
                layout: Some(&trace_pl),
                vertex: VertexState {
                    module: &paint_mod,
                    entry_point: Some("vertex_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(FragmentState {
                    module: &paint_mod,
                    entry_point: Some("fragment_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(ColorTargetState {
                        format: TextureFormat::Rgba8Unorm,
                        blend: None,
                        write_mask: ColorWrites::ALL,
                    })],
                }),
                primitive: PrimitiveState {
                    topology: PrimitiveTopology::TriangleStrip,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: Some(DepthStencilState {
                    format: TextureFormat::Depth24PlusStencil8,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(CompareFunction::Always),
                    stencil: StencilState {
                        front: face,
                        back: face,
                        read_mask: read,
                        write_mask: write,
                    },
                    bias: Default::default(),
                }),
                multisample: MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
            paint.insert(stage, pipeline);
        }

        let composite_layout = self
            .raw
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some("PCB trace composite bindings"),
                entries: &[
                    BindGroupLayoutEntry {
                        binding: 0,
                        visibility: ShaderStages::VERTEX_FRAGMENT,
                        ty: BindingType::Buffer {
                            ty: BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 2,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: false },
                            view_dimension: TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 4,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: false },
                            view_dimension: TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                ],
            });
        let comp_pl = self.raw.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("PCB trace composite layout"),
            bind_group_layouts: &[Some(&composite_layout)],
            immediate_size: 0,
        });
        let comp_mod = self.raw.create_shader_module(ShaderModuleDescriptor {
            label: Some("PCB trace composite"),
            source: ShaderSource::Wgsl(shaders::source(Shader::TraceComposite).into()),
        });
        let ignore_face = StencilFaceState::IGNORE;
        let composite = self.raw.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("PCB trace composite pipeline"),
            layout: Some(&comp_pl),
            vertex: VertexState {
                module: &comp_mod,
                entry_point: Some("vertex_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(FragmentState {
                module: &comp_mod,
                entry_point: Some("fragment_main"),
                compilation_options: Default::default(),
                targets: &[Some(ColorTargetState {
                    format: self.format,
                    blend: Some(BlendState::ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
            }),
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleStrip,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(DepthStencilState {
                format: TextureFormat::Depth24PlusStencil8,
                depth_write_enabled: Some(false),
                depth_compare: Some(CompareFunction::Always),
                stencil: StencilState {
                    front: ignore_face,
                    back: ignore_face,
                    read_mask: 0,
                    write_mask: 0,
                },
                bias: Default::default(),
            }),
            multisample: MultisampleState {
                count: self.sample_count,
                ..Default::default()
            },
            multiview_mask: None,
            cache: None,
        });
        Ok(TraceUnionPipeline {
            trace_layout,
            coverage,
            paint,
            composite_layout,
            composite,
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
            u64::from(size[0]) * u64::from(size[1]) * 9 <= 256 * 1024 * 1024,
            "GPU_TRACE_SCRATCH_BUDGET"
        );
        if slot.as_ref().is_some_and(|s| s.size == size) {
            return Ok(());
        }
        let extent = Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        };
        let make_view = |label, format, usage| {
            self.raw
                .create_texture(&TextureDescriptor {
                    label: Some(label),
                    size: extent,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                })
                .create_view(&Default::default())
        };
        let usage = TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING;
        *slot = Some(TraceScratch {
            size,
            coverage_view: make_view("PCB trace coverage", TextureFormat::R8Unorm, usage),
            paint_view: make_view("PCB trace paint", TextureFormat::Rgba8Unorm, usage),
            stencil_view: make_view(
                "PCB trace stencil",
                TextureFormat::Depth24PlusStencil8,
                TextureUsages::RENDER_ATTACHMENT,
            ),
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
            rect.left >= 0 && rect.top >= 0 && rect.right > rect.left && rect.bottom > rect.top,
            "GPU_SCISSOR_INVALID"
        );
        let material = MaterialUniforms::identity();
        let mut uniforms = [0u8; 128 + size_of::<MaterialUniforms>()];
        uniforms[128..].copy_from_slice(bytemuck::bytes_of(&material));
        let mut binds = Vec::with_capacity(draws.len());
        for draw in draws {
            uniforms[..128].copy_from_slice(&draw.uniforms);
            let ub = self.uniform_buffer("PCB trace cov uniforms", &uniforms)?;
            let bg = self.raw.create_bind_group(&BindGroupDescriptor {
                label: Some("PCB trace cov bindings"),
                layout: &pipeline.trace_layout,
                entries: &[
                    BindGroupEntry {
                        binding: 0,
                        resource: ub.as_entire_binding(),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: draw.vertices.raw.as_entire_binding(),
                    },
                ],
            });
            binds.push((bg, draw.instances));
        }
        let mut encoder = self.encoder.borrow_mut();
        let attachments = [Some(RenderPassColorAttachment {
            view: &scratch.coverage_view,
            resolve_target: None,
            depth_slice: None,
            ops: Operations {
                load: LoadOp::Clear(Color::TRANSPARENT),
                store: StoreOp::Store,
            },
        })];
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("PCB trace coverage"),
            color_attachments: &attachments,
            ..Default::default()
        });
        pass.set_pipeline(&pipeline.coverage);
        pass.set_scissor_rect(
            rect.left as u32,
            rect.top as u32,
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        );
        for (bg, instances) in &binds {
            pass.set_bind_group(0, bg, &[]);
            pass.draw(0..4, 0..*instances);
        }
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
            rect.left >= 0 && rect.top >= 0 && rect.right > rect.left && rect.bottom > rect.top,
            "GPU_SCISSOR_INVALID"
        );
        let material = MaterialUniforms::identity();
        let mut uniforms = [0u8; 128 + size_of::<MaterialUniforms>()];
        uniforms[128..].copy_from_slice(bytemuck::bytes_of(&material));
        let stages: &[TracePaintPass] = if has_priority {
            &TracePaintPass::ALL
        } else {
            &TracePaintPass::BASE
        };
        let mut staged = Vec::with_capacity(stages.len());
        for &stage in stages {
            let (_, _, reference, _, _, flags) = stage.state();
            let mut binds = Vec::with_capacity(draws.len());
            for draw in draws {
                uniforms[..128].copy_from_slice(&draw.with_batch_flags(flags));
                let ub = self.uniform_buffer("PCB trace paint uniforms", &uniforms)?;
                let bg = self.raw.create_bind_group(&BindGroupDescriptor {
                    label: Some("PCB trace paint bindings"),
                    layout: &pipeline.trace_layout,
                    entries: &[
                        BindGroupEntry {
                            binding: 0,
                            resource: ub.as_entire_binding(),
                        },
                        BindGroupEntry {
                            binding: 1,
                            resource: draw.vertices.raw.as_entire_binding(),
                        },
                    ],
                });
                binds.push((bg, draw.instances));
            }
            staged.push((stage, reference, binds));
        }
        let mut encoder = self.encoder.borrow_mut();
        let attachments = [Some(RenderPassColorAttachment {
            view: &scratch.paint_view,
            resolve_target: None,
            depth_slice: None,
            ops: Operations {
                load: LoadOp::Clear(Color::TRANSPARENT),
                store: StoreOp::Store,
            },
        })];
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("PCB trace paint"),
            color_attachments: &attachments,
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &scratch.stencil_view,
                depth_ops: None,
                stencil_ops: Some(Operations {
                    load: LoadOp::Clear(0),
                    store: StoreOp::Discard,
                }),
            }),
            ..Default::default()
        });
        pass.set_scissor_rect(
            rect.left as u32,
            rect.top as u32,
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        );
        for (stage, reference, binds) in &staged {
            pass.set_pipeline(&pipeline.paint[stage]);
            pass.set_stencil_reference(*reference);
            for (bg, instances) in binds {
                pass.set_bind_group(0, bg, &[]);
                pass.draw(0..4, 0..*instances);
            }
        }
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
            rect.left >= 0 && rect.top >= 0 && rect.right > rect.left && rect.bottom > rect.top,
            "GPU_SCISSOR_INVALID"
        );
        let material = MaterialUniforms {
            inherited: [self.effective_opacity(), brightness, 0.0, 0.0],
            pattern_mask,
        };
        let mut bytes = [0u8; size_of::<TraceCompositeUniforms>() + size_of::<MaterialUniforms>()];
        bytes[..size_of::<TraceCompositeUniforms>()].copy_from_slice(bytemuck::bytes_of(uniforms));
        bytes[size_of::<TraceCompositeUniforms>()..].copy_from_slice(bytemuck::bytes_of(&material));
        let ub = self.uniform_buffer("PCB trace composite uniforms", &bytes)?;
        let bg = self.raw.create_bind_group(&BindGroupDescriptor {
            label: Some("PCB trace composite bindings"),
            layout: &pipeline.composite_layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: ub.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::TextureView(&scratch.coverage_view),
                },
                BindGroupEntry {
                    binding: 4,
                    resource: BindingResource::TextureView(&scratch.paint_view),
                },
            ],
        });
        let mut offscreen = self.offscreen.borrow_mut();
        if let Some(target) = offscreen.as_mut() {
            let color_load = if target.clear {
                target.clear = false;
                LoadOp::Clear(Color::TRANSPARENT)
            } else {
                LoadOp::Load
            };
            let stencil_load = if target.stencil_initialized {
                LoadOp::Load
            } else {
                target.stencil_initialized = true;
                LoadOp::Clear(0)
            };
            let mut encoder = self.encoder.borrow_mut();
            let attachments = [Some(RenderPassColorAttachment {
                view: &target.color,
                resolve_target: None,
                depth_slice: None,
                ops: Operations {
                    load: color_load,
                    store: StoreOp::Store,
                },
            })];
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("PCB trace composite offscreen"),
                color_attachments: &attachments,
                depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                    view: &target.stencil,
                    depth_ops: None,
                    stencil_ops: Some(Operations {
                        load: stencil_load,
                        store: StoreOp::Store,
                    }),
                }),
                ..Default::default()
            });
            pass.set_pipeline(&pipeline.composite);
            pass.set_bind_group(0, &bg, &[]);
            pass.set_scissor_rect(
                rect.left as u32,
                rect.top as u32,
                (rect.right - rect.left) as u32,
                (rect.bottom - rect.top) as u32,
            );
            pass.draw(0..4, 0..1);
            return Ok(());
        }
        drop(offscreen);
        self.ensure_stencil();
        let stencil = self.stencil.borrow();
        let stencil = stencil.as_ref().context("GPU_STENCIL_MISSING")?;
        let mut encoder = self.encoder.borrow_mut();
        let attachments = [Some(RenderPassColorAttachment {
            view: self.color,
            resolve_target: None,
            depth_slice: None,
            ops: Operations {
                load: LoadOp::Load,
                store: StoreOp::Store,
            },
        })];
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("PCB trace composite"),
            color_attachments: &attachments,
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: stencil,
                depth_ops: None,
                stencil_ops: Some(Operations {
                    load: if self.initialized.replace(true) {
                        LoadOp::Load
                    } else {
                        LoadOp::Clear(0)
                    },
                    store: StoreOp::Store,
                }),
            }),
            ..Default::default()
        });
        pass.set_pipeline(&pipeline.composite);
        pass.set_bind_group(0, &bg, &[]);
        pass.set_scissor_rect(
            rect.left as u32,
            rect.top as u32,
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        );
        pass.draw(0..4, 0..1);
        Ok(())
    }
    pub fn board_blit_pipeline(&self) -> anyhow::Result<BoardBlitPipeline> {
        let layout = self
            .raw
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: Some("PCB board blit bindings"),
                entries: &[
                    BindGroupLayoutEntry {
                        binding: 0,
                        visibility: ShaderStages::VERTEX_FRAGMENT,
                        ty: BindingType::Buffer {
                            ty: BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 2,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 3,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Sampler(SamplerBindingType::Filtering),
                        count: None,
                    },
                    BindGroupLayoutEntry {
                        binding: 4,
                        visibility: ShaderStages::FRAGMENT,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: true },
                            view_dimension: TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                ],
            });
        let pl = self.raw.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("PCB board blit layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let module = self.raw.create_shader_module(ShaderModuleDescriptor {
            label: Some("PCB board blit"),
            source: ShaderSource::Wgsl(shaders::source(Shader::BoardBlit).into()),
        });
        let ignore_face = StencilFaceState::IGNORE;
        let pipeline = self.raw.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("PCB board blit pipeline"),
            layout: Some(&pl),
            vertex: VertexState {
                module: &module,
                entry_point: Some("vertex_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(FragmentState {
                module: &module,
                entry_point: Some("fragment_main"),
                compilation_options: Default::default(),
                targets: &[Some(ColorTargetState {
                    format: self.format,
                    blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
            }),
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleStrip,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(DepthStencilState {
                format: TextureFormat::Depth24PlusStencil8,
                depth_write_enabled: Some(false),
                depth_compare: Some(CompareFunction::Always),
                stencil: StencilState {
                    front: ignore_face,
                    back: ignore_face,
                    read_mask: 0,
                    write_mask: 0,
                },
                bias: Default::default(),
            }),
            multisample: MultisampleState {
                count: self.sample_count,
                ..Default::default()
            },
            multiview_mask: None,
            cache: None,
        });
        let sampler = self.raw.create_sampler(&SamplerDescriptor {
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            ..Default::default()
        });
        Ok(BoardBlitPipeline {
            layout,
            pipeline,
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
            u64::from(size[0]) * u64::from(size[1]) * 8 <= 256 * 1024 * 1024,
            "GPU_BOARD_SURFACE_BUDGET"
        );
        let extent = Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        };
        let texture = self.raw.create_texture(&TextureDescriptor {
            label: Some("PCB board cache"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: self.format,
            usage: TextureUsages::RENDER_ATTACHMENT
                | TextureUsages::TEXTURE_BINDING
                | TextureUsages::COPY_SRC
                | TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let stencil_view = self
            .raw
            .create_texture(&TextureDescriptor {
                label: Some("PCB board cache stencil"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: TextureFormat::Depth24PlusStencil8,
                usage: TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default());
        Ok(BoardSurface {
            size,
            format: self.format,
            texture,
            view,
            stencil_view,
        })
    }
    pub fn clear_surface(&self, surface: &BoardSurface) -> anyhow::Result<()> {
        let mut encoder = self.encoder.borrow_mut();
        let attachments = [Some(RenderPassColorAttachment {
            view: &surface.view,
            resolve_target: None,
            depth_slice: None,
            ops: Operations {
                load: LoadOp::Clear(Color::TRANSPARENT),
                store: StoreOp::Store,
            },
        })];
        let _pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("PCB clear board surface"),
            color_attachments: &attachments,
            ..Default::default()
        });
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
        self.encoder.borrow_mut().copy_texture_to_texture(
            TexelCopyTextureInfo {
                texture: &src.texture,
                mip_level: 0,
                origin: Origin3d {
                    x: src_origin[0],
                    y: src_origin[1],
                    z: 0,
                },
                aspect: TextureAspect::All,
            },
            TexelCopyTextureInfo {
                texture: &dst.texture,
                mip_level: 0,
                origin: Origin3d {
                    x: dst_origin[0],
                    y: dst_origin[1],
                    z: 0,
                },
                aspect: TextureAspect::All,
            },
            Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
        );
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
            previous_stencil_dirty: StencilDirtyGrid,
        }
        impl Drop for Guard<'_, '_> {
            fn drop(&mut self) {
                *self.device.offscreen.borrow_mut() = self.previous_offscreen.take();
                self.device.override_opacity.set(self.previous_opacity);
                self.device.stencil_dirty.set(self.previous_stencil_dirty);
            }
        }
        let previous_offscreen = self.offscreen.borrow_mut().replace(OffscreenTarget {
            color: surface.view.clone(),
            stencil: surface.stencil_view.clone(),
            clear,
            stencil_initialized: false,
        });
        let previous_opacity = self.override_opacity.replace(Some(1.0));
        let previous_stencil_dirty = self.stencil_dirty.replace(StencilDirtyGrid::clean());
        let _guard = Guard {
            device: self,
            previous_offscreen,
            previous_opacity,
            previous_stencil_dirty,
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
            rect.left >= 0 && rect.top >= 0 && rect.right > rect.left && rect.bottom > rect.top,
            "GPU_SCISSOR_INVALID"
        );
        let material = MaterialUniforms {
            inherited: [self.effective_opacity(), 1.0, 0.0, 0.0],
            pattern_mask: [0xffff; 16],
        };
        let mut bytes = [0u8; size_of::<BoardBlitUniforms>() + size_of::<MaterialUniforms>()];
        bytes[..size_of::<BoardBlitUniforms>()].copy_from_slice(bytemuck::bytes_of(uniforms));
        bytes[size_of::<BoardBlitUniforms>()..].copy_from_slice(bytemuck::bytes_of(&material));
        let ub = self.uniform_buffer("PCB board blit uniforms", &bytes)?;
        let bg = self.raw.create_bind_group(&BindGroupDescriptor {
            label: Some("PCB board blit bindings"),
            layout: &pipeline.layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: ub.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::TextureView(&base.view),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::Sampler(&pipeline.sampler),
                },
                BindGroupEntry {
                    binding: 4,
                    resource: BindingResource::TextureView(&overview.unwrap_or(base).view),
                },
            ],
        });
        self.ensure_stencil();
        let stencil = self.stencil.borrow();
        let stencil = stencil.as_ref().context("GPU_STENCIL_MISSING")?;
        let mut encoder = self.encoder.borrow_mut();
        let attachments = [Some(RenderPassColorAttachment {
            view: self.color,
            resolve_target: None,
            depth_slice: None,
            ops: Operations {
                load: LoadOp::Load,
                store: StoreOp::Store,
            },
        })];
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("PCB board blit"),
            color_attachments: &attachments,
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: stencil,
                depth_ops: None,
                stencil_ops: Some(Operations {
                    load: if self.initialized.replace(true) {
                        LoadOp::Load
                    } else {
                        LoadOp::Clear(0)
                    },
                    store: StoreOp::Store,
                }),
            }),
            ..Default::default()
        });
        pass.set_pipeline(&pipeline.pipeline);
        pass.set_bind_group(0, &bg, &[]);
        pass.set_scissor_rect(
            rect.left as u32,
            rect.top as u32,
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        );
        pass.draw(0..4, 0..1);
        Ok(())
    }
    pub fn draw(&self, pipeline: &Pipeline, draw: Draw<'_, Buffer, Atlas>) -> anyhow::Result<()> {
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
            left >= 0 && top >= 0 && right > left && bottom > top,
            "GPU_SCISSOR_INVALID"
        );
        let mut bytes = draw.uniforms.to_vec();
        bytes.extend_from_slice(bytemuck::bytes_of(
            &draw.material_uniforms(self.effective_opacity()),
        ));
        let uniforms = self.uniform_buffer("PCB draw uniforms", &bytes)?;
        let mut entries = vec![
            BindGroupEntry {
                binding: 0,
                resource: uniforms.as_entire_binding(),
            },
            BindGroupEntry {
                binding: 1,
                resource: draw.vertices.raw.as_entire_binding(),
            },
        ];
        if let Some(atlas) = draw.atlas {
            entries.extend([
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::TextureView(&atlas.view),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::Sampler(&atlas.sampler),
                },
            ]);
        }
        let bindings = self.raw.create_bind_group(&BindGroupDescriptor {
            label: Some("PCB draw bindings"),
            layout: &pipeline.layout,
            entries: &entries,
        });
        let mut offscreen = self.offscreen.borrow_mut();
        if let Some(target) = offscreen.as_mut() {
            let color_load = if target.clear {
                target.clear = false;
                LoadOp::Clear(Color::TRANSPARENT)
            } else {
                LoadOp::Load
            };
            let stencil_load = if target.stencil_initialized {
                LoadOp::Load
            } else {
                target.stencil_initialized = true;
                LoadOp::Clear(0)
            };
            let mut encoder = self.encoder.borrow_mut();
            let attachments = [Some(RenderPassColorAttachment {
                view: &target.color,
                resolve_target: None,
                depth_slice: None,
                ops: Operations {
                    load: color_load,
                    store: StoreOp::Store,
                },
            })];
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("PCB draw offscreen"),
                color_attachments: &attachments,
                depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                    view: &target.stencil,
                    depth_ops: None,
                    stencil_ops: Some(Operations {
                        load: stencil_load,
                        store: StoreOp::Store,
                    }),
                }),
                ..Default::default()
            });
            pass.set_pipeline(
                &pipeline.variants[&(draw.stencil, self.active.get(), draw.indices.is_some())],
            );
            pass.set_bind_group(0, &bindings, &[]);
            pass.set_stencil_reference(draw.stencil.state(self.active.get()).2);
            pass.set_scissor_rect(
                left as u32,
                top as u32,
                (right - left) as u32,
                (bottom - top) as u32,
            );
            if let Some(indices) = draw.indices {
                pass.set_index_buffer(indices.raw.slice(..), IndexFormat::Uint32);
                pass.draw_indexed(draw.start..draw.start + draw.count, 0, 0..draw.instances);
            } else {
                pass.draw(draw.start..draw.start + draw.count, 0..draw.instances);
            }
            return Ok(());
        }
        drop(offscreen);
        self.ensure_stencil();
        let stencil = self.stencil.borrow();
        let stencil = stencil.as_ref().context("GPU_STENCIL_MISSING")?;
        let mut encoder = self.encoder.borrow_mut();
        let attachments = [Some(RenderPassColorAttachment {
            view: self.color,
            resolve_target: None,
            depth_slice: None,
            ops: Operations {
                load: LoadOp::Load,
                store: StoreOp::Store,
            },
        })];
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("PCB draw"),
            color_attachments: &attachments,
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: stencil,
                depth_ops: None,
                stencil_ops: Some(Operations {
                    load: if self.initialized.replace(true) {
                        LoadOp::Load
                    } else {
                        LoadOp::Clear(0)
                    },
                    store: StoreOp::Store,
                }),
            }),
            ..Default::default()
        });
        pass.set_pipeline(
            &pipeline.variants[&(draw.stencil, self.active.get(), draw.indices.is_some())],
        );
        pass.set_bind_group(0, &bindings, &[]);
        pass.set_stencil_reference(draw.stencil.state(self.active.get()).2);
        pass.set_scissor_rect(
            left as u32,
            top as u32,
            (right - left) as u32,
            (bottom - top) as u32,
        );
        if let Some(indices) = draw.indices {
            pass.set_index_buffer(indices.raw.slice(..), IndexFormat::Uint32);
            pass.draw_indexed(draw.start..draw.start + draw.count, 0, 0..draw.instances);
        } else {
            pass.draw(draw.start..draw.start + draw.count, 0..draw.instances);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/backend/wgpu/pixels.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/backend/wgpu/resources.rs"]
mod resource_tests;

#[cfg(test)]
#[path = "../../../tests/unit/backend/wgpu/solid_pixels.rs"]
mod solid_tests;
