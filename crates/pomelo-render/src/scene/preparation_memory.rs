//! Adaptive shared CPU allowances for native geometry preparation.
use crate::tracks::PrepareError;
use pomelo_core::memory::{MemoryBudget, MemoryReservation};

pub struct PreparationMemory {
    budget: MemoryBudget,
    system: sysinfo::System,
    /// Set when the last telemetry refresh reported less reclaimable memory than
    /// [`pressure_floor`], so limit failures are reported as memory pressure
    /// rather than as an oversized board.
    under_pressure: bool,
}

/// Geometry whose reservation follows its allocation through every Arc owner.
/// Only native preparation outputs implement this sealed trait.
pub trait PreparedGeometry: sealed::Sealed {}

mod sealed {
    use super::MemoryReservation;
    pub trait Sealed {
        fn attach_reservation(&mut self, reservation: MemoryReservation);
    }
}

macro_rules! tracked_geometry {
    ($($geometry:ty),+ $(,)?) => { $(
        impl sealed::Sealed for $geometry {
            fn attach_reservation(&mut self, reservation: MemoryReservation) {
                self.memory_reservation = Some(reservation);
            }
        }
        impl PreparedGeometry for $geometry {}
    )+ };
}
tracked_geometry!(
    crate::tracks::PreparedTracks,
    crate::copper::PreparedCopper,
    crate::pads::PreparedPads
);
impl sealed::Sealed for crate::drills::PreparedDrills {
    fn attach_reservation(&mut self, reservation: MemoryReservation) {
        sealed::Sealed::attach_reservation(&mut self.geometry, reservation);
    }
}
impl PreparedGeometry for crate::drills::PreparedDrills {}

const PRESSURE_FLOOR_CAP: u64 = 512 * 1024 * 1024;

/// Smallest amount of memory considered "reasonably available": an eighth of
/// physical RAM, capped at 512 MiB.
fn pressure_floor(total: u64) -> u64 {
    (total / 8).min(PRESSURE_FLOOR_CAP)
}

/// Effective available memory plus whether telemetry reported memory pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AvailableMemory {
    pub bytes: u64,
    pub under_pressure: bool,
}

// `sysinfo 0.31` on macOS subtracts `compressor_page_count` from `free + inactive + purgeable`,
// under-reporting available RAM by several GiB. `total - used` equals `free + inactive` (true
// immediately reclaimable memory) on most systems, but when the compressor holds more pages than
// are reclaimable both values saturate to 0 even though macOS can still decompress/swap to
// satisfy small allocations. Keep a nonzero floor there so a heavily compressed (but healthy)
// system does not collapse the geometry budget to 0 B.
fn resolve_available_memory(
    total: u64,
    available: u64,
    used: u64,
    apply_floor: bool,
) -> AvailableMemory {
    let reported = if apply_floor {
        available.max(total.saturating_sub(used))
    } else {
        available
    }
    .min(total);
    let floor = pressure_floor(total);
    let under_pressure = total != 0 && reported < floor;
    let bytes = if apply_floor {
        reported.max(floor)
    } else {
        reported
    };
    AvailableMemory {
        bytes,
        under_pressure,
    }
}

pub(crate) fn available_memory(system: &sysinfo::System) -> AvailableMemory {
    resolve_available_memory(
        system.total_memory(),
        system.available_memory(),
        system.used_memory(),
        cfg!(target_os = "macos"),
    )
}

#[cfg(any(test, feature = "native-gpu"))]
pub(crate) fn effective_available_memory(system: &sysinfo::System) -> u64 {
    available_memory(system).bytes
}

// Leave half the physical memory outside this managed pool and a quarter of
// currently available memory for untracked application/OS work. Missing resource
// telemetry retains a bounded fallback rather than treating zero as infinite RAM.
fn adaptive_limit(used: usize, total: u64, available: u64) -> usize {
    if total == 0 {
        return used
            .saturating_add(512 * 1024 * 1024)
            .min(2 * 1024 * 1024 * 1024);
    }
    let total = usize::try_from(total).unwrap_or(usize::MAX);
    let available = usize::try_from(available).unwrap_or(usize::MAX).min(total);
    (total / 2).min(used.saturating_add(available - available / 4))
}

