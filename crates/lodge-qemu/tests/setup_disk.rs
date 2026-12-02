//! Builds a small stand-in for the virtio-win ISO with xorriso, then checks
//! that Lodge's own ISO reader finds the ARM64 drivers in it and that the
//! setup CD holds the answer file, the first-logon script and the drivers
//! in the folders Windows Setup looks in. Skipped when xorriso isn't
//! installed (CI installs it; on a Mac, Lodge uses the built-in hdiutil).

use std::fs;
use std::path::Path;
use std::process::Command;

use lodge_core::library::VmBundle;
use lodge_core::{Arch, DiskFormat, GuestOs, NetworkMode, NewVm, VmConfig};
use lodge_qemu::iso::Iso;
use lodge_qemu::unattend::{Unattend, arm64_driver_folders, build_setup_disk, setup_disk_path};

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn put(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// A tree shaped like virtio-win: one folder per driver, then a Windows
/// version, then an architecture.
fn fake_virtio_win(dir: &Path) -> std::path::PathBuf {
    let tree = dir.join("tree");
    put(
        &tree,
        "viostor/w11/ARM64/viostor.inf",
        b"[Version]\r\nSignature=\"$WINDOWS NT$\"\r\n",
    );
    put(&tree, "viostor/w11/ARM64/viostor.sys", &vec![7u8; 300_000]);
    put(&tree, "viostor/w11/ARM64/viostor.cat", b"cat");
    put(&tree, "viostor/w11/amd64/viostor.inf", b"wrong architecture");
    put(&tree, "NetKVM/w11/ARM64/netkvm.inf", b"netkvm");
    put(&tree, "NetKVM/w11/ARM64/netkvm.sys", &vec![9u8; 5000]);
    put(&tree, "viogpudo/w11/ARM64/viogpudo.inf", b"gpu");
    put(&tree, "Balloon/w10/ARM64/balloon.inf", b"only for Windows 10");
    put(&tree, "guest-agent/qemu-ga-x86_64.msi", b"msi");
    let iso = dir.join("virtio-win.iso");
    let out = Command::new("xorriso")
        .args(["-as", "mkisofs", "-J", "-joliet-long", "-V", "virtio-win", "-o"])
        .arg(&iso)
        .arg(&tree)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    iso
}

fn unattend() -> Unattend {
    Unattend {
        user: "sam".into(),
        password: "pa<ss>&\"word".into(),
        language: "en-US".into(),
        time_zone: "Central Standard Time".into(),
        computer_name: "LODGE-WIN11".into(),
        remote_desktop: true,
        guest_tweaks: true,
        accept_license: false,
        benchmark: true,
    }
}

#[test]
fn reads_iso_and_builds_setup_disk() {
    if !have("xorriso") {
        eprintln!("skipping: xorriso is needed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = fake_virtio_win(tmp.path());

    // The ISO reader: Joliet keeps the real case, lookups ignore case.
    let mut iso = Iso::open(&iso_path).unwrap();
    assert_eq!(
        arm64_driver_folders(&mut iso).unwrap(),
        vec!["NetKVM", "viogpudo", "viostor"]
    );
    let sys = iso.find("VIOSTOR/w11/arm64/viostor.SYS").unwrap().unwrap();
    assert_eq!(iso.read(&sys).unwrap(), vec![7u8; 300_000]);
    assert!(iso.find("viostor/w11/ARM64/missing.inf").unwrap().is_none());

    // The setup CD.
    let cfg = VmConfig::from_request(
        NewVm {
            name: "win11".into(),
            guest: GuestOs::Windows,
            cpus: Some(4),
            memory_bytes: None,
            disk_bytes: None,
            install_media: None,
            drivers_media: None,
            display: None,
            network: NetworkMode::Nat,
            tpm: Some(true),
        },
        Arch::Arm64,
        DiskFormat::Raw,
    )
    .unwrap();
    let vm = VmBundle {
        dir: tmp.path().to_path_buf(),
        config: cfg,
    };
    let folders = build_setup_disk(&vm, &unattend(), &iso_path).unwrap();
    assert_eq!(folders, vec!["NetKVM", "viogpudo", "viostor"]);

    // Read the setup CD back with Lodge's own ISO reader, the way Windows
    // would see it (Joliet names).
    let img = setup_disk_path(&vm);
    assert!(img.extension().unwrap() == "iso");
    assert!(
        !tmp.path().join("setup-files").exists(),
        "the staging folder holds the password and must go"
    );
    let mut setup = Iso::open(&img).unwrap();
    fn read(setup: &mut Iso, path: &str) -> Vec<u8> {
        let e = setup
            .find(path)
            .unwrap()
            .unwrap_or_else(|| panic!("{path} missing"));
        setup.read(&e).unwrap()
    }
    let xml = String::from_utf8(read(&mut setup, "autounattend.xml")).unwrap();
    assert!(xml.contains("<Value>pa&lt;ss&gt;&amp;&quot;word</Value>"));
    assert!(xml.contains("<AcceptEula>false</AcceptEula>"));
    // Windows Setup rejects an answer file that isn't well-formed XML.
    if have("xmllint") {
        let f = tmp.path().join("check.xml");
        fs::write(&f, &xml).unwrap();
        let out = Command::new("xmllint").arg("--noout").arg(&f).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(read(&mut setup, "lodge/firstlogon.ps1").starts_with(b"# Written by Lodge"));
    // Boot drivers in both places, the display driver only in drivers\.
    assert_eq!(
        read(&mut setup, "$WinPEDriver$/viostor/viostor.sys"),
        vec![7u8; 300_000]
    );
    assert_eq!(read(&mut setup, "$WinPEDriver$/NetKVM/netkvm.inf"), b"netkvm");
    assert_eq!(read(&mut setup, "drivers/viogpudo/viogpudo.inf"), b"gpu");
    assert_eq!(read(&mut setup, "drivers/viostor/viostor.cat"), b"cat");
    assert!(setup.find("$WinPEDriver$/viogpudo").unwrap().is_none());
    let drivers = setup.find("drivers").unwrap().unwrap();
    let names: Vec<String> = setup
        .list(&drivers)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names.len(), 3, "{names:?}");
    // Real case kept (Windows matches case-insensitively, but people read it).
    assert!(names.contains(&"NetKVM".to_string()), "{names:?}");
}

#[test]
fn refuses_drivers_iso_without_arm64_storage_driver() {
    if !have("xorriso") {
        eprintln!("skipping: xorriso is needed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let tree = tmp.path().join("tree");
    put(&tree, "NetKVM/w11/ARM64/netkvm.inf", b"netkvm");
    let iso = tmp.path().join("old.iso");
    assert!(
        Command::new("xorriso")
            .args(["-as", "mkisofs", "-J", "-o"])
            .arg(&iso)
            .arg(&tree)
            .output()
            .unwrap()
            .status
            .success()
    );
    let cfg = VmConfig::from_request(
        NewVm {
            name: "w".into(),
            guest: GuestOs::Windows,
            cpus: None,
            memory_bytes: None,
            disk_bytes: None,
            install_media: None,
            drivers_media: None,
            display: None,
            network: NetworkMode::Nat,
            tpm: Some(true),
        },
        Arch::Arm64,
        DiskFormat::Raw,
    )
    .unwrap();
    let vm = VmBundle {
        dir: tmp.path().to_path_buf(),
        config: cfg,
    };
    let err = build_setup_disk(&vm, &unattend(), &iso).unwrap_err().to_string();
    assert!(err.contains("viostor"), "{err}");
}
