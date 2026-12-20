//! Native platform adapter for the existing PCB renderer.
mod driver;
pub(crate) use driver::{
    Atlas, BoardBlitPipeline, BoardSurface, Buffer, Device, Pipeline, SolidDriver, TraceScratch,
    TraceUnionPipeline,
};
native_painter!(Wgpu, wgpu, Device::new, "GPUI_WGPU");
