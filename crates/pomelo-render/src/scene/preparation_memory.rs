//! Unified shared CPU allowances and incremental reservations for geometry preparation.
use crate::tracks::PrepareError;
use pomelo_core::memory::{
    MemoryBudget, MemoryPressure, MemoryReservation, SystemMemorySampler, SystemMemorySnapshot,
};

pub struct PreparationMemory {
    budget: MemoryBudget,
    /// Lazily initialized only on the coordinator that refreshes OS telemetry; worker clones
    /// operating on a shared `MemoryBudget` pay zero `sysinfo` allocation overhead.
    sampler: Option<SystemMemorySampler>,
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

impl PreparationMemory {
    pub fn new(budget: MemoryBudget) -> Self {
        Self {
            budget,
            sampler: None,
        }
    }

    /// Refresh cross-platform capacity ceilings and native OS pressure signals on the shared
    /// [`MemoryBudget`], returning the evaluated snapshot.
    pub fn refresh_system(&mut self) -> SystemMemorySnapshot {
        let sampler = self.sampler.get_or_insert_with(SystemMemorySampler::new);
        let snapshot = sampler.sample(self.budget.used());
        self.budget.apply_snapshot(snapshot);
        snapshot
    }

    /// Refresh system telemetry and return remaining unreserved bytes in the shared budget.
    pub fn refresh_available(&mut self) -> usize {
        self.refresh_system();
        self.budget.available()
    }

    pub fn pressure(&self) -> MemoryPressure {
        self.budget.pressure()
    }

    pub fn constrained_by_pressure(&self) -> bool {
        self.budget.constrained_by_pressure()
    }

    fn map_limit_error(&self, used_before: usize, actual: usize, limit: usize) -> PrepareError {
        if self.budget.constrained_by_pressure() {
            // `MemoryLimit::actual` is `used_before + requested`; strip `used_before` when
            // `actual` came from `MemoryBudget` so the diagnostic reports what this stage needed
            // versus how much headroom remained.
            let needed = if limit == self.budget.limit() && actual > used_before {
                actual - used_before
            } else {
                actual
            };
            let available = limit.saturating_sub(used_before);
            PrepareError::MemoryPressure {
                actual: needed,
                available,
            }
        } else {
            PrepareError::Limit { actual, limit }
        }
    }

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
        let mut reservation = MemoryReservation::empty(&self.budget);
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

    pub fn prepare<T: PreparedGeometry>(
        &mut self,
        build: impl FnOnce(usize) -> Result<T, PrepareError>,
        allocation_bytes: impl FnOnce(&T) -> usize,
    ) -> Result<T, PrepareError> {
        let allowance = self.refresh_available();
        self.prepare_bounded(allowance, build, allocation_bytes)
    }

