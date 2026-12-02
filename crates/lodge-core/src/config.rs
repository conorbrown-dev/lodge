//! The VM's settings file (`vm.toml`).
//!
//! Everything a backend needs to build a virtual machine is described here in
//! plain data. The file is the single source of truth: backends read it, they
//! never keep their own copy of these settings. That keeps the core
//! platform-neutral and means a VM folder can be inspected or edited by hand.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};

/// Bumped whenever the file layout changes in a way older builds can't read.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

/// Which family of operating system will run inside the VM.
///
/// Backends use this to pick sensible firmware settings: for example Hyper-V
/// needs a different Secure Boot certificate for Linux than for Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuestOs {
    Linux,
    Windows,
    Other,
}

impl std::str::FromStr for GuestOs {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "linux" => Ok(Self::Linux),
            "windows" => Ok(Self::Windows),
            "other" => Ok(Self::Other),
            _ => Err(Error::Invalid(format!(
                "unknown guest OS '{s}' (use linux, windows or other)"
            ))),
        }
    }
}

impl std::fmt::Display for GuestOs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::Other => "other",
        })
    }
}

/// CPU architecture. A hardware hypervisor can only run guests built for the
/// same architecture as the host chip, so an Apple Silicon Mac runs ARM64
/// guests and a Ryzen PC runs x86-64 guests. Running the "other" architecture
/// would need full CPU emulation, which is slow and out of scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    Arm64,
    X86_64,
}

impl Arch {
    /// The architecture of the machine this program is running on.
    pub fn host() -> Option<Self> {
        match std::env::consts::ARCH {
            "aarch64" => Some(Self::Arm64),
            "x86_64" => Some(Self::X86_64),
            _ => None,
        }
    }
}

impl std::fmt::Display for Arch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Arm64 => "arm64",
            Self::X86_64 => "x86_64",
        })
    }
}

/// On-disk format of the VM's main hard disk.
///
/// Each hypervisor reads a different format natively: Apple's framework reads
/// raw images, Hyper-V reads VHDX. Using the native one avoids a conversion
/// layer in the hot I/O path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiskFormat {
    Raw,
    Vhdx,
}

impl DiskFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Raw => "img",
            Self::Vhdx => "vhdx",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskConfig {
    /// File name inside the VM folder.
    pub file: String,
    pub size_bytes: u64,
    pub format: DiskFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayConfig {
    pub width: u32,
    pub height: u32,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
        }
    }
}

/// How the VM reaches the network. Only NAT for now: the VM shares the host's
/// connection and needs no extra permissions or switch setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    Nat,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConfig {
    pub mode: NetworkMode,
    /// Fixed MAC address so the guest keeps the same identity (and DHCP
    /// lease) across boots. Filled in by the backend on first start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            mode: NetworkMode::Nat,
            mac_address: None,
        }
    }
}

/// How the main disk is wired into a QEMU VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiskBus {
    /// An emulated NVMe drive. Windows has the driver built in, so it works
    /// with any installer, but every disk request is a trip through a fully
    /// emulated controller, and QEMU can't save the VM's state with it.
    #[default]
    Nvme,
    /// virtio-blk, a disk designed for VMs: far fewer round trips per
    /// request, its own I/O thread, and suspend works. Windows needs the
    /// virtio-win "viostor" driver, which unattended installs load for you.
    Virtio,
}

/// The VM's graphics card under QEMU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Gpu {
    /// A plain framebuffer every OS can draw on, stuck at 800x600 in
    /// Windows. Used while Windows installs.
    #[default]
    Ramfb,
    /// virtio-gpu: any resolution, resizes with the window. Windows needs
    /// the virtio-win "viogpudo" driver.
    Virtio,
}

/// Settings only the QEMU engine uses (Windows VMs on a Mac).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct QemuSettings {
    pub disk_bus: DiskBus,
    pub gpu: Gpu,
    /// Port on this computer (127.0.0.1 only) forwarded to the guest's
    /// Remote Desktop, so `lodge rdp` can connect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rdp_port: Option<u16>,
    /// Windows is still installing itself from Lodge's answer file. While
    /// true, Lodge attaches its setup CD, presses Enter at "Press any key
    /// to boot from CD", and lets the disk skip flushes to speed the install.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub installing: bool,
}

