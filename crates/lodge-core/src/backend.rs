//! The contract every platform backend fulfils.
//!
//! Think of `Hypervisor` like an interface in C#: the CLI (and later a GUI)
//! only ever talks to `dyn Hypervisor`, and the build picks the macOS or
//! Windows implementation at compile time. Adding Linux/KVM later means
//! writing one more implementation, not touching the CLI.

use crate::config::{Arch, DiskFormat, GuestOs, VmConfig};
use crate::error::{Error, Result};
use crate::host::HostInfo;
use crate::library::VmBundle;
use crate::size::format_size;

/// What a backend can do on this kind of host.
#[derive(Debug, Clone)]
pub struct Capabilities {
    pub arch: Arch,
    pub disk_format: DiskFormat,
    pub guests: &'static [GuestOs],
    pub tpm: bool,
    pub secure_boot: bool,
}

/// How a `lodge doctor` line reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    /// Something only some VMs need (e.g. QEMU for Windows on a Mac).
    Warn,
    Fail,
}

/// One line of `lodge doctor` output.
#[derive(Debug, Clone)]
pub struct Finding {
    pub level: Level,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct HostCheck {
    pub findings: Vec<Finding>,
}

impl HostCheck {
    fn push(&mut self, level: Level, msg: impl Into<String>) {
        self.findings.push(Finding {
            level,
            message: msg.into(),
        });
    }
    pub fn pass(&mut self, msg: impl Into<String>) {
        self.push(Level::Ok, msg);
    }
    pub fn warn(&mut self, msg: impl Into<String>) {
        self.push(Level::Warn, msg);
    }
    pub fn fail(&mut self, msg: impl Into<String>) {
        self.push(Level::Fail, msg);
    }
    /// Ready unless something failed; warnings only affect some VMs.
    pub fn ready(&self) -> bool {
        self.findings.iter().all(|f| f.level != Level::Fail)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmState {
    Stopped,
    Starting,
    Running,
    Paused,
    /// Saved to disk mid-run; the next start picks up where it left off.
    Suspended,
    Stopping,
    Other(String),
}

impl VmState {
    /// True while the VM holds resources (memory, disk locks), so it can't
    /// be edited or deleted.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            VmState::Starting | VmState::Running | VmState::Paused | VmState::Suspended | VmState::Stopping
        )
    }
}

impl std::fmt::Display for VmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmState::Stopped => f.write_str("stopped"),
            VmState::Starting => f.write_str("starting"),
            VmState::Running => f.write_str("running"),
            VmState::Paused => f.write_str("paused"),
            VmState::Suspended => f.write_str("suspended"),
            VmState::Stopping => f.write_str("stopping"),
            VmState::Other(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// No display window; the guest's serial console is wired to this
    /// terminal instead. Useful for Linux servers.
    pub headless: bool,
}

pub trait Hypervisor {
    /// Short human name, e.g. "Apple Virtualization".
    fn name(&self) -> &'static str;
    /// The engine that runs this particular VM, when a backend has more
    /// than one (the Mac uses QEMU for Windows guests).
    fn engine(&self, _cfg: &VmConfig) -> &'static str {
        self.name()
    }
    fn capabilities(&self) -> Capabilities;
    /// Everything `lodge doctor` checks: OS version, hypervisor enabled,
    /// permissions, signing.
    fn check_host(&self) -> HostCheck;
    /// Called once, right after the VM folder and `vm.toml` exist. Creates
    /// the disk and registers the VM with the hypervisor if it needs that.
    fn provision(&self, vm: &VmBundle) -> Result<()>;
    /// Pushes changed settings (CPUs, memory, ISO) to the hypervisor. Only
    /// called while the VM is stopped.
    fn apply_settings(&self, vm: &VmBundle) -> Result<()>;
    /// Boots the VM. On macOS this blocks and shows the VM's window until the
    /// guest shuts down; on Windows it starts the VM and opens its console.
    fn start(&self, vm: &VmBundle, opts: &RunOptions) -> Result<()>;
    /// Asks the guest to shut down, or pulls the plug if `force`.
    fn stop(&self, vm: &VmBundle, force: bool) -> Result<()>;
    /// Saves the running VM's memory and devices to disk and stops it; the
    /// next start resumes exactly where it was, open windows and all.
    fn suspend(&self, _vm: &VmBundle) -> Result<String> {
        Err(crate::Error::Unsupported(format!(
            "{} can't suspend VMs yet",
            self.name()
        )))
    }
    fn state(&self, vm: &VmBundle) -> Result<VmState>;
    /// Unregisters the VM from the hypervisor. The core deletes the folder
    /// afterwards.
    fn destroy(&self, vm: &VmBundle) -> Result<()>;
}

