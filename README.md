# Lodge

A small, Parallels-style virtual machine manager written in Rust. It creates
VMs on your own computer, boots them from an installer ISO, and shows them in
a window.

| Host | Hypervisor Lodge uses | Guests in v0.1 |
| --- | --- | --- |
| macOS 13+ on Apple Silicon (or Intel) | Apple's Virtualization framework, called directly from Rust | Linux for the host's chip (ARM64 on an M1) |
| macOS on Apple Silicon | QEMU on Apple's Hypervisor framework, with a virtual TPM | Windows 11 for ARM |
| Windows 10/11 Pro, Enterprise or Education | Hyper-V | Windows (with Secure Boot and a virtual TPM, so Windows 11 installs) and x86-64 Linux |

Linux hosts aren't supported yet; there the CLI works for creating and listing
VM folders but can't boot them.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how it fits together and
what comes next.

## Commands

```
lodge doctor                         check this computer is ready
lodge create <name> --iso <file>     make a VM (options: --os, --cpus, --memory, --disk, --resolution, --tpm, --drivers-iso)
lodge list                           all VMs and their state
lodge info <name>                    one VM's settings
lodge start <name>                   boot it in a window (--headless for a serial console on macOS)
lodge stop <name>                    ask the guest to shut down (--force turns it off)
lodge set <name> --memory 8G         change CPUs, memory or ISOs while stopped
lodge eject <name>                   detach the installer (and drivers ISO) once the OS is installed
lodge delete <name>                  delete the VM and its disk (asks you to type the name)
```

VMs live in one folder each: `~/Library/Application Support/Lodge/VMs` on a
Mac, `%LOCALAPPDATA%\Lodge\VMs` on Windows. Set `LODGE_HOME` to use another
folder (for example an external drive).

## Trying it on a Mac (Apple Silicon)

1. Install Rust if you haven't: `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`
2. Build and sign. Signing is required: macOS only lets a program create VMs
   if it carries Apple's virtualization entitlement. The script adds it with
   an ad-hoc signature, which needs no developer account. Re-run it after
   every build.
   ```
   cargo build --release
   ./scripts/macos-sign.sh
   ./target/release/lodge doctor
   ```
3. Download an **ARM64 (aarch64)** Linux installer ISO, for example Ubuntu
   Server for ARM or Fedora Workstation for aarch64. An x86-64 ISO won't boot
   on an M1.
4. Create and start a VM:
   ```
   ./target/release/lodge create ubuntu --iso ~/Downloads/<the-iso>.iso --cpus 4 --memory 8G --disk 64G
   ./target/release/lodge start ubuntu
   ```
   A window opens with the installer. `lodge start` stays running while the VM
   runs. Closing the window asks the guest to shut down; closing it again
   turns the VM off.
5. When the install finishes and the guest has shut down, detach the ISO so
   it boots from its own disk, then start it again:
   ```
   ./target/release/lodge eject ubuntu
   ./target/release/lodge start ubuntu
   ```

If something fails, the guest's serial output is in `serial.log` in the VM's
folder. Set `LODGE_DEBUG=1` to print the QEMU command for Windows VMs.

## Windows 11 on a Mac (Apple Silicon)

Apple's Virtualization framework can't run Windows: it has no TPM chip, and
its virtual hardware has no Windows drivers. So for Windows guests Lodge runs
QEMU instead, still on Apple's hypervisor, so the CPU runs at full speed. Its
screen is a plain one with no 3D acceleration, so expect it to feel slower
than Parallels for graphics.

1. Install QEMU and swtpm (the virtual TPM chip), then build and sign as
   above and check `lodge doctor` shows no warnings for Windows VMs:
   ```
   brew install qemu swtpm
   ./target/release/lodge doctor
   ```
2. Download two ISOs:
   - **Windows 11 for ARM64** from Microsoft's Windows 11 download page
     (pick the Arm64 ISO, not the usual x64 one).
   - **virtio-win**, the drivers Windows needs for the network card, from
     the Fedora virtio-win project ("latest-virtio/virtio-win.iso").
3. Create and start the VM:
   ```
   ./target/release/lodge create win11 --os windows --iso ~/Downloads/<Win11 Arm64>.iso --drivers-iso ~/Downloads/virtio-win.iso
   ./target/release/lodge start win11
   ```
   A QEMU window opens. Click in it and press a key when it says "Press any
   key to boot from CD or DVD" (it only waits a few seconds; if you miss it,
   `lodge stop win11 --force` and start again).
4. Windows setup needs two nudges, because Lodge's firmware has no Secure
   Boot and the network driver isn't in Windows yet:
   - On the **first setup screen** (language), before clicking Next, press
     Shift+F10, type `regedit`, and under `HKEY_LOCAL_MACHINE\SYSTEM\Setup`
     create a key named `LabConfig` with a DWORD value
     `BypassSecureBootCheck` set to `1`. Close regedit and carry on. (The TPM
     check passes on its own.) Some setup screens have no Back button, which
     is why this comes first.
   - At the **network** step, press Shift+F10 and run `OOBE\BYPASSNRO`.
     The VM restarts; then choose "I don't have internet" and make a local
     account.
5. Once on the desktop, open Device Manager, right-click the Ethernet
   controller, choose Update driver, and browse to the `NetKVM` folder on
   the virtio-win drive. Then `lodge stop win11`, `lodge eject win11`, and
   start it again.

The screen starts at 800x600. To make it bigger, press Esc (or F2) while
the TianoCore logo shows, then Device Manager > OVMF Platform Configuration >
Change Preferred Resolution.

## Trying it on Windows

1. Hyper-V needs Windows Pro, Enterprise or Education. Check with `winver`.
   Turn it on from an **administrator** PowerShell, then restart:
   ```
   Enable-WindowsOptionalFeature -Online -FeatureName Microsoft-Hyper-V -All
   ```
   (If it's already on, this changes nothing.)
2. Install Rust from https://rustup.rs. It needs the "Desktop development
   with C++" build tools from Visual Studio; the installer offers them.
3. Build and check, from a terminal opened with **Run as administrator**
   (or after adding yourself to the "Hyper-V Administrators" group and
   signing out and in):
   ```
   cargo build --release
   .\target\release\lodge.exe doctor
   ```
4. Create and start a VM from a Windows 11 or x86-64 Linux ISO:
   ```
   .\target\release\lodge.exe create win11 --os windows --iso C:\ISOs\Win11.iso
   .\target\release\lodge.exe start win11
   ```
   The VM window (Hyper-V's `vmconnect`) opens first so you can catch the
   "Press any key to boot from CD or DVD" prompt, which only shows for a few
   seconds. If you miss it, close the window, run `lodge stop win11 --force`,
   and start again.
5. After installing, `lodge eject win11` so it boots from its disk.

Lodge's VMs are normal Hyper-V VMs named `lodge-<name>`, so you'll also see
them in Hyper-V Manager. Set `LODGE_DEBUG=1` to print the PowerShell each
command runs.

## Developing

```
cargo test --workspace                      # all tests (no hypervisor needed)
cargo test -p lodge-qemu -- --ignored       # boots QEMU's firmware and TPM (needs QEMU and swtpm)
cargo clippy --workspace --all-targets      # lints
LODGE_BACKEND=none cargo run -- list        # try the CLI without a hypervisor
```

The CI workflow in `.github/workflows/ci.yml` builds and tests on Linux,
macOS and Windows.
