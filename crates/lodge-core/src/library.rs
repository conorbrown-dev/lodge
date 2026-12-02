//! Where VMs live on disk.
//!
//! Each VM is one folder named after it, holding everything it needs:
//!
//! ```text
//! <library>/ubuntu/
//!     vm.toml          settings (see config.rs)
//!     disk.img         main disk (disk.vhdx on Windows)
//!     efi-vars.fd      UEFI firmware settings (macOS)
//!     machine-id.bin   stable hardware identity (macOS)
//!     serial.log       guest serial console output (macOS)
//!     Hyper-V/         Hyper-V's own files for this VM (Windows)
//! ```
//!
//! Keeping it all in one folder means a VM can be backed up, moved or deleted
//! as a unit, like a Parallels `.pvm` bundle.

use std::fs;
use std::path::{Path, PathBuf};

use crate::backend::Hypervisor;
use crate::config::{VmConfig, validate_name};
use crate::error::{Error, IoContext, Result};

const CONFIG_FILE: &str = "vm.toml";

#[derive(Debug, Clone)]
pub struct VmBundle {
    pub dir: PathBuf,
    pub config: VmConfig,
}

impl VmBundle {
    pub fn config_path(&self) -> PathBuf {
        self.dir.join(CONFIG_FILE)
    }
    pub fn disk_path(&self) -> PathBuf {
        self.dir.join(&self.config.disk.file)
    }
    pub fn efi_vars_path(&self) -> PathBuf {
        self.dir.join("efi-vars.fd")
    }
    pub fn machine_id_path(&self) -> PathBuf {
        self.dir.join("machine-id.bin")
    }
    pub fn serial_log_path(&self) -> PathBuf {
        self.dir.join("serial.log")
    }
    pub fn run_lock_path(&self) -> PathBuf {
        self.dir.join("run.pid")
    }
    pub fn name(&self) -> &str {
        &self.config.name
    }

    fn load(dir: &Path) -> Result<Self> {
        let path = dir.join(CONFIG_FILE);
        let text = fs::read_to_string(&path).ctx(|| format!("reading {}", path.display()))?;
        let config = VmConfig::from_toml(&text).map_err(|e| Error::BadConfigFile {
            path: path.clone(),
            message: e.to_string(),
        })?;
        Ok(Self {
            dir: dir.to_path_buf(),
            config,
        })
    }

    /// Writes `vm.toml` safely: write a temp file, then rename over the old
    /// one. A crash mid-write can't leave a half-written settings file.
    pub fn save(&self) -> Result<()> {
        self.config.validate_basic()?;
        let text = self.config.to_toml()?;
        let tmp = self.dir.join(".vm.toml.tmp");
        fs::write(&tmp, text).ctx(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, self.config_path()).ctx(|| format!("saving {}", self.config_path().display()))
    }
}

pub struct ListResult {
    pub vms: Vec<VmBundle>,
    /// Folders that look like VMs but whose settings can't be read.
    pub broken: Vec<(PathBuf, Error)>,
}

pub struct Library {
    root: PathBuf,
}