impl PreparationMemory {
    pub fn prepare_board3d(
        &mut self,
        board: &pomelo_core::model::BoardScene,
        preview: super::board3d::PreviewStackup,
        cancel: &pomelo_core::task::CancellationToken,
    ) -> Result<super::board3d::PreparedBoard3d, super::solid::SolidPrepareError> {
        self.prepare_board3d_layers(board, preview, None, cancel)
    }

    pub fn prepare_board3d_layers(
        &mut self,
        board: &pomelo_core::model::BoardScene,
        preview: super::board3d::PreviewStackup,
        included_layers: Option<&std::collections::BTreeSet<pomelo_core::model::LayerId>>,
        cancel: &pomelo_core::task::CancellationToken,
    ) -> Result<super::board3d::PreparedBoard3d, super::solid::SolidPrepareError> {
        use super::{board3d::PreparedBoard3d, solid::SolidPrepareError};
        use pomelo_core::geometry3d::solid::{SolidError, SolidLimits};
        let allowance = self.refresh_available();
        let error = |e: pomelo_core::memory::MemoryLimit| {
            SolidPrepareError::Scene(SolidError::Limit {
                resource: "shared preparation bytes",
                actual: e.actual,
                limit: e.limit,
            })
        };
        let mut reservation = self.budget.reserve(allowance).map_err(error)?;
        let limits = SolidLimits {
            max_allocation_bytes: allowance,
            ..Default::default()
        };
        let mut scene = if let Some(layers) = included_layers {
            PreparedBoard3d::preview_layers(board, preview, layers, limits, cancel)?
        } else {
            PreparedBoard3d::preview(board, preview, limits, cancel)?
        };
        reservation
            .resize(scene.allocation_bytes())
            .map_err(error)?;
        scene.memory_reservation = Some(reservation);
        Ok(scene)
    }

    pub fn prepare_tracks(
        &mut self,
        build: impl FnOnce(
            crate::tracks::TraceLimits,
        ) -> Result<crate::tracks::PreparedTracks, PrepareError>,
    ) -> Result<crate::tracks::PreparedTracks, PrepareError> {
        self.prepare(
            |bytes| {
                build(crate::tracks::TraceLimits {
                    max_instances: u32::MAX as usize,
                    max_bytes: bytes,
                })
            },
            crate::tracks::PreparedTracks::allocation_bytes,
        )
    }
    pub fn prepare_copper(
        &mut self,
        build: impl FnOnce(
            crate::copper::CopperLimits,
        ) -> Result<crate::copper::PreparedCopper, PrepareError>,
    ) -> Result<crate::copper::PreparedCopper, PrepareError> {
        self.prepare(
            |bytes| {
                build(crate::copper::CopperLimits {
                    max_vertices: u32::MAX as usize,
                    max_indices: u32::MAX as usize,
                    max_zones: u32::MAX as usize,
                    max_bytes: bytes,
                })
            },
            crate::copper::PreparedCopper::allocation_bytes,
        )
    }
    pub fn prepare_pads(
        &mut self,
        build: impl FnOnce(crate::pads::PadLimits) -> Result<crate::pads::PreparedPads, PrepareError>,
    ) -> Result<crate::pads::PreparedPads, PrepareError> {
        self.prepare(
            |bytes| {
                build(crate::pads::PadLimits {
                    max_pads: u32::MAX as usize,
                    max_bytes: bytes,
                })
            },
            crate::pads::PreparedPads::allocation_bytes,
        )
    }
    pub fn new(budget: MemoryBudget) -> Self {
        Self {
            budget,
            system: sysinfo::System::new(),
            under_pressure: false,
        }
    }

    pub fn refresh_available(&mut self) -> usize {
        self.system.refresh_memory();
        let available = available_memory(&self.system);
        self.under_pressure = available.under_pressure;
        self.budget.set_limit(adaptive_limit(
            self.budget.used(),
            self.system.total_memory(),
            available.bytes,
        ));
        self.budget.available()
    }

