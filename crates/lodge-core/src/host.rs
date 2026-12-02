//! Facts about the machine Lodge is running on.

use crate::config::Arch;

#[derive(Debug, Clone)]
pub struct HostInfo {
    pub os: &'static str,
    pub arch: Option<Arch>,
    pub logical_cpus: u32,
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
            memory_bytes,
        }
    }
}