impl Library {
    /// `LODGE_HOME` overrides the location (handy for tests and for keeping
    /// VMs on an external drive). Otherwise:
    /// - macOS: `~/Library/Application Support/Lodge/VMs`
    /// - Windows: `%LOCALAPPDATA%\Lodge\VMs`
    /// - Linux: `~/.local/share/Lodge/VMs`
    pub fn default_root() -> Result<PathBuf> {
        if let Some(home) = std::env::var_os("LODGE_HOME") {
            return Ok(PathBuf::from(home));
        }
        dirs::data_local_dir()
            .map(|d| d.join("Lodge").join("VMs"))
            .ok_or_else(|| Error::Invalid("couldn't find a folder for VM data; set LODGE_HOME".into()))
    }

    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root).ctx(|| format!("creating VM library {}", root.display()))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn list(&self) -> Result<ListResult> {
        let mut out = ListResult {
            vms: Vec::new(),
            broken: Vec::new(),
        };
        let entries = fs::read_dir(&self.root).ctx(|| format!("listing {}", self.root.display()))?;
        for entry in entries {
            let entry = entry.ctx(|| format!("listing {}", self.root.display()))?;
            let dir = entry.path();
            if !dir.join(CONFIG_FILE).is_file() {
                continue;
            }
            match VmBundle::load(&dir) {
                Ok(vm) => out.vms.push(vm),
                Err(e) => out.broken.push((dir, e)),
            }
        }
        out.vms.sort_by(|a, b| a.config.name.cmp(&b.config.name));
        Ok(out)
    }

    pub fn get(&self, name: &str) -> Result<VmBundle> {
        validate_name(name)?;
        let dir = self.root.join(name);
        if !dir.join(CONFIG_FILE).is_file() {
            return Err(Error::NotFound(name.to_string()));
        }
        VmBundle::load(&dir)
    }

    /// Creates the folder, writes settings, then lets the backend make the
    /// disk and register the VM. If the backend fails, the half-made folder
    /// is removed so a retry starts clean.
    pub fn create(&self, config: VmConfig, backend: &dyn Hypervisor) -> Result<VmBundle> {
        config.validate_basic()?;
        let dir = self.root.join(&config.name);
        if dir.exists() {
            return Err(Error::AlreadyExists(config.name));
        }
        fs::create_dir(&dir).ctx(|| format!("creating {}", dir.display()))?;
        let vm = VmBundle { dir, config };
        let result = vm.save().and_then(|_| backend.provision(&vm));
        if let Err(e) = result {
            let _ = backend.destroy(&vm);
            let _ = fs::remove_dir_all(&vm.dir);
            return Err(e);
        }
        Ok(vm)
    }

    /// Unregisters and deletes a stopped VM, including its disk.
    pub fn delete(&self, name: &str, backend: &dyn Hypervisor) -> Result<()> {
        let vm = self.get(name)?;
        if backend.state(&vm)?.is_active() {
            return Err(Error::Running(name.to_string()));
        }
        backend.destroy(&vm)?;
        // Belt and braces before a recursive delete: the folder must be a
        // direct child of the library and be the folder we just loaded.
        if vm.dir.parent() != Some(self.root.as_path()) || !vm.config_path().is_file() {
            return Err(Error::Invalid(format!(
                "refusing to delete unexpected folder {}",
                vm.dir.display()
            )));
        }
        fs::remove_dir_all(&vm.dir).ctx(|| format!("deleting {}", vm.dir.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::NoHypervisor;
    use crate::config::{Arch, DiskFormat, GuestOs, NetworkMode, NewVm};

    fn new_cfg(name: &str) -> VmConfig {
        VmConfig::from_request(
            NewVm {
                name: name.into(),
                guest: GuestOs::Linux,
                cpus: Some(1),
                memory_bytes: Some(1 << 30),
                disk_bytes: Some(2 << 30),
                install_media: None,
                drivers_media: None,
                display: None,
                network: NetworkMode::Nat,
                tpm: None,
            },
            Arch::X86_64,
            DiskFormat::Raw,
        )
        .unwrap()
    }

    #[test]
    fn create_list_get_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        lib.create(new_cfg("b-vm"), &NoHypervisor).unwrap();
        lib.create(new_cfg("a-vm"), &NoHypervisor).unwrap();
        assert!(matches!(
            lib.create(new_cfg("a-vm"), &NoHypervisor),
            Err(Error::AlreadyExists(_))
        ));

        let listed = lib.list().unwrap();
        let names: Vec<&str> = listed.vms.iter().map(|v| v.name()).collect();
        assert_eq!(names, ["a-vm", "b-vm"]);

        let vm = lib.get("a-vm").unwrap();
        assert_eq!(fs::metadata(vm.disk_path()).unwrap().len(), 2 << 30);

        lib.delete("a-vm", &NoHypervisor).unwrap();
        assert!(matches!(lib.get("a-vm"), Err(Error::NotFound(_))));
        assert_eq!(lib.list().unwrap().vms.len(), 1);
    }

    #[test]
    fn broken_settings_are_reported_not_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        lib.create(new_cfg("good"), &NoHypervisor).unwrap();
        fs::create_dir(tmp.path().join("bad")).unwrap();
        fs::write(tmp.path().join("bad").join(CONFIG_FILE), "not = [valid").unwrap();
        let listed = lib.list().unwrap();
        assert_eq!(listed.vms.len(), 1);
        assert_eq!(listed.broken.len(), 1);
    }

    #[test]
    fn get_rejects_path_tricks() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        assert!(lib.get("../etc").is_err());
    }

    #[test]
    fn save_round_trips_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut vm = lib.create(new_cfg("edit-me"), &NoHypervisor).unwrap();
        vm.config.cpus = 3;
        vm.save().unwrap();
        assert_eq!(lib.get("edit-me").unwrap().config.cpus, 3);
    }
}
