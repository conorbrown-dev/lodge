//! Turns `vm.toml` into a `VZVirtualMachineConfiguration`.
//!
//! The framework works like building a PC from parts: we pick a platform
//! (the "motherboard" and its serial number), firmware (UEFI), CPUs and
//! memory, then plug in devices (disk, DVD-style installer, network card,
//! graphics card, keyboard, mouse, a random-number source). Apple then
//! validates the whole build before it will boot.

use std::fs;
use std::path::Path;

use objc2::rc::Retained;
use objc2::{AllocAnyThread, ClassType};
use objc2_foundation::{NSArray, NSData, NSError, NSFileHandle, NSString, NSURL};
use objc2_virtualization::*;

use lodge_core::config::NetworkMode;
use lodge_core::{Error, Result, VmBundle};

/// Formats an `NSError` from the framework as a readable message.
pub fn ns_error(context: &str, err: &NSError) -> Error {
    Error::Backend(format!("{context}: {}", err.localizedDescription()))
}

fn file_url(path: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
}

/// Creates the two files a VM's firmware needs, once, at creation time:
/// - the UEFI variable store (like a PC's NVRAM: boot entries live here),
/// - the machine identifier (like a motherboard serial number; keeping it
///   stable stops the guest from thinking it moved to new hardware).
pub fn create_firmware_files(vm: &VmBundle) -> Result<()> {
    unsafe {
        VZEFIVariableStore::initCreatingVariableStoreAtURL_options_error(
            VZEFIVariableStore::alloc(),
            &file_url(&vm.efi_vars_path()),
            VZEFIVariableStoreInitializationOptions::empty(),
        )
        .map_err(|e| ns_error("creating the UEFI variable store", &e))?;

        let id = VZGenericMachineIdentifier::new();
        let bytes = id.dataRepresentation().to_vec();
        fs::write(vm.machine_id_path(), bytes)
            .map_err(|e| Error::Backend(format!("saving machine id: {e}")))?;
    }
    Ok(())
}

/// Where the guest's serial console goes.
pub enum Serial {
    /// Appended to `serial.log` in the VM folder (window mode).
    LogFile,
    /// This terminal's stdin/stdout (headless mode).
    Terminal,
}

