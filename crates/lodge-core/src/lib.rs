//! Lodge core: the platform-neutral half of the VM manager.
//!
//! The core knows what a VM *is* (its settings, its folder on disk, its disk
//! image) and defines the [`Hypervisor`] trait that each platform implements.
//! It never talks to a hypervisor itself, so it compiles and tests anywhere.

pub mod backend;
pub mod config;
pub mod disk;
pub mod error;
pub mod host;
pub mod library;
pub mod size;

pub use backend::{Capabilities, HostCheck, Hypervisor, RunOptions, VmState};
pub use config::{Arch, DiskFormat, GuestOs, NetworkMode, NewVm, VmConfig};
pub use error::{Error, Result};
pub use library::{Library, VmBundle};