    /// Whether the last [`Self::refresh_available`] observed system memory pressure.
    pub fn under_pressure(&self) -> bool {
        self.under_pressure
    }

    pub fn prepare<T: PreparedGeometry>(
        &mut self,
        build: impl FnOnce(usize) -> Result<T, PrepareError>,
        allocation_bytes: impl FnOnce(&T) -> usize,
    ) -> Result<T, PrepareError> {
        let allowance = self.refresh_available();
        self.prepare_bounded(allowance, build, allocation_bytes)
    }

    #[cfg(test)]
    fn prepare_reserved<T: PreparedGeometry>(
        &mut self,
        build: impl FnOnce(usize) -> Result<T, PrepareError>,
        allocation_bytes: impl FnOnce(&T) -> usize,
    ) -> Result<T, PrepareError> {
        let allowance = self.budget.available();
        self.prepare_bounded(allowance, build, allocation_bytes)
    }

    /// Build geometry under an explicit ceiling (e.g., a disjoint parallel share)
    /// without starving sibling threads sharing the same `MemoryBudget`.
    pub fn prepare_bounded<T: PreparedGeometry>(
        &mut self,
        max_bytes: usize,
        build: impl FnOnce(usize) -> Result<T, PrepareError>,
        allocation_bytes: impl FnOnce(&T) -> usize,
    ) -> Result<T, PrepareError> {
        let allowance = self.budget.available().min(max_bytes);
        let under_pressure = self.under_pressure;
        let limit_error = move |actual: usize, limit: usize| {
            if under_pressure {
                PrepareError::MemoryPressure {
                    actual,
                    available: limit,
                }
            } else {
                PrepareError::Limit { actual, limit }
            }
        };
        // Hold the grant through construction, including temporary allocations.
        // A failed/cancelled builder automatically returns its whole grant.
        let mut reservation = self
            .budget
            .reserve(allowance)
            .map_err(|error| limit_error(error.actual, error.limit))?;
        let mut prepared = build(allowance).map_err(|error| match error {
            PrepareError::Limit { actual, limit } => limit_error(actual, limit),
            other => other,
        })?;
        reservation
            .resize(allocation_bytes(&prepared))
            .map_err(|error| limit_error(error.actual, error.limit))?;
        prepared.attach_reservation(reservation);
        Ok(prepared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    struct Allocation {
        bytes: usize,
        memory_reservation: Option<MemoryReservation>,
    }
    impl Allocation {
        fn new(bytes: usize) -> Self {
            Self {
                bytes,
                memory_reservation: None,
            }
        }
    }
    tracked_geometry!(Allocation);
    #[test]
    fn resource_allowance_grows_with_headroom_and_shrinks_under_pressure() {
        assert_eq!(adaptive_limit(100, 1000, 800), 500);
        assert_eq!(adaptive_limit(100, 1000, 200), 250);
        assert_eq!(adaptive_limit(400, 1000, 0), 400);
        assert_eq!(adaptive_limit(600, 1000, 100), 500);
        assert!(adaptive_limit(0, 0, 0) <= 2 * 1024 * 1024 * 1024);
    }

    #[test]
    fn effective_available_memory_is_bounded_by_total_ram() {
        let mut system = sysinfo::System::new();
        system.refresh_memory();
        let avail = effective_available_memory(&system);
        assert!(avail <= system.total_memory());
        assert!(avail >= system.available_memory().min(system.total_memory()));
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn macos_compressor_saturation_keeps_a_nonzero_budget() {
        // sysinfo reports available = 0 and used = total when compressed pages exceed
        // free + inactive + purgeable (16 GiB machine, ~6 GiB compressed).
        let memory = resolve_available_memory(16 * GIB, 0, 16 * GIB, true);
        assert_eq!(memory.bytes, 512 * 1024 * 1024);
        assert!(memory.under_pressure);
        let limit = adaptive_limit(0, 16 * GIB, memory.bytes);
        assert!(limit >= 14_486_144, "small boards must still fit: {limit}");

        // Small machines get an eighth of RAM rather than the 512 MiB cap.
        assert_eq!(
            resolve_available_memory(2 * GIB, 0, 2 * GIB, true).bytes,
            GIB / 4
        );
        // Healthy telemetry is passed through unchanged.
        let healthy = resolve_available_memory(16 * GIB, 3 * GIB, 10 * GIB, true);
        assert_eq!(healthy.bytes, 6 * GIB);
        assert!(!healthy.under_pressure);
    }

    #[test]
    fn other_platforms_report_pressure_without_inflating_telemetry() {
        let memory = resolve_available_memory(16 * GIB, 0, 16 * GIB, false);
        assert_eq!(memory.bytes, 0);
        assert!(memory.under_pressure);
        // Missing telemetry is handled by adaptive_limit's fallback, not as pressure.
        assert!(!resolve_available_memory(0, 0, 0, false).under_pressure);
    }

    #[test]
    fn limit_failures_under_memory_pressure_are_reported_as_pressure() {
        let budget = MemoryBudget::new(0);
        let mut controller = PreparationMemory::new(budget);
        controller.under_pressure = true;
        let error = controller
            .prepare_reserved::<Allocation>(
                |allowance| {
                    Err(PrepareError::Limit {
                        actual: 14_486_144,
                        limit: allowance,
                    })
                },
                |value| value.bytes,
            )
            .err()
            .unwrap();
        assert!(matches!(
            error,
            PrepareError::MemoryPressure {
                actual: 14_486_144,
                available: 0
            }
        ));
        assert_eq!(&*error.diagnostic().code, "RENDER_PREPARE_MEMORY_PRESSURE");
    }

    #[test]
    fn native_geometry_remains_charged_until_the_last_pending_frame_releases_it() {
        use bytemuck::Zeroable;
        let budget = MemoryBudget::new(128);
        let mut controller = PreparationMemory::new(budget.clone());
        let source = controller
            .prepare_reserved(
                |_| {
                    Ok(crate::tracks::PreparedTracks {
                        placements: false,
                        instances: vec![crate::tracks::TraceInstance::zeroed()],
                        batches: vec![],
                        memory_reservation: None,
                    })
                },
                crate::tracks::PreparedTracks::allocation_bytes,
            )
            .unwrap();
        let document_source = Arc::new(source);
        let pending_frame = Arc::clone(&document_source);
        drop(controller);
        drop(document_source);
        assert_eq!(budget.used(), 128);
        assert!(budget.reserve(1).is_err());
        drop(pending_frame);
        assert_eq!(budget.used(), 0);
        assert!(budget.reserve(128).is_ok());
    }

    #[test]
    fn document_residency_survives_stage_failure_and_returns_on_close() {
        let budget = MemoryBudget::new(100);
        let mut first = PreparationMemory::new(budget.clone());
        let first_geometry = first
            .prepare_reserved(
                |allowance| {
                    assert_eq!(allowance, 100);
                    Ok(Allocation::new(60))
                },
                |value| value.bytes,
            )
            .unwrap();
        let mut second = PreparationMemory::new(budget.clone());
        assert!(matches!(
            second.prepare_reserved::<Allocation>(
                |allowance| {
                    assert_eq!(allowance, 40);
                    Err(PrepareError::Cancelled)
                },
                |value| value.bytes
            ),
            Err(PrepareError::Cancelled)
        ));
        assert_eq!(budget.used(), 60);
        let second_geometry = second
            .prepare_reserved(|_| Ok(Allocation::new(30)), |value| value.bytes)
            .unwrap();
        assert_eq!(budget.used(), 90);
        drop(first);
        assert_eq!(budget.used(), 90);
        let document_geometry = Arc::new(first_geometry);
        let pending_frame = Arc::clone(&document_geometry);
        drop(document_geometry);
        assert_eq!(budget.used(), 90);
        drop(pending_frame);
        assert_eq!(budget.used(), 30);
        drop(second);
        assert_eq!(budget.used(), 30);
        drop(second_geometry);
        assert_eq!(budget.used(), 0);
    }
}
