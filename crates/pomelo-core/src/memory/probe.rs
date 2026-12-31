//! Low-level OS memory pressure and commit-limit probes across macOS, Windows, and Linux.

/// macOS XNU kernel `memorystatus` metrics queried via `sysctlbyname`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MacOsProbe {
    /// `kern.memorystatus_vm_pressure_level`: 1 = Normal, 2 = Warn, 4 = Critical.
    pub vm_pressure_level: Option<i32>,
    /// `kern.memorystatus_level`: system-wide free percentage (`0..=100`), accounting for
    /// compressed pages and purgeable/file-backed caches (same metric as `memory_pressure(1)`).
    pub free_percent: Option<u8>,
}

/// Windows physical and commit-charge metrics from `GlobalMemoryStatusEx`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WindowsProbe {
    pub total_phys: u64,
    pub avail_phys: u64,
    /// Maximum commit limit available to the current process (respects Job Object caps).
    pub total_commit: u64,
    /// Remaining committable bytes (`ullAvailPageFile`) before `VirtualAlloc` fails.
    pub avail_commit: u64,
}

/// Linux kernel Pressure Stall Information (`/proc/pressure/memory`) 10-second averages.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct LinuxPsi {
    /// Percentage of time (`0.0..=100.0`) at least one task stalled reclaiming memory.
    pub some_avg10: f32,
    /// Percentage of time (`0.0..=100.0`) all non-idle tasks stalled thrashing memory.
    pub full_avg10: f32,
}

/// Linux cgroup v1/v2 container limits extracted from `sysinfo::CGroupLimits`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LinuxCgroup {
    pub total_memory: u64,
    pub free_memory: u64,
    pub free_swap: u64,
    pub rss: u64,
}

/// Platform-specific raw signals complementing `sysinfo::System`.
/// All variants are kept unconditionally so every OS's evaluation logic is type-checked and
/// unit-tested on every host platform.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code)]
pub(crate) enum PlatformProbe {
    MacOs(MacOsProbe),
    Windows(Option<WindowsProbe>),
    Linux {
        psi: Option<LinuxPsi>,
        cgroup: Option<LinuxCgroup>,
    },
    Other,
}

/// Parse Linux `/proc/pressure/memory` contents into 10-second stall percentages.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_linux_psi(contents: &str) -> Option<LinuxPsi> {
    let mut some_avg10 = None;
    let mut full_avg10 = None;
    for line in contents.lines() {
        let mut parts = line.split_ascii_whitespace();
        let Some(kind) = parts.next() else {
            continue;
        };
        let avg10 = parts
            .find_map(|token| token.strip_prefix("avg10="))
            .and_then(|value| value.parse::<f32>().ok())
            .filter(|value| value.is_finite() && (0.0..=100.0).contains(value));
        match kind {
            "some" => some_avg10 = avg10,
            "full" => full_avg10 = avg10,
            _ => {}
        }
    }
    if some_avg10.is_none() && full_avg10.is_none() {
        return None;
    }
    Some(LinuxPsi {
        some_avg10: some_avg10.unwrap_or(0.0),
        full_avg10: full_avg10.unwrap_or(0.0),
    })
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn macos_sysctl_i32(name: &core::ffi::CStr) -> Option<i32> {
    let mut value: libc::c_int = 0;
    let mut size = core::mem::size_of::<libc::c_int>();
    // SAFETY: `name` is a valid NUL-terminated C string, `value` points to a stack `c_int`,
    // `size` is initialized to its exact byte size, and `newp` is null (read-only query).
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast::<libc::c_void>(),
            &raw mut size,
            core::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && size == core::mem::size_of::<libc::c_int>() {
        Some(value)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn probe_current(_system: &sysinfo::System) -> PlatformProbe {
    let vm_pressure_level = macos_sysctl_i32(c"kern.memorystatus_vm_pressure_level");
    let free_percent = macos_sysctl_i32(c"kern.memorystatus_level")
        .and_then(|pct| u8::try_from(pct).ok())
        .filter(|&pct| pct <= 100);
    PlatformProbe::MacOs(MacOsProbe {
        vm_pressure_level,
        free_percent,
    })
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn query_windows_memory_status() -> Option<WindowsProbe> {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: core::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is a valid stack `MEMORYSTATUSEX` whose `dwLength` matches its exact size.
    unsafe { GlobalMemoryStatusEx(&raw mut status).ok()? };
    Some(WindowsProbe {
        total_phys: status.ullTotalPhys,
        avail_phys: status.ullAvailPhys,
        total_commit: status.ullTotalPageFile,
        avail_commit: status.ullAvailPageFile,
    })
}

#[cfg(target_os = "windows")]
pub(crate) fn probe_current(_system: &sysinfo::System) -> PlatformProbe {
    PlatformProbe::Windows(query_windows_memory_status())
}

#[cfg(target_os = "linux")]
pub(crate) fn probe_current(system: &sysinfo::System) -> PlatformProbe {
    let psi = std::fs::read_to_string("/proc/pressure/memory")
        .ok()
        .as_deref()
        .and_then(parse_linux_psi);
    let cgroup = system.cgroup_limits().map(|limits| LinuxCgroup {
        total_memory: limits.total_memory,
        free_memory: limits.free_memory,
        free_swap: limits.free_swap,
        rss: limits.rss,
    });
    PlatformProbe::Linux { psi, cgroup }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub(crate) fn probe_current(_system: &sysinfo::System) -> PlatformProbe {
    PlatformProbe::Other
}
