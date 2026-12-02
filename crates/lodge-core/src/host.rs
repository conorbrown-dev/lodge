//! Facts about the machine Lodge is running on.

use crate::config::Arch;

#[derive(Debug, Clone)]
pub struct HostInfo {
    pub os: &'static str,
    pub arch: Option<Arch>,
    pub logical_cpus: u32,
    /// Apple Silicon's fast "performance" cores, as opposed to its
    /// power-saving "efficiency" cores. `None` elsewhere.
    pub performance_cpus: Option<u32>,
    pub memory_bytes: u64,
}

impl HostInfo {
    pub fn detect() -> Self {
        // 0 means "unknown"; validation skips memory checks in that case.
        let memory_bytes = sysinfo::System::new()
            .map(|mut sys| {
                sys.refresh_memory();
                sys.total_memory()
            })
            .unwrap_or(0);
        Self {
            os: std::env::consts::OS,
            arch: Arch::host(),
            logical_cpus: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1),
            performance_cpus: performance_cpus(),
            memory_bytes,
        }
    }

    /// A sensible CPU count for a Windows VM on this machine: the
    /// performance cores minus two, which stay free for macOS, QEMU's own
    /// disk and display threads and the window you're typing into. A vCPU
    /// that lands on an efficiency core runs at a fraction of the speed, and
    /// Windows can't tell, so giving it more vCPUs than fast cores makes it
    /// slower, not faster.
    pub fn suggested_windows_cpus(&self) -> Option<u32> {
        self.performance_cpus.map(|p| p.saturating_sub(2).clamp(2, 8))
    }
}

#[cfg(target_os = "macos")]
fn performance_cpus() -> Option<u32> {
    // `hw.perflevel0` is the fastest core type on Apple Silicon.
    let mut value: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    let name = c"hw.perflevel0.physicalcpu";
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut value as *mut i32).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && value > 0).then_some(value as u32)
}

#[cfg(not(target_os = "macos"))]
fn performance_cpus() -> Option<u32> {
    None
}
