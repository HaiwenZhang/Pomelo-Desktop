//! Uniform native painter API; the compilation target selects the implementation.
#[cfg(target_os = "windows")]
pub use super::d3d11::{NAME, painter};
#[cfg(target_os = "macos")]
pub use super::metal::{NAME, painter};
#[cfg(target_os = "linux")]
pub use super::wgpu::{NAME, painter};
pub use super::{
    BoardCacheStatistics, BoardCacheTelemetry, BoardFrame, BoardRenderer, CopperRenderer,
    CopperStatistics, CopperTelemetry, NativeGpuContext, NativeGpuRenderer, ObjectColors,
    OverlayPass, PadRenderer, PcbProbeRenderer, ProbeScene, ProbeStatistics, ProbeTelemetry,
    SolidFrame, SolidRenderer, SolidTelemetry, TraceFrame, TraceRenderer, TraceSelection,
    TraceStatistics, TraceTelemetry, display_bounds,
};
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
compile_error!("native-gpu supports Windows, macOS and Linux");
