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

use serde_json::{Value, json};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use lodge_core::backend::{HostCheck, VmState};
use lodge_core::config::{DiskBus, Gpu};
use lodge_core::{Error, Result, VmBundle};

use crate::args::{Accel, Display, Launch, build_args};
use crate::qmp::Qmp;
use crate::tools::Tools;
use crate::unattend::setup_disk_path;
use crate::{FLASH_SIZE, firmware_code_path, firmware_vars_path, lock, qmp, qmp_socket_path};
use crate::{is_suspended, report, suspend_info_path, suspend_state_path, tpm_socket_path, tpm_state_dir};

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
    } else if is_suspended(vm) {
        VmState::Suspended
    } else {
        VmState::Stopped
    }
}

fn discard_suspended_state(vm: &VmBundle) {
    let _ = fs::remove_file(suspend_state_path(vm));
    let _ = fs::remove_file(suspend_info_path(vm));
}

/// Presses the VM's power button (the guest shuts down cleanly), or with
/// `force` ends QEMU at once, like pulling the plug.
pub fn stop(vm: &VmBundle, force: bool) -> Result<()> {
    let Some(pid) = lock::running_pid(vm) else {
        // A suspended VM has nothing running; "turning it off" means
        // throwing away its saved state, so the next start boots afresh.
        if force && is_suspended(vm) {
            discard_suspended_state(vm);
            return Ok(());
        }
        return Err(Error::Backend(format!("'{}' isn't running", vm.name())));
    };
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
    let resume = is_suspended(vm);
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
    let args = build_args(
        vm,
        Launch {
            accel,
            display,
            resume,
        },
    )?;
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
    let started = Instant::now();

    if resume {
        if let Err(e) = restore(vm, &qmp_sock, &mut qemu) {
            let _ = qemu.kill();
            let _ = qemu.wait();
            lock::clear(vm);
            return Err(Error::Backend(format!(
                "{e}\nThe saved state is still there. `lodge stop {} --force` throws it away so the VM boots afresh.",
                vm.name()
            )));
        }
        eprintln!(
            "Resumed '{}' in {:.1} seconds.",
            vm.name(),
            started.elapsed().as_secs_f64()
        );
        discard_suspended_state(vm);
    } else if needs_boot_key(vm) {
        press_boot_key(qmp_sock.clone(), accel);
    }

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
    finish_install_if_done(vm);
    if status.success() {
        Ok(())
    } else {
        Err(Error::Backend(format!("QEMU exited with {status}")))
    }
}

/// Windows' installer shows "Press any key to boot from CD or DVD" for a
/// few seconds and otherwise skips the CD. On the first boot of an
/// unattended install (the disk is still empty) Lodge presses Enter for
/// the user until the installer has had its chance.
fn needs_boot_key(vm: &VmBundle) -> bool {
    use std::os::unix::fs::MetadataExt;
    let q = &vm.config.qemu;
    let used = fs::metadata(vm.disk_path())
        .map(|m| m.blocks() * 512)
        .unwrap_or(0);
    q.installing && vm.config.install_media.is_some() && used < 1024 * 1024 * 1024
}

/// How much of the Windows ISO the VM has read once Windows' boot manager
/// is loading the installer. The firmware and the "press any key" prompt
/// read only the ISO's small boot image (about 1.5 MB); the installer image
/// that follows is hundreds of megabytes.
const BOOT_STARTED_BYTES: u64 = 32 * 1024 * 1024;

/// Bytes the VM has read from the Windows ISO so far.
fn iso_bytes_read(q: &mut Qmp) -> u64 {
    q.execute("query-blockstats", None)
        .ok()
        .and_then(|v| {
            v.as_array()?
                .iter()
                .find(|d| d["device"] == "install")
                .and_then(|d| d["stats"]["rd_bytes"].as_u64())
        })
        .unwrap_or(0)
}