    /// Prepare geometry against the shared `MemoryBudget` using an upfront stage estimate or
    /// incremental [`MemoryReservation::grow`] calls inside `build`, rather than locking out 100%
    /// of remaining pool capacity.
    ///
    /// Sibling worker threads share the full pool without artificial `1/3` lane caps, so skewed
    /// large boards (e.g. 85% copper, 10% pads, 5% tracks) succeed in a single parallel pass while
    /// preserving a strict global byte ceiling.
    pub fn prepare_stage<T: PreparedGeometry>(
        &self,
        estimated_bytes: usize,
        build: impl FnOnce(&mut MemoryReservation, usize) -> Result<T, PrepareError>,
        allocation_bytes: impl FnOnce(&T) -> usize,
    ) -> Result<T, PrepareError> {
        let used_before = self.budget.used();
        let mut reservation = self
            .budget
            .reserve(estimated_bytes)
            .map_err(|e| self.map_limit_error(used_before, e.actual, e.limit))?;
        let stage_ceiling = reservation.bytes().saturating_add(self.budget.available());
        let mut prepared = build(&mut reservation, stage_ceiling).map_err(|error| match error {
            PrepareError::Limit { actual, limit } => {
                if self.budget.constrained_by_pressure() {
                    PrepareError::MemoryPressure {
                        actual,
                        available: limit,
                    }
                } else {
                    let other_used = self.budget.limit().saturating_sub(limit);
                    PrepareError::Limit {
                        actual: other_used.saturating_add(actual),
                        limit: self.budget.limit(),
                    }
                }
            }
            other => other,
        })?;
        let used_for_resize = self.budget.used().saturating_sub(reservation.bytes());
        reservation
            .resize(allocation_bytes(&prepared))
            .map_err(|e| self.map_limit_error(used_for_resize, e.actual, e.limit))?;
        prepared.attach_reservation(reservation);
        Ok(prepared)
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

    /// Build geometry under an explicit ceiling while holding that ceiling's grant through
    /// construction, resizing down to retained bytes upon completion.
    pub fn prepare_bounded<T: PreparedGeometry>(
        &mut self,
        max_bytes: usize,
        build: impl FnOnce(usize) -> Result<T, PrepareError>,
        allocation_bytes: impl FnOnce(&T) -> usize,
    ) -> Result<T, PrepareError> {
        let used_before = self.budget.used();
        let allowance = self.budget.available().min(max_bytes);
        let mut reservation = self
            .budget
            .reserve(allowance)
            .map_err(|e| self.map_limit_error(used_before, e.actual, e.limit))?;
        let mut prepared = build(allowance).map_err(|error| match error {
            PrepareError::Limit { actual, limit } => {
                if self.budget.constrained_by_pressure() {
                    PrepareError::MemoryPressure {
                        actual,
                        available: limit,
                    }
                } else {
                    PrepareError::Limit { actual, limit }
                }
            }
            other => other,
        })?;
        let used_for_resize = self.budget.used().saturating_sub(reservation.bytes());
        reservation
            .resize(allocation_bytes(&prepared))
            .map_err(|e| self.map_limit_error(used_for_resize, e.actual, e.limit))?;
        prepared.attach_reservation(reservation);
        Ok(prepared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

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
    fn skewed_parallel_lanes_share_one_pool_without_artificial_third_caps() {
        // 1000 B total pool: simultaneous peak estimates are 90 B (tracks) + 760 B (copper, 76% >
        // old 1/3 lane cap of 333 B!) + 150 B (pads) = 1000 B, shrinking to 80 + 750 + 150 = 980 B.
        let budget = MemoryBudget::new(1000);
        let barrier = Barrier::new(3);
        let (tracks, copper, pads) = std::thread::scope(|scope| {
            let b1 = budget.clone();
            let sync = &barrier;
            let t1 = scope.spawn(move || {
                let mem = PreparationMemory::new(b1);
                sync.wait();
                mem.prepare_stage(90, |_, _| Ok(Allocation::new(80)), |a| a.bytes)
                    .unwrap()
            });
            let b2 = budget.clone();
            let t2 = scope.spawn(move || {
                let mem = PreparationMemory::new(b2);
                sync.wait();
                mem.prepare_stage(760, |_, _| Ok(Allocation::new(750)), |a| a.bytes)
                    .unwrap()
            });
            let b3 = budget.clone();
            let t3 = scope.spawn(move || {
                let mem = PreparationMemory::new(b3);
                sync.wait();
                mem.prepare_stage(
                    0,
                    |res, _| {
                        res.grow(150).map_err(|e| PrepareError::Limit {
                            actual: e.actual,
                            limit: e.limit,
                        })?;
                        Ok(Allocation::new(150))
                    },
                    |a| a.bytes,
                )
                .unwrap()
            });
            (t1.join().unwrap(), t2.join().unwrap(), t3.join().unwrap())
        });
        assert_eq!(budget.used(), 80 + 750 + 150);
        // Any additional overdraw beyond 1000 B is strictly rejected.
        let extra = PreparationMemory::new(budget.clone());
        assert!(matches!(
            extra.prepare_stage::<Allocation>(30, |_, _| Ok(Allocation::new(30)), |a| a.bytes),
            Err(PrepareError::Limit {
                actual: 1010,
                limit: 1000
            })
        ));
        drop((tracks, copper, pads));
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn pressure_state_propagates_across_cloned_worker_budgets() {
        let budget = MemoryBudget::new(0);
        budget.set_constrained_by_pressure(true);
        // Simulate a worker thread constructing its own `PreparationMemory` from a cloned budget.
        let worker_budget = budget.clone();
        let error = std::thread::spawn(move || {
            let mem = PreparationMemory::new(worker_budget);
            mem.prepare_stage::<Allocation>(
                14_486_144,
                |_, allowance| {
                    Err(PrepareError::Limit {
                        actual: 14_486_144,
                        limit: allowance,
                    })
                },
                |value| value.bytes,
            )
            .err()
            .unwrap()
        })
        .join()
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
    fn unconstrained_budget_overflow_still_reports_geometry_limit() {
        let budget = MemoryBudget::new(10_000_000);
        let mem = PreparationMemory::new(budget);
        let error = mem
            .prepare_stage::<Allocation>(
                14_486_144,
                |_, _| Ok(Allocation::new(14_486_144)),
                |a| a.bytes,
            )
            .err()
            .unwrap();
        assert!(matches!(
            error,
            PrepareError::Limit {
                actual: 14_486_144,
                limit: 10_000_000
            }
        ));
        assert_eq!(&*error.diagnostic().code, "RENDER_PREPARE_LIMIT");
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