impl QemuSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The complete description of one VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmConfig {
    pub schema_version: u32,
    pub id: Uuid,
    pub name: String,
    pub guest: GuestOs,
    pub arch: Arch,
    pub cpus: u32,
    pub memory_bytes: u64,
    pub disk: DiskConfig,
    /// An installer ISO attached as a removable drive. `None` once ejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_media: Option<PathBuf>,
    /// A second ISO with drivers, e.g. virtio-win for Windows on a Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drivers_media: Option<PathBuf>,
    #[serde(default)]
    pub display: DisplayConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    /// Only meaningful on Hyper-V today; Apple's framework and Lodge's QEMU
    /// setup have no Secure Boot.
    #[serde(default = "default_true")]
    pub secure_boot: bool,
    /// Virtual TPM, needed by Windows 11. Hyper-V on Windows; QEMU with
    /// swtpm for Windows VMs on a Mac.
    #[serde(default)]
    pub tpm: bool,
    #[serde(default, skip_serializing_if = "QemuSettings::is_default")]
    pub qemu: QemuSettings,
}

fn default_true() -> bool {
    true
}

/// Inputs for creating a new VM. Anything left as `None` gets a default that
/// fits the guest OS.
#[derive(Debug, Clone)]
pub struct NewVm {
    pub name: String,
    pub guest: GuestOs,
    pub cpus: Option<u32>,
    pub memory_bytes: Option<u64>,
    pub disk_bytes: Option<u64>,
    pub install_media: Option<PathBuf>,
    pub drivers_media: Option<PathBuf>,
    pub display: Option<DisplayConfig>,
    pub network: NetworkMode,
    pub tpm: Option<bool>,
}

pub const GIB: u64 = 1024 * 1024 * 1024;
pub const MIB: u64 = 1024 * 1024;

impl VmConfig {
    /// Turns a creation request into a full config, filling defaults.
    /// `arch` and `disk_format` come from the backend, because they are facts
    /// about the host, not choices the user makes.
    pub fn from_request(req: NewVm, arch: Arch, disk_format: DiskFormat) -> Result<Self> {
        validate_name(&req.name)?;
        let windows = req.guest == GuestOs::Windows;
        let cfg = Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            id: Uuid::new_v4(),
            name: req.name,
            guest: req.guest,
            arch,
            cpus: req.cpus.unwrap_or(if windows { 4 } else { 2 }),
            memory_bytes: req
                .memory_bytes
                .unwrap_or(if windows { 8 * GIB } else { 4 * GIB }),
            disk: DiskConfig {
                file: format!("disk.{}", disk_format.extension()),
                size_bytes: req
                    .disk_bytes
                    .unwrap_or(if windows { 80 * GIB } else { 40 * GIB }),
                format: disk_format,
            },
            install_media: req.install_media,
            drivers_media: req.drivers_media,
            display: req.display.unwrap_or_default(),
            network: NetworkConfig {
                mode: req.network,
                mac_address: (req.network == NetworkMode::Nat).then(random_mac),
            },
            secure_boot: true,
            // Windows 11 refuses to install without a TPM, so turn it on for
            // Windows guests unless the user said otherwise.
            tpm: req.tpm.unwrap_or(windows),
            qemu: QemuSettings::default(),
        };
        cfg.validate_basic()?;
        Ok(cfg)
    }

    /// Checks that don't depend on the host machine.
    pub fn validate_basic(&self) -> Result<()> {
        validate_name(&self.name)?;
        if self.schema_version > CONFIG_SCHEMA_VERSION {
            return Err(Error::Invalid(format!(
                "VM '{}' was made by a newer version of Lodge (settings version {})",
                self.name, self.schema_version
            )));
        }
        if self.cpus == 0 {
            return Err(Error::Invalid("a VM needs at least 1 CPU".into()));
        }
        if self.memory_bytes < 512 * MIB {
            return Err(Error::Invalid("a VM needs at least 512 MB of memory".into()));
        }
        if self.memory_bytes % MIB != 0 {
            // Hyper-V wants whole megabytes; Apple's framework wants a
            // multiple of 1 MB too. Rounding silently would surprise people.
            return Err(Error::Invalid(
                "memory must be a whole number of megabytes".into(),
            ));
        }
        if self.disk.size_bytes < GIB {
            return Err(Error::Invalid("the disk must be at least 1 GB".into()));
        }
        if self.display.width < 640 || self.display.height < 480 {
            return Err(Error::Invalid("the display must be at least 640x480".into()));
        }
        Ok(())
    }

    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(text)?;
        cfg.validate_basic()?;
        Ok(cfg)
    }
}

