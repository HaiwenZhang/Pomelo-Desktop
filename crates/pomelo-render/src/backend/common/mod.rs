//! Shared native GPU context and pipeline scheduling.
mod color_runs;
pub(super) mod copper;
mod net_runs;
mod object_filter;
pub(super) mod pad;
mod pad_index;
mod pad_overlay;
mod pad_ranges;
mod pad_visibility;
pub(super) mod probe;
pub(super) mod trace;
use super::Shader;
#[cfg(target_os = "windows")]
pub(super) use super::d3d11::Device;
pub(super) mod driver;
#[cfg(target_os = "macos")]
use super::metal::Device;
#[cfg(target_os = "linux")]
pub(super) use super::wgpu::Device;
use gpui::{Bounds, ContentMask, ScaledPixels};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}
impl Rect {
    pub(crate) fn intersect(self, other: Self) -> Option<Self> {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        (right > left && bottom > top).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }
}
pub struct NativeGpuContext<'a> {
    pub(crate) device: Device<'a>,
    pub viewport: [f32; 2],
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
}
impl NativeGpuContext<'_> {
    pub(crate) fn clip_bounds(&self) -> Bounds<ScaledPixels> {
        let base = self.bounds.intersect(&self.content_mask.bounds);
        let Some(override_rect) = self.device.clip_override() else {
            return base;
        };
        let extra = Bounds::new(
            gpui::point(
                ScaledPixels(override_rect.left as f32),
                ScaledPixels(override_rect.top as f32),
            ),
            gpui::size(
                ScaledPixels((override_rect.right - override_rect.left) as f32),
                ScaledPixels((override_rect.bottom - override_rect.top) as f32),
            ),
        );
        base.intersect(&extra)
    }
}
pub trait NativeGpuRenderer: Send + 'static {
    type Snapshot: Send + Sync + 'static;

    fn draw(
        &mut self,
        context: &NativeGpuContext<'_>,
        snapshot: &Self::Snapshot,
    ) -> anyhow::Result<()>;
    fn reset(&mut self);
}
