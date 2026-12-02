//! `lodge`: the command-line front end.
//!
//! This file only parses commands and prints results. All the real work is in
//! `lodge-core` (VM folders and settings) and the platform backend picked at
//! compile time below.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use lodge_core::backend::{Hypervisor, Level, RunOptions, validate_for_host};
use lodge_core::config::{DiskBus, DisplayConfig, Gpu, GuestOs, NetworkMode, NewVm, VmConfig};
use lodge_core::host::HostInfo;
use lodge_core::library::Library;
use lodge_core::size::{format_size, parse_size};

#[derive(Parser)]
#[command(name = "lodge", version, about = "Create and run local virtual machines")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check that this computer is ready to run VMs
    Doctor,
    /// Create a new VM from an installer ISO
    Create {
        name: String,
        /// Installer ISO to boot from (e.g. an Ubuntu or Windows ISO)
        #[arg(long)]
        iso: Option<PathBuf>,
        /// A second ISO with drivers, e.g. virtio-win for Windows on a Mac
        #[arg(long)]
        drivers_iso: Option<PathBuf>,
        /// Guest operating system: linux, windows or other
        #[arg(long, default_value = "linux")]
        os: GuestOs,
        #[arg(long)]
        cpus: Option<u32>,
        /// Memory, e.g. 4G or 4096M
        #[arg(long)]
        memory: Option<String>,
        /// Disk size, e.g. 64G (the file grows as the guest uses it)
        #[arg(long)]
        disk: Option<String>,
        /// Display size, e.g. 1920x1080
        #[arg(long)]
        resolution: Option<String>,
        /// Give the VM no network card
        #[arg(long)]
        no_network: bool,
        /// Add a virtual TPM (default on for Windows guests)
        #[arg(long, overrides_with = "no_tpm")]
        tpm: bool,
        #[arg(long)]
        no_tpm: bool,
        /// Windows on a Mac: install Windows by itself, with no typing.
        /// Needs --iso (Windows 11 Arm64) and --drivers-iso (virtio-win)
        #[arg(long)]
        unattended: bool,
        /// With --unattended: the Windows account to create (default: your
        /// Mac user name). Lodge asks for its password.
        #[arg(long)]
        user: Option<String>,
        /// With --unattended: say that you have read and accept Microsoft's
        /// license terms for Windows. Without it, Setup stops at the license
        /// page for you to accept, then carries on by itself
        #[arg(long)]
        accept_windows_license: bool,
        /// With --unattended: Windows' language, matching the ISO
        #[arg(long, default_value = "en-US")]
        language: String,
        /// With --unattended: leave Remote Desktop off
        #[arg(long)]
        no_rdp: bool,
        /// With --unattended: leave Windows' power and visual settings alone
        #[arg(long)]
        no_guest_tweaks: bool,
        /// With --unattended: after the first sign-in, run Windows' own
        /// benchmarks, report the numbers (`lodge report`) and shut down
        #[arg(long)]
        benchmark: bool,
        /// Windows on a Mac: nvme or virtio (default: virtio with
        /// --unattended, which loads its driver; nvme otherwise)
        #[arg(long)]
        disk_bus: Option<String>,
    },
    /// Save a running VM to disk and stop it; `lodge start` resumes it
    Suspend { name: String },
    /// Open the VM in Remote Desktop (Windows VMs on a Mac): sharper,
    /// resizable and smoother than the VM window
    Rdp { name: String },
    /// Show what the guest reported: install finished, drivers, benchmarks
    Report { name: String },
    /// List VMs and whether they're running
    #[command(alias = "ls")]
    List,
    /// Show one VM's settings
    Info { name: String },
    /// Boot a VM (opens its window)
    Start {
        name: String,
        /// No window; attach this terminal to the guest's serial console
        #[arg(long)]
        headless: bool,
    },
    /// Shut a VM down (asks the guest; --force turns it off at once)
    Stop {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Change a stopped VM's CPUs, memory or ISOs
    Set {
        name: String,
        #[arg(long)]
        cpus: Option<u32>,
        #[arg(long)]
        memory: Option<String>,
        #[arg(long)]
        iso: Option<PathBuf>,
        #[arg(long)]
        drivers_iso: Option<PathBuf>,
        /// Windows on a Mac: ramfb (works everywhere, 800x600) or virtio
        /// (any size; needs the viogpudo driver in Windows)
        #[arg(long)]
        gpu: Option<String>,
    },
    /// Detach the installer and driver ISOs so the VM boots from its own disk
    Eject { name: String },
    /// Delete a VM and its disk
    #[command(alias = "rm")]
    Delete {
        name: String,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
}

/// Picks the hypervisor for the OS this binary was built for.
/// `LODGE_BACKEND=none` swaps in a do-nothing backend, so the tests (and
/// anyone curious) can exercise the CLI on a machine without a hypervisor.
fn backend() -> Box<dyn Hypervisor> {
    if std::env::var("LODGE_BACKEND").as_deref() == Ok("none") {
        return Box::new(lodge_core::backend::NoHypervisor);
    }
    #[cfg(target_os = "macos")]
    return Box::new(lodge_macos::MacHost);
    #[cfg(windows)]
    return Box::new(lodge_windows::HyperV);
    #[cfg(not(any(target_os = "macos", windows)))]
    return Box::new(lodge_core::backend::NoHypervisor);
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    let hv = backend();
    let library = Library::open(Library::default_root()?)?;
    match cli.command {
        Command::Doctor => doctor(hv.as_ref(), &library),
        Command::Create {
            name,
            iso,
            drivers_iso,
            os,
            cpus,
            memory,
            disk,
            resolution,
            no_network,
            tpm,
            no_tpm,
            unattended,
            user,
            accept_windows_license,
            language,
            no_rdp,
            no_guest_tweaks,
            benchmark,
            disk_bus,
        } => {
            let host = HostInfo::detect();
            let cpus = cpus.or_else(|| {
                (os == GuestOs::Windows)
                    .then(|| host.suggested_windows_cpus())
                    .flatten()
            });
            let req = NewVm {
                name,
                guest: os,
                cpus,
                memory_bytes: memory.as_deref().map(parse_size).transpose()?,
                disk_bytes: disk.as_deref().map(parse_size).transpose()?,
                install_media: iso.as_deref().map(absolute_iso).transpose()?,
                drivers_media: drivers_iso.as_deref().map(absolute_iso).transpose()?,
                display: resolution.as_deref().map(parse_resolution).transpose()?,
                network: if no_network {
                    NetworkMode::None
                } else {
                    NetworkMode::Nat
                },
                tpm: if tpm {
                    Some(true)
                } else if no_tpm {
                    Some(false)
                } else {
                    None
                },
            };
            let auto = if unattended {
                Some(AutoInstall {
                    user,
                    accept_license: accept_windows_license,
                    language,
                    remote_desktop: !no_rdp,
                    guest_tweaks: !no_guest_tweaks,
                    benchmark,
                })
            } else {
                if user.is_some() || accept_windows_license || benchmark {
                    bail!("--user, --accept-windows-license and --benchmark go with --unattended");
                }
                None
            };
            let disk_bus = match disk_bus.as_deref() {
                None if unattended => DiskBus::Virtio,
                None => DiskBus::Nvme,
                Some("nvme") => DiskBus::Nvme,
                Some("virtio") => DiskBus::Virtio,
                Some(other) => bail!("--disk-bus is nvme or virtio, not '{other}'"),
            };
            create(hv.as_ref(), &library, req, auto, disk_bus)
        }
        Command::Suspend { name } => {
            let vm = library.get(&name)?;
            println!("{}", hv.suspend(&vm)?);
            Ok(())
        }
        Command::Rdp { name } => rdp(&library, &name),
        Command::Report { name } => {
            let vm = library.get(&name)?;
            let lines = lodge_qemu::report::read(&vm);
            if lines.is_empty() {
                println!(
                    "'{name}' hasn't reported anything yet. Lodge-installed Windows reports once it has finished installing and signed in for the first time."
                );
            }
            for l in &lines {
                println!("{}", lodge_qemu::report::describe(l));
            }
            Ok(())
        }
        Command::List => list(hv.as_ref(), &library),
        Command::Info { name } => info(hv.as_ref(), &library, &name),
        Command::Start { name, headless } => {
            let vm = library.get(&name)?;
            for w in validate_for_host(&vm.config, &hv.capabilities(), &HostInfo::detect())? {
                eprintln!("warning: {w}");
            }
            let verb = if hv.state(&vm)? == lodge_core::backend::VmState::Suspended {
                "Resuming"
            } else {
                "Starting"
            };
            println!("{verb} '{}' with {}...", vm.name(), hv.engine(&vm.config));
            hv.start(&vm, &RunOptions { headless })?;
            Ok(())
        }
        Command::Stop { name, force } => {
            let vm = library.get(&name)?;
            hv.stop(&vm, force)?;
            println!(
                "{} '{}'.",
                if force { "Turned off" } else { "Asked to shut down" },
                vm.name()
            );
            Ok(())
        }
        Command::Set {
            name,
            cpus,
            memory,
            iso,
            drivers_iso,
            gpu,
        } => {
            let gpu = match gpu.as_deref() {
                None => None,
                Some("ramfb") => Some(Gpu::Ramfb),
                Some("virtio") => Some(Gpu::Virtio),
                Some(other) => bail!("--gpu is ramfb or virtio, not '{other}'"),
            };
            let iso = iso.as_deref().map(absolute_iso).transpose()?;
            let drivers_iso = drivers_iso.as_deref().map(absolute_iso).transpose()?;
            let memory = memory.as_deref().map(parse_size).transpose()?;
            edit(hv.as_ref(), &library, &name, |cfg| {
                if let Some(c) = cpus {
                    cfg.cpus = c;
                }
                if let Some(m) = memory {
                    cfg.memory_bytes = m;
                }
                if iso.is_some() {
                    cfg.install_media = iso.clone();
                }
                if drivers_iso.is_some() {
                    cfg.drivers_media = drivers_iso.clone();
                }
                if let Some(g) = gpu {
                    cfg.qemu.gpu = g;
                }
            })
        }
        Command::Eject { name } => edit(hv.as_ref(), &library, &name, |cfg| {
            cfg.install_media = None;
            cfg.drivers_media = None;
        }),
        Command::Delete { name, yes } => {
            let vm = library.get(&name)?;
            if !yes && !confirm_delete(vm.name(), &vm.dir)? {
                println!("Nothing deleted.");
                return Ok(());
            }
            library.delete(&name, hv.as_ref())?;
            println!("Deleted '{name}'.");
            Ok(())
        }
    }
}

fn doctor(hv: &dyn Hypervisor, library: &Library) -> Result<()> {
    let host = HostInfo::detect();
    println!("Lodge {} using {}", env!("CARGO_PKG_VERSION"), hv.name());
    println!(
        "Host: {} {} with {} CPUs and {} of memory",
        host.os,
        host.arch
            .map(|a| a.to_string())
            .unwrap_or_else(|| "unknown".into()),
        host.logical_cpus,
        format_size(host.memory_bytes)
    );
    println!("VMs are stored in {}\n", library.root().display());
    let check = hv.check_host();
    for f in &check.findings {
        let tag = match f.level {
            Level::Ok => " ok ",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        println!("  [{tag}] {}", f.message);
    }
    if check.ready() {
        println!("\nReady to run VMs.");
        Ok(())
    } else {
        bail!("this computer isn't ready yet; fix the FAIL items above")
    }
}

/// Choices for `lodge create --unattended`.
struct AutoInstall {
    user: Option<String>,
    accept_license: bool,
    language: String,
    remote_desktop: bool,
    guest_tweaks: bool,
    benchmark: bool,
}

/// A free TCP port on this computer, for Remote Desktop.
fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").context("finding a free port")?;
    Ok(l.local_addr()?.port())
}

/// Asks for the Windows account's password, unless the environment gives
/// one (for scripts such as scripts/win11-e2e.sh).
fn windows_password(user: &str) -> Result<String> {
    if let Ok(p) = std::env::var("LODGE_WINDOWS_PASSWORD") {
        return Ok(p);
    }
    loop {
        let a = rpassword::prompt_password(format!("Password for the Windows account '{user}': "))?;
        if a.is_empty() {
            eprintln!("Windows' Remote Desktop refuses accounts without a password; please choose one.");
            continue;
        }
        let b = rpassword::prompt_password("Type it again: ")?;
        if a == b {
            return Ok(a);
        }
        eprintln!("Those didn't match; try again.");
    }
}

fn create(
    hv: &dyn Hypervisor,
    library: &Library,
    req: NewVm,
    auto: Option<AutoInstall>,
    disk_bus: DiskBus,
) -> Result<()> {
    let caps = hv.capabilities();
    let mut config = VmConfig::from_request(req, caps.arch, caps.disk_format)?;
    config.qemu.disk_bus = disk_bus;
    let mut unattend = None;
    if let Some(auto) = &auto {
        if cfg!(windows) {
            bail!("--unattended is for Windows VMs on a Mac so far");
        }
        if config.guest != GuestOs::Windows {
            bail!("--unattended installs Windows; add --os windows");
        }
        if config.install_media.is_none() {
            bail!("--unattended needs the Windows 11 Arm64 ISO: --iso <file>");
        }
        let Some(virtio) = config.drivers_media.clone() else {
            bail!("--unattended needs the virtio-win drivers ISO: --drivers-iso <virtio-win.iso>");
        };
        let user = match &auto.user {
            Some(u) => u.clone(),
            None => std::env::var("USER").unwrap_or_else(|_| "lodge".into()),
        };
        if user.is_empty()
            || user.len() > 20
            || user.contains([
                '"', '/', '\\', '[', ']', ':', ';', '|', '=', ',', '+', '*', '?', '<', '>', '@',
            ])
        {
            bail!(
                "'{user}' can't be a Windows user name; pick one with --user (letters, digits, spaces, - and _)"
            );
        }
        if auto.remote_desktop {
            config.qemu.rdp_port = Some(free_port()?);
        }
        config.qemu.installing = true;
        let password = windows_password(&user)?;
        unattend = Some((
            lodge_qemu::unattend::Unattend {
                computer_name: lodge_qemu::unattend::computer_name(&config.name),
                time_zone: lodge_qemu::unattend::windows_time_zone(&lodge_qemu::unattend::host_time_zone())
                    .to_string(),
                user,
                password,
                language: auto.language.clone(),
                remote_desktop: auto.remote_desktop,
                guest_tweaks: auto.guest_tweaks,
                accept_license: auto.accept_license,
                benchmark: auto.benchmark,
            },
            virtio,
        ));
    }
    for w in validate_for_host(&config, &caps, &HostInfo::detect())? {
        eprintln!("warning: {w}");
    }
    if config.install_media.is_none() {
        eprintln!(
            "note: no --iso given; the VM has an empty disk and nothing to boot. Add one with `lodge set {} --iso <file>`.",
            config.name
        );
    }
    let vm = library.create(config, hv)?;
    println!("Created '{}' in {}", vm.name(), vm.dir.display());
    if let Some((u, virtio)) = &unattend {
        let made = lodge_qemu::unattend::build_setup_disk(&vm, u, virtio);
        match made {
            Ok(drivers) => {
                // The setup CD replaces the virtio-win ISO.
                let mut vm = vm.clone();
                vm.config.drivers_media = None;
                vm.save()?;
                println!(
                    "Windows will install itself, with drivers for: {}.",
                    drivers.join(", ")
                );
                if !u.accept_license {
                    println!(
                        "Setup will stop once, at Microsoft's license terms, for you to read and accept. Then it carries on by itself (add --accept-windows-license to skip that page)."
                    );
                }
                println!(
                    "The account '{}' and its password are on the VM's setup CD until the install finishes; Lodge deletes it then.",
                    u.user
                );
                println!(
                    "Windows will be the Pro edition, not yet activated; enter your own product key in Windows' Settings to activate it."
                );
            }
            Err(e) => {
                let _ = library.delete(vm.name(), hv);
                return Err(e).context("preparing the unattended install");
            }
        }
    }
    println!("Start it with: lodge start {}", vm.name());
    Ok(())
}

/// Writes a Remote Desktop file for the VM and opens it. On a Mac, the
/// free "Windows App" from the App Store opens it.
fn rdp(library: &Library, name: &str) -> Result<()> {
    let vm = library.get(name)?;
    let Some(port) = vm.config.qemu.rdp_port else {
        bail!(
            "'{name}' has no Remote Desktop port; only Windows VMs made with `lodge create --unattended` get one"
        );
    };
    // Settings, one per line: where to connect, resize the Windows desktop
    // to the window, use the Mac's full screen resolution, and let the
    // client pick the best image codec for the connection.
    let text = format!(
        "full address:s:127.0.0.1:{port}\r\n\
         prompt for credentials:i:1\r\n\
         dynamic resolution:i:1\r\n\
         smart sizing:i:0\r\n\
         screen mode id:i:1\r\n\
         desktopwidth:i:{w}\r\n\
         desktopheight:i:{h}\r\n\
         session bpp:i:32\r\n\
         connection type:i:7\r\n\
         networkautodetect:i:0\r\n\
         bandwidthautodetect:i:0\r\n\
         audiomode:i:0\r\n\
         redirectclipboard:i:1\r\n\
         use multimon:i:0\r\n",
        w = vm.config.display.width,
        h = vm.config.display.height,
    );
    let file = vm.dir.join(format!("{name}.rdp"));
    std::fs::write(&file, text).with_context(|| format!("writing {}", file.display()))?;
    println!("Remote Desktop file: {}", file.display());
    #[cfg(target_os = "macos")]
    {
        let ok = std::process::Command::new("open")
            .arg(&file)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            println!("Install Microsoft's free \"Windows App\" from the App Store, then run this again.");
        }
    }
    #[cfg(windows)]
    {
        std::process::Command::new("mstsc").arg(&file).spawn()?;
    }
    Ok(())
}

