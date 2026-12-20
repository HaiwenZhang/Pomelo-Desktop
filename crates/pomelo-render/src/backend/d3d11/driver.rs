//! Direct3D resources and commands. PCB batching and rendering policy live in common.
mod solid;
use super::super::{
    Shader,
    common::{
        Rect,
        driver::{
            BoardBlitUniforms, Draw, MaterialUniforms, StencilDirtyGrid, StencilMode, StencilScope,
            TraceBatchDraw, TraceCompositeUniforms, TracePaintPass,
        },
    },
};
use super::shaders::{compile_shader, source};
use anyhow::{Context as _, ensure};
pub(crate) use solid::SolidDriver;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct3D::{
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
                D3D11_SRV_DIMENSION_BUFFEREX,
            },
            Direct3D11::*,
            Dxgi::Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT,
                DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R32_TYPELESS,
                DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC,
            },
        },
    },
    core::{Interface, PCSTR, s},
};

pub(crate) struct Buffer {
    raw: ID3D11Buffer,
    view: Option<ID3D11ShaderResourceView>,
    size: usize,
}
pub(crate) struct Atlas {
    view: ID3D11ShaderResourceView,
    sampler: ID3D11SamplerState,
}
pub(crate) struct Pipeline {
    vertex: ID3D11VertexShader,
    clear_vertex: Option<ID3D11VertexShader>,
    fragment: ID3D11PixelShader,
    uniforms: ID3D11Buffer,
    uniform_size: usize,
    blend: ID3D11BlendState,
    no_color: ID3D11BlendState,
    rasterizer: ID3D11RasterizerState,
    states: BTreeMap<(StencilMode, bool), ID3D11DepthStencilState>,
}
pub(crate) struct TraceScratch {
    pub(crate) size: [u32; 2],
    coverage_rtv: ID3D11RenderTargetView,
    coverage_srv: ID3D11ShaderResourceView,
    paint_rtv: ID3D11RenderTargetView,
    paint_srv: ID3D11ShaderResourceView,
    stencil_dsv: ID3D11DepthStencilView,
}
pub(crate) struct TraceUnionPipeline {
    cov_vertex: ID3D11VertexShader,
    cov_fragment: ID3D11PixelShader,
    cov_blend: ID3D11BlendState,
    paint_vertex: ID3D11VertexShader,
    paint_fragment: ID3D11PixelShader,
    paint_blend: ID3D11BlendState,
    paint_states: BTreeMap<TracePaintPass, ID3D11DepthStencilState>,
    trace_uniforms: ID3D11Buffer,
    comp_vertex: ID3D11VertexShader,
    comp_fragment: ID3D11PixelShader,
    comp_uniforms: ID3D11Buffer,
    comp_blend: ID3D11BlendState,
    ignore_stencil: ID3D11DepthStencilState,
    rasterizer: ID3D11RasterizerState,
}
pub(crate) struct BoardSurface {
    pub(crate) size: [u32; 2],
    format: DXGI_FORMAT,
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    srv: ID3D11ShaderResourceView,
    stencil_dsv: ID3D11DepthStencilView,
}
pub(crate) struct BoardBlitPipeline {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    uniforms: ID3D11Buffer,
    blend: ID3D11BlendState,
    ignore_stencil: ID3D11DepthStencilState,
    rasterizer: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
}
struct OffscreenTarget {
    rtv: ID3D11RenderTargetView,
    stencil: ID3D11DepthStencilView,
}
struct StencilTarget {
    size: [u32; 2],
    view: ID3D11DepthStencilView,
}
struct OutputState {
    targets: [Option<ID3D11RenderTargetView>; 1],
    depth: Option<ID3D11DepthStencilView>,
    state: Option<ID3D11DepthStencilState>,
    reference: u32,
}
type BindingKey = (usize, bool, [i32; 4], StencilMode, bool, usize, usize);
struct DrawState {
    output: OutputState,
    bindings: Option<BindingKey>,
    vertices: Option<usize>,
}
pub(crate) struct DrawScope<'d, 'a> {
    device: &'d Device<'a>,
    owns: bool,
}
impl Drop for DrawScope<'_, '_> {
    fn drop(&mut self) {
        if self.owns {
            self.device.batched.set(false);
            if let Some(state) = self.device.draw_state.borrow_mut().take() {
                self.device.restore_output(&state.output);
            }
        }
    }
}
pub(crate) struct Device<'a> {
    raw: &'a ID3D11Device,
    pub(crate) context: &'a ID3D11DeviceContext,
    opacity: f32,
    sample_count: u32,
    size: [u32; 2],
    stencil: RefCell<Option<StencilTarget>>,
    active: Cell<bool>,
    batched: Cell<bool>,
    draw_state: RefCell<Option<DrawState>>,
    offscreen: RefCell<Option<OffscreenTarget>>,
    override_opacity: Cell<Option<f32>>,
    clip_override: Cell<Option<Rect>>,
    stencil_dirty: Cell<StencilDirtyGrid>,
}
impl<'a> Device<'a> {
    pub(crate) fn new(
        raw: &'a ID3D11Device,
        context: &'a ID3D11DeviceContext,
        opacity: f32,
    ) -> Self {
        Self {
            raw,
            context,
            opacity,
            sample_count: 1,
            size: [0, 0],
            stencil: RefCell::new(None),
            active: Cell::new(false),
            batched: Cell::new(false),
            draw_state: RefCell::new(None),
            offscreen: RefCell::new(None),
            override_opacity: Cell::new(None),
            clip_override: Cell::new(None),
            stencil_dirty: Cell::new(StencilDirtyGrid::all_dirty()),
        }
    }
    pub(super) fn from_paint(context: &gpui::D3D11PaintContext<'a>) -> Self {
        // Board shaders emit full-target clip coordinates; GPUI initially sets an
        // element-local viewport. Its isolated callback restores this state on return.
        // SAFETY: the borrowed immediate context and target extent belong to this frame.
        unsafe {
            context.context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: context.target.size[0] as f32,
                Height: context.target.size[1] as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
        }
        let mut result = Self::new(context.device, context.context, context.target.opacity);
        result.sample_count = context.target.sample_count;
        result.size = context.target.size;
        result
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
    fn current_color_format(&self) -> DXGI_FORMAT {
        let output = self.capture_output();
        if let Some(rtv) = output.targets[0].as_ref() {
            let mut desc = D3D11_RENDER_TARGET_VIEW_DESC::default();
            // SAFETY: valid COM render target view returns its descriptor.
            unsafe {
                rtv.GetDesc(&mut desc);
            }
            if desc.Format != DXGI_FORMAT(0) {
                return desc.Format;
            }
        }
        DXGI_FORMAT_B8G8R8A8_UNORM
    }
    pub fn structured_buffer(&self, data: &[u8], stride: usize) -> anyhow::Result<Buffer> {
        self.create_buffer(data.len(), Some(data), false, stride)
    }
    pub fn buffer(&self, data: &[u8], index: bool) -> anyhow::Result<Buffer> {
        self.create_buffer(data.len(), Some(data), index, 16)
    }
    /// Maximum byte count representable by a D3D11 buffer descriptor.
    pub fn buffer_limit(&self, _: bool) -> usize {
        u32::MAX as usize
    }
    pub fn buffer_empty(&self, size: usize, index: bool) -> anyhow::Result<Buffer> {
        self.create_buffer(size, None, index, 16)
    }
    fn create_buffer(
        &self,
        size: usize,
        data: Option<&[u8]>,
        index: bool,
        stride: usize,
    ) -> anyhow::Result<Buffer> {
        ensure!(size > 0 && size <= u32::MAX as usize, "GPU_BUFFER_SIZE");
        ensure!(
            index || (stride > 0 && size.is_multiple_of(stride)),
            "GPU_BUFFER_STRIDE"
        );
        let initial = data.map(|bytes| D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            ..Default::default()
        });
        let mut raw = None;
        let mut view = None;
        // SAFETY: initialization bytes cover the allocation; descriptors and COM outputs are checked.
        unsafe {
            self.raw.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size as u32,
                    Usage: if data.is_some() {
                        D3D11_USAGE_IMMUTABLE
                    } else {
                        D3D11_USAGE_DEFAULT
                    },
                    BindFlags: if index {
                        D3D11_BIND_INDEX_BUFFER.0 as u32
                    } else {
                        D3D11_BIND_SHADER_RESOURCE.0 as u32
                    },
                    MiscFlags: if index {
                        0
                    } else {
                        D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32
                    },
                    ..Default::default()
                },
                initial.as_ref().map(|value| value as *const _),
                Some(&mut raw),
            )?;
            let raw = raw.context("GPU_BUFFER_MISSING")?;
            if !index {
                self.raw.CreateShaderResourceView(
                    &raw,
                    Some(&D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R32_TYPELESS,
                        ViewDimension: D3D11_SRV_DIMENSION_BUFFEREX,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            BufferEx: D3D11_BUFFEREX_SRV {
                                FirstElement: 0,
                                NumElements: (size / 4) as u32,
                                Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
                            },
                        },
                    }),
                    Some(&mut view),
                )?;
            }
            Ok(Buffer { raw, view, size })
        }
    }
    pub fn write_buffer(&self, buffer: &Buffer, offset: usize, data: &[u8]) -> anyhow::Result<()> {
        ensure!(
            offset
                .checked_add(data.len())
                .is_some_and(|end| end <= buffer.size),
            "GPU_UPLOAD_RANGE"
        );
        let range = D3D11_BOX {
            left: offset as u32,
            right: (offset + data.len()) as u32,
            top: 0,
            bottom: 1,
            front: 0,
            back: 1,
        };
        // SAFETY: checked source and destination range; the immediate context snapshots upload bytes.
        unsafe {
            self.context.UpdateSubresource(
                &buffer.raw,
                0,
                Some(&range),
                data.as_ptr().cast(),
                0,
                0,
            );
            self.raw.GetDeviceRemovedReason()?;
        }
        Ok(())
    }
    pub fn atlas(&self, width: u32, height: u32, data: &[u8]) -> anyhow::Result<Atlas> {
        ensure!(
            data.len() == width as usize * height as usize * 4,
            "GPU_ATLAS_SIZE"
        );
        let (mut texture, mut view, mut sampler) = (None, None, None);
        // SAFETY: decoded RGBA bytes cover the immutable image; all output handles are checked.
        unsafe {
            self.raw.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_IMMUTABLE,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                },
                Some(&D3D11_SUBRESOURCE_DATA {
                    pSysMem: data.as_ptr().cast(),
                    SysMemPitch: width * 4,
                    ..Default::default()
                }),
                Some(&mut texture),
            )?;
            self.raw.CreateShaderResourceView(
                texture.as_ref().context("GPU_ATLAS_TEXTURE_MISSING")?,
                None,
                Some(&mut view),
            )?;
            self.raw.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: 0.0,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
        }
        Ok(Atlas {
            view: view.context("GPU_ATLAS_VIEW_MISSING")?,
            sampler: sampler.context("GPU_ATLAS_SAMPLER_MISSING")?,
        })
    }
    pub fn pipeline(&self, shader: Shader) -> anyhow::Result<Pipeline> {
        let source = source(shader)?;
        let entry = |name: &str| std::ffi::CString::new(name).context("GPU_SHADER_ENTRY");
        let (vertex_entry, fragment_entry) = (entry(&source.vertex)?, entry(&source.fragment)?);
        let vertex_blob = compile_shader(
            &source.text,
            s!("pomelo-render"),
            PCSTR(vertex_entry.as_ptr().cast()),
            s!("vs_5_0"),
        )?;
        let fragment_blob = compile_shader(
            &source.text,
            s!("pomelo-render"),
            PCSTR(fragment_entry.as_ptr().cast()),
            s!("ps_5_0"),
        )?;
        let (
            mut vertex,
            mut fragment,
            mut clear_vertex,
            mut uniforms,
            mut blend,
            mut no_color,
            mut rasterizer,
        ) = (None, None, None, None, None, None, None);
        let uniform_size = match shader {
            Shader::Copper => 256,
            Shader::Probe => 192,
            _ => 208,
        };
        // SAFETY: live compiler blobs and initialized descriptors; validated COM outputs stay on this device.
        unsafe {
            self.raw.CreateVertexShader(
                std::slice::from_raw_parts(
                    vertex_blob.GetBufferPointer().cast(),
                    vertex_blob.GetBufferSize(),
                ),
                None,
                Some(&mut vertex),
            )?;
            self.raw.CreatePixelShader(
                std::slice::from_raw_parts(
                    fragment_blob.GetBufferPointer().cast(),
                    fragment_blob.GetBufferSize(),
                ),
                None,
                Some(&mut fragment),
            )?;
            if shader == Shader::Copper {
                let clear = entry(source.clear.as_deref().context("GPU_COPPER_CLEAR_ENTRY")?)?;
                let blob = compile_shader(
                    &source.text,
                    s!("pomelo-render"),
                    PCSTR(clear.as_ptr().cast()),
                    s!("vs_5_0"),
                )?;
                self.raw.CreateVertexShader(
                    std::slice::from_raw_parts(
                        blob.GetBufferPointer().cast(),
                        blob.GetBufferSize(),
                    ),
                    None,
                    Some(&mut clear_vertex),
                )?;
            }
            self.raw.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: uniform_size as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut uniforms),
            )?;
            let mut desc = D3D11_BLEND_DESC::default();
            desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_SRC_ALPHA,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            self.raw.CreateBlendState(&desc, Some(&mut blend))?;
            desc.RenderTarget[0].RenderTargetWriteMask = 0;
            self.raw.CreateBlendState(&desc, Some(&mut no_color))?;
            self.raw.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    DepthClipEnable: true.into(),
                    ScissorEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut rasterizer),
            )?;
        }
        let mut states = BTreeMap::new();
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
                let (read, write, _, equal, invert, zero) = mode.state(inherited);
                let face = D3D11_DEPTH_STENCILOP_DESC {
                    StencilFailOp: D3D11_STENCIL_OP_KEEP,
                    StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
                    StencilPassOp: if invert {
                        D3D11_STENCIL_OP_INVERT
                    } else if zero {
                        D3D11_STENCIL_OP_ZERO
                    } else if write != 0 {
                        D3D11_STENCIL_OP_REPLACE
                    } else {
                        D3D11_STENCIL_OP_KEEP
                    },
                    StencilFunc: if equal {
                        D3D11_COMPARISON_EQUAL
                    } else {
                        D3D11_COMPARISON_ALWAYS
                    },
                };
                let mut state = None;
                // SAFETY: common stencil masks fit eight bits and apply identical front/back operations.
                unsafe {
                    self.raw.CreateDepthStencilState(
                        &D3D11_DEPTH_STENCIL_DESC {
                            DepthEnable: false.into(),
                            DepthWriteMask: D3D11_DEPTH_WRITE_MASK_ZERO,
                            DepthFunc: D3D11_COMPARISON_ALWAYS,
                            StencilEnable: true.into(),
                            StencilReadMask: read as u8,
                            StencilWriteMask: write as u8,
                            FrontFace: face,
                            BackFace: face,
                        },
                        Some(&mut state),
                    )?;
                }
                states.insert(
                    (mode, inherited),
                    state.context("GPU_STENCIL_STATE_MISSING")?,
                );
            }
        }
        Ok(Pipeline {
            vertex: vertex.context("GPU_VERTEX_SHADER_MISSING")?,
            clear_vertex,
            fragment: fragment.context("GPU_FRAGMENT_SHADER_MISSING")?,
            uniforms: uniforms.context("GPU_UNIFORM_MISSING")?,
            uniform_size,
            blend: blend.context("GPU_BLEND_MISSING")?,
            no_color: no_color.context("GPU_BLEND_MISSING")?,
            rasterizer: rasterizer.context("GPU_RASTERIZER_MISSING")?,
            states,
        })
    }
    fn ensure_stencil(&self, size: [f32; 2]) -> anyhow::Result<()> {
        ensure!(
            size.into_iter()
                .all(|v| v.is_finite() && v > 0.0 && v <= 16384.0),
            "GPU_STENCIL_TARGET_SIZE"
        );
        let size = size.map(|v| v.ceil() as u32);
        ensure!(
            u64::from(size[0]) * u64::from(size[1]) * 4 <= 256 * 1024 * 1024,
            "GPU_STENCIL_BUDGET"
        );
        if self
            .stencil
            .borrow()
            .as_ref()
            .is_some_and(|s| s.size == size)
        {
            return Ok(());
        }
        let (mut texture, mut view) = (None, None);
        // SAFETY: private same-device attachment matching the frame's dimensions and samples.
        unsafe {
            self.raw.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: size[0],
                    Height: size[1],
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_D24_UNORM_S8_UINT,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: self.sample_count,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut texture),
            )?;
            self.raw.CreateDepthStencilView(
                texture.as_ref().context("GPU_STENCIL_TEXTURE_MISSING")?,
                None,
                Some(&mut view),
            )?;
        }
        *self.stencil.borrow_mut() = Some(StencilTarget {
            size,
            view: view.context("GPU_STENCIL_VIEW_MISSING")?,
        });
        Ok(())
    }
    pub fn stencil_scope(&self, size: [f32; 2]) -> anyhow::Result<StencilScope<'_>> {
        self.ensure_stencil(size)?;
        let previous = self.active.replace(true);
        Ok(StencilScope {
            active: &self.active,
            previous,
        })
    }
    /// Reuse bindings only until this native pipeline invocation returns to its caller.
    /// Callers keep resources alive and issue all context draws through this device in the scope.
    pub(crate) fn draw_scope(&self) -> DrawScope<'_, 'a> {
        DrawScope {
            device: self,
            owns: !self.batched.replace(true),
        }
    }
    fn capture_output(&self) -> OutputState {
        let mut output = OutputState {
            targets: [None],
            depth: None,
            state: None,
            reference: 0,
        };
        // SAFETY: COM outputs retain the borrowed context's current attachments and depth state.
        unsafe {
            self.context
                .OMGetRenderTargets(Some(&mut output.targets), Some(&mut output.depth));
            self.context
                .OMGetDepthStencilState(Some(&mut output.state), Some(&mut output.reference));
        }
        output
    }
    fn restore_output(&self, output: &OutputState) {
        // SAFETY: retained COM resources remain alive through restoration, including error unwinding.
        unsafe {
            self.context.VSSetShaderResources(0, Some(&[None]));
            self.context.PSSetShaderResources(2, Some(&[None]));
            self.context
                .OMSetRenderTargets(Some(&output.targets), output.depth.as_ref());
            self.context
                .OMSetDepthStencilState(output.state.as_ref(), output.reference);
        }
    }
    fn invalidate_draw_state(&self) {
        if let Some(state) = self.draw_state.borrow_mut().as_mut() {
            state.bindings = None;
            state.vertices = None;
        }
    }
    fn create_dynamic_cbuffer(&self, size: usize) -> anyhow::Result<ID3D11Buffer> {
        let mut buffer = None;
        // SAFETY: initialized descriptor for a dynamic constant buffer on this device.
        unsafe {
            self.raw.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut buffer),
            )?;
        }
        buffer.context("GPU_UNIFORM_MISSING")
    }
    fn write_cbuffer(&self, buffer: &ID3D11Buffer, bytes: &[u8]) -> anyhow::Result<()> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: caller ensures bytes length matches the dynamic constant buffer size.
        unsafe {
            self.context
                .Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.pData.cast(), bytes.len());
            self.context.Unmap(buffer, 0);
        }
        Ok(())
    }
    fn compile_pair(
        &self,
        shader: Shader,
    ) -> anyhow::Result<(ID3D11VertexShader, ID3D11PixelShader)> {
        let src = source(shader)?;
        let entry = |name: &str| std::ffi::CString::new(name).context("GPU_SHADER_ENTRY");
        let (ve, fe) = (entry(&src.vertex)?, entry(&src.fragment)?);
        let vb = compile_shader(
            &src.text,
            s!("pomelo-render"),
            PCSTR(ve.as_ptr().cast()),
            s!("vs_5_0"),
        )?;
        let fb = compile_shader(
            &src.text,
            s!("pomelo-render"),
            PCSTR(fe.as_ptr().cast()),
            s!("ps_5_0"),
        )?;
        let (mut vs, mut ps) = (None, None);
        // SAFETY: valid compiled bytecode blobs from D3DCompile.
        unsafe {
            self.raw.CreateVertexShader(
                std::slice::from_raw_parts(vb.GetBufferPointer().cast(), vb.GetBufferSize()),
                None,
                Some(&mut vs),
            )?;
            self.raw.CreatePixelShader(
                std::slice::from_raw_parts(fb.GetBufferPointer().cast(), fb.GetBufferSize()),
                None,
                Some(&mut ps),
            )?;
        }
        Ok((
            vs.context("GPU_VERTEX_SHADER_MISSING")?,
            ps.context("GPU_PIXEL_SHADER_MISSING")?,
        ))
    }
    pub fn trace_union_pipeline(&self) -> anyhow::Result<TraceUnionPipeline> {
        let (cov_vertex, cov_fragment) = self.compile_pair(Shader::TraceCoverage)?;
        let (paint_vertex, paint_fragment) = self.compile_pair(Shader::TracePaint)?;
        let (comp_vertex, comp_fragment) = self.compile_pair(Shader::TraceComposite)?;
        let trace_uniforms = self.create_dynamic_cbuffer(208)?;
        let comp_uniforms = self.create_dynamic_cbuffer(160)?;
        let (mut cov_blend, mut paint_blend, mut comp_blend, mut ignore_stencil, mut rasterizer) =
            (None, None, None, None, None);
        // SAFETY: valid D3D11 state descriptors on this device.
        unsafe {
            let mut max_desc = D3D11_BLEND_DESC::default();
            max_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_ONE,
                BlendOp: D3D11_BLEND_OP_MAX,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_ONE,
                BlendOpAlpha: D3D11_BLEND_OP_MAX,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_RED.0 as u8,
            };
            self.raw.CreateBlendState(&max_desc, Some(&mut cov_blend))?;

            let mut none_desc = D3D11_BLEND_DESC::default();
            none_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: false.into(),
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                ..Default::default()
            };
            self.raw
                .CreateBlendState(&none_desc, Some(&mut paint_blend))?;

            let mut alpha_desc = D3D11_BLEND_DESC::default();
            alpha_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_SRC_ALPHA,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            self.raw
                .CreateBlendState(&alpha_desc, Some(&mut comp_blend))?;

            let keep_face = D3D11_DEPTH_STENCILOP_DESC {
                StencilFailOp: D3D11_STENCIL_OP_KEEP,
                StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
                StencilPassOp: D3D11_STENCIL_OP_KEEP,
                StencilFunc: D3D11_COMPARISON_ALWAYS,
            };
            self.raw.CreateDepthStencilState(
                &D3D11_DEPTH_STENCIL_DESC {
                    DepthEnable: false.into(),
                    DepthWriteMask: D3D11_DEPTH_WRITE_MASK_ZERO,
                    DepthFunc: D3D11_COMPARISON_ALWAYS,
                    StencilEnable: false.into(),
                    StencilReadMask: 0,
                    StencilWriteMask: 0,
                    FrontFace: keep_face,
                    BackFace: keep_face,
                },
                Some(&mut ignore_stencil),
            )?;
            self.raw.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    DepthClipEnable: true.into(),
                    ScissorEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut rasterizer),
            )?;
        }
        let mut paint_states = BTreeMap::new();
        for stage in TracePaintPass::ALL {
            let (read, write, _, equal, replace, _) = stage.state();
            let face = D3D11_DEPTH_STENCILOP_DESC {
                StencilFailOp: D3D11_STENCIL_OP_KEEP,
                StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
                StencilPassOp: if replace {
                    D3D11_STENCIL_OP_REPLACE
                } else {
                    D3D11_STENCIL_OP_KEEP
                },
                StencilFunc: if equal {
                    D3D11_COMPARISON_EQUAL
                } else {
                    D3D11_COMPARISON_ALWAYS
                },
            };
            let mut state = None;
            // SAFETY: valid stencil descriptor for trace paint priority gating.
            unsafe {
                self.raw.CreateDepthStencilState(
                    &D3D11_DEPTH_STENCIL_DESC {
                        DepthEnable: false.into(),
                        DepthWriteMask: D3D11_DEPTH_WRITE_MASK_ZERO,
                        DepthFunc: D3D11_COMPARISON_ALWAYS,
                        StencilEnable: true.into(),
                        StencilReadMask: read as u8,
                        StencilWriteMask: write as u8,
                        FrontFace: face,
                        BackFace: face,
                    },
                    Some(&mut state),
                )?;
            }
            paint_states.insert(stage, state.context("GPU_STENCIL_STATE_MISSING")?);
        }
        Ok(TraceUnionPipeline {
            cov_vertex,
            cov_fragment,
            cov_blend: cov_blend.context("GPU_BLEND_MISSING")?,
            paint_vertex,
            paint_fragment,
            paint_blend: paint_blend.context("GPU_BLEND_MISSING")?,
            paint_states,
            trace_uniforms,
            comp_vertex,
            comp_fragment,
            comp_uniforms,
            comp_blend: comp_blend.context("GPU_BLEND_MISSING")?,
            ignore_stencil: ignore_stencil.context("GPU_STENCIL_STATE_MISSING")?,
            rasterizer: rasterizer.context("GPU_RASTERIZER_MISSING")?,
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
        let make_color =
            |format| -> anyhow::Result<(ID3D11RenderTargetView, ID3D11ShaderResourceView)> {
                let (mut tex, mut rtv, mut srv) = (None, None, None);
                // SAFETY: valid 2D render target + shader resource texture descriptor.
                unsafe {
                    self.raw.CreateTexture2D(
                        &D3D11_TEXTURE2D_DESC {
                            Width: size[0],
                            Height: size[1],
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: format,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)
                                as u32,
                            ..Default::default()
                        },
                        None,
                        Some(&mut tex),
                    )?;
                    let tex = tex.context("GPU_SCRATCH_TEXTURE_MISSING")?;
                    self.raw
                        .CreateRenderTargetView(&tex, None, Some(&mut rtv))?;
                    self.raw
                        .CreateShaderResourceView(&tex, None, Some(&mut srv))?;
                }
                Ok((
                    rtv.context("GPU_SCRATCH_RTV_MISSING")?,
                    srv.context("GPU_SCRATCH_SRV_MISSING")?,
                ))
            };
        let (coverage_rtv, coverage_srv) = make_color(DXGI_FORMAT_R8_UNORM)?;
        let (paint_rtv, paint_srv) = make_color(DXGI_FORMAT_R8G8B8A8_UNORM)?;
        let (mut stex, mut stencil_dsv) = (None, None);
        // SAFETY: valid 1x depth-stencil texture matching scratch dimensions.
        unsafe {
            self.raw.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: size[0],
                    Height: size[1],
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_D24_UNORM_S8_UINT,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut stex),
            )?;
            let stex = stex.context("GPU_SCRATCH_STENCIL_MISSING")?;
            self.raw
                .CreateDepthStencilView(&stex, None, Some(&mut stencil_dsv))?;
        }
        *slot = Some(TraceScratch {
            size,
            coverage_rtv,
            coverage_srv,
            paint_rtv,
            paint_srv,
            stencil_dsv: stencil_dsv.context("GPU_SCRATCH_DSV_MISSING")?,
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
        let saved = self.capture_output();
        let material = MaterialUniforms::identity();
        let mut uniforms = [0u8; 128 + size_of::<MaterialUniforms>()];
        uniforms[128..].copy_from_slice(bytemuck::bytes_of(&material));
        // SAFETY: synchronous D3D11 draw calls into owned 1x scratch coverage texture.
        unsafe {
            self.context.PSSetShaderResources(2, Some(&[None, None]));
            self.context
                .OMSetRenderTargets(Some(&[Some(scratch.coverage_rtv.clone())]), None);
            self.context
                .ClearRenderTargetView(&scratch.coverage_rtv, &[0.0, 0.0, 0.0, 0.0]);
            self.context
                .OMSetDepthStencilState(&pipeline.ignore_stencil, 0);
            self.context
                .OMSetBlendState(&pipeline.cov_blend, None, u32::MAX);
            self.context.RSSetState(&pipeline.rasterizer);
            self.context.RSSetScissorRects(Some(&[RECT {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            }]));
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.VSSetShader(&pipeline.cov_vertex, None);
            self.context.PSSetShader(&pipeline.cov_fragment, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(pipeline.trace_uniforms.clone())]));
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(pipeline.trace_uniforms.clone())]));
            for draw in draws {
                uniforms[..128].copy_from_slice(&draw.uniforms);
                self.write_cbuffer(&pipeline.trace_uniforms, &uniforms)?;
                self.context
                    .VSSetShaderResources(0, Some(std::slice::from_ref(&draw.vertices.view)));
                self.context.DrawInstanced(4, draw.instances, 0, 0);
            }
        }
        self.restore_output(&saved);
        self.invalidate_draw_state();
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
        let saved = self.capture_output();
        let material = MaterialUniforms::identity();
        let mut uniforms = [0u8; 128 + size_of::<MaterialUniforms>()];
        uniforms[128..].copy_from_slice(bytemuck::bytes_of(&material));
        let stages: &[TracePaintPass] = if has_priority {
            &TracePaintPass::ALL
        } else {
            &TracePaintPass::BASE
        };
        // SAFETY: synchronous D3D11 draw calls into owned 1x scratch paint + stencil textures.
        unsafe {
            self.context.PSSetShaderResources(2, Some(&[None, None]));
            self.context.OMSetRenderTargets(
                Some(&[Some(scratch.paint_rtv.clone())]),
                Some(&scratch.stencil_dsv),
            );
            self.context
                .ClearRenderTargetView(&scratch.paint_rtv, &[0.0, 0.0, 0.0, 0.0]);
            self.context
                .ClearDepthStencilView(&scratch.stencil_dsv, D3D11_CLEAR_STENCIL.0, 1.0, 0);
            self.context
                .OMSetBlendState(&pipeline.paint_blend, None, u32::MAX);
            self.context.RSSetState(&pipeline.rasterizer);
            self.context.RSSetScissorRects(Some(&[RECT {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            }]));
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.VSSetShader(&pipeline.paint_vertex, None);
            self.context.PSSetShader(&pipeline.paint_fragment, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(pipeline.trace_uniforms.clone())]));
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(pipeline.trace_uniforms.clone())]));
            for &stage in stages {
                let (_, _, reference, _, _, flags) = stage.state();
                self.context
                    .OMSetDepthStencilState(&pipeline.paint_states[&stage], reference);
                for draw in draws {
                    uniforms[..128].copy_from_slice(&draw.with_batch_flags(flags));
                    self.write_cbuffer(&pipeline.trace_uniforms, &uniforms)?;
                    self.context
                        .VSSetShaderResources(0, Some(std::slice::from_ref(&draw.vertices.view)));
                    self.context.DrawInstanced(4, draw.instances, 0, 0);
                }
            }
        }
        self.restore_output(&saved);
        self.invalidate_draw_state();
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
        self.write_cbuffer(&pipeline.comp_uniforms, &bytes)?;
        let saved = self.capture_output();
        let offscreen = self.offscreen.borrow();
        // SAFETY: synchronous composite draw sampling owned scratch SRVs onto active target.
        unsafe {
            if let Some(target) = offscreen.as_ref() {
                self.context
                    .OMSetRenderTargets(Some(&[Some(target.rtv.clone())]), None);
            }
            self.context
                .OMSetDepthStencilState(&pipeline.ignore_stencil, 0);
            self.context
                .OMSetBlendState(&pipeline.comp_blend, None, u32::MAX);
            self.context.RSSetState(&pipeline.rasterizer);
            self.context.RSSetScissorRects(Some(&[RECT {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            }]));
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.VSSetShader(&pipeline.comp_vertex, None);
            self.context.PSSetShader(&pipeline.comp_fragment, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(pipeline.comp_uniforms.clone())]));
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(pipeline.comp_uniforms.clone())]));
            self.context.PSSetShaderResources(
                2,
                Some(&[
                    Some(scratch.coverage_srv.clone()),
                    Some(scratch.paint_srv.clone()),
                ]),
            );
            self.context.Draw(4, 0);
            self.context.PSSetShaderResources(2, Some(&[None, None]));
        }
        drop(offscreen);
        self.restore_output(&saved);
        self.invalidate_draw_state();
        Ok(())
    }
    pub fn board_blit_pipeline(&self) -> anyhow::Result<BoardBlitPipeline> {
        let (vertex, fragment) = self.compile_pair(Shader::BoardBlit)?;
        let uniforms = self.create_dynamic_cbuffer(192)?;
        let (mut blend, mut ignore_stencil, mut rasterizer, mut sampler) = (None, None, None, None);
        // SAFETY: valid D3D11 premultiplied-alpha blit state descriptors.
        unsafe {
            let mut desc = D3D11_BLEND_DESC::default();
            desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            self.raw.CreateBlendState(&desc, Some(&mut blend))?;
            let keep_face = D3D11_DEPTH_STENCILOP_DESC {
                StencilFailOp: D3D11_STENCIL_OP_KEEP,
                StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
                StencilPassOp: D3D11_STENCIL_OP_KEEP,
                StencilFunc: D3D11_COMPARISON_ALWAYS,
            };
            self.raw.CreateDepthStencilState(
                &D3D11_DEPTH_STENCIL_DESC {
                    DepthEnable: false.into(),
                    DepthWriteMask: D3D11_DEPTH_WRITE_MASK_ZERO,
                    DepthFunc: D3D11_COMPARISON_ALWAYS,
                    StencilEnable: false.into(),
                    StencilReadMask: 0,
                    StencilWriteMask: 0,
                    FrontFace: keep_face,
                    BackFace: keep_face,
                },
                Some(&mut ignore_stencil),
            )?;
            self.raw.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    DepthClipEnable: true.into(),
                    ScissorEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut rasterizer),
            )?;
            self.raw.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: 0.0,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
        }
        Ok(BoardBlitPipeline {
            vertex,
            fragment,
            uniforms,
            blend: blend.context("GPU_BLEND_MISSING")?,
            ignore_stencil: ignore_stencil.context("GPU_STENCIL_STATE_MISSING")?,
            rasterizer: rasterizer.context("GPU_RASTERIZER_MISSING")?,
            sampler: sampler.context("GPU_SAMPLER_MISSING")?,
        })
    }
    pub fn board_surface_matches(&self, surface: &BoardSurface, size: [u32; 2]) -> bool {
        surface.size == size && surface.format == self.current_color_format()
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
        let format = self.current_color_format();
        let (mut texture, mut rtv, mut srv, mut stex, mut stencil_dsv) =
            (None, None, None, None, None);
        // SAFETY: valid 1x offscreen color + stencil surface matching target format.
        unsafe {
            self.raw.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: size[0],
                    Height: size[1],
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    ..Default::default()
                },
                None,
                Some(&mut texture),
            )?;
            let texture = texture.context("GPU_BOARD_TEXTURE_MISSING")?;
            self.raw
                .CreateRenderTargetView(&texture, None, Some(&mut rtv))?;
            self.raw
                .CreateShaderResourceView(&texture, None, Some(&mut srv))?;
            self.raw.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: size[0],
                    Height: size[1],
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_D24_UNORM_S8_UINT,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut stex),
            )?;
            let stex = stex.context("GPU_BOARD_STENCIL_MISSING")?;
            self.raw
                .CreateDepthStencilView(&stex, None, Some(&mut stencil_dsv))?;
            Ok(BoardSurface {
                size,
                format,
                texture,
                rtv: rtv.context("GPU_BOARD_RTV_MISSING")?,
                srv: srv.context("GPU_BOARD_SRV_MISSING")?,
                stencil_dsv: stencil_dsv.context("GPU_BOARD_DSV_MISSING")?,
            })
        }
    }
    pub fn clear_surface(&self, surface: &BoardSurface) -> anyhow::Result<()> {
        // SAFETY: owned render target view cleared to transparent black.
        unsafe {
            self.context
                .ClearRenderTargetView(&surface.rtv, &[0.0, 0.0, 0.0, 0.0]);
        }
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
        let region = D3D11_BOX {
            left: src_origin[0],
            top: src_origin[1],
            front: 0,
            right: src_origin[0] + size[0],
            bottom: src_origin[1] + size[1],
            back: 1,
        };
        // SAFETY: bounds-checked GPU texture region copy between distinct same-format textures.
        unsafe {
            self.context.CopySubresourceRegion(
                &dst.texture,
                0,
                dst_origin[0],
                dst_origin[1],
                0,
                &src.texture,
                0,
                Some(&region),
            );
        }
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
            saved: OutputState,
        }
        impl Drop for Guard<'_, '_> {
            fn drop(&mut self) {
                *self.device.offscreen.borrow_mut() = self.previous_offscreen.take();
                self.device.override_opacity.set(self.previous_opacity);
                self.device.stencil_dirty.set(self.previous_stencil_dirty);
                self.device.restore_output(&self.saved);
                self.device.invalidate_draw_state();
            }
        }
        let saved = self.capture_output();
        // SAFETY: bind owned offscreen RTV/DSV and clear if requested.
        unsafe {
            self.context.PSSetShaderResources(2, Some(&[None, None]));
            if clear {
                self.context
                    .ClearRenderTargetView(&surface.rtv, &[0.0, 0.0, 0.0, 0.0]);
            }
            self.context
                .ClearDepthStencilView(&surface.stencil_dsv, D3D11_CLEAR_STENCIL.0, 1.0, 0);
            self.context.OMSetRenderTargets(
                Some(&[Some(surface.rtv.clone())]),
                Some(&surface.stencil_dsv),
            );
        }
        let previous_offscreen = self.offscreen.borrow_mut().replace(OffscreenTarget {
            rtv: surface.rtv.clone(),
            stencil: surface.stencil_dsv.clone(),
        });
        let previous_opacity = self.override_opacity.replace(Some(1.0));
        let previous_stencil_dirty = self.stencil_dirty.replace(StencilDirtyGrid::clean());
        self.invalidate_draw_state();
        let _guard = Guard {
            device: self,
            previous_offscreen,
            previous_opacity,
            previous_stencil_dirty,
            saved,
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
        self.write_cbuffer(&pipeline.uniforms, &bytes)?;
        let saved = self.capture_output();
        // SAFETY: synchronous premultiplied-alpha quad blit onto active GPUI target.
        unsafe {
            self.context
                .OMSetDepthStencilState(&pipeline.ignore_stencil, 0);
            self.context
                .OMSetBlendState(&pipeline.blend, None, u32::MAX);
            self.context.RSSetState(&pipeline.rasterizer);
            self.context.RSSetScissorRects(Some(&[RECT {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            }]));
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.VSSetShader(&pipeline.vertex, None);
            self.context.PSSetShader(&pipeline.fragment, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(pipeline.uniforms.clone())]));
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(pipeline.uniforms.clone())]));
            self.context.PSSetShaderResources(
                2,
                Some(&[
                    Some(base.srv.clone()),
                    Some(overview.unwrap_or(base).srv.clone()),
                ]),
            );
            self.context
                .PSSetSamplers(0, Some(&[Some(pipeline.sampler.clone())]));
            self.context.Draw(4, 0);
            self.context.PSSetShaderResources(2, Some(&[None, None]));
        }
        self.restore_output(&saved);
        self.invalidate_draw_state();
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
            left >= 0 && top >= 0 && right > left && bottom > top,
            "GPU_SCISSOR_INVALID"
        );
        ensure!(
            draw.uniforms.len() + size_of::<super::super::common::driver::MaterialUniforms>()
                == pipeline.uniform_size,
            "GPU_UNIFORM_SIZE"
        );
        let inherited = self.active.get();
        let offscreen = self.offscreen.borrow();
        let stencil_holder = self.stencil.borrow();
        let stencil = if inherited || draw.stencil != StencilMode::Inherited {
            if let Some(target) = offscreen.as_ref() {
                Some(&target.stencil)
            } else {
                Some(&stencil_holder.as_ref().context("GPU_STENCIL_MISSING")?.view)
            }
        } else {
            None
        };
        let mut state = self.draw_state.borrow_mut();
        if self.batched.get() && state.is_none() {
            *state = Some(DrawState {
                output: self.capture_output(),
                bindings: None,
                vertices: None,
            });
        }
        let direct_output = state.is_none().then(|| self.capture_output());
        let output = state
            .as_ref()
            .map(|state| &state.output)
            .or(direct_output.as_ref())
            .context("GPU_OUTPUT_STATE_MISSING")?;
        let offscreen_targets = offscreen.as_ref().map(|target| [Some(target.rtv.clone())]);
        let render_targets = offscreen_targets.as_ref().unwrap_or(&output.targets);
        let bindings = (
            pipeline.uniforms.as_raw() as usize,
            draw.indices.is_some(),
            [left, top, right, bottom],
            draw.stencil,
            inherited,
            draw.atlas.map_or(0, |atlas| atlas.view.as_raw() as usize),
            draw.atlas
                .map_or(0, |atlas| atlas.sampler.as_raw() as usize),
        );
        let bind = state
            .as_ref()
            .is_none_or(|state| state.bindings != Some(bindings));
        let vertices = draw
            .vertices
            .view
            .as_ref()
            .map_or(0, |view| view.as_raw() as usize);
        let bind_vertices = state
            .as_ref()
            .is_none_or(|state| state.vertices != Some(vertices));
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: synchronous callback on the borrowed immediate context, checked uniform ABI and resources.
        unsafe {
            self.context.Map(
                &pipeline.uniforms,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped),
            )?;
            std::ptr::copy_nonoverlapping(
                draw.uniforms.as_ptr(),
                mapped.pData.cast(),
                draw.uniforms.len(),
            );
            std::ptr::copy_nonoverlapping(
                bytemuck::bytes_of(&draw.material_uniforms(self.effective_opacity())).as_ptr(),
                mapped.pData.cast::<u8>().add(draw.uniforms.len()),
                size_of::<super::super::common::driver::MaterialUniforms>(),
            );
            self.context.Unmap(&pipeline.uniforms, 0);
            if bind {
                self.context
                    .OMSetRenderTargets(Some(render_targets), stencil);
                self.context.OMSetDepthStencilState(
                    &pipeline.states[&(draw.stencil, inherited)],
                    draw.stencil.state(inherited).2,
                );
                self.context.OMSetBlendState(
                    if draw.stencil.color() {
                        &pipeline.blend
                    } else {
                        &pipeline.no_color
                    },
                    None,
                    u32::MAX,
                );
                self.context.RSSetState(&pipeline.rasterizer);
                self.context.RSSetScissorRects(Some(&[RECT {
                    left,
                    top,
                    right,
                    bottom,
                }]));
                self.context.IASetInputLayout(None);
                self.context
                    .IASetPrimitiveTopology(if draw.indices.is_some() {
                        D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST
                    } else {
                        D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP
                    });
                self.context.VSSetShader(
                    if draw.indices.is_some() {
                        &pipeline.vertex
                    } else {
                        pipeline.clear_vertex.as_ref().unwrap_or(&pipeline.vertex)
                    },
                    None,
                );
                self.context.PSSetShader(&pipeline.fragment, None);
                self.context
                    .VSSetConstantBuffers(0, Some(&[Some(pipeline.uniforms.clone())]));
                self.context
                    .PSSetConstantBuffers(0, Some(&[Some(pipeline.uniforms.clone())]));
                self.context
                    .PSSetShaderResources(2, Some(&[draw.atlas.map(|atlas| atlas.view.clone())]));
                self.context
                    .PSSetSamplers(0, Some(&[draw.atlas.map(|atlas| atlas.sampler.clone())]));
            }
            if bind_vertices {
                self.context
                    .VSSetShaderResources(0, Some(std::slice::from_ref(&draw.vertices.view)));
            }
            if let Some(indices) = draw.indices {
                self.context
                    .IASetIndexBuffer(&indices.raw, DXGI_FORMAT_R32_UINT, 0);
                self.context.DrawIndexed(draw.count, draw.start, 0);
            } else {
                self.context
                    .DrawInstanced(draw.count, draw.instances, draw.start, 0);
            }
            if let Some(output) = direct_output.as_ref() {
                self.restore_output(output);
            }
            self.raw.GetDeviceRemovedReason()?;
        }
        if let Some(state) = state.as_mut() {
            state.bindings = Some(bindings);
            state.vertices = Some(vertices);
        }
        Ok(())
    }
}
