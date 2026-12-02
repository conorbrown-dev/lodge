//! What the guest tells Lodge about itself.
//!
//! The first-sign-in script in a Lodge-installed Windows sends one line of
//! JSON per event to `guest-report.log` (see `unattend.rs` for how). Lodge
//! reads it to learn that the install finished, which drivers loaded, and
//! the benchmark numbers.

use serde_json::Value;

use lodge_core::VmBundle;

use crate::guest_report_path;

/// Every report line the guest has sent, oldest first. Lines that aren't
/// JSON (a connection cut off halfway, say) are skipped.
pub fn read(vm: &VmBundle) -> Vec<Value> {
    std::fs::read_to_string(guest_report_path(vm))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .filter(|v| v.is_object())
        .collect()
}

/// The guest's "Windows is installed and signed in" report, if it sent one.
pub fn ready(vm: &VmBundle) -> Option<Value> {
    read(vm).into_iter().find(|v| v["stage"] == "ready")
}

/// A short human summary of one report line.
pub fn describe(v: &Value) -> String {
    let time = v["time"].as_str().unwrap_or("");
    match v["stage"].as_str().unwrap_or("?") {
        "ready" => {
            let list = |k: &str| {
                v[k].as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "none".into())
            };
            format!(
                "{time} Windows is ready: {}. Booted in {}s. Virtio drivers: {}. Devices without a driver: {}.",
                v["windows"].as_str().unwrap_or("?"),
                v["boot_seconds"],
                list("virtio_drivers"),
                list("devices_without_driver"),
            )
        }
        "benchmark" => {
            let mut s = format!(
                "{time} {} ({}s):",
                v["test"].as_str().unwrap_or("?"),
                v["seconds"]
            );
            for r in v["results"].as_array().into_iter().flatten() {
                s.push_str("\n    ");
                s.push_str(r.as_str().unwrap_or(""));
            }
            s
        }
        "done" => format!(
            "{time} First-sign-in script finished in {}s.",
            v["script_seconds"]
        ),
        other => format!("{time} {other}: {v}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lodge_core::config::{Arch, DiskFormat, GuestOs, NetworkMode, NewVm, VmConfig};

    #[test]
    fn reads_lines_and_skips_junk() {
        let dir = tempfile::tempdir().unwrap();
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
                tpm: None,
            },
            Arch::Arm64,
            DiskFormat::Raw,
        )
        .unwrap();
        let vm = VmBundle {
            dir: dir.path().into(),
            config: cfg,
        };
        assert!(ready(&vm).is_none());
        std::fs::write(
            guest_report_path(&vm),
            "{\"stage\":\"ready\",\"windows\":\"Windows 11 Pro\",\"boot_seconds\":31,\"virtio_drivers\":[\"Red Hat VirtIO GPU DOD controller\"]}\n{\"stage\":\"benchm\n{\"stage\":\"done\",\"script_seconds\":12}\n",
        )
        .unwrap();
        assert_eq!(read(&vm).len(), 2);
        let r = ready(&vm).unwrap();
        assert!(describe(&r).contains("Booted in 31s"));
    }
}