fn press_boot_key(sock: std::path::PathBuf, accel: Accel) {
    // With the software CPU the firmware takes minutes to reach the prompt.
    let window = match accel {
        Accel::Tcg => Duration::from_secs(300),
        _ => Duration::from_secs(45),
    };
    thread::spawn(move || {
        let deadline = Instant::now() + window;
        let key = json!({ "keys": [{ "type": "qcode", "data": "ret" }] });
        // QEMU's control socket serves one client at a time, so connect for
        // each press and let go in between; `lodge stop` or `lodge suspend`
        // can then get in at any moment.
        while Instant::now() < deadline {
            if let Ok(mut q) = Qmp::connect(&sock) {
                // Stop as soon as the installer is loading: by then the
                // "press any key" prompt has passed, and a stray Enter must
                // never reach Windows Setup (its license page is yours).
                if iso_bytes_read(&mut q) > BOOT_STARTED_BYTES {
                    return;
                }
                let _ = q.execute("send-key", Some(key.clone()));
            }
            thread::sleep(Duration::from_millis(700));
        }
    });
}

/// Once the guest has reported that Windows is installed and signed in,
/// switch the VM from "installing" to everyday settings: detach the ISOs and
/// the setup CD (it holds the account password), stop skipping disk
/// flushes, and use the resizable virtio display if its driver loaded.
fn finish_install_if_done(vm: &VmBundle) {
    if !vm.config.qemu.installing {
        return;
    }
    let Some(ready) = report::ready(vm) else {
        return;
    };
    let mut done = vm.clone();
    done.config.qemu.installing = false;
    done.config.install_media = None;
    done.config.drivers_media = None;
    if ready["display_driver"] == true {
        done.config.qemu.gpu = Gpu::Virtio;
    }
    match done.save() {
        Ok(()) => {
            let _ = fs::remove_file(setup_disk_path(vm));
            eprintln!("Windows finished installing. {}", report::describe(&ready));
            if done.config.qemu.gpu == Gpu::Virtio {
                eprintln!(
                    "From the next start the screen resizes with the window (virtio display). If it stays black, `lodge set {} --gpu ramfb` switches back.",
                    vm.name()
                );
            }
        }
        Err(e) => eprintln!("warning: couldn't record that Windows finished installing: {e}"),
    }
}

/// How a saved state was written, so resuming can read it the same way.
fn migration_setup(q: &mut Qmp, info: &Value) -> Result<()> {
    let mut caps = Vec::new();
    if info["mapped_ram"] == true {
        caps.push(json!({ "capability": "mapped-ram", "state": true }));
        caps.push(json!({ "capability": "multifd", "state": true }));
    }
    if !caps.is_empty() {
        q.execute("migrate-set-capabilities", Some(json!({ "capabilities": caps })))?;
    }
    if let Some(n) = info["multifd_channels"].as_u64() {
        q.execute("migrate-set-parameters", Some(json!({ "multifd-channels": n })))?;
    }
    Ok(())
}

/// The migration target, as QMP arguments. QEMU 8.2 and later take a
/// structured "channels" form, which copes with any file name; older ones
/// only a "file:" URI, where a comma would end the name.
fn file_target(q: &mut Qmp, path: &Path) -> Result<Value> {
    let v = q.execute("query-version", None)?;
    let (major, minor) = (
        v["qemu"]["major"].as_u64().unwrap_or(0),
        v["qemu"]["minor"].as_u64().unwrap_or(0),
    );
    let name = path.to_string_lossy().into_owned();
    if (major, minor) >= (8, 2) {
        Ok(json!({ "channels": [{
            "channel-type": "main",
            "addr": { "transport": "file", "filename": name, "offset": 0 }
        }] }))
    } else if name.contains(',') {
        Err(Error::Backend(format!(
            "QEMU {major}.{minor} can't save to a folder whose path has a comma; update QEMU"
        )))
    } else {
        Ok(json!({ "uri": format!("file:{name}") }))
    }
}

