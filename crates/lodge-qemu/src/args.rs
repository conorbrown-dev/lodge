//! Builds QEMU's command line from `vm.toml`.
//!
//! QEMU is configured entirely by its arguments, a bit like assembling a PC
//! from a parts list: one `-device` per card, one `-drive` per disk. This
//! module only produces that list, so it's easy to test on any computer.

use std::path::Path;

use lodge_core::config::{Arch, GuestOs, MIB, NetworkMode};
use lodge_core::{Error, Result, VmBundle};

use crate::{firmware_code_path, firmware_vars_path, qmp_socket_path, tpm_socket_path};

/// Who runs the guest's CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accel {
    /// Apple's Hypervisor.framework: the guest runs on the real CPU.
    Hvf,
    /// Linux's KVM, same idea.
    Kvm,
    /// QEMU translates every instruction in software. Far too slow for
    /// Windows, but it needs nothing from the host, so the tests use it.
    Tcg,
}

/// Where the guest's screen goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Display {
    /// A window on the host's desktop.
    Window,
    /// No window; the guest's serial console is wired to this terminal.
    Serial,
    /// No screen at all; the serial console goes to serial.log (tests).
    None,
}

/// True for VMs the QEMU engine should run on a Mac.
pub fn prefers_qemu(guest: GuestOs) -> bool {
    guest == GuestOs::Windows
}

/// QEMU separates options with commas, so a comma inside a file name has to
/// be written twice.
fn escape(path: &Path) -> String {
    path.to_string_lossy().replace(',', ",,")
}

fn push(args: &mut Vec<String>, flag: &str, value: impl Into<String>) {
    args.push(flag.to_string());
    args.push(value.into());
}

