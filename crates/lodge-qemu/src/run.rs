//! Creating, starting, stopping and checking VMs run by QEMU.

use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use lodge_core::backend::{HostCheck, VmState};
use lodge_core::{Error, Result, VmBundle};

use crate::args::{Accel, Display, build_args};
use crate::tools::Tools;
use crate::{FLASH_SIZE, firmware_code_path, firmware_vars_path, lock, qmp, qmp_socket_path};
use crate::{tpm_socket_path, tpm_state_dir};

fn io(context: &str, e: std::io::Error) -> Error {
    Error::Backend(format!("{context}: {e}"))
}

/// Copies a firmware image into the VM folder and pads it to the size QEMU's
/// flash chips need. Keeping a copy per VM means a QEMU upgrade can't change
/// the firmware under an installed Windows.
fn copy_flash(from: &Path, to: &Path) -> Result<()> {
    fs::copy(from, to).map_err(|e| io(&format!("copying {}", from.display()), e))?;
    let f = fs::OpenOptions::new()
        .write(true)
        .open(to)
        .map_err(|e| io(&format!("opening {}", to.display()), e))?;
    let len = f.metadata().map_err(|e| io("reading firmware size", e))?.len();
    if len < FLASH_SIZE {
        f.set_len(FLASH_SIZE).map_err(|e| io("padding firmware", e))?;
    }
    Ok(())
}

/// Creates the disk, the firmware copies and the TPM's state folder.
pub fn provision(vm: &VmBundle, tools: &Tools) -> Result<()> {
    let fw = tools.firmware()?;
    if vm.config.tpm {
        tools.swtpm()?;
    }
    lodge_core::disk::create_sparse_raw(&vm.disk_path(), vm.config.disk.size_bytes)?;
    copy_flash(&fw.code, &firmware_code_path(vm))?;
    copy_flash(&fw.vars, &firmware_vars_path(vm))?;
    fs::create_dir_all(tpm_state_dir(vm)).map_err(|e| io("creating the TPM folder", e))?;
    Ok(())
}

/// The QEMU part of `lodge doctor`. These are warnings rather than failures
/// on a Mac, because only Windows VMs need QEMU.
pub fn check_host(check: &mut HostCheck, arch: lodge_core::config::Arch) {
    let tools = match Tools::locate(arch) {
        Ok(t) => t,
        Err(e) => {
            check.warn(format!("Windows VMs: {e}"));
            return;
        }
    };
    let version = Command::new(&tools.qemu)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.lines().next().map(str::to_string))
        .unwrap_or_else(|| "version unknown".into());
    check.pass(format!("Windows VMs: {version} at {}", tools.qemu.display()));
    match tools.firmware() {
        Ok(fw) => check.pass(format!("Windows VMs: UEFI firmware at {}", fw.code.display())),
        Err(e) => check.warn(format!("Windows VMs: {e}")),
    }
    match tools.swtpm() {
        Ok(p) => check.pass(format!("Windows VMs: swtpm (virtual TPM) at {}", p.display())),
        Err(e) => check.warn(format!("Windows VMs: {e}")),
    }
}

pub fn state(vm: &VmBundle) -> VmState {
    if lock::running_pid(vm).is_some() {
        VmState::Running
    } else {
        VmState::Stopped
    }
}

/// Presses the VM's power button (the guest shuts down cleanly), or with
/// `force` ends QEMU at once, like pulling the plug.
pub fn stop(vm: &VmBundle, force: bool) -> Result<()> {
    let pid =
        lock::running_pid(vm).ok_or_else(|| Error::Backend(format!("'{}' isn't running", vm.name())))?;
    let cmd = if force { "quit" } else { "system_powerdown" };
    match qmp::command(&qmp_socket_path(vm), cmd) {
        Ok(_) => Ok(()),
        // QEMU may exit before it answers "quit"; that's success too.
        Err(_) if force && lock::running_pid(vm).is_none() => Ok(()),
        Err(e) if force => {
            if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
                return Err(Error::Backend(format!(
                    "{e}; and couldn't end QEMU (process {pid}): {}",
                    std::io::Error::last_os_error()
                )));
            }
            lock::clear(vm);
            Ok(())
        }
        Err(e) => Err(Error::Backend(format!(
            "{e}; `lodge stop {} --force` turns it off",
            vm.name()
        ))),
    }
}

