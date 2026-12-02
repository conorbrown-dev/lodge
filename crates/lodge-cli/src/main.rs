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
use lodge_core::config::{DisplayConfig, GuestOs, NetworkMode, NewVm, VmConfig};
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
    },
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
        } => {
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
            create(hv.as_ref(), &library, req)
        }
        Command::List => list(hv.as_ref(), &library),
        Command::Info { name } => info(hv.as_ref(), &library, &name),
        Command::Start { name, headless } => {
            let vm = library.get(&name)?;
            for w in validate_for_host(&vm.config, &hv.capabilities(), &HostInfo::detect())? {
                eprintln!("warning: {w}");
            }
            println!("Starting '{}' with {}...", vm.name(), hv.engine(&vm.config));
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
        } => {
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

fn create(hv: &dyn Hypervisor, library: &Library, req: NewVm) -> Result<()> {
    let caps = hv.capabilities();
    let config = VmConfig::from_request(req, caps.arch, caps.disk_format)?;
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
    println!("Start it with: lodge start {}", vm.name());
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