fn list(hv: &dyn Hypervisor, library: &Library) -> Result<()> {
    let listed = library.list()?;
    if listed.vms.is_empty() && listed.broken.is_empty() {
        println!("No VMs yet. Create one with: lodge create <name> --iso <installer.iso>");
        return Ok(());
    }
    println!(
        "{:<20} {:<10} {:<8} {:>5} {:>8} {:>8}",
        "NAME", "STATE", "OS", "CPUS", "MEMORY", "DISK"
    );
    for vm in &listed.vms {
        let state = hv
            .state(vm)
            .map(|s| s.to_string())
            .unwrap_or_else(|e| format!("error: {e}"));
        let c = &vm.config;
        println!(
            "{:<20} {:<10} {:<8} {:>5} {:>8} {:>8}",
            c.name,
            state,
            c.guest.to_string(),
            c.cpus,
            format_size(c.memory_bytes),
            format_size(c.disk.size_bytes)
        );
    }
    for (dir, err) in &listed.broken {
        eprintln!("warning: skipped {}: {err}", dir.display());
    }
    Ok(())
}

fn info(hv: &dyn Hypervisor, library: &Library, name: &str) -> Result<()> {
    let vm = library.get(name)?;
    let c = &vm.config;
    println!("Name:       {}", c.name);
    println!("State:      {}", hv.state(&vm)?);
    println!("Guest:      {} ({})", c.guest, c.arch);
    println!("CPUs:       {}", c.cpus);
    println!("Memory:     {}", format_size(c.memory_bytes));
    println!(
        "Disk:       {} ({}, {})",
        format_size(c.disk.size_bytes),
        disk_usage(&vm.disk_path()),
        vm.disk_path().display()
    );
    println!(
        "Installer:  {}",
        c.install_media
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none".into())
    );
    if let Some(d) = &c.drivers_media {
        println!("Drivers:    {}", d.display());
    }
    println!("Engine:     {}", hv.engine(c));
    println!("Display:    {}x{}", c.display.width, c.display.height);
    println!(
        "Network:    {}",
        match c.network.mode {
            NetworkMode::Nat => format!(
                "NAT{}",
                c.network
                    .mac_address
                    .as_deref()
                    .map(|m| format!(", MAC {m}"))
                    .unwrap_or_default()
            ),
            NetworkMode::None => "none".into(),
        }
    );
    println!("TPM:        {}", if c.tpm { "on" } else { "off" });
    if lodge_qemu::prefers_qemu(c.guest) && cfg!(target_os = "macos") {
        let q = &c.qemu;
        println!(
            "QEMU:       {:?} disk, {:?} display{}{}",
            q.disk_bus,
            q.gpu,
            q.rdp_port
                .map(|p| format!(", Remote Desktop on 127.0.0.1:{p}"))
                .unwrap_or_default(),
            if q.installing {
                ", Windows still installing"
            } else {
                ""
            }
        );
    }
    println!("Folder:     {}", vm.dir.display());
    Ok(())
}