fn wait_for_socket(path: &Path, child: &mut Child, what: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(Error::Backend(format!("{what} exited early ({status})")));
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(Error::Backend(format!("{what} didn't start within 10 seconds")))
}

/// Ends a helper process if it's still running.
struct KillOnDrop(Option<Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Boots the VM and blocks until it shuts down.
///
/// Ctrl-C, closing the terminal or `kill` on this process presses the VM's
/// power button; a second one pulls the plug.
pub fn run(vm: &VmBundle, tools: &Tools, accel: Accel, display: Display) -> Result<()> {
    if let Some(pid) = lock::running_pid(vm) {
        return Err(Error::Backend(format!(
            "'{}' is already running (QEMU process {pid})",
            vm.name()
        )));
    }
    if !firmware_code_path(vm).is_file() || !firmware_vars_path(vm).is_file() {
        return Err(Error::Backend(format!(
            "the firmware files in {} are missing",
            vm.dir.display()
        )));
    }
    let args = build_args(vm, accel, display)?;
    if std::env::var_os("LODGE_DEBUG").is_some() {
        eprintln!("{} {}", tools.qemu.display(), args.join(" "));
    }

    let qmp_sock = qmp_socket_path(vm);
    let tpm_sock = tpm_socket_path(vm);
    let _ = fs::remove_file(&qmp_sock);
    let _ = fs::remove_file(&tpm_sock);

    // In a window, the VM gets its own process group: Ctrl-C in this
    // terminal then reaches only us, and we turn it into a clean shutdown
    // instead of QEMU dying mid-write. With the serial console in this
    // terminal, QEMU must stay in the foreground group to read the keyboard.
    let own_group = display != Display::Serial;

    let _swtpm = if vm.config.tpm {
        let state_dir = tpm_state_dir(vm);
        fs::create_dir_all(&state_dir).map_err(|e| io("creating the TPM folder", e))?;
        let mut cmd = Command::new(tools.swtpm()?);
        cmd.arg("socket")
            .arg("--tpm2")
            .arg("--tpmstate")
            .arg(format!("dir={}", state_dir.display()))
            .arg("--ctrl")
            .arg(format!("type=unixio,path={}", tpm_sock.display()))
            // Exit when QEMU disconnects, so it can't outlive the VM.
            .arg("--terminate")
            .stdin(Stdio::null())
            .process_group(0);
        let mut child = cmd.spawn().map_err(|e| io("starting swtpm", e))?;
        wait_for_socket(&tpm_sock, &mut child, "swtpm")?;
        KillOnDrop(Some(child))
    } else {
        KillOnDrop(None)
    };

    let mut cmd = Command::new(&tools.qemu);
    cmd.args(&args).current_dir(&vm.dir);
    if own_group {
        cmd.stdin(Stdio::null()).process_group(0);
    }
    let mut qemu = cmd
        .spawn()
        .map_err(|e| io(&format!("starting {}", tools.qemu.display()), e))?;
    let qemu_pid = qemu.id();
    lock::write(vm, qemu_pid).map_err(|e| io("writing run.pid", e))?;

    // Turn our own shutdown signals into power-button presses.
    let mut signals =
        Signals::new([SIGINT, SIGTERM, SIGHUP]).map_err(|e| io("installing signal handlers", e))?;
    let handle = signals.handle();
    let presses = Arc::new(AtomicU32::new(0));
    let presses_in_thread = Arc::clone(&presses);
    let sock_for_thread = qmp_sock.clone();
    let watcher = thread::spawn(move || {
        for _ in signals.forever() {
            let n = presses_in_thread.fetch_add(1, Ordering::SeqCst);
            let cmd = if n == 0 { "system_powerdown" } else { "quit" };
            if n == 0 {
                eprintln!("Asking the guest to shut down (press Ctrl-C again to turn it off)...");
            }
            if qmp::command(&sock_for_thread, cmd).is_err() && n > 0 {
                unsafe { libc::kill(qemu_pid as i32, libc::SIGKILL) };
            }
        }
    });

    let status = qemu.wait();
    handle.close();
    let _ = watcher.join();
    lock::clear(vm);
    let _ = fs::remove_file(&qmp_sock);
    let _ = fs::remove_file(&tpm_sock);
    let _ = std::io::stdout().flush();

    let status = status.map_err(|e| io("waiting for QEMU", e))?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Backend(format!("QEMU exited with {status}")))
    }
}
