mod config;
mod lock;
mod run;

use std::process::Command;

use objc2_foundation::NSProcessInfo;
use objc2_virtualization::VZVirtualMachine;

use lodge_core::backend::{Capabilities, HostCheck, Hypervisor, RunOptions, VmState};
use lodge_core::config::{Arch, DiskFormat, GuestOs};
use lodge_core::{Error, Result, VmBundle};

pub struct AppleVirtualization;

impl Hypervisor for AppleVirtualization {
    fn name(&self) -> &'static str {
        "Apple Virtualization"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            arch: Arch::host().unwrap_or(Arch::Arm64),
            disk_format: DiskFormat::Raw,
            // Apple's framework boots any UEFI operating system for the host's
            // architecture, but Windows needs a TPM and drivers it doesn't
            // provide, so we only offer Linux (and "other" UEFI systems).
            guests: &[GuestOs::Linux, GuestOs::Other],
            tpm: false,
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
        check
    }

    fn provision(&self, vm: &VmBundle) -> Result<()> {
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
        if let Some(pid) = lock::running_pid(vm) {
            return Err(Error::Backend(format!(
                "'{}' is already running (process {pid})",
                vm.name()
            )));
        }
        run::run_vm(vm, opts)
    }

    fn stop(&self, vm: &VmBundle, force: bool) -> Result<()> {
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

    fn state(&self, vm: &VmBundle) -> Result<VmState> {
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
