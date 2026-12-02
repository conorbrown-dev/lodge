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

    // The firmware should start within a minute and a half even on a
    // software CPU: it writes to the serial console and switches the screen
    // from QEMU's 640x480 "not initialized" placeholder to its own mode.
    let shot = tmp.path().join("screen.ppm");
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        qmp.execute("screendump", Some(json!({ "filename": shot.to_str().unwrap() })))
            .unwrap();
        thread::sleep(Duration::from_millis(300));
        let header = std::fs::read(&shot).unwrap_or_default();
        let header = String::from_utf8_lossy(&header[..header.len().min(20)]).to_string();
        let serial = std::fs::read_to_string(vm.serial_log_path()).unwrap_or_default();
        let screen_set_up = header.starts_with("P6") && !header.contains("640 480");
        if screen_set_up && !serial.trim().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the firmware never started (screen header {header:?}, serial {serial:?})"
        );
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
