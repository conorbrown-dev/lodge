# How Lodge is built

## The one idea that shapes everything

A VM manager doesn't run the virtual machine's CPU or memory itself. Modern
chips have virtualization built in (Apple Silicon's virtualization
extensions, AMD-V on a Ryzen), and each OS exposes that hardware through its
own hypervisor. The guest's code runs directly on the real CPU at close to
native speed; the hypervisor only steps in for things like disk and network
I/O.

So Lodge is a **control plane**: it decides what virtual hardware a VM gets,
asks the OS hypervisor to build and run it, and gives you a window and a
command line. Speed comes from picking the hypervisor each OS is best at and
using its fastest device types (virtio on macOS, Hyper-V's synthetic devices
on Windows), not from the manager's language.

Rust still earns its place:

- **Safety at the boundary.** The macOS backend calls Objective-C APIs
  directly. Rust's ownership rules (and the `objc2` bindings) make
  reference-counting and thread rules compile-time checks instead of crashes.
  For example, the code that touches the VM window can only be called with a
  "main thread marker", so it can't accidentally run on a background thread.
- **Small and dependency-free.** The Windows build is a single 1.4 MB
  `lodge.exe`; there's no runtime to install.
- **Room to go lower later.** If Lodge ever emulates devices itself (see
  "What's next"), that's parsing untrusted data from the guest at high speed,
  which is exactly where Rust's memory safety matters most.

## The pieces

```
lodge-cli            the `lodge` command: parses input, prints results
   |
   |  talks only to the Hypervisor trait
   v
lodge-core           platform-neutral: VM settings, folders, disks, validation
   ^           ^
   |           |  each implements Hypervisor
lodge-macos   lodge-windows
(Apple         (Hyper-V via its
 Virtualization  PowerShell module)
 framework)
   |
   |  Windows guests
   v
lodge-qemu   (QEMU + swtpm, on Apple's Hypervisor framework)
```

`Hypervisor` (in `lodge-core/src/backend.rs`) works like a C# interface. It
has the operations every platform must provide: check the host, provision a
new VM, apply changed settings, start, stop, report state, destroy. The CLI
only ever holds a `Box<dyn Hypervisor>`. Which implementation is compiled in
is chosen by `#[cfg(target_os = ...)]`, so the macOS binary contains no
Windows code and vice versa. Adding Linux (KVM) later means writing one more
implementation, without touching the CLI or core.

### lodge-core

- `config.rs`: the `vm.toml` settings file. It's the single source of
  truth: backends rebuild or update the VM from it rather than keeping their
  own copy. Defaults depend on the guest (Windows gets 4 CPUs, 8 GB, 80 GB
  and a TPM; Linux 2 CPUs, 4 GB, 40 GB).
- `library.rs`: one folder per VM, like a Parallels `.pvm` bundle, so a VM
  can be backed up, moved or deleted as a unit. Settings are saved by writing
  a temp file and renaming it, so a crash can't leave a half-written file.
  Creating a VM cleans up after itself if the backend fails halfway.
- `backend.rs`: the trait, plus checks that stop impossible VMs early (an
  x86 VM on an ARM Mac, more memory than the host has).
- `disk.rs`: sparse raw disks. The file's length is set without writing
  data, so a "64 GB" disk starts out using almost no space.

### Disk formats