/// Checks a config against this host and backend before we create or start
/// anything. Returns warnings that shouldn't block (e.g. lots of memory).
pub fn validate_for_host(cfg: &VmConfig, caps: &Capabilities, host: &HostInfo) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    if cfg.arch != caps.arch {
        return Err(Error::Invalid(format!(
            "this VM is built for {} but this computer runs {} guests; hardware virtualization can't cross architectures",
            cfg.arch, caps.arch
        )));
    }
    if !caps.guests.contains(&cfg.guest) {
        let list: Vec<String> = caps.guests.iter().map(|g| g.to_string()).collect();
        return Err(Error::Invalid(format!(
            "{} guests aren't supported on this host yet (supported: {})",
            cfg.guest,
            list.join(", ")
        )));
    }
    if cfg.cpus > host.logical_cpus {
        return Err(Error::Invalid(format!(
            "{} CPUs requested but this computer has {}",
            cfg.cpus, host.logical_cpus
        )));
    }
    if host.memory_bytes > 0 && cfg.memory_bytes >= host.memory_bytes {
        return Err(Error::Invalid(format!(
            "{} of memory requested but this computer has {}",
            format_size(cfg.memory_bytes),
            format_size(host.memory_bytes)
        )));
    }
    if host.memory_bytes > 0 && cfg.memory_bytes > host.memory_bytes / 4 * 3 {
        warnings.push(format!(
            "{} is over three quarters of this computer's memory; the host may slow down",
            format_size(cfg.memory_bytes)
        ));
    }
    if cfg.tpm && !caps.tpm {
        warnings.push("this host can't give the VM a TPM; Windows 11 setup will refuse to install".into());
    }
    Ok(warnings)
}

/// Stand-in used on hosts Lodge doesn't support yet (e.g. Linux) and in tests. It lets
/// you create, list and delete VM folders, which is what the tests use, but
/// refuses to start anything.
pub struct NoHypervisor;

impl Hypervisor for NoHypervisor {
    fn name(&self) -> &'static str {
        "none"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            arch: Arch::host().unwrap_or(Arch::X86_64),
            disk_format: DiskFormat::Raw,
            guests: &[GuestOs::Linux, GuestOs::Windows, GuestOs::Other],
            tpm: false,
            secure_boot: false,
        }
    }
    fn check_host(&self) -> HostCheck {
        let mut c = HostCheck::default();
        c.fail("no hypervisor backend is in use (Lodge supports macOS and Windows hosts)");
        c
    }
    fn provision(&self, vm: &VmBundle) -> Result<()> {
        crate::disk::create_sparse_raw(&vm.disk_path(), vm.config.disk.size_bytes)
    }
    fn apply_settings(&self, _vm: &VmBundle) -> Result<()> {
        Ok(())
    }
    fn start(&self, _vm: &VmBundle, _opts: &RunOptions) -> Result<()> {
        Err(Error::Unsupported(
            "no hypervisor backend is in use here (Lodge supports macOS and Windows hosts)".into(),
        ))
    }
    fn stop(&self, _vm: &VmBundle, _force: bool) -> Result<()> {
        Ok(())
    }
    fn state(&self, _vm: &VmBundle) -> Result<VmState> {
        Ok(VmState::Stopped)
    }
    fn destroy(&self, _vm: &VmBundle) -> Result<()> {
        Ok(())
    }
}
