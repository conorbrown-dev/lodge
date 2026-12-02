//! Boots a real (empty) Windows-style VM under QEMU with the software CPU:
//! firmware, NVMe disk, TPM via swtpm and the control socket, then turns it
//! off. Needs qemu-system-aarch64, swtpm and the ARM64 UEFI firmware, so
//! it's ignored by default:
//!
//!     cargo test -p lodge-qemu -- --ignored

#![cfg(unix)]

use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use lodge_core::backend::{NoHypervisor, VmState};
use lodge_core::config::{Arch, DiskFormat, GIB, GuestOs, NetworkMode, NewVm, VmConfig};
use lodge_core::library::Library;
use lodge_qemu::qmp::Qmp;
use lodge_qemu::{Accel, Display, Tools};

#[test]
#[ignore = "needs QEMU, swtpm and UEFI firmware installed"]
fn boots_firmware_with_tpm_and_powers_off() {
    let tmp = tempfile::tempdir().unwrap();
    let library = Library::open(tmp.path().join("vms")).unwrap();
    // Stand-ins for the Windows and virtio-win ISOs, to check both attach.
    let iso = tmp.path().join("installer, test.iso");
    let drivers = tmp.path().join("drivers.iso");
    std::fs::write(&iso, vec![0u8; 1 << 20]).unwrap();
    std::fs::write(&drivers, vec![0u8; 1 << 20]).unwrap();
    let cfg = VmConfig::from_request(
        NewVm {
            name: "smoke".into(),
            guest: GuestOs::Windows,
            cpus: Some(2),
            memory_bytes: Some(GIB),
            disk_bytes: Some(GIB),
            install_media: Some(iso),
            drivers_media: Some(drivers),
            display: None,
            network: NetworkMode::Nat,
            tpm: Some(true),
        },
        Arch::Arm64,
        DiskFormat::Raw,
    )
    .unwrap();

    let tools = Tools::locate(Arch::Arm64).expect("QEMU not found");
    // Library::create needs a backend; NoHypervisor only makes the disk, so
    // provision the QEMU files ourselves afterwards.
    let vm = library.create(cfg, &NoHypervisor).unwrap();
    std::fs::remove_file(vm.disk_path()).unwrap();
    lodge_qemu::provision(&vm, &tools).unwrap();

    // If an assertion fails, still turn the VM off so QEMU and swtpm don't
    // outlive the test.
    struct PowerOff(lodge_core::library::VmBundle);
    impl Drop for PowerOff {
        fn drop(&mut self) {
            let _ = lodge_qemu::stop(&self.0, true);
        }
    }
    let _power_off = PowerOff(vm.clone());

    let vm_for_thread = vm.clone();
    let tools_for_thread = tools.clone();
    let runner =
        thread::spawn(move || lodge_qemu::run(&vm_for_thread, &tools_for_thread, Accel::Tcg, Display::None));

    // Wait for the control socket, then check the VM is running and has a TPM.
    let sock = lodge_qemu::qmp_socket_path(&vm);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut qmp = loop {
        if let Ok(q) = Qmp::connect(&sock) {
            break q;
        }
        assert!(Instant::now() < deadline, "QEMU's control socket never came up");
        assert!(!runner.is_finished(), "QEMU exited early: {:?}", runner.join());
        thread::sleep(Duration::from_millis(200));
    };
    let status = qmp.execute("query-status", None).unwrap();
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(lodge_qemu::state(&vm), VmState::Running);
    let tpms = qmp.execute("query-tpm", None).unwrap();
    assert_eq!(tpms[0]["model"], "tpm-tis", "{tpms}");

    // The firmware prints its version on the serial console as soon as it
    // runs; that's the proof it started. Drawing its logo can take minutes on
    // a slow machine's software CPU, so the screen is only reported, not
    // required: QEMU shows a 640x480 "not initialized" placeholder until then.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let serial = std::fs::read_to_string(vm.serial_log_path()).unwrap_or_default();
        if serial.contains("UEFI firmware") || serial.contains("BdsDxe") || serial.contains("TianoCore") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the firmware never started (serial {serial:?})"
        );
        thread::sleep(Duration::from_secs(1));
    }
    let shot = tmp.path().join("screen.ppm");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        qmp.execute("screendump", Some(json!({ "filename": shot.to_str().unwrap() })))
            .unwrap();
        thread::sleep(Duration::from_millis(300));
        let header = std::fs::read(&shot).unwrap_or_default();
        let header = String::from_utf8_lossy(&header[..header.len().min(20)]).to_string();
        if header.starts_with("P6") && !header.contains("640 480") {
            eprintln!("the firmware set up the screen");
            break;
        }
        if Instant::now() > deadline {
            eprintln!("note: the firmware hadn't set up the screen yet (slow software CPU)");
            break;
        }
        thread::sleep(Duration::from_secs(2));
    }
    if let Some(dest) = std::env::var_os("LODGE_SMOKE_SCREENSHOT") {
        std::fs::copy(&shot, dest).unwrap();
    }
    drop(qmp);

    lodge_qemu::stop(&vm, true).unwrap();
    let result = runner.join().unwrap();
    // "quit" makes QEMU exit normally.
    result.unwrap();
    assert_eq!(lodge_qemu::state(&vm), VmState::Stopped);
    assert!(!sock.exists());
    assert!(
        lodge_qemu::tpm_state_dir(&vm)
            .read_dir()
            .unwrap()
            .next()
            .is_some(),
        "swtpm saved no state"
    );
}

