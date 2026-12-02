//! A QEMU engine for guests that Apple's framework can't run, above all
//! Windows 11 on an Apple Silicon Mac.
//!
//! Apple's Virtualization framework is a ready-made virtual PC with no TPM
//! and only "virtio" devices, which Windows has no drivers for out of the
//! box. QEMU builds the virtual PC itself and offers hardware Windows can
//! install on: an NVMe disk, USB keyboard and tablet, a simple framebuffer
//! display (ramfb) and a TPM 2.0 chip, emulated by the separate `swtpm`
//! program. The CPU still runs at full speed, because QEMU hands it to the
//! host's hypervisor (Hypervisor.framework on a Mac, KVM on Linux).
//!
//! This crate is plain Rust with no Apple or Windows APIs, so its command
//! builder is unit-tested everywhere and the whole engine can be smoke-tested
//! on Linux with QEMU's software CPU (see `tests/smoke.rs`).

mod args;
pub mod iso;
pub mod report;
pub mod tools;
pub mod unattend;

#[cfg(unix)]
mod lock;
#[cfg(unix)]
pub mod qmp;
#[cfg(unix)]
mod run;

pub use args::{Accel, Display, Launch, build_args, prefers_qemu};
pub use tools::{Firmware, Tools};

#[cfg(unix)]
pub use run::{check_host, provision, run, state, stop, suspend};

use std::path::PathBuf;

use lodge_core::VmBundle;

/// The size QEMU's `virt` machine expects for each UEFI flash chip.
pub const FLASH_SIZE: u64 = 64 * 1024 * 1024;

/// Files the QEMU engine keeps next to `vm.toml`.
pub fn firmware_code_path(vm: &VmBundle) -> PathBuf {
    vm.dir.join("firmware-code.fd")
}

/// The UEFI variable store (boot entries live here). Same file name the
/// Apple engine uses.
pub fn firmware_vars_path(vm: &VmBundle) -> PathBuf {
    vm.efi_vars_path()
}

/// swtpm keeps the TPM's state (its keys, and BitLocker's secrets once
/// Windows uses it) in this folder. Deleting it is like swapping the chip.
pub fn tpm_state_dir(vm: &VmBundle) -> PathBuf {
    vm.dir.join("tpm")
}

/// Control sockets live in the temp folder, not the VM folder: macOS limits
/// a socket's path to 104 bytes, and a VM folder under "Application
/// Support" can be longer than that.
pub fn qmp_socket_path(vm: &VmBundle) -> PathBuf {
    std::env::temp_dir().join(format!("lodge-{}-qmp.sock", short_id(vm)))
}

pub fn tpm_socket_path(vm: &VmBundle) -> PathBuf {
    std::env::temp_dir().join(format!("lodge-{}-tpm.sock", short_id(vm)))
}

fn short_id(vm: &VmBundle) -> String {
    vm.config.id.simple().to_string()[..12].to_string()
}

/// Lines of JSON the guest sends back (see `unattend.rs`).
pub fn guest_report_path(vm: &VmBundle) -> PathBuf {
    vm.dir.join("guest-report.log")
}

/// The VM's saved memory and device state while it's suspended.
pub fn suspend_state_path(vm: &VmBundle) -> PathBuf {
    vm.dir.join("suspended.state")
}

/// Notes on how the state above was saved, which resuming has to match.
pub fn suspend_info_path(vm: &VmBundle) -> PathBuf {
    vm.dir.join("suspended.json")
}

/// True while the VM is suspended to disk.
pub fn is_suspended(vm: &VmBundle) -> bool {
    suspend_info_path(vm).is_file() && suspend_state_path(vm).is_file()
}