pub fn build(vm: &VmBundle, serial: Serial) -> Result<Retained<VZVirtualMachineConfiguration>> {
    let cfg = &vm.config;
    // SAFETY (for the whole block): every call below is a plain Objective-C
    // setter or initializer on objects we just created and own; none of them
    // is shared with another thread until the configuration is complete.
    unsafe {
        let conf = VZVirtualMachineConfiguration::new();
        conf.setCPUCount(cfg.cpus as usize);
        conf.setMemorySize(cfg.memory_bytes);

        // Platform: generic (non-Mac) hardware with our saved identity.
        let id_bytes = fs::read(vm.machine_id_path())
            .map_err(|e| Error::Backend(format!("reading {}: {e}", vm.machine_id_path().display())))?;
        let machine_id = VZGenericMachineIdentifier::initWithDataRepresentation(
            VZGenericMachineIdentifier::alloc(),
            &NSData::with_bytes(&id_bytes),
        )
        .ok_or_else(|| Error::Backend("machine-id.bin is corrupt".into()))?;
        let platform = VZGenericPlatformConfiguration::new();
        platform.setMachineIdentifier(&machine_id);
        conf.setPlatform(&platform);

        // Firmware: UEFI, so standard ISOs boot like on a PC.
        let store =
            VZEFIVariableStore::initWithURL(VZEFIVariableStore::alloc(), &file_url(&vm.efi_vars_path()));
        let boot = VZEFIBootLoader::new();
        boot.setVariableStore(Some(&store));
        conf.setBootLoader(Some(&boot));

        // Storage: the main disk as a fast virtio disk, plus the installer
        // ISO (if any) as a read-only USB stick, which UEFI will boot from.
        let disk_attachment = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
            VZDiskImageStorageDeviceAttachment::alloc(),
            &file_url(&vm.disk_path()),
            false,
        )
        .map_err(|e| ns_error("opening the VM disk", &e))?;
        let disk = VZVirtioBlockDeviceConfiguration::initWithAttachment(
            VZVirtioBlockDeviceConfiguration::alloc(),
            &disk_attachment,
        );
        let mut storage: Vec<Retained<VZStorageDeviceConfiguration>> = vec![Retained::into_super(disk)];
        if let Some(iso) = &cfg.install_media {
            if !iso.is_file() {
                return Err(Error::Invalid(format!(
                    "the installer ISO {} is missing; `lodge eject {}` detaches it",
                    iso.display(),
                    cfg.name
                )));
            }
            let iso_attachment = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
                VZDiskImageStorageDeviceAttachment::alloc(),
                &file_url(iso),
                true,
            )
            .map_err(|e| ns_error("opening the installer ISO", &e))?;
            let usb = VZUSBMassStorageDeviceConfiguration::initWithAttachment(
                VZUSBMassStorageDeviceConfiguration::alloc(),
                &iso_attachment,
            );
            storage.push(Retained::into_super(usb));
        }
        conf.setStorageDevices(&NSArray::from_retained_slice(&storage));

        // Network: virtio card behind NAT (shares the Mac's connection).
        if cfg.network.mode == NetworkMode::Nat {
            let net = VZVirtioNetworkDeviceConfiguration::new();
            let nat = VZNATNetworkDeviceAttachment::new();
            net.setAttachment(Some(&nat));
            if let Some(mac) = &cfg.network.mac_address {
                let mac = VZMACAddress::initWithString(VZMACAddress::alloc(), &NSString::from_str(mac))
                    .ok_or_else(|| Error::Invalid(format!("'{mac}' isn't a valid MAC address")))?;
                net.setMACAddress(&mac);
            }
            conf.setNetworkDevices(&NSArray::from_slice(&[net.as_super()]));
        }

        // Display, keyboard and mouse.
        let scanout = VZVirtioGraphicsScanoutConfiguration::initWithWidthInPixels_heightInPixels(
            VZVirtioGraphicsScanoutConfiguration::alloc(),
            cfg.display.width as isize,
            cfg.display.height as isize,
        );
        let gpu = VZVirtioGraphicsDeviceConfiguration::new();
        gpu.setScanouts(&NSArray::from_slice(&[&*scanout]));
        conf.setGraphicsDevices(&NSArray::from_slice(&[gpu.as_super()]));
        let keyboard = VZUSBKeyboardConfiguration::new();
        conf.setKeyboards(&NSArray::from_slice(&[keyboard.as_super()]));
        let pointer = VZUSBScreenCoordinatePointingDeviceConfiguration::new();
        conf.setPointingDevices(&NSArray::from_slice(&[pointer.as_super()]));

        // Randomness for the guest's crypto, and a balloon so macOS can
        // reclaim memory the guest isn't using.
        let entropy = VZVirtioEntropyDeviceConfiguration::new();
        conf.setEntropyDevices(&NSArray::from_slice(&[entropy.as_super()]));
        let balloon = VZVirtioTraditionalMemoryBalloonDeviceConfiguration::new();
        conf.setMemoryBalloonDevices(&NSArray::from_slice(&[balloon.as_super()]));

        // Serial console (Linux shows it on /dev/hvc0).
        let attachment: Retained<VZSerialPortAttachment> = match serial {
            Serial::LogFile => Retained::into_super(
                VZFileSerialPortAttachment::initWithURL_append_error(
                    VZFileSerialPortAttachment::alloc(),
                    &file_url(&vm.serial_log_path()),
                    true,
                )
                .map_err(|e| ns_error("opening serial.log", &e))?,
            ),
            Serial::Terminal => Retained::into_super(
                VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
                    VZFileHandleSerialPortAttachment::alloc(),
                    Some(&NSFileHandle::fileHandleWithStandardInput()),
                    Some(&NSFileHandle::fileHandleWithStandardOutput()),
                ),
            ),
        };
        let console = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        console.setAttachment(Some(&attachment));
        conf.setSerialPorts(&NSArray::from_slice(&[console.as_super()]));

        conf.validateWithError()
            .map_err(|e| ns_error("Apple's Virtualization framework rejected the VM settings", &e))?;
        Ok(conf)
    }
}
