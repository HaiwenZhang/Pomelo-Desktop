//! Cross-platform memory capacity ceilings and pressure evaluation.
//!
//! Design principles (modeled after DuckDB, Apache DataFusion, Chromium, and Firefox):
//! 1. **Steady-state budget ceiling (`75%` of effective RAM)**: never use transient free/available
//!    RAM as a hard gatekeeper on healthy systems. Operating systems reclaim page cache, compress
//!    inactive pages, and swap background processes on demand when a large board is imported.
//! 2. **Hard OS boundary awareness**: respect Linux container `cgroup` limits and Windows
//!    `ullAvailPageFile` (commit limit headroom) so allocations fail gracefully before hitting
//!    hard OS/container process termination.
//! 3. **Native three-level pressure (`Normal` / `Moderate` / `Critical`)**: use OS-native signals
//!    (macOS XNU `memorystatus`, Windows commit/physical watermarks, Linux PSI + `MemAvailable`)
//!    to shed caches and scale down parallel scratch threads under `Moderate` pressure, and only
//!    restrict large new allocations under `Critical` distress.

use super::probe::{LinuxCgroup, LinuxPsi, MacOsProbe, PlatformProbe, WindowsProbe, probe_current};
use std::sync::{Mutex, OnceLock};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const MISSING_TELEMETRY_ALLOWANCE: u64 = 512 * MIB;
const MISSING_TELEMETRY_CAP: u64 = 2 * GIB;
/// Emergency growth allowance permitted even during `Critical` pressure so small boards (~tens of
/// MiB) can still attempt `try_reserve` while multi-hundred-MiB/GiB imports fail fast and safely.
const CRITICAL_GROWTH_MAX: u64 = 64 * MIB;

/// Normalized OS-wide memory pressure level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryPressure {
    /// Comfortable headroom; run full parallelism and keep caches warm.
    Normal,
    /// Active compression or reclaim; allow imports, shrink opportunistic caches, and reduce
    /// high-scratch worker concurrency.
    Moderate,
    /// Severe OS distress (kernel critical signal, PSI thrashing, or commit exhaustion); tighten
    /// new growth and report limit failures as system memory pressure.
    Critical,
}

/// Evaluated capacity ceilings and pressure state for one refresh cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMemorySnapshot {
    /// Effective physical/container RAM in bytes (`0` only when OS telemetry is unavailable).
    pub effective_total: u64,
    /// Steady-state geometry budget ceiling (75% of `effective_total`, or explicit user override).
    pub steady_ceiling: usize,
    /// Active ceiling to apply to [`super::MemoryBudget::set_limit`]. Equals `steady_ceiling`
    /// under `Normal` and `Moderate` pressure unless bounded by Windows commit space or a no-swap
    /// Linux cgroup container.
    pub budget_ceiling: usize,
    /// Opportunistic headroom for reusable GPU caches and parallel triangulation worker sizing,
    /// automatically scaled down under `Moderate` and `Critical` pressure.
    pub cache_headroom: u64,
    /// Maximum single GPU buffer upload allowance.
    pub upload_ceiling: usize,
    /// Current OS memory pressure level.
    pub pressure: MemoryPressure,
    /// `true` when `budget_ceiling` was tightened below `steady_ceiling` by OS memory pressure,
    /// Windows commit exhaustion, or hard cgroup exhaustion (so limit errors should report
    /// `RENDER_PREPARE_MEMORY_PRESSURE` rather than blaming the board size).
    pub constrained_by_pressure: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RawTelemetry {
    pub total_memory: u64,
    pub available_memory: u64,
    pub used_memory: u64,
    pub free_swap: u64,
    pub user_limit_override: Option<u64>,
    pub platform: PlatformProbe,
}

/// Stateful sampler owning a reusable `sysinfo::System` handle.
pub struct SystemMemorySampler {
    system: sysinfo::System,
    user_limit_override: Option<u64>,
}

impl Default for SystemMemorySampler {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemMemorySampler {
    pub fn new() -> Self {
        Self {
            system: sysinfo::System::new(),
            user_limit_override: env_budget_override_bytes(),
        }
    }

