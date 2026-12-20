//! Cached run-length encoded base color overrides (net colors, hidden nets, object colors)
//! per uploaded chunk. Eliminates per-frame per-instance BTreeMap scans when custom net
//! colors or hidden nets are active.

use super::super::ObjectColors;
use pomelo_core::{
    display::{BoardDisplay, DisplayCategory as Category},
    model::NetId,
    selection::SelectedObject,
};
use std::{ops::Range, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ColorOverride {
    Default,
    Hidden,
    Rgb([f32; 3]),
}

impl ColorOverride {
    pub(super) fn resolve(
        display: Option<&BoardDisplay>,
        object_colors: Option<&ObjectColors>,
        object: SelectedObject,
        net: NetId,
    ) -> Self {
        if display.is_some_and(|d| !d.net_visible(net)) {
            return Self::Hidden;
        }
        if let Some(&rgb) = object_colors.and_then(|colors| colors.get(&object)) {
            return Self::Rgb(rgb);
        }
        let category = match object {
            SelectedObject::Segment(_) => Category::Trace,
            SelectedObject::Pin(_) => Category::Pin,
            SelectedObject::Via(_) => Category::Via,
            SelectedObject::Zone(_) => Category::Zone,
            SelectedObject::Drawing(_) => Category::Drawing,
            SelectedObject::Placement(_) => Category::Placement,
        };
        if let Some(color) = display.and_then(|d| d.appearance.net_material(net, category)) {
            let [r, g, b, _] = color.rgba();
            return Self::Rgb([r, g, b]);
        }
        Self::Default
    }

    pub(super) fn rgba(self, opacity: f32) -> Option<[f32; 4]> {
        match self {
            Self::Default => None,
            Self::Hidden => Some([0.0; 4]),
            Self::Rgb([r, g, b]) => Some([r, g, b, opacity]),
        }
    }
}

#[derive(Clone)]
pub(super) struct ColorOverrideKey {
    display: Option<Arc<BoardDisplay>>,
    object_colors: Option<Arc<ObjectColors>>,
}

impl ColorOverrideKey {
    pub(super) fn new(
        display: &Option<Arc<BoardDisplay>>,
        object_colors: &Option<Arc<ObjectColors>>,
    ) -> Self {
        Self {
            display: display.clone(),
            object_colors: object_colors.clone(),
        }
    }

    pub(super) fn matches(
        &self,
        display: &Option<Arc<BoardDisplay>>,
        object_colors: &Option<Arc<ObjectColors>>,
    ) -> bool {
        opt_arc_ptr_eq(&self.display, display) && opt_arc_ptr_eq(&self.object_colors, object_colors)
    }
}

fn opt_arc_ptr_eq<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Run {
    start: u32,
    end: u32,
    override_color: ColorOverride,
}

pub(super) struct ColorRuns {
    runs: Vec<Run>,
}

impl ColorRuns {
    pub(super) fn build(
        count: usize,
        mut resolve: impl FnMut(usize) -> ColorOverride,
    ) -> anyhow::Result<Self> {
        let mut runs: Vec<Run> = Vec::new();
        for index in 0..count {
            let color = resolve(index);
            if let Some(last) = runs
                .last_mut()
                .filter(|run| run.override_color == color && run.end == index as u32)
            {
                last.end = index as u32 + 1;
            } else {
                runs.try_reserve(1)?;
                runs.push(Run {
                    start: index as u32,
                    end: index as u32 + 1,
                    override_color: color,
                });
            }
        }
        Ok(Self { runs })
    }

    /// Visits every contiguous run intersecting local `range` in source order.
    pub(super) fn visit(
        &self,
        range: Range<usize>,
        mut emit: impl FnMut(Range<usize>, ColorOverride) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if range.is_empty() || self.runs.is_empty() {
            return Ok(());
        }
        let first = self
            .runs
            .partition_point(|run| (run.end as usize) <= range.start);
        for run in &self.runs[first..] {
            let run_start = run.start as usize;
            if run_start >= range.end {
                break;
            }
            let start = run_start.max(range.start);
            let end = (run.end as usize).min(range.end);
            if start < end {
                emit(start..end, run.override_color)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn run_count(&self) -> usize {
        self.runs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_runs_coalesce_adjacent_matches_and_slice_arbitrary_ranges() {
        let palette = [
            ColorOverride::Default,
            ColorOverride::Rgb([1.0, 0.0, 0.0]),
            ColorOverride::Hidden,
            ColorOverride::Rgb([0.0, 1.0, 0.0]),
        ];
        let values: Vec<ColorOverride> = (0..1000)
            .map(|i| palette[(i / 17) % palette.len()])
            .collect();
        let runs = ColorRuns::build(values.len(), |i| values[i]).unwrap();
        assert_eq!(runs.run_count(), 1000usize.div_ceil(17));

        for range in [0..0, 0..1, 15..20, 17..34, 100..500, 0..1000, 999..1000] {
            let mut visited = Vec::new();
            runs.visit(range.clone(), |sub, color| {
                for idx in sub {
                    visited.push((idx, color));
                }
                Ok(())
            })
            .unwrap();
            let expected: Vec<_> = range.clone().map(|i| (i, values[i])).collect();
            assert_eq!(visited, expected, "range={range:?}");
        }
    }

    #[test]
    fn uniform_chunk_collapses_to_single_run() {
        let runs = ColorRuns::build(16_384, |_| ColorOverride::Default).unwrap();
        assert_eq!(runs.run_count(), 1);
    }
}
