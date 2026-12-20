//! Explicit native draw commands. Frame encoders and targets remain borrowed.
#[cfg(target_os = "windows")]
pub(crate) use super::super::d3d11::{
    Atlas, BoardBlitPipeline, BoardSurface, Buffer, Pipeline, TraceScratch, TraceUnionPipeline,
};
#[cfg(target_os = "macos")]
pub(crate) use super::super::metal::{
    Atlas, BoardBlitPipeline, BoardSurface, Buffer, Pipeline, TraceScratch, TraceUnionPipeline,
};
#[cfg(target_os = "linux")]
pub(crate) use super::super::wgpu::{
    Atlas, BoardBlitPipeline, BoardSurface, Buffer, Pipeline, TraceScratch, TraceUnionPipeline,
};
use super::Rect;

/// Stencil-gated paint passes for deduplicated translucent trace rendering.
/// Bit layout on the dedicated 1x scratch stencil (isolated from copper polygon bits 0..1):
/// - `0x02`: highlighted/priority solid core (`coverage >= 0.5`)
/// - `0x04`: normal solid core (`coverage >= 0.5`)
/// - `0x08`: highlighted/priority anti-aliased fringe (`0 < coverage < 0.5`)
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TracePaintPass {
    PrioritySolid,
    NormalSolid,
    PriorityFringe,
    NormalFringe,
}

impl TracePaintPass {
    pub const ALL: [Self; 4] = [
        Self::PrioritySolid,
        Self::NormalSolid,
        Self::PriorityFringe,
        Self::NormalFringe,
    ];
    pub const BASE: [Self; 2] = [Self::NormalSolid, Self::NormalFringe];

    /// Returns `(read_mask, write_mask, reference, compare_equal, replace, batch_flags)`.
    /// `batch_flags` uses bits 5..6 (`0x20` solid-only, `0x40` priority-only), leaving low bits
    /// untouched for dynamic zone border modes.
    pub const fn state(self) -> (u32, u32, u32, bool, bool, u32) {
        match self {
            Self::PrioritySolid => (0x00, 0x02, 0x02, false, true, 0x20 | 0x40),
            Self::NormalSolid => (0x02, 0x04, 0x04, true, true, 0x20),
            Self::PriorityFringe => (0x06, 0x08, 0x08, true, true, 0x40),
            Self::NormalFringe => (0x0E, 0x00, 0x00, true, false, 0),
        }
    }
}

pub(crate) struct TraceBatchDraw<'a, B = Buffer> {
    pub uniforms: [u8; 128],
    pub vertices: &'a B,
    pub instances: u32,
}

impl<B> TraceBatchDraw<'_, B> {
    pub fn with_batch_flags(&self, flags: u32) -> [u8; 128] {
        let mut out = self.uniforms;
        let current = u32::from_ne_bytes([out[108], out[109], out[110], out[111]]);
        let updated = (current | flags).to_ne_bytes();
        out[108..112].copy_from_slice(&updated);
        out
    }
}

#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub(crate) struct TraceCompositeUniforms {
    pub viewport: [f32; 4],
    pub canvas: [f32; 4],
    pub rect: [f32; 4],
    pub color: [f32; 4],
    pub params: [u32; 4],
}
const _: () = assert!(size_of::<TraceCompositeUniforms>() == 80);

#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub(crate) struct BoardBlitUniforms {
    pub viewport: [f32; 4],
    pub rect: [f32; 4],
    pub base_uv: [f32; 4],
    pub overview_uv: [f32; 4],
    pub base_bounds: [f32; 4],
    pub overview_bounds: [f32; 4],
    pub flags: [u32; 4],
}
const _: () = assert!(size_of::<BoardBlitUniforms>() == 112);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StencilMode {
    Inherited,
    Clear,
    Exterior,
    Holes,
    Toggle,
    ApplyOuter,
    ApplyHole,
    ClearScratch,
    Shade,
}
impl StencilMode {
    pub fn state(self, inherited: bool) -> (u32, u32, u32, bool, bool, bool) {
        // read mask, write mask, reference, compare-equal, invert, zero
        match self {
            Self::Inherited if inherited => (3, 0, 1, true, false, false),
            Self::Inherited => (0, 0, 0, false, false, false),
            Self::Clear => (3, 3, 0, false, false, true),
            Self::Exterior => (3, 1, 1, false, false, false),
            Self::Holes => (3, 2, 2, false, false, false),
            Self::Toggle => (2, 2, 0, false, true, false),
            Self::ApplyOuter => (2, 1, 3, true, false, false),
            Self::ApplyHole => (2, 1, 2, true, false, false),
            Self::ClearScratch => (2, 2, 0, false, false, true),
            Self::Shade => (3, 0, 1, true, false, false),
        }
    }
    pub fn color(self) -> bool {
        matches!(self, Self::Inherited | Self::Shade)
    }
}
pub(crate) struct Draw<'a, B = Buffer, A = Atlas> {
    pub uniforms: &'a [u8],
    pub brightness: f32,
    pub pixel_filter: [f32; 2],
    pub pattern_mask: [u32; 16],
    pub vertices: &'a B,
    pub indices: Option<&'a B>,
    pub start: u32,
    pub count: u32,
    pub instances: u32,
    pub rect: Rect,
    pub stencil: StencilMode,
    pub atlas: Option<&'a A>,
}
pub(crate) struct StencilScope<'a> {
    pub active: &'a std::cell::Cell<bool>,
    pub previous: bool,
}
impl Drop for StencilScope<'_> {
    fn drop(&mut self) {
        self.active.set(self.previous);
    }
}

