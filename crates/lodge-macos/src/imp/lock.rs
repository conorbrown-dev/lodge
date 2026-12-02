//! `run.pid` records which process is running a VM, so `lodge stop` and
//! `lodge list` (in another terminal) can find it.

use std::fs;

use lodge_core::VmBundle;

pub fn running_pid(vm: &VmBundle) -> Option<i32> {
    let path = vm.run_lock_path();
    let pid: i32 = fs::read_to_string(&path).ok()?.trim().parse().ok()?;
    // Signal 0 checks the process exists without sending anything. If it's
    // gone (the run crashed or was killed), the lock is stale: tidy it up.
    let alive = pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM));
    if alive {
        Some(pid)
    } else {
        let _ = fs::remove_file(path);
        None
    }
}

pub fn write(vm: &VmBundle) -> std::io::Result<()> {
    fs::write(vm.run_lock_path(), std::process::id().to_string())
}

pub fn clear(vm: &VmBundle) {
    let _ = fs::remove_file(vm.run_lock_path());
}