/// A random MAC address in the "locally administered" range, which is
/// reserved for software like us, so it can never clash with a real
/// network card's address.
pub fn random_mac() -> String {
    let mut b = [0u8; 6];
    b.copy_from_slice(&Uuid::new_v4().as_bytes()[..6]);
    b[0] = (b[0] | 0x02) & !0x01; // locally administered, unicast
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(":")
}

/// VM names become folder names and Hyper-V VM names, so keep them to
/// characters that are safe everywhere.
pub fn validate_name(name: &str) -> Result<()> {
    let ok_len = (1..=40).contains(&name.len());
    let ok_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let ok_start = name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    if ok_len && ok_chars && ok_start {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "'{name}' isn't a valid VM name: use 1-40 letters, digits, '-' or '_', starting with a letter or digit"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(name: &str, guest: GuestOs) -> NewVm {
        NewVm {
            name: name.into(),
            guest,
            cpus: None,
            memory_bytes: None,
            disk_bytes: None,
            install_media: Some("/isos/ubuntu.iso".into()),
            drivers_media: None,
            display: None,
            network: NetworkMode::Nat,
            tpm: None,
        }
    }

    #[test]
    fn defaults_follow_guest_os() {
        let linux =
            VmConfig::from_request(req("ubuntu", GuestOs::Linux), Arch::Arm64, DiskFormat::Raw).unwrap();
        assert_eq!(linux.cpus, 2);
        assert_eq!(linux.memory_bytes, 4 * GIB);
        assert!(!linux.tpm);
        assert_eq!(linux.disk.file, "disk.img");

        let win =
            VmConfig::from_request(req("win11", GuestOs::Windows), Arch::X86_64, DiskFormat::Vhdx).unwrap();
        assert_eq!(win.cpus, 4);
        assert!(win.tpm);
        assert_eq!(win.disk.file, "disk.vhdx");
    }

    #[test]
    fn toml_round_trip() {
        let cfg =
            VmConfig::from_request(req("dev-box", GuestOs::Linux), Arch::X86_64, DiskFormat::Vhdx).unwrap();
        let text = cfg.to_toml().unwrap();
        assert!(text.contains("name = \"dev-box\""));
        assert_eq!(VmConfig::from_toml(&text).unwrap(), cfg);
    }

    #[test]
    fn rejects_bad_names() {
        for bad in [
            "",
            "has space",
            "../escape",
            "-leading",
            "a".repeat(41).as_str(),
            "semi;colon",
            "quote'",
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?} should be rejected");
        }
        for good in ["ubuntu", "win-11", "a_b_9"] {
            assert!(validate_name(good).is_ok());
        }
    }

    #[test]
    fn mac_is_local_unicast() {
        for _ in 0..50 {
            let mac = random_mac();
            let first = u8::from_str_radix(&mac[..2], 16).unwrap();
            assert_eq!(first & 0x03, 0x02, "{mac}");
            assert_eq!(mac.len(), 17);
        }
    }

    #[test]
    fn rejects_tiny_memory() {
        let mut r = req("x", GuestOs::Linux);
        r.memory_bytes = Some(100 * MIB);
        assert!(VmConfig::from_request(r, Arch::Arm64, DiskFormat::Raw).is_err());
    }
}