pub fn build_args(vm: &VmBundle, accel: Accel, display: Display) -> Result<Vec<String>> {
    let cfg = &vm.config;
    if cfg.arch != Arch::Arm64 {
        return Err(Error::Unsupported(
            "the QEMU engine only runs ARM64 guests so far (Windows 11 for ARM on Apple Silicon)".into(),
        ));
    }
    if cfg.memory_bytes % MIB != 0 {
        return Err(Error::Invalid(
            "memory must be a whole number of megabytes".into(),
        ));
    }
    let mut a = Vec::new();

    push(&mut a, "-name", cfg.name.clone());
    // QEMU's generic ARM board: no legacy hardware, UEFI firmware, PCIe.
    push(&mut a, "-machine", "virt");
    match accel {
        Accel::Hvf => {
            push(&mut a, "-accel", "hvf");
            push(&mut a, "-cpu", "host");
        }
        Accel::Kvm => {
            push(&mut a, "-accel", "kvm");
            push(&mut a, "-cpu", "host");
        }
        Accel::Tcg => {
            push(&mut a, "-accel", "tcg,thread=multi");
            // `pauth-impdef` swaps a slow, exact pointer-signing algorithm for
            // a fast one, which is fine for a software CPU.
            push(&mut a, "-cpu", "max,pauth-impdef=on");
        }
    }
    push(&mut a, "-smp", cfg.cpus.to_string());
    push(&mut a, "-m", format!("{}M", cfg.memory_bytes / MIB));

    // Firmware: two flash chips, like a PC's BIOS chip and its settings
    // (NVRAM). The first is read-only; the second remembers boot entries.
    push(
        &mut a,
        "-drive",
        format!(
            "if=pflash,format=raw,unit=0,readonly=on,file={}",
            escape(&firmware_code_path(vm))
        ),
    );
    push(
        &mut a,
        "-drive",
        format!(
            "if=pflash,format=raw,unit=1,file={}",
            escape(&firmware_vars_path(vm))
        ),
    );

    // Screen, keyboard and mouse. ramfb is a plain framebuffer that the
    // firmware and Windows' built-in display driver both understand. The
    // tablet reports absolute positions, so the pointer tracks the host's.
    push(&mut a, "-device", "ramfb");
    push(&mut a, "-device", "qemu-xhci,id=xhci");
    push(&mut a, "-device", "usb-kbd,bus=xhci.0");
    push(&mut a, "-device", "usb-tablet,bus=xhci.0");

    // Main disk as NVMe, which Windows supports out of the box (ARM laptops
    // use NVMe drives), so setup sees it without extra drivers. `discard`
    // lets the file shrink back when Windows frees space.
    push(
        &mut a,
        "-drive",
        format!(
            "if=none,id=disk0,format=raw,discard=unmap,detect-zeroes=unmap,file={}",
            escape(&vm.disk_path())
        ),
    );
    push(&mut a, "-device", "nvme,drive=disk0,serial=lodge-disk0");

    // Installer and driver ISOs as USB sticks; the firmware boots from a
    // USB stick when the disk is still empty.
    let media = [
        ("install", cfg.install_media.as_deref()),
        ("drivers", cfg.drivers_media.as_deref()),
    ];
    for (id, path) in media {
        if let Some(path) = path {
            if !path.is_file() {
                return Err(Error::Invalid(format!(
                    "{} is missing; `lodge eject {}` detaches it",
                    path.display(),
                    cfg.name
                )));
            }
            push(
                &mut a,
                "-drive",
                format!(
                    "if=none,id={id},format=raw,media=cdrom,readonly=on,file={}",
                    escape(path)
                ),
            );
            push(&mut a, "-device", format!("usb-storage,drive={id},removable=on"));
        }
    }

    // Network behind NAT. Windows needs the virtio "NetKVM" driver for this
    // card, from the virtio-win drivers ISO.
    match cfg.network.mode {
        NetworkMode::Nat => {
            push(&mut a, "-netdev", "user,id=net0");
            // `romfile=` skips the card's network-boot ROM: Windows doesn't
            // need it, and some QEMU installs don't ship it.
            let mut dev = "virtio-net-pci,netdev=net0,romfile=".to_string();
            if let Some(mac) = &cfg.network.mac_address {
                dev.push_str(&format!(",mac={mac}"));
            }
            push(&mut a, "-device", dev);
        }
        NetworkMode::None => push(&mut a, "-nic", "none"),
    }

    // TPM 2.0 chip. The chip's logic runs in the separate swtpm program;
    // QEMU talks to it over a socket.
    if cfg.tpm {
        push(
            &mut a,
            "-chardev",
            format!("socket,id=chrtpm,path={}", escape(&tpm_socket_path(vm))),
        );
        push(&mut a, "-tpmdev", "emulator,id=tpm0,chardev=chrtpm");
        push(&mut a, "-device", "tpm-tis-device,tpmdev=tpm0");
    }

    if cfg.guest == GuestOs::Windows {
        // Windows keeps the hardware clock in local time, unlike Linux.
        push(&mut a, "-rtc", "base=localtime");
    }

    // QMP: QEMU's control socket. `lodge stop` uses it to press the power
    // button, and `--force` to pull the plug.
    push(
        &mut a,
        "-qmp",
        format!("unix:{},server=on,wait=off", escape(&qmp_socket_path(vm))),
    );

    match display {
        // QEMU picks the platform's own window (Cocoa on a Mac).
        Display::Window => {}
        Display::Serial => {
            push(&mut a, "-display", "none");
            push(&mut a, "-serial", "mon:stdio");
        }
        Display::None => {
            push(&mut a, "-display", "none");
            push(
                &mut a,
                "-serial",
                format!("file:{}", escape(&vm.serial_log_path())),
            );
            push(&mut a, "-monitor", "none");
        }
    }
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lodge_core::config::{DiskFormat, NewVm, VmConfig};

    fn vm(guest: GuestOs, tpm: bool) -> VmBundle {
        let cfg = VmConfig::from_request(
            NewVm {
                name: "win11".into(),
                guest,
                cpus: Some(4),
                memory_bytes: Some(8 * 1024 * MIB),
                disk_bytes: None,
                install_media: None,
                drivers_media: None,
                display: None,
                network: NetworkMode::Nat,
                tpm: Some(tpm),
            },
            Arch::Arm64,
            DiskFormat::Raw,
        )
        .unwrap();
        VmBundle {
            dir: "/vms/my,vm".into(),
            config: cfg,
        }
    }

    fn joined(args: &[String]) -> String {
        args.join(" ")
    }

    #[test]
    fn windows_gets_tpm_nvme_and_hvf() {
        let a = build_args(&vm(GuestOs::Windows, true), Accel::Hvf, Display::Window).unwrap();
        let s = joined(&a);
        assert!(s.contains("-accel hvf -cpu host"));
        assert!(s.contains("-smp 4 -m 8192M"));
        assert!(s.contains("-device nvme,drive=disk0"));
        assert!(s.contains("-device tpm-tis-device,tpmdev=tpm0"));
        assert!(s.contains("-rtc base=localtime"));
        assert!(s.contains("virtio-net-pci,netdev=net0,romfile=,mac="));
        assert!(!s.contains("-display"));
    }

    #[test]
    fn commas_in_paths_are_doubled() {
        let v = vm(GuestOs::Windows, false);
        let a = build_args(&v, Accel::Hvf, Display::Window).unwrap();
        let s = joined(&a);
        let disk = v.disk_path().to_string_lossy().replace(',', ",,");
        assert!(disk.contains("my,,vm"));
        assert!(s.contains(&format!("file={disk}")), "{s}");
        assert!(!s.contains("tpm"));
    }

    #[test]
    fn missing_iso_is_reported() {
        let mut v = vm(GuestOs::Windows, true);
        v.config.install_media = Some("/nowhere/win11.iso".into());
        let e = build_args(&v, Accel::Hvf, Display::Window).unwrap_err();
        assert!(e.to_string().contains("lodge eject win11"));
    }

    #[test]
    fn software_cpu_for_tests() {
        let a = build_args(&vm(GuestOs::Windows, true), Accel::Tcg, Display::None).unwrap();
        let s = joined(&a);
        assert!(s.contains("-cpu max,pauth-impdef=on"));
        assert!(s.contains("-display none"));
    }

    #[test]
    fn intel_guests_are_refused() {
        let mut v = vm(GuestOs::Windows, true);
        v.config.arch = Arch::X86_64;
        assert!(build_args(&v, Accel::Hvf, Display::Window).is_err());
    }
}