/// One shared tail layout for all native drivers; keep pixel filters and patterns
/// out of per-backend packing code so the platform paths cannot silently diverge.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub(crate) struct MaterialUniforms {
    pub inherited: [f32; 4],
    pub pattern_mask: [u32; 16],
}
const _: () = assert!(size_of::<MaterialUniforms>() == 80);
const _: () = assert!(std::mem::offset_of!(MaterialUniforms, pattern_mask) == 16);
impl MaterialUniforms {
    pub fn identity() -> Self {
        Self {
            inherited: [1.0, 1.0, 0.0, 0.0],
            pattern_mask: [0xffff; 16],
        }
    }
}
impl<B, A> Draw<'_, B, A> {
    pub fn material_uniforms(&self, opacity: f32) -> MaterialUniforms {
        MaterialUniforms {
            inherited: [
                opacity,
                self.brightness,
                self.pixel_filter[0],
                self.pixel_filter[1],
            ],
            pattern_mask: self.pattern_mask,
        }
    }
}

/// Coarse 16x16 screen-space tile mask tracking which regions of the active stencil
/// attachment may contain non-zero values since the last full stencil clear.
/// Disjoint holed copper zones can skip redundant `StencilMode::Clear` quad draws.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StencilDirtyGrid {
    rows: [u16; 16],
}

impl Default for StencilDirtyGrid {
    fn default() -> Self {
        Self::all_dirty()
    }
}

impl StencilDirtyGrid {
    pub const fn clean() -> Self {
        Self { rows: [0; 16] }
    }

    pub const fn all_dirty() -> Self {
        Self {
            rows: [u16::MAX; 16],
        }
    }

    /// Returns `true` if any coarse tile overlapping `rect` may contain non-zero stencil
    /// bits, and marks all overlapping coarse tiles as dirty for subsequent draws.
    pub fn check_and_mark(&mut self, rect: Rect, viewport: [f32; 2]) -> bool {
        let w = viewport[0];
        let h = viewport[1];
        if !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            self.rows = [u16::MAX; 16];
            return true;
        }
        let tile = |coord: i32, extent: f32| -> usize {
            let scaled = (coord.max(0) as f32 / extent * 16.0).floor();
            (scaled as isize).clamp(0, 15) as usize
        };
        let x0 = tile(rect.left, w);
        let x1 = tile(rect.right.saturating_sub(1), w);
        let y0 = tile(rect.top, h);
        let y1 = tile(rect.bottom.saturating_sub(1), h);
        let width = x1 - x0 + 1;
        let mask = (((1u32 << width) - 1) << x0) as u16;
        let mut dirty = false;
        for row in &mut self.rows[y0..=y1] {
            if (*row & mask) != 0 {
                dirty = true;
            }
            *row |= mask;
        }
        dirty
    }
}

#[cfg(test)]
mod stencil_grid_tests {
    use super::*;

    #[test]
    fn disjoint_rects_skip_clear_while_overlapping_rects_require_clear() {
        let mut grid = StencilDirtyGrid::clean();
        let vp = [1600.0, 1600.0];
        let a = Rect {
            left: 10,
            top: 10,
            right: 80,
            bottom: 80,
        };
        let b = Rect {
            left: 500,
            top: 500,
            right: 580,
            bottom: 580,
        };
        let c = Rect {
            left: 50,
            top: 50,
            right: 120,
            bottom: 120,
        };
        assert!(!grid.check_and_mark(a, vp));
        assert!(!grid.check_and_mark(b, vp));
        assert!(grid.check_and_mark(c, vp));
        assert!(grid.check_and_mark(b, vp));
    }

    #[test]
    fn all_dirty_always_requires_clear() {
        let mut grid = StencilDirtyGrid::all_dirty();
        assert!(grid.check_and_mark(
            Rect {
                left: 0,
                top: 0,
                right: 10,
                bottom: 10,
            },
            [128.0, 128.0],
        ));
    }
}
