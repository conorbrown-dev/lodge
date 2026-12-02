//! Windows backend: real Hyper-V VMs, managed through Hyper-V's PowerShell
//! module. See `script.rs` for why, and the README for the road to a fully
//! native Rust backend (Host Compute Service API).

pub mod runner;
pub mod script;

use lodge_core::backend::{Capabilities, HostCheck, Hypervisor, RunOptions, VmState};
use lodge_core::config::{Arch, DiskFormat, GuestOs};
use lodge_core::{Error, Result, VmBundle};

pub struct HyperV;

impl Hypervisor for HyperV {
    fn name(&self) -> &'static str {
        "Hyper-V"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            arch: Arch::host().unwrap_or(Arch::X86_64),
            disk_format: DiskFormat::Vhdx,
            guests: &[GuestOs::Windows, GuestOs::Linux, GuestOs::Other],
            tpm: true,
            secure_boot: true,
        }
    }

    fn check_host(&self) -> HostCheck {
        let mut check = HostCheck::default();
        match runner::run(&script::check_host()) {
            Ok(text) => {
                for line in text.lines() {
                    match line.split_once('|') {
                        Some(("OK", msg)) => check.pass(msg),
                        Some(("FAIL", msg)) => check.fail(msg),
                        _ => {}
                    }
                }
            }
            Err(e) => check.fail(format!("couldn't run the Hyper-V checks: {e}")),
        }
        check
    }

    fn provision(&self, vm: &VmBundle) -> Result<()> {
        runner::run(&script::provision(vm)?).map(drop)
    }

    fn apply_settings(&self, vm: &VmBundle) -> Result<()> {
        runner::run(&script::apply_settings(vm)?).map(drop)
    }

    fn start(&self, vm: &VmBundle, opts: &RunOptions) -> Result<()> {
        let hv_name = script::hyperv_name(&vm.config);
        if !opts.headless {
            // Open the console first so the very first boot screen is visible;
            // Windows ISOs show "Press any key to boot from CD" for only a few
            // seconds. vmconnect waits for the VM if it isn't running yet.
            open_console(&hv_name)?;
        }
        runner::run(&script::start(vm))?;
        if opts.headless {
            println!(
                "Started without a window. The serial console is on {} (connect with PuTTY: Serial, that path, 115200).",
                script::serial_pipe(&vm.config)
            );
        }
        Ok(())
    }

    fn stop(&self, vm: &VmBundle, force: bool) -> Result<()> {
        runner::run(&script::stop(vm, force)).map(drop).map_err(|e| {
            if force {
                e
            } else {
                Error::Backend(format!(
                    "{e}\nThe guest may not support a clean shutdown request yet; `lodge stop {} --force` turns it off.",
                    vm.name()
                ))
            }
        })
    }

    fn suspend(&self, vm: &VmBundle) -> Result<String> {
        runner::run(&script::suspend(vm))?;
        Ok(format!(
            "Suspended '{}'. `lodge start {}` resumes it.",
            vm.name(),
            vm.name()
        ))
    }

    fn state(&self, vm: &VmBundle) -> Result<VmState> {
        let out = runner::run(&script::state(vm))?;
        Ok(map_state(out.trim()))
    }

    fn destroy(&self, vm: &VmBundle) -> Result<()> {
        runner::run(&script::destroy(vm)).map(drop)
    }
}

/// Hyper-V's state names (Microsoft.HyperV.PowerShell.VMState) to ours.
pub fn map_state(s: &str) -> VmState {
    match s {
        "Off" => VmState::Stopped,
        "Running" => VmState::Running,
        "Starting" => VmState::Starting,
        "Stopping" | "Saving" | "Pausing" => VmState::Stopping,
        // A saved VM still owns its memory image, so treat it like paused.
        "Paused" => VmState::Paused,
        "Saved" => VmState::Suspended,
        "Missing" => VmState::Other("missing from Hyper-V".into()),
        other => VmState::Other(other.to_lowercase()),
    }
}

#[cfg(windows)]
fn open_console(hv_name: &str) -> Result<()> {
    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    let exe = std::path::Path::new(&windir)
        .join("System32")
        .join("vmconnect.exe");
    std::process::Command::new(exe)
        .args(["localhost", hv_name])
        .spawn()
        .map(drop)
        .map_err(|e| Error::Backend(format!("couldn't open the VM window (vmconnect.exe): {e}")))
}

#[cfg(not(windows))]
fn open_console(_hv_name: &str) -> Result<()> {
    Err(Error::Unsupported("Hyper-V is only available on Windows".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_states() {
        assert_eq!(map_state("Off"), VmState::Stopped);
        assert_eq!(map_state("Running"), VmState::Running);
        assert!(map_state("Saved").is_active());
        assert!(!map_state("Missing").is_active());
    }
}