/// Applies a settings change to a stopped VM. The backend sees the new
/// settings first; they're only saved to vm.toml if it accepts them, so a
/// rejected change leaves everything as it was.
fn edit(
    hv: &dyn Hypervisor,
    library: &Library,
    name: &str,
    change: impl FnOnce(&mut VmConfig),
) -> Result<()> {
    let mut vm = library.get(name)?;
    if hv.state(&vm)?.is_active() {
        bail!("'{name}' is running; stop it first (lodge stop {name})");
    }
    change(&mut vm.config);
    vm.config.validate_basic()?;
    validate_for_host(&vm.config, &hv.capabilities(), &HostInfo::detect())?;
    hv.apply_settings(&vm)?;
    vm.save()?;
    println!("Updated '{name}'.");
    Ok(())
}

/// Makes the ISO path absolute so the VM still finds it when started from a
/// different folder. Not `canonicalize`: on Windows that adds a `\\?\`
/// prefix that Hyper-V's tools don't accept.
fn absolute_iso(p: &Path) -> Result<PathBuf> {
    if !p.is_file() {
        bail!("installer ISO not found: {}", p.display());
    }
    std::path::absolute(p).with_context(|| format!("resolving {}", p.display()))
}

fn parse_resolution(s: &str) -> Result<DisplayConfig> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .with_context(|| format!("'{s}' isn't a resolution (try 1920x1080)"))?;
    Ok(DisplayConfig {
        width: w.trim().parse().with_context(|| format!("bad width in '{s}'"))?,
        height: h.trim().parse().with_context(|| format!("bad height in '{s}'"))?,
    })
}

fn confirm_delete(name: &str, dir: &Path) -> Result<bool> {
    print!(
        "This deletes '{name}' and its disk in {}.\nType the VM's name to confirm: ",
        dir.display()
    );
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim() == name)
}

/// How much space the disk really uses. Disks are sparse, so this is usually
/// far less than their size.
fn disk_usage(path: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(path) {
            Ok(m) => format!("{} used", format_size(m.blocks() * 512)),
            Err(_) => "missing".into(),
        }
    }
    #[cfg(not(unix))]
    {
        match std::fs::metadata(path) {
            Ok(m) => format!("{} file", format_size(m.len())),
            Err(_) => "missing".into(),
        }
    }
}
