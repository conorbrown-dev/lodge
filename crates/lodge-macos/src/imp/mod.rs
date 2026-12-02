mod config;
mod lock;
mod run;

use std::process::Command;

use objc2_foundation::NSProcessInfo;
use objc2_virtualization::VZVirtualMachine;

use lodge_core::backend::{Capabilities, HostCheck, Hypervisor, RunOptions, VmState};
use lodge_core::config::{Arch, DiskFormat, GuestOs, VmConfig};
use lodge_core::{Error, Result, VmBundle};
use lodge_qemu::{Accel, Display, Tools};

/// The Mac backend. It has two engines:
/// - Apple's Virtualization framework for Linux (and other UEFI systems):
///   small, fast, no extra installs.
/// - QEMU for Windows, because Apple's framework has no TPM and only
///   devices Windows has no drivers for. QEMU still runs the guest's CPU
///   at full speed through Apple's Hypervisor framework.
pub struct MacHost;

fn arch() -> Arch {
    Arch::host().unwrap_or(Arch::Arm64)
}

fn uses_qemu(cfg: &VmConfig) -> bool {
    lodge_qemu::prefers_qemu(cfg.guest)
}

impl Hypervisor for MacHost {
    fn name(&self) -> &'static str {
        "Apple Virtualization (QEMU for Windows)"
    }

    fn engine(&self, cfg: &VmConfig) -> &'static str {
        if uses_qemu(cfg) {
            "QEMU"
        } else {
            "Apple Virtualization"
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            arch: arch(),
            disk_format: DiskFormat::Raw,
            guests: &[GuestOs::Linux, GuestOs::Windows, GuestOs::Other],
            // Windows VMs (QEMU) get a TPM; `provision` refuses one for
            // Apple-framework VMs.
            tpm: true,
            secure_boot: false,
        }
    }

    fn check_host(&self) -> HostCheck {
        let mut check = HostCheck::default();
        let v = NSProcessInfo::processInfo().operatingSystemVersion();
        let version = format!("{}.{}.{}", v.majorVersion, v.minorVersion, v.patchVersion);
        if v.majorVersion >= 13 {
            check.pass(format!("macOS {version}"));
        } else {
            check.fail(format!(
                "macOS {version} is too old; Lodge needs macOS 13 Ventura or later (UEFI boot and virtio graphics)"
            ));
        }
        if unsafe { VZVirtualMachine::isSupported() } {
            check.pass("This Mac supports hardware virtualization");
        } else {
            check.fail(
                "This Mac doesn't support Apple's Virtualization framework (are we inside another VM?)",
            );
        }
        match has_entitlement() {
            Some(true) => check.pass("lodge is signed with the virtualization entitlement"),
            Some(false) => check.fail(
                "lodge isn't signed with the virtualization entitlement; run scripts/macos-sign.sh after building",
            ),
            None => check.fail("couldn't check lodge's code signature (codesign not found)"),
        }
        lodge_qemu::check_host(&mut check, arch());
        check
    }

    fn provision(&self, vm: &VmBundle) -> Result<()> {
        if uses_qemu(&vm.config) {
            return lodge_qemu::provision(vm, &Tools::locate(vm.config.arch)?);
        }
        if vm.config.tpm {
            return Err(Error::Unsupported(
                "on a Mac only Windows VMs get a TPM; create this one with --no-tpm".into(),
            ));
        }
        lodge_core::disk::create_sparse_raw(&vm.disk_path(), vm.config.disk.size_bytes)?;
        config::create_firmware_files(vm)
    }

    fn apply_settings(&self, vm: &VmBundle) -> Result<()> {
        // Nothing is registered anywhere: the VM is rebuilt from vm.toml on
        // every start, so a saved settings file is already applied.
        let _ = vm;
        Ok(())
    }

    fn start(&self, vm: &VmBundle, opts: &RunOptions) -> Result<()> {
        if uses_qemu(&vm.config) {
            let display = if opts.headless {
                Display::Serial
            } else {
                Display::Window
            };
            return lodge_qemu::run(vm, &Tools::locate(vm.config.arch)?, Accel::Hvf, display);
        }
        if let Some(pid) = lock::running_pid(vm) {
            return Err(Error::Backend(format!(
                "'{}' is already running (process {pid})",
                vm.name()
            )));
        }
        run::run_vm(vm, opts)
    }

    fn stop(&self, vm: &VmBundle, force: bool) -> Result<()> {
        if uses_qemu(&vm.config) {
            return lodge_qemu::stop(vm, force);
        }
        let pid =
            lock::running_pid(vm).ok_or_else(|| Error::Backend(format!("'{}' isn't running", vm.name())))?;
        // SIGTERM asks the running `lodge start` to press the VM's power
        // button (the guest shuts down cleanly). SIGKILL ends that process,
        // and with it the VM, at once.
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        if unsafe { libc::kill(pid, sig) } != 0 {
            return Err(Error::Backend(format!(
                "couldn't signal process {pid}: {}",
                std::io::Error::last_os_error()
            )));
        }
        if force {
            lock::clear(vm);
        }
        Ok(())
    }

    fn suspend(&self, vm: &VmBundle) -> Result<String> {
        if uses_qemu(&vm.config) {
            return lodge_qemu::suspend(vm);
        }
        Err(Error::Unsupported(
            "suspend works for Windows VMs so far; Linux VMs (Apple's engine) can only shut down".into(),
        ))
    }

    fn state(&self, vm: &VmBundle) -> Result<VmState> {
        if uses_qemu(&vm.config) {
            return Ok(lodge_qemu::state(vm));
        }
        Ok(if lock::running_pid(vm).is_some() {
            VmState::Running
        } else {
            VmState::Stopped
        })
    }

    fn destroy(&self, _vm: &VmBundle) -> Result<()> {
        Ok(())
    }
}

/// Reads our own code signature. Apple only lets a process create VMs if it
/// is signed with `com.apple.security.virtualization`.
fn has_entitlement() -> Option<bool> {
    let exe = std::env::current_exe().ok()?;
    let out = Command::new("/usr/bin/codesign")
        .args(["-d", "--entitlements", "-", "--xml"])
        .arg(exe)
        .output()
        .ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Some(text.contains("com.apple.security.virtualization"))
}