    /// Override the steady-state geometry budget ceiling (pass `None` to restore automatic 75%).
    pub fn set_user_limit_override(&mut self, bytes: Option<u64>) {
        self.user_limit_override = bytes.filter(|&b| b > 0);
    }

    /// Refresh OS memory telemetry and compute ceilings given `used_in_budget` currently reserved.
    pub fn sample(&mut self, used_in_budget: usize) -> SystemMemorySnapshot {
        self.system.refresh_memory();
        let platform = probe_current(&self.system);
        evaluate_telemetry(
            used_in_budget,
            RawTelemetry {
                total_memory: self.system.total_memory(),
                available_memory: self.system.available_memory(),
                used_memory: self.system.used_memory(),
                free_swap: self.system.free_swap(),
                user_limit_override: self.user_limit_override,
                platform,
            },
        )
    }
}

/// Sample system memory using a shared process-wide sampler (convenient for one-shot callers such
/// as import worker sizing and GPU cache checks).
pub fn sample_system_memory(used_in_budget: usize) -> SystemMemorySnapshot {
    static GLOBAL_SAMPLER: OnceLock<Mutex<SystemMemorySampler>> = OnceLock::new();
    let mutex = GLOBAL_SAMPLER.get_or_init(|| Mutex::new(SystemMemorySampler::new()));
    let mut sampler = mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    sampler.sample(used_in_budget)
}

fn env_budget_override_bytes() -> Option<u64> {
    let raw = std::env::var("POMELO_GEOMETRY_BUDGET_MB").ok()?;
    let megabytes = raw.trim().parse::<u64>().ok()?;
    megabytes.checked_mul(MIB).filter(|&bytes| bytes > 0)
}

fn to_usize_saturating(bytes: u64) -> usize {
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

/// 75% of effective physical/container memory (`total - total / 4`), bounded by addressable space.
fn default_steady_ceiling_u64(effective_total: u64) -> u64 {
    // On 32-bit targets, also keep below half of usize::MAX.
    let arch_cap = (usize::MAX as u64) - (usize::MAX as u64) / 4;
    (effective_total - effective_total / 4).min(arch_cap)
}

pub(crate) fn evaluate_telemetry(used_in_budget: usize, raw: RawTelemetry) -> SystemMemorySnapshot {
    let used_u64 = used_in_budget as u64;

    let (effective_total, raw_cache_headroom, hard_growth_cap, pressure) = match raw.platform {
        PlatformProbe::MacOs(macos) => evaluate_macos(&raw, macos),
        PlatformProbe::Windows(win) => evaluate_windows(&raw, win),
        PlatformProbe::Linux { psi, cgroup } => evaluate_linux(&raw, psi, cgroup),
        PlatformProbe::Other => evaluate_generic(&raw),
    };

    // Missing telemetry fallback: keep bounded growth rather than treating 0 as either 0 B or ∞.
    if effective_total == 0 {
        let fallback_limit = to_usize_saturating(
            used_u64
                .saturating_add(MISSING_TELEMETRY_ALLOWANCE)
                .min(MISSING_TELEMETRY_CAP),
        );
        let ceiling = raw
            .user_limit_override
            .map_or(fallback_limit, to_usize_saturating);
        return SystemMemorySnapshot {
            effective_total: 0,
            steady_ceiling: ceiling,
            budget_ceiling: ceiling,
            cache_headroom: MISSING_TELEMETRY_ALLOWANCE,
            upload_ceiling: (ceiling / 2).max(to_usize_saturating(256 * MIB)),
            pressure: MemoryPressure::Normal,
            constrained_by_pressure: false,
        };
    }

    let steady_u64 = raw
        .user_limit_override
        .unwrap_or_else(|| default_steady_ceiling_u64(effective_total));

    // Apply hard OS growth boundary (Windows commit limit or no-swap Linux cgroup) when present.
    let mut active_u64 = match hard_growth_cap {
        Some(max_additional) => steady_u64.min(used_u64.saturating_add(max_additional)),
        None => steady_u64,
    };

    // Under Critical OS distress, restrict new growth to a small emergency window so tiny boards
    // can still try_reserve while large imports fail fast with RENDER_PREPARE_MEMORY_PRESSURE.
    if pressure == MemoryPressure::Critical {
        let critical_window = (effective_total / 16).min(CRITICAL_GROWTH_MAX);
        let allowed_window =
            hard_growth_cap.map_or(critical_window, |cap| critical_window.min(cap));
        active_u64 = active_u64.min(used_u64.saturating_add(allowed_window));
    }

    let steady_ceiling = to_usize_saturating(steady_u64);
    let budget_ceiling = to_usize_saturating(active_u64);
    let constrained_by_pressure =
        pressure == MemoryPressure::Critical || budget_ceiling < steady_ceiling;

    let cache_headroom = match pressure {
        MemoryPressure::Normal => raw_cache_headroom,
        MemoryPressure::Moderate => raw_cache_headroom / 2,
        MemoryPressure::Critical => 0,
    };

    let remaining_budget = budget_ceiling.saturating_sub(used_in_budget);
    let upload_ceiling = match pressure {
        MemoryPressure::Critical => remaining_budget / 2,
        MemoryPressure::Normal | MemoryPressure::Moderate => {
            (budget_ceiling / 2).max(to_usize_saturating(cache_headroom / 2))
        }
    };

    SystemMemorySnapshot {
        effective_total,
        steady_ceiling,
        budget_ceiling,
        cache_headroom,
        upload_ceiling,
        pressure,
        constrained_by_pressure,
    }
}

fn evaluate_macos(
    raw: &RawTelemetry,
    macos: MacOsProbe,
) -> (u64, u64, Option<u64>, MemoryPressure) {
    let total = raw.total_memory;
    if total == 0 {
        return (0, 0, None, MemoryPressure::Normal);
    }

    // Kernel `memorystatus_vm_pressure_level` (1 = Normal, 2 = Warn, 4 = Critical) is authoritative
    // on macOS because XNU accounts for compressor efficiency, file cache, and swap rate.
    let pressure = match macos.vm_pressure_level {
        Some(level) if level >= 4 => MemoryPressure::Critical,
        Some(2..=3) => MemoryPressure::Moderate,
        Some(1) => MemoryPressure::Normal,
        _ => match macos.free_percent {
            Some(pct) if pct <= 5 => MemoryPressure::Critical,
            Some(pct) if pct <= 15 => MemoryPressure::Moderate,
            Some(_) => MemoryPressure::Normal,
            None => MemoryPressure::Normal,
        },
    };

    // `kern.memorystatus_level` reflects true system-wide free/reclaimable percentage (never
    // poisoned by sysinfo 0.31 subtracting `compressor_page_count` down to 0).
    let sysinfo_reclaimable = raw
        .available_memory
        .max(total.saturating_sub(raw.used_memory))
        .min(total);
    let headroom = match macos.free_percent {
        Some(pct) => ((total / 100).saturating_mul(u64::from(pct)))
            .max(sysinfo_reclaimable)
            .min(total),
        None => sysinfo_reclaimable.max((total / 8).min(512 * MIB)),
    };

    // macOS grows compressed memory and dynamic swapfiles automatically, so there is no fixed
    // commit ceiling comparable to Windows `CommitLimit`.
    (total, headroom, None, pressure)
}

fn evaluate_windows(
    raw: &RawTelemetry,
    win: Option<WindowsProbe>,
) -> (u64, u64, Option<u64>, MemoryPressure) {
    let Some(win) = win.filter(|w| w.total_phys > 0) else {
        // Fallback when running under tests or if GlobalMemoryStatusEx is unavailable.
        let total = raw.total_memory;
        if total == 0 {
            return (0, 0, None, MemoryPressure::Normal);
        }
        // Estimate remaining commit space from sysinfo physical + free swap when swap is reported.
        let approx_commit = raw.available_memory.saturating_add(raw.free_swap);
        let pressure = if approx_commit < 256 * MIB {
            MemoryPressure::Critical
        } else if raw.available_memory < (total / 16).min(512 * MIB) {
            MemoryPressure::Moderate
        } else {
            MemoryPressure::Normal
        };
        return (total, raw.available_memory.min(total), None, pressure);
    };

    let total = win.total_phys;
    // Leave a safety margin of commit space so Win32/UI/GPU-driver threads never fail VirtualAlloc.
    let commit_margin = (total / 32).clamp(128 * MIB, 512 * MIB);
    let safe_commit_growth = win.avail_commit.saturating_sub(commit_margin);

    let critical_phys = (total / 32).clamp(64 * MIB, 256 * MIB);
    let moderate_phys = (total / 16).clamp(128 * MIB, 512 * MIB);
    let moderate_commit = (total / 8).clamp(256 * MIB, GIB);

    let pressure = if win.avail_commit < commit_margin.max(256 * MIB)
        || (win.avail_phys < critical_phys && win.avail_commit < 512 * MIB)
    {
        MemoryPressure::Critical
    } else if win.avail_commit < moderate_commit || win.avail_phys < moderate_phys {
        MemoryPressure::Moderate
    } else {
        MemoryPressure::Normal
    };

    let headroom = win.avail_phys.min(win.avail_commit).min(total);
    (total, headroom, Some(safe_commit_growth), pressure)
}

fn evaluate_linux(
    raw: &RawTelemetry,
    psi: Option<LinuxPsi>,
    cgroup: Option<LinuxCgroup>,
) -> (u64, u64, Option<u64>, MemoryPressure) {
    let host_total = raw.total_memory;
    if host_total == 0 {
        return (0, 0, None, MemoryPressure::Normal);
    }

    // Detect active container limits (`cgroup.total_memory < host_total`).
    // Inside a cgroup, `memory.current` includes reclaimable file cache, whereas `rss` tracks
    // anonymous memory; `total - rss` avoids mistaking container page cache for unfreeable RAM.
    let cgroup_constrained =
        cgroup.filter(|cg| cg.total_memory > 0 && cg.total_memory < host_total);
    let (effective_total, effective_available, effective_swap, hard_growth_cap) =
        if let Some(cg) = cgroup_constrained {
            let cg_reclaimable = cg.total_memory.saturating_sub(cg.rss).max(cg.free_memory);
            let avail = raw.available_memory.min(cg_reclaimable);
            let swap = raw.free_swap.min(cg.free_swap);
            // If swap is disabled in the container, exceeding the cgroup limit triggers SIGKILL.
            let hard_cap = (swap == 0).then(|| {
                let margin = (cg.total_memory / 32).clamp(64 * MIB, 256 * MIB);
                avail.saturating_sub(margin)
            });
            (cg.total_memory, avail, swap, hard_cap)
        } else {
            (
                host_total,
                raw.available_memory.min(host_total),
                raw.free_swap,
                None,
            )
        };

    let critical_avail = (effective_total / 32).clamp(64 * MIB, 256 * MIB);
    let moderate_avail = (effective_total / 12).clamp(128 * MIB, 768 * MIB);

    let psi_pressure = match psi {
        Some(p) if p.full_avg10 >= 25.0 => MemoryPressure::Critical,
        Some(p) if p.full_avg10 >= 5.0 || p.some_avg10 >= 30.0 => MemoryPressure::Moderate,
        _ => MemoryPressure::Normal,
    };

    let mem_pressure = if effective_available < critical_avail && effective_swap < 256 * MIB {
        MemoryPressure::Critical
    } else if effective_available < moderate_avail {
        MemoryPressure::Moderate
    } else {
        MemoryPressure::Normal
    };

    let pressure = psi_pressure.max(mem_pressure);
    (
        effective_total,
        effective_available,
        hard_growth_cap,
        pressure,
    )
}

fn evaluate_generic(raw: &RawTelemetry) -> (u64, u64, Option<u64>, MemoryPressure) {
    let total = raw.total_memory;
    if total == 0 {
        return (0, 0, None, MemoryPressure::Normal);
    }
    let avail = raw.available_memory.min(total);
    let pressure = if avail < (total / 32).min(128 * MIB) && raw.free_swap < 128 * MIB {
        MemoryPressure::Critical
    } else if avail < (total / 12).min(512 * MIB) {
        MemoryPressure::Moderate
    } else {
        MemoryPressure::Normal
    };
    (total, avail, None, pressure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::probe::parse_linux_psi;

    #[test]
    fn macos_heavy_compression_retains_75_percent_steady_budget_and_normal_pressure() {
        // Reproduces the exact user report: 16 GiB Mac, 6.06 GiB in compressor so sysinfo reports
        // available = 0 and used = 16 GiB, while XNU vm_pressure_level = 1 (Normal) and 56% free.
        let snap = evaluate_telemetry(
            0,
            RawTelemetry {
                total_memory: 16 * GIB,
                available_memory: 0,
                used_memory: 16 * GIB,
                free_swap: 512 * MIB,
                user_limit_override: None,
                platform: PlatformProbe::MacOs(MacOsProbe {
                    vm_pressure_level: Some(1),
                    free_percent: Some(56),
                }),
            },
        );
        assert_eq!(snap.pressure, MemoryPressure::Normal);
        assert_eq!(snap.budget_ceiling, (12 * GIB) as usize);
        assert!(!snap.constrained_by_pressure);
        assert!(snap.cache_headroom >= 8 * GIB);
    }

    #[test]
    fn macos_moderate_warning_allows_large_boards_while_halving_cache_headroom() {
        let snap = evaluate_telemetry(
            0,
            RawTelemetry {
                total_memory: 16 * GIB,
                available_memory: 0,
                used_memory: 15 * GIB,
                free_swap: 256 * MIB,
                user_limit_override: None,
                platform: PlatformProbe::MacOs(MacOsProbe {
                    vm_pressure_level: Some(2),
                    free_percent: Some(20),
                }),
            },
        );
        assert_eq!(snap.pressure, MemoryPressure::Moderate);
        // Large boards (e.g. 6 GiB) can still import by letting XNU compress/swap background apps.
        assert_eq!(snap.budget_ceiling, (12 * GIB) as usize);
        assert!(!snap.constrained_by_pressure);
        // Opportunistic caches/workers scale down by half.
        assert!(snap.cache_headroom <= 2 * GIB);
    }

    #[test]
    fn macos_critical_kernel_pressure_allows_small_boards_but_flags_large_ones_as_pressure() {
        let snap = evaluate_telemetry(
            0,
            RawTelemetry {
                total_memory: 16 * GIB,
                available_memory: 0,
                used_memory: 16 * GIB,
                free_swap: 0,
                user_limit_override: None,
                platform: PlatformProbe::MacOs(MacOsProbe {
                    vm_pressure_level: Some(4),
                    free_percent: Some(2),
                }),
            },
        );
        assert_eq!(snap.pressure, MemoryPressure::Critical);
        assert!(snap.constrained_by_pressure);
        // 14.4 MB board still fits inside the 64 MiB emergency window; 500 MB board is blocked.
        assert_eq!(snap.budget_ceiling, (64 * MIB) as usize);
        assert_eq!(snap.cache_headroom, 0);
    }

    #[test]
    fn windows_allows_large_boards_via_pagefile_commit_headroom_even_when_phys_ram_is_busy() {
        // 16 GiB Windows PC where background browsers use 13.5 GiB physical RAM (avail_phys = 2.5 GiB),
        // but pagefile gives 18 GiB remaining commit space. A 8 GiB large board must be allowed!
        let snap = evaluate_telemetry(
            0,
            RawTelemetry {
                total_memory: 16 * GIB,
                available_memory: 2560 * MIB,
                used_memory: 13_824 * MIB,
                free_swap: 16 * GIB,
                user_limit_override: None,
                platform: PlatformProbe::Windows(Some(WindowsProbe {
                    total_phys: 16 * GIB,
                    avail_phys: 2560 * MIB,
                    total_commit: 32 * GIB,
                    avail_commit: 18 * GIB,
                })),
            },
        );
        assert_eq!(snap.pressure, MemoryPressure::Normal);
        assert_eq!(snap.budget_ceiling, (12 * GIB) as usize);
        assert!(!snap.constrained_by_pressure);
    }

    #[test]
    fn windows_low_commit_limit_caps_ceiling_before_virtualalloc_exhaustion_and_flags_pressure() {
        // 16 GiB Windows PC with pagefile disabled and only 700 MiB commit space left.
        let snap = evaluate_telemetry(
            0,
            RawTelemetry {
                total_memory: 16 * GIB,
                available_memory: 700 * MIB,
                used_memory: 15 * GIB,
                free_swap: 0,
                user_limit_override: None,
                platform: PlatformProbe::Windows(Some(WindowsProbe {
                    total_phys: 16 * GIB,
                    avail_phys: 700 * MIB,
                    total_commit: 16 * GIB,
                    avail_commit: 700 * MIB,
                })),
            },
        );
        // 700 MiB - 512 MiB safety margin = 188 MiB: 14 MB small board still fits, 500 MB board
        // fails gracefully with constrained_by_pressure = true!
        assert_eq!(snap.budget_ceiling, (188 * MIB) as usize);
        assert!(snap.constrained_by_pressure);
    }

    #[test]
    fn linux_cgroup_container_respects_container_cap_without_penalizing_page_cache() {
        // 64 GiB host running a 4 GiB Docker container that has 3 GiB file page cache + 512 MiB RSS,
        // and swap disabled. Reclaimable container memory is 3.5 GiB, not 512 MiB!
        let snap = evaluate_telemetry(
            0,
            RawTelemetry {
                total_memory: 64 * GIB,
                available_memory: 40 * GIB,
                used_memory: 24 * GIB,
                free_swap: 0,
                user_limit_override: None,
                platform: PlatformProbe::Linux {
                    psi: parse_linux_psi(
                        "some avg10=0.50 avg60=0.20 avg300=0.10 total=1200\n\
                         full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
                    ),
                    cgroup: Some(LinuxCgroup {
                        total_memory: 4 * GIB,
                        free_memory: 512 * MIB,
                        free_swap: 0,
                        rss: 512 * MIB,
                    }),
                },
            },
        );
        assert_eq!(snap.effective_total, 4 * GIB);
        assert_eq!(snap.pressure, MemoryPressure::Normal);
        assert_eq!(snap.budget_ceiling, (3 * GIB) as usize);
        assert!(!snap.constrained_by_pressure);
    }

    #[test]
    fn linux_psi_thrashing_triggers_critical_pressure() {
        let psi = parse_linux_psi(
            "some avg10=62.15 avg60=40.00 avg300=12.00 total=99999\n\
             full avg10=31.40 avg60=18.00 avg300=5.00 total=44444\n",
        );
        assert_eq!(
            psi,
            Some(LinuxPsi {
                some_avg10: 62.15,
                full_avg10: 31.40,
            })
        );
        let snap = evaluate_telemetry(
            0,
            RawTelemetry {
                total_memory: 16 * GIB,
                available_memory: 2 * GIB,
                used_memory: 14 * GIB,
                free_swap: 4 * GIB,
                user_limit_override: None,
                platform: PlatformProbe::Linux { psi, cgroup: None },
            },
        );
        assert_eq!(snap.pressure, MemoryPressure::Critical);
        assert!(snap.constrained_by_pressure);
        assert_eq!(snap.budget_ceiling, (64 * MIB) as usize);
    }

    #[test]
    fn missing_telemetry_keeps_bounded_fallback() {
        let snap = evaluate_telemetry(
            0,
            RawTelemetry {
                total_memory: 0,
                available_memory: 0,
                used_memory: 0,
                free_swap: 0,
                user_limit_override: None,
                platform: PlatformProbe::Other,
            },
        );
        assert_eq!(snap.budget_ceiling, (512 * MIB) as usize);
        assert!(!snap.constrained_by_pressure);
    }

    #[test]
    fn live_system_probe_returns_sane_nonzero_budget() {
        let snap = sample_system_memory(0);
        assert!(snap.budget_ceiling >= (64 * MIB) as usize);
        if snap.effective_total > 0 && snap.pressure != MemoryPressure::Critical {
            assert!(snap.budget_ceiling <= snap.steady_ceiling);
        }
    }
}
