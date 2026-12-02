//! End-to-end tests of the `lodge` binary, run against the do-nothing
//! backend so they pass on any OS (including CI machines without Hyper-V).
//! They cover everything except actually booting a VM.

use assert_cmd::Command;

fn lodge(home: &std::path::Path) -> Command {
    let mut c = Command::cargo_bin("lodge").unwrap();
    c.env("LODGE_HOME", home).env("LODGE_BACKEND", "none");
    c
}

fn stdout(c: &mut Command) -> String {
    String::from_utf8(c.assert().success().get_output().stdout.clone()).unwrap()
}

#[test]
fn create_list_edit_delete() {
    let home = tempfile::tempdir().unwrap();
    let iso = home.path().join("installer.iso");
    std::fs::write(&iso, b"not really an iso").unwrap();

    let out = stdout(
        lodge(home.path())
            .args(["create", "dev", "--iso"])
            .arg(&iso)
            .args(["--cpus", "1", "--memory", "1G", "--disk", "8G"]),
    );
    assert!(out.contains("Created 'dev'"), "{out}");

    let out = stdout(lodge(home.path()).arg("list"));
    assert!(out.contains("dev") && out.contains("stopped"), "{out}");

    let out = stdout(lodge(home.path()).args(["info", "dev"]));
    assert!(
        out.contains("Memory:     1 GB") && out.contains("installer.iso"),
        "{out}"
    );

    stdout(lodge(home.path()).args(["set", "dev", "--memory", "2G"]));
    stdout(lodge(home.path()).args(["eject", "dev"]));
    let out = stdout(lodge(home.path()).args(["info", "dev"]));
    assert!(
        out.contains("Memory:     2 GB") && out.contains("Installer:  none"),
        "{out}"
    );

    // Duplicate names and bad input fail with a message, not a panic.
    lodge(home.path()).args(["create", "dev"]).assert().failure();
    lodge(home.path()).args(["create", "bad name"]).assert().failure();
    lodge(home.path())
        .args(["create", "x", "--memory", "lots"])
        .assert()
        .failure();
    lodge(home.path())
        .args(["create", "x", "--iso", "/no/such.iso"])
        .assert()
        .failure();

    stdout(lodge(home.path()).args(["delete", "dev", "--yes"]));
    let out = stdout(lodge(home.path()).arg("list"));
    assert!(out.contains("No VMs yet"), "{out}");
}

#[test]
fn start_explains_missing_backend() {
    let home = tempfile::tempdir().unwrap();
    stdout(lodge(home.path()).args(["create", "x", "--memory", "1G", "--disk", "2G", "--cpus", "1"]));
    let out = lodge(home.path())
        .args(["start", "x"])
        .assert()
        .failure()
        .get_output()
        .stderr
        .clone();
    assert!(String::from_utf8_lossy(&out).contains("no hypervisor backend"));
}

#[test]
fn delete_needs_typed_confirmation() {
    let home = tempfile::tempdir().unwrap();
    stdout(lodge(home.path()).args(["create", "keep", "--memory", "1G", "--disk", "2G", "--cpus", "1"]));
    let out = stdout(lodge(home.path()).args(["delete", "keep"]).write_stdin("nope\n"));
    assert!(out.contains("Nothing deleted"));
    assert!(stdout(lodge(home.path()).arg("list")).contains("keep"));
}
