//! Builds QEMU's command line from `vm.toml`.
//!
//! QEMU is configured entirely by its arguments, a bit like assembling a PC
//! from a parts list: one `-device` per card, one `-drive` per disk. This
//! module only produces that list, so it's easy to test on any computer.

use std::path::Path;

use lodge_core::config::{Arch, DiskBus, Gpu, GuestOs, MIB, NetworkMode};
use lodge_core::{Error, Result, VmBundle};

use crate::unattend::{REPORT_ADDR, REPORT_PORT, setup_disk_path};
use crate::{firmware_code_path, firmware_vars_path, guest_report_path, qmp_socket_path, tpm_socket_path};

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

/// How this particular start should go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Launch {
    pub accel: Accel,
    pub display: Display,
    /// Wait for a saved state instead of booting (see `run::suspend`).
    pub resume: bool,
}

impl Launch {
    pub fn new(accel: Accel, display: Display) -> Self {
        Self {
            accel,
            display,
            resume: false,
        }
    }
}

/// Quotes a path for `/bin/sh`.
fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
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

pub fn build_args(vm: &VmBundle, launch: Launch) -> Result<Vec<String>> {
    let Launch {
        accel,
        display,
        resume,
    } = launch;
    let cfg = &vm.config;
    let q = &cfg.qemu;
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
    // One socket with N cores, said explicitly. Windows 11 Pro only uses
    // two sockets' worth of CPUs, and its scheduler treats cores that share
    // a socket as close together, so this is the shape it handles best.
    push(
        &mut a,
        "-smp",
        format!("{n},sockets=1,cores={n},threads=1", n = cfg.cpus),
    );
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
    // firmware and Windows' built-in display driver both understand, fixed
    // at 800x600 in Windows. virtio-gpu takes any size and follows the
    // window, once Windows has the viogpudo driver. The tablet reports
    // absolute positions, so the pointer tracks the host's with no lag or
    // "mouse capture".
    match q.gpu {
        Gpu::Ramfb => push(&mut a, "-device", "ramfb"),
        Gpu::Virtio => push(
            &mut a,
            "-device",
            format!(
                "virtio-gpu-pci,xres={},yres={}",
                cfg.display.width, cfg.display.height
            ),
        ),
    }
    push(&mut a, "-device", "qemu-xhci,id=xhci");
    push(&mut a, "-device", "usb-kbd,bus=xhci.0");
    push(&mut a, "-device", "usb-tablet,bus=xhci.0");

    // Main disk. `discard` lets the file shrink back when Windows frees
    // space. "writeback" caching lets macOS hold recent writes in memory,
    // and Windows' own flushes still reach the SSD. While Windows installs
    // from Lodge's answer file, flushes are skipped ("no-flush"): Setup
    // flushes constantly, and if the Mac crashed mid-install you'd start
    // the install again anyway.
    let cache = if q.installing {
        "cache.direct=off,cache.no-flush=on"
    } else {
        "cache.direct=off,cache.no-flush=off"
    };
    push(
        &mut a,
        "-drive",
        format!(
            "if=none,id=disk0,format=raw,aio=threads,{cache},discard=unmap,detect-zeroes=unmap,file={}",
            escape(&vm.disk_path())
        ),
    );
    match q.disk_bus {
        // NVMe: Windows supports it out of the box (ARM laptops use NVMe
        // drives), so Setup sees it without extra drivers.
        DiskBus::Nvme => push(&mut a, "-device", "nvme,drive=disk0,serial=lodge-disk0"),
        // virtio-blk with its own I/O thread: the guest drops requests into
        // a shared queue and rings once, and a dedicated host thread does
        // the reads and writes, so disk work never stalls the vCPUs. One
        // queue per vCPU lets every CPU submit at once.
        DiskBus::Virtio => {
            push(&mut a, "-object", "iothread,id=io0");
            push(
                &mut a,
                "-device",
                format!(
                    "virtio-blk-pci,drive=disk0,iothread=io0,num-queues={},serial=lodge-disk0",
                    cfg.cpus.clamp(1, 16)
                ),
            );
        }
    }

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
    // Lodge's own setup CD (answer file, drivers, first-sign-in script)
    // while Windows installs itself.
    let setup = setup_disk_path(vm);
    if q.installing && setup.is_file() {
        push(
            &mut a,
            "-drive",
            format!(
                "if=none,id=setup,format=raw,media=cdrom,readonly=on,file={}",
                escape(&setup)
            ),
        );
        push(&mut a, "-device", "usb-storage,drive=setup,removable=on");
    }

    // Network behind NAT. Windows needs the virtio "NetKVM" driver for this
    // card, from the virtio-win drivers ISO.
    match cfg.network.mode {
        NetworkMode::Nat => {
            let mut net = "user,id=net0".to_string();
            // Remote Desktop, reachable only from this Mac.
            if let Some(port) = q.rdp_port {
                net.push_str(&format!(",hostfwd=tcp:127.0.0.1:{port}-:3389"));
            }
            // The guest's report line: QEMU runs `cat` for each connection
            // to this address and appends what it receives to the log.
            if cfg.guest == GuestOs::Windows {
                let cmd = format!("cat >> {}", sh_quote(&guest_report_path(vm)));
                net.push_str(&format!(
                    ",guestfwd=tcp:{REPORT_ADDR}:{REPORT_PORT}-cmd:{}",
                    cmd.replace(',', ",,")
                ));
            }
            push(&mut a, "-netdev", net);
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

    if resume {
        // Start paused and wait for Lodge to feed in the saved state.
        push(&mut a, "-incoming", "defer");
    }

    match display {
        // On a Mac, QEMU's Cocoa window scales the guest's screen to the
        // window instead of showing it at a fixed size. Elsewhere QEMU picks.
        Display::Window => {
            if cfg!(target_os = "macos") {
                push(&mut a, "-display", "cocoa,zoom-to-fit=on");
            }
        }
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

    fn win(accel: Accel, display: Display) -> Launch {
        Launch::new(accel, display)
    }

    fn joined(args: &[String]) -> String {
        args.join(" ")
    }

    #[test]
    fn windows_gets_tpm_nvme_and_hvf() {
        let a = build_args(&vm(GuestOs::Windows, true), win(Accel::Hvf, Display::Window)).unwrap();
        let s = joined(&a);
        assert!(s.contains("-accel hvf -cpu host"));
        assert!(s.contains("-smp 4,sockets=1,cores=4,threads=1 -m 8192M"));
        assert!(s.contains("-device nvme,drive=disk0"));
        assert!(s.contains("-device tpm-tis-device,tpmdev=tpm0"));
        assert!(s.contains("-rtc base=localtime"));
        assert!(s.contains("virtio-net-pci,netdev=net0,romfile=,mac="));
        assert!(s.contains("-device ramfb"));
        let log = guest_report_path(&vm(GuestOs::Windows, true))
            .to_string_lossy()
            .replace(',', ",,");
        assert!(
            s.contains(&format!("guestfwd=tcp:10.0.2.100:6000-cmd:cat >> '{log}'")),
            "{s}"
        );
        assert!(!s.contains("hostfwd"));
        assert!(!s.contains("-incoming"));
    }

    #[test]
    fn fast_devices_and_resume() {
        let mut v = vm(GuestOs::Windows, true);
        v.config.qemu.disk_bus = DiskBus::Virtio;
        v.config.qemu.gpu = Gpu::Virtio;
        v.config.qemu.rdp_port = Some(53389);
        let mut l = win(Accel::Hvf, Display::Window);
        l.resume = true;
        let s = joined(&build_args(&v, l).unwrap());
        assert!(s.contains("-object iothread,id=io0"));
        assert!(s.contains("virtio-blk-pci,drive=disk0,iothread=io0,num-queues=4"));
        assert!(s.contains("virtio-gpu-pci,xres=1920,yres=1080"));
        assert!(s.contains("hostfwd=tcp:127.0.0.1:53389-:3389"));
        assert!(s.contains("cache.no-flush=off"));
        assert!(s.contains("-incoming defer"));
        assert!(!s.contains("nvme"));
    }

    #[test]
    fn installing_skips_flushes() {
        let mut v = vm(GuestOs::Windows, true);
        v.config.qemu.installing = true;
        let s = joined(&build_args(&v, win(Accel::Hvf, Display::Window)).unwrap());
        assert!(s.contains("cache.no-flush=on"));
    }

    #[test]
    fn commas_in_paths_are_doubled() {
        let v = vm(GuestOs::Windows, false);
        let a = build_args(&v, win(Accel::Hvf, Display::Window)).unwrap();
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
        let e = build_args(&v, win(Accel::Hvf, Display::Window)).unwrap_err();
        assert!(e.to_string().contains("lodge eject win11"));
    }

    #[test]
    fn software_cpu_for_tests() {
        let a = build_args(&vm(GuestOs::Windows, true), win(Accel::Tcg, Display::None)).unwrap();
        let s = joined(&a);
        assert!(s.contains("-cpu max,pauth-impdef=on"));
        assert!(s.contains("-display none"));
    }

    #[test]
    fn intel_guests_are_refused() {
        let mut v = vm(GuestOs::Windows, true);
        v.config.arch = Arch::X86_64;
        assert!(build_args(&v, win(Accel::Hvf, Display::Window)).is_err());
    }
}