/// Runs one QMP command on a fresh connection. Lodge's own helpers (the
/// boot-key presser, resume) use the socket too, and QEMU serves one client
/// at a time, so tests don't hold on to it.
fn qmp(vm: &lodge_core::library::VmBundle, cmd: &str, args: Option<serde_json::Value>) -> serde_json::Value {
    let sock = lodge_qemu::qmp_socket_path(vm);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match Qmp::connect(&sock).and_then(|mut q| q.execute(cmd, args.clone())) {
            Ok(v) => return v,
            Err(e) => {
                assert!(Instant::now() < deadline, "{cmd}: {e}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn hmp(vm: &lodge_core::library::VmBundle, line: &str) -> String {
    qmp(vm, "human-monitor-command", Some(json!({ "command-line": line })))
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn firmware_started(vm: &lodge_core::library::VmBundle) -> bool {
    let serial = std::fs::read_to_string(vm.serial_log_path()).unwrap_or_default();
    serial.contains("UEFI firmware") || serial.contains("BdsDxe") || serial.contains("TianoCore")
}

/// The fast-device setup Lodge gives Windows VMs it installs by itself
/// (virtio disk with its own I/O thread, virtio display, the setup CD,
/// Remote Desktop and guest-report forwarding), then suspend and resume,
/// with timings printed for comparison against a cold boot:
///
///     cargo test -p lodge-qemu --test smoke -- --ignored --nocapture
#[test]
#[ignore = "needs QEMU, swtpm and UEFI firmware installed"]
fn fast_devices_suspend_and_resume() {
    use lodge_core::config::{DiskBus, Gpu};

    let tmp = tempfile::tempdir().unwrap();
    let library = Library::open(tmp.path().join("vms")).unwrap();
    let iso = tmp.path().join("win11.iso");
    std::fs::write(&iso, vec![0u8; 1 << 20]).unwrap();
    let mut cfg = VmConfig::from_request(
        NewVm {
            name: "fast".into(),
            guest: GuestOs::Windows,
            cpus: Some(2),
            memory_bytes: Some(GIB),
            disk_bytes: Some(GIB),
            install_media: Some(iso),
            drivers_media: None,
            display: None,
            network: NetworkMode::Nat,
            tpm: Some(true),
        },
        Arch::Arm64,
        DiskFormat::Raw,
    )
    .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    cfg.qemu.disk_bus = DiskBus::Virtio;
    cfg.qemu.gpu = Gpu::Virtio;
    cfg.qemu.rdp_port = Some(port);
    cfg.qemu.installing = true;

    let tools = Tools::locate(Arch::Arm64).expect("QEMU not found");
    let vm = library.create(cfg, &NoHypervisor).unwrap();
    std::fs::remove_file(vm.disk_path()).unwrap();
    lodge_qemu::provision(&vm, &tools).unwrap();
    std::fs::write(lodge_qemu::unattend::setup_disk_path(&vm), vec![0u8; 1 << 20]).unwrap();

    struct PowerOff(lodge_core::library::VmBundle);
    impl Drop for PowerOff {
        fn drop(&mut self) {
            let _ = lodge_qemu::stop(&self.0, true);
        }
    }
    let _power_off = PowerOff(vm.clone());

    let start = |vm: &lodge_core::library::VmBundle| {
        let (vm, tools) = (vm.clone(), tools.clone());
        thread::spawn(move || lodge_qemu::run(&vm, &tools, Accel::Tcg, Display::None))
    };

    // Cold boot.
    let cold = Instant::now();
    let runner = start(&vm);
    let deadline = Instant::now() + Duration::from_secs(180);
    while !firmware_started(&vm) {
        assert!(Instant::now() < deadline, "the firmware never started");
        assert!(!runner.is_finished(), "QEMU exited early: {:?}", runner.join());
        thread::sleep(Duration::from_millis(100));
    }
    let cold = cold.elapsed();

    let tree = hmp(&vm, "info qtree");
    for dev in ["virtio-blk-pci", "virtio-gpu-pci", "usb-storage"] {
        assert!(tree.contains(dev), "{dev} missing from:\n{tree}");
    }
    let threads = qmp(&vm, "query-iothreads", None);
    assert!(threads.to_string().contains("io0"), "{threads}");
    let blocks = qmp(&vm, "query-block", None).to_string();
    assert!(blocks.contains("\"setup\""), "{blocks}");
    let net = hmp(&vm, "info usernet");
    assert!(
        net.contains(&port.to_string()),
        "no Remote Desktop forward in:\n{net}"
    );

    // Let the firmware run a little longer, so memory isn't trivially empty.
    thread::sleep(Duration::from_secs(5));

    let summary = lodge_qemu::suspend(&vm).unwrap();
    runner.join().unwrap().unwrap();
    assert_eq!(lodge_qemu::state(&vm), VmState::Suspended);
    let state_mb = std::fs::metadata(lodge_qemu::suspend_state_path(&vm))
        .unwrap()
        .len()
        / (1 << 20);

    // Resume.
    let resumed = Instant::now();
    let runner = start(&vm);
    loop {
        let st = qmp(&vm, "query-status", None);
        if st["status"] == "running" {
            break;
        }
        assert!(resumed.elapsed() < Duration::from_secs(60), "never resumed: {st}");
        assert!(!runner.is_finished(), "QEMU exited: {:?}", runner.join());
        thread::sleep(Duration::from_millis(20));
    }
    let resumed = resumed.elapsed();
    assert_eq!(lodge_qemu::state(&vm), VmState::Running);
    // The saved state is used up, and the devices came back.
    let deadline = Instant::now() + Duration::from_secs(10);
    while lodge_qemu::is_suspended(&vm) {
        assert!(Instant::now() < deadline, "the saved state wasn't cleared");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(hmp(&vm, "info usernet").contains(&port.to_string()));

    eprintln!(
        "cold boot to firmware: {:.1} s (software CPU)",
        cold.as_secs_f64()
    );
    eprintln!("{summary}");
    eprintln!(
        "state file: {state_mb} MB; resume to running: {:.2} s",
        resumed.as_secs_f64()
    );
    if let Some(out) = std::env::var_os("LODGE_SMOKE_TIMINGS") {
        std::fs::write(
            out,
            format!(
                "cold_boot_to_firmware_s={:.2}\nresume_s={:.2}\nstate_mb={state_mb}\nsuspend={summary}\n",
                cold.as_secs_f64(),
                resumed.as_secs_f64()
            ),
        )
        .unwrap();
    }

    lodge_qemu::stop(&vm, true).unwrap();
    runner.join().unwrap().unwrap();
    assert_eq!(lodge_qemu::state(&vm), VmState::Stopped);
}
