//! Finds QEMU, swtpm and the UEFI firmware on this computer.
//!
//! Lodge doesn't bundle QEMU: it's a large GPL program that Homebrew keeps
//! up to date (`brew install qemu swtpm`). We look where Homebrew and Linux
//! packages put it, and the environment variables `LODGE_QEMU`,
//! `LODGE_SWTPM`, `LODGE_FIRMWARE_CODE` and `LODGE_FIRMWARE_VARS` override
//! the search.

use std::env;
use std::path::{Path, PathBuf};

use lodge_core::config::Arch;
use lodge_core::{Error, Result};

/// The two UEFI flash images: the firmware itself and an empty settings store.
#[derive(Debug, Clone)]
pub struct Firmware {
    pub code: PathBuf,
    pub vars: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Tools {
    pub qemu: PathBuf,
    pub swtpm: Option<PathBuf>,
    pub firmware: Option<Firmware>,
}

const EXTRA_BIN_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];

pub fn qemu_program(arch: Arch) -> &'static str {
    match arch {
        Arch::Arm64 => "qemu-system-aarch64",
        Arch::X86_64 => "qemu-system-x86_64",
    }
}

const INSTALL_HINT: &str = if cfg!(target_os = "macos") {
    "install it with Homebrew: brew install qemu swtpm"
} else {
    "install QEMU, swtpm and the ARM64 UEFI firmware from your package manager"
};

impl Tools {
    /// Finds QEMU (required), plus swtpm and firmware (reported as missing
    /// if absent, so `lodge doctor` can list everything at once).
    pub fn locate(arch: Arch) -> Result<Tools> {
        let qemu = find_program(qemu_program(arch), "LODGE_QEMU").ok_or_else(|| {
            Error::Unsupported(format!("{} wasn't found; {INSTALL_HINT}", qemu_program(arch)))
        })?;
        let swtpm = find_program("swtpm", "LODGE_SWTPM");
        let firmware = find_firmware(&qemu, arch);
        Ok(Tools {
            qemu,
            swtpm,
            firmware,
        })
    }

    pub fn firmware(&self) -> Result<&Firmware> {
        self.firmware.as_ref().ok_or_else(|| {
            Error::Unsupported(format!(
                "QEMU's ARM64 UEFI firmware (edk2-aarch64-code.fd) wasn't found next to {}; {INSTALL_HINT}",
                self.qemu.display()
            ))
        })
    }

    pub fn swtpm(&self) -> Result<&Path> {
        self.swtpm.as_deref().ok_or_else(|| {
            Error::Unsupported(format!(
                "swtpm, which provides the VM's TPM chip, wasn't found; {INSTALL_HINT}"
            ))
        })
    }
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

fn find_program(name: &str, env_var: &str) -> Option<PathBuf> {
    if let Some(p) = env::var_os(env_var) {
        let p = PathBuf::from(p);
        return is_executable(&p).then_some(p);
    }
    let exe = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let path_dirs = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default();
    // Apps started from Finder get a minimal PATH without Homebrew, so also
    // look in the usual install folders.
    path_dirs
        .into_iter()
        .chain(EXTRA_BIN_DIRS.iter().map(PathBuf::from))
        .map(|d| d.join(&exe))
        .find(|p| is_executable(p))
}

fn find_firmware(qemu: &Path, arch: Arch) -> Option<Firmware> {
    if let (Some(code), Some(vars)) = (
        env::var_os("LODGE_FIRMWARE_CODE"),
        env::var_os("LODGE_FIRMWARE_VARS"),
    ) {
        return Some(Firmware {
            code: code.into(),
            vars: vars.into(),
        });
    }
    if arch != Arch::Arm64 {
        return None;
    }
    // QEMU's own share folder: next to the binary for Homebrew
    // (…/bin/qemu-system-aarch64 → …/share/qemu), following the symlink
    // into the Cellar too.
    let mut dirs = Vec::new();
    for q in [Some(qemu.to_path_buf()), qemu.canonicalize().ok()]
        .into_iter()
        .flatten()
    {
        if let Some(prefix) = q.parent().and_then(Path::parent) {
            dirs.push(prefix.join("share/qemu"));
        }
    }
    dirs.extend(
        [
            "/opt/homebrew/share/qemu",
            "/usr/local/share/qemu",
            "/usr/share/qemu",
        ]
        .map(PathBuf::from),
    );

    let mut candidates: Vec<(PathBuf, PathBuf)> = dirs
        .iter()
        .map(|d| (d.join("edk2-aarch64-code.fd"), d.join("edk2-arm-vars.fd")))
        .collect();
    // Debian and Ubuntu package it separately as "AAVMF".
    candidates.push((
        "/usr/share/AAVMF/AAVMF_CODE.fd".into(),
        "/usr/share/AAVMF/AAVMF_VARS.fd".into(),
    ));
    candidates
        .into_iter()
        .find(|(c, v)| c.is_file() && v.is_file())
        .map(|(code, vars)| Firmware { code, vars })
}