/// Polls until a save or restore finishes. Returns QEMU's final report.
fn wait_for_migration(q: &mut Qmp, what: &str) -> Result<Value> {
    loop {
        let st = q.execute("query-migrate", None)?;
        match st["status"].as_str().unwrap_or("") {
            "completed" => return Ok(st),
            "failed" | "cancelled" => {
                return Err(Error::Backend(format!(
                    "{what} failed: {}",
                    st["error-desc"].as_str().unwrap_or("QEMU gave no reason")
                )));
            }
            _ => thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn restore(vm: &VmBundle, sock: &Path, qemu: &mut Child) -> Result<()> {
    let info: Value = serde_json::from_str(
        &fs::read_to_string(suspend_info_path(vm)).map_err(|e| io("reading suspended.json", e))?,
    )
    .map_err(|e| Error::Backend(format!("suspended.json is damaged: {e}")))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut q = loop {
        if let Ok(q) = Qmp::connect(sock) {
            break q;
        }
        if let Ok(Some(status)) = qemu.try_wait() {
            return Err(Error::Backend(format!("QEMU exited while resuming ({status})")));
        }
        if Instant::now() > deadline {
            return Err(Error::Backend("QEMU's control socket never came up".into()));
        }
        thread::sleep(Duration::from_millis(20));
    };
    migration_setup(&mut q, &info)?;
    let target = file_target(&mut q, &suspend_state_path(vm))?;
    q.execute("migrate-incoming", Some(target))?;
    // An incoming migration reports through query-migrate too.
    wait_for_migration(&mut q, "resuming")?;
    // Wait until QEMU has applied everything, then let the CPUs run.
    loop {
        let st = q.execute("query-status", None)?;
        match st["status"].as_str().unwrap_or("") {
            "inmigrate" => thread::sleep(Duration::from_millis(20)),
            _ => break,
        }
    }
    q.execute("cont", None)?;
    Ok(())
}

/// Saves the running VM to `suspended.state` and stops QEMU. The next
/// `run` resumes from it. Returns a one-line summary with the timings.
///
/// How it works: QEMU's "migration" feature normally copies a running VM to
/// another computer. Pointed at a file instead, it writes the VM's memory
/// and every device's state there. Lodge pauses the VM first, so nothing
/// changes while it's written, and the disk needs no copy: it stays exactly
/// as the paused VM left it. On QEMU 9 and later, "mapped-ram" puts each
/// memory page at a fixed spot in the file and skips pages that are all
/// zeros, and "multifd" writes and reads with several threads at once, so
/// both directions run at close to the SSD's speed.
pub fn suspend(vm: &VmBundle) -> Result<String> {
    let pid =
        lock::running_pid(vm).ok_or_else(|| Error::Backend(format!("'{}' isn't running", vm.name())))?;
    if vm.config.qemu.disk_bus == DiskBus::Nvme {
        return Err(Error::Unsupported(format!(
            "QEMU can't save a VM whose disk is NVMe (its emulated NVMe controller has no save support). VMs made with `lodge create --unattended` use the virtio disk, which can. '{}' can only be shut down.",
            vm.name()
        )));
    }
    let started = Instant::now();
    let mut q = Qmp::connect(&qmp_socket_path(vm))?;
    let caps = q.execute("query-migrate-capabilities", None)?;
    let mapped_ram = caps
        .as_array()
        .is_some_and(|a| a.iter().any(|c| c["capability"] == "mapped-ram"));
    let channels = vm.config.cpus.clamp(2, 8);
    let info = json!({
        "mapped_ram": mapped_ram,
        "multifd_channels": if mapped_ram { Some(channels) } else { None },
        "memory_bytes": vm.config.memory_bytes,
        "cpus": vm.config.cpus,
    });
    let state = suspend_state_path(vm);
    let _ = fs::remove_file(&state);

    q.execute("stop", None)?;
    let result = (|| {
        migration_setup(&mut q, &info)?;
        let target = file_target(&mut q, &state)?;
        q.execute("migrate", Some(target))?;
        wait_for_migration(&mut q, "saving")
    })();
    let done = match result {
        Ok(done) => done,
        Err(e) => {
            // Leave the VM running as it was.
            let _ = q.execute("cont", None);
            let _ = fs::remove_file(&state);
            return Err(e);
        }
    };
    let save_secs = started.elapsed().as_secs_f64();
    fs::write(
        suspend_info_path(vm),
        serde_json::to_string_pretty(&info).unwrap_or_default(),
    )
    .map_err(|e| io("writing suspended.json", e))?;
    let _ = q.execute("quit", None);
    drop(q);
    // Wait for QEMU (and so `run`) to finish.
    let deadline = Instant::now() + Duration::from_secs(30);
    while lock::running_pid(vm) == Some(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    let on_disk = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&state).map(|m| m.blocks() * 512).unwrap_or(0)
    };
    let mb = |b: f64| b / (1024.0 * 1024.0);
    let _ = done;
    Ok(format!(
        "Suspended '{}' in {:.1} seconds ({:.0} MB saved{}). `lodge start {}` resumes it.",
        vm.name(),
        save_secs,
        mb(on_disk as f64),
        if mapped_ram { ", skipping empty memory" } else { "" },
        vm.name()
    ))
}
