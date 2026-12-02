//! macOS backend: Apple's Virtualization framework, called directly from
//! Rust through the `objc2` bindings.
//!
//! Virtualization.framework is Apple's high-level hypervisor API (it sits on
//! top of the lower-level Hypervisor.framework). It gives us virtio disks,
//! networking with NAT, a GPU-backed display view and UEFI firmware, so a
//! Linux ISO boots exactly as it would on a PC. Parallels and UTM use the
//! same framework for their "Apple" VMs.
//!
//! One important difference from Hyper-V: the VM runs *inside our process*.
//! There is no background service, so `lodge start` stays open (with the VM's
//! window) for as long as the VM runs, and `lodge stop` signals that process.

#[cfg(target_os = "macos")]
mod imp;

#[cfg(target_os = "macos")]
pub use imp::AppleVirtualization;