Each hypervisor gets its native format, so there's no conversion layer in
the I/O path: **raw** images on macOS (what Apple's framework reads), and
**VHDX** on Windows (created by Hyper-V's own `New-VHD`, dynamically
growing). Moving a VM between a Mac and a PC isn't a goal anyway, because
the guest's CPU architecture differs.

### macOS backend (`lodge-macos`)

Uses Apple's **Virtualization framework**, the same one UTM and Parallels use
for their Apple-hypervisor VMs, through the `objc2-virtualization` crate.

A VM is assembled like a PC from parts (`imp/config.rs`):

- Generic platform with a saved machine identifier (like a motherboard
  serial number, so the guest doesn't think it moved to new hardware).
- UEFI firmware with a saved variable store (its NVRAM), so standard ISOs
  boot.
- Main disk as a virtio block device; the installer ISO as a read-only USB
  stick.
- Virtio network card behind NAT (shares the Mac's connection, needs no
  extra permissions), with a fixed MAC address so DHCP leases stick.
- Virtio GPU, USB keyboard and pointer, an entropy source and a memory
  balloon.
- A serial console that goes to `serial.log`, or to your terminal with
  `--headless`.

The VM runs **inside the `lodge start` process** (Apple's framework has no
background service), and its callbacks arrive on the main thread, so
`imp/run.rs` hands the main thread to the macOS event loop. A `run.pid` file
lets `lodge stop` in another terminal find it: SIGTERM asks the guest to
shut down (like pressing a power button), SIGKILL ends it at once.

Requirements: macOS 13 or later, and the binary must be signed with the
`com.apple.security.virtualization` entitlement (`scripts/macos-sign.sh`).

Why Windows doesn't use this framework: Apple's framework can't give a
guest a TPM, and all its devices are "virtio" ones that Windows has no
drivers for out of the box. Windows guests go to the QEMU engine below.
macOS guests are possible with Apple's framework and are on the list below.

### QEMU engine for Windows on the Mac (`lodge-qemu`)

Parallels runs Windows on Apple Silicon by building its own virtual PC on
Apple's low-level **Hypervisor framework**, which only provides the CPU and
memory; Parallels supplies the firmware, TPM, devices and Windows drivers.
Lodge gets the same structure without writing a virtual PC from scratch, by
running **QEMU** with `-accel hvf`: QEMU provides the devices, and the guest's
CPU still runs natively on Apple's hypervisor.

The VM is assembled from parts Windows 11 for ARM can install on with no
extra drivers:

- QEMU's `virt` ARM board with UEFI firmware (edk2), copied into the VM
  folder so a QEMU upgrade can't change it under an installed Windows.
- An **NVMe** disk (Windows supports NVMe out of the box), backed by the same
  sparse raw file the Apple engine uses.
- A **TPM 2.0** chip. The chip's logic runs in `swtpm`, a separate program
  Lodge starts first; its state (keys, BitLocker secrets) lives in the VM's
  `tpm` folder.
- USB keyboard and tablet, the installer and drivers ISOs as USB sticks, and
  `ramfb`, a plain framebuffer that both the firmware and Windows' basic
  display driver understand.
- A virtio network card behind NAT, which needs the virtio-win NetKVM driver.

`lodge stop` talks to QEMU over **QMP**, its JSON control socket:
`system_powerdown` presses the power button, `quit` pulls the plug. Like the
Apple engine, `lodge start` stays open while the VM runs; QEMU runs in its
own process group so Ctrl-C there becomes a clean shutdown instead of
killing QEMU mid-write.

`lodge create --unattended` adds a small **setup CD** (`setup.iso`, a CD so
Windows can never number it "disk 0" and wipe it)
holding Windows' answer file, the ARM64 virtio drivers (read straight out of
the virtio-win ISO by Lodge's own ISO reader, `iso.rs`) and a first-sign-in
script. Those VMs use paravirtual devices: a virtio-blk disk on its own I/O
thread, virtio-gpu once its driver is in, and Remote Desktop forwarded to a
local port. Windows reports back through QEMU's `guestfwd`, which turns a
connection to 10.0.2.100:6000 into lines appended to `guest-report.log`; when
the "ready" line arrives, Lodge detaches the ISOs and setup CD and switches
to everyday settings. `lodge suspend` saves the VM with QEMU's migration to
a file (with `mapped-ram` and parallel `multifd` writes on QEMU 9+) and the
next start resumes from it. [PERFORMANCE.md](PERFORMANCE.md) explains each
choice.

Trade-offs against Parallels: no Secure Boot (the answer file skips that
check), no 3D graphics, and QEMU must be installed separately (it's GPL,
so Lodge runs it as a separate program rather than bundling it). The command
builder is unit-tested everywhere, and CI boots the firmware and TPM on
Linux with QEMU's software CPU.

### Windows backend (`lodge-windows`)

Uses **Hyper-V**, which is built into Windows Pro and up. Lodge drives it
through Hyper-V's PowerShell module, which is Microsoft's supported wrapper
over the same management API Hyper-V Manager uses. That choice gets, with
very little code that can go wrong:

- real Generation 2 (UEFI) VMs that also appear in Hyper-V Manager,
- a display window via Hyper-V's own `vmconnect`,
- Secure Boot with the right certificates for Windows or Linux guests,
- a virtual TPM, so Windows 11 setup passes its hardware check,
- NAT networking through Hyper-V's built-in "Default Switch".

Each script is built as text in `script.rs` and unit-tested on any OS. Every
user-supplied value (names, paths) is turned into a PowerShell single-quoted
literal, which PowerShell never expands, so a file name can't inject code.
Scripts are passed with `-EncodedCommand` to sidestep command-line quoting
entirely. The trade-off is roughly half a second of PowerShell start-up per
command, which doesn't matter for start/stop.

## What v0.1 deliberately leaves out

- A manager window (list of VMs, create wizard). The CLI and the per-VM
  window come first because they prove the backends.
- Windows on Intel Macs (the QEMU engine only builds ARM VMs so far).
- Shared folders, clipboard sharing, sound, USB passthrough.
- Snapshots (suspend and resume is built; disk snapshots aren't).
- Downloading ISOs for you.

## What's next, in a sensible order

1. **Desktop manager UI with Tauri.** Tauri apps are a Rust backend with a
   web (React/TypeScript) front end, so `lodge-core` plugs straight in. The
   manager would launch each VM as its own `lodge start` process, so a
   crashing VM can't take the manager down, and on macOS each VM keeps its
   own native window.
2. **Instant Windows VMs**: APFS clones of an installed, suspended Windows
   (disk and saved state) so a new VM or a snapshot takes a second and no
   extra space. Secure Boot firmware.
3. **Shared folders** (virtiofs on macOS; on Windows, SMB or Hyper-V's
   enhanced session), and **clipboard** (Apple's framework supports the SPICE
   clipboard agent).
4. **macOS guests on the Mac**, installed from Apple's restore images
   (`VZMacOSRestoreImage`).
5. **Snapshots**: APFS clones of the disk on macOS (instant and
   space-free), Hyper-V checkpoints on Windows.
6. **A native Rust Windows backend** using the Host Compute Service API
   (`computecore.dll`, what WSL2 and Windows Sandbox use) to drop PowerShell.
   Going further, the Windows Hypervisor Platform API would let Lodge run on
   Windows Home and own the whole virtual machine monitor, but that means
   writing device emulation, which is a big project.
7. **Linux hosts** via KVM, completing the trio.
