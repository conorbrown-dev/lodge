//! PowerShell scripts that drive Hyper-V.
//!
//! Why PowerShell? Hyper-V's full-featured management API (the one Hyper-V
//! Manager uses) is WMI/COM, and its PowerShell module is the officially
//! supported wrapper over it. Driving the cmdlets gives us real Hyper-V VMs
//! that also show up in Hyper-V Manager, with a display through `vmconnect`,
//! Secure Boot and a virtual TPM, with very little code that can go wrong.
//! Every script is built here as plain text so it can be unit-tested on any
//! OS; only `runner.rs` actually executes them, and only on Windows.
//!
//! Safety: every value that comes from the user (names, paths) goes through
//! [`quote`], which makes it a PowerShell single-quoted literal. Inside
//! single quotes PowerShell expands nothing, so a path can't inject code.

use lodge_core::config::{GuestOs, MIB, NetworkMode, VmConfig};
use lodge_core::{Error, Result, VmBundle};

/// Hyper-V names are global on the machine, so prefix ours to avoid
/// colliding with VMs made in Hyper-V Manager.
pub fn hyperv_name(cfg: &VmConfig) -> String {
    format!("lodge-{}", cfg.name)
}

/// The named pipe the VM's first serial port is wired to, for headless use.
pub fn serial_pipe(cfg: &VmConfig) -> String {
    format!(r"\\.\pipe\{}-com1", hyperv_name(cfg))
}

/// Makes any string a safe PowerShell literal. PowerShell treats the curly
/// "smart" single quotes as quote characters too, so those are doubled as
/// well as the plain one.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Wraps a script body so any failure stops the script and comes back as a
/// clean error message on stderr with exit code 1.
pub fn wrap(body: &str) -> String {
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         $ProgressPreference = 'SilentlyContinue'\n\
         [Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n\
         try {{\n{body}\n}} catch {{\n  [Console]::Error.WriteLine($_.Exception.Message)\n  exit 1\n}}\n"
    )
}

fn prelude(vm: &VmBundle) -> String {
    format!("$vmName = {}\n", quote(&hyperv_name(&vm.config)))
}

/// Host readiness. Prints one `OK|message` or `FAIL|message` per line.
pub fn check_host() -> String {
    wrap(
        r#"
$os = Get-CimInstance Win32_OperatingSystem
"OK|$($os.Caption) build $($os.BuildNumber)"
if (-not (Get-Command New-VM -ErrorAction SilentlyContinue)) {
  "FAIL|Hyper-V isn't turned on. It needs Windows 10/11 Pro, Enterprise or Education. Turn on 'Hyper-V' in 'Turn Windows features on or off', then restart."
} else {
  "OK|Hyper-V PowerShell module is installed"
}
if ((Get-CimInstance Win32_ComputerSystem).HypervisorPresent) {
  "OK|The Hyper-V hypervisor is running"
} else {
  "FAIL|The hypervisor isn't running. Turn on Hyper-V and restart; if it's on, check that SVM/virtualization is enabled in the BIOS."
}
$id = [Security.Principal.WindowsIdentity]::GetCurrent()
$p = New-Object Security.Principal.WindowsPrincipal($id)
$admin = $p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$hvAdmin = $p.IsInRole([Security.Principal.SecurityIdentifier]'S-1-5-32-578')
if ($admin -or $hvAdmin) {
  "OK|You have permission to manage Hyper-V"
} else {
  "FAIL|You need to be in the 'Hyper-V Administrators' group (or run as administrator). Add yourself, then sign out and back in."
}
if (Get-Command Get-VMSwitch -ErrorAction SilentlyContinue) {
  if (Get-VMSwitch -Name 'Default Switch' -ErrorAction SilentlyContinue) {
    "OK|Hyper-V 'Default Switch' is available for NAT networking"
  } else {
    "FAIL|Hyper-V's 'Default Switch' is missing, so VMs won't get networking"
  }
}
"#,
    )
}

/// Creates the VHDX and registers the VM, then applies settings.
pub fn provision(vm: &VmBundle) -> Result<String> {
    let cfg = &vm.config;
    let switch = match cfg.network.mode {
        NetworkMode::Nat => "-SwitchName 'Default Switch'",
        NetworkMode::None => "",
    };
    let body = format!(
        "{prelude}\
         if (Get-VM -Name $vmName -ErrorAction SilentlyContinue) {{ throw \"Hyper-V already has a VM named $vmName\" }}\n\
         New-VHD -Path {disk} -SizeBytes {size} -Dynamic | Out-Null\n\
         New-VM -Name $vmName -Generation 2 -MemoryStartupBytes {mem} -VHDPath {disk} -Path {hvdir} {switch} | Out-Null\n\
         {settings}",
        prelude = prelude(vm),
        disk = quote(&vm.disk_path().to_string_lossy()),
        size = cfg.disk.size_bytes,
        mem = cfg.memory_bytes,
        hvdir = quote(&vm.dir.join("Hyper-V").to_string_lossy()),
        settings = settings_body(vm)?,
    );
    Ok(wrap(&body))
}

pub fn apply_settings(vm: &VmBundle) -> Result<String> {
    Ok(wrap(&format!("{}{}", prelude(vm), settings_body(vm)?)))
}

/// The part shared by provisioning and later edits: CPUs, memory, ISO,
/// firmware, TPM and the serial pipe. Every line is safe to run again.
fn settings_body(vm: &VmBundle) -> Result<String> {
    let cfg = &vm.config;
    // Hyper-V allocates memory in 2 MB pages and rejects other amounts.
    if cfg.memory_bytes % (2 * MIB) != 0 {
        return Err(Error::Invalid(
            "on Hyper-V, memory must be a multiple of 2 MB".into(),
        ));
    }
    let template = match cfg.guest {
        GuestOs::Windows => "MicrosoftWindows",
        // Linux shims (shim.efi) are signed by Microsoft's third-party CA.
        GuestOs::Linux | GuestOs::Other => "MicrosoftUEFICertificateAuthority",
    };
    let mut s = String::new();
    s += &format!(
        "Set-VM -Name $vmName -AutomaticCheckpointsEnabled $false -AutomaticStopAction ShutDown -Notes {}\n",
        quote(&format!("Managed by Lodge ({})", cfg.id))
    );
    s += &format!("Set-VMProcessor -VMName $vmName -Count {}\n", cfg.cpus);
    s += &format!(
        "Set-VMMemory -VMName $vmName -DynamicMemoryEnabled $false -StartupBytes {}\n",
        cfg.memory_bytes
    );
    // Rebuild the DVD drive from scratch so the ISO always matches vm.toml.
    s += "Get-VMDvdDrive -VMName $vmName | Remove-VMDvdDrive\n";
    s += "$hdd = Get-VMHardDiskDrive -VMName $vmName | Select-Object -First 1\n";
    match &cfg.install_media {
        Some(iso) => {
            s += &format!(
                "$dvd = Add-VMDvdDrive -VMName $vmName -Path {} -Passthru\n",
                quote(&iso.to_string_lossy())
            );
            // Boot the installer first; once it's ejected the disk is first.
            s += "Set-VMFirmware -VMName $vmName -BootOrder $dvd, $hdd\n";
        }
        None => s += "Set-VMFirmware -VMName $vmName -FirstBootDevice $hdd\n",
    }
    if cfg.secure_boot {
        s += &format!(
            "Set-VMFirmware -VMName $vmName -EnableSecureBoot On -SecureBootTemplate {}\n",
            quote(template)
        );
    } else {
        s += "Set-VMFirmware -VMName $vmName -EnableSecureBoot Off\n";
    }
    if cfg.tpm {
        // A vTPM's secrets are encrypted with a "key protector". On client
        // Windows the local "UntrustedGuardian" provides it; create it if a
        // fresh install doesn't have it yet. Only done when turning the TPM
        // on, because replacing the protector would lock the guest out of
        // BitLocker keys stored in its TPM.
        s += "if (-not (Get-VMSecurity -VMName $vmName).TpmEnabled) {\n";
        s += "  if (-not (Get-HgsGuardian -Name 'UntrustedGuardian' -ErrorAction SilentlyContinue)) { New-HgsGuardian -Name 'UntrustedGuardian' -GenerateCertificates | Out-Null }\n";
        s += "  Set-VMKeyProtector -VMName $vmName -NewLocalKeyProtector\n";
        s += "  Enable-VMTPM -VMName $vmName\n";
        s += "}\n";
    } else {
        s += "if ((Get-VMSecurity -VMName $vmName).TpmEnabled) { Disable-VMTPM -VMName $vmName }\n";
    }
    s += &format!(
        "Set-VMComPort -VMName $vmName -Number 1 -Path {}\n",
        quote(&serial_pipe(cfg))
    );
    Ok(s)
}

pub fn start(vm: &VmBundle) -> String {
    wrap(&format!(
        "{}$vm = Get-VM -Name $vmName\nif ($vm.State -ne 'Running') {{ Start-VM -Name $vmName }}\n",
        prelude(vm)
    ))
}

/// Hyper-V's own suspend: memory and devices go to disk, and the next
/// Start-VM resumes from them.
pub fn suspend(vm: &VmBundle) -> String {
    wrap(&format!("{}Save-VM -Name $vmName\n", prelude(vm)))
}

pub fn stop(vm: &VmBundle, force: bool) -> String {
    let cmd = if force {
        // Like pulling the power cord. A suspended VM has no power to pull,
        // so throw its saved state away instead.
        "if ((Get-VM -Name $vmName).State -eq 'Saved') { Remove-VMSavedState -VMName $vmName } else { Stop-VM -Name $vmName -TurnOff -Force -Confirm:$false }\n"
    } else {
        // Asks the guest to shut down through Hyper-V's integration services.
        "Stop-VM -Name $vmName -Force -Confirm:$false\n"
    };
    wrap(&format!("{}{cmd}", prelude(vm)))
}

/// Prints the VM's state name, or `Missing` if Hyper-V doesn't know it.
pub fn state(vm: &VmBundle) -> String {
    wrap(&format!(
        "{}$vm = Get-VM -Name $vmName -ErrorAction SilentlyContinue\nif ($vm) {{ $vm.State.ToString() }} else {{ 'Missing' }}\n",
        prelude(vm)
    ))
}

pub fn destroy(vm: &VmBundle) -> String {
    wrap(&format!(
        "{}$vm = Get-VM -Name $vmName -ErrorAction SilentlyContinue\n\
         if ($vm) {{\n\
           if ($vm.State -ne 'Off') {{ Stop-VM -Name $vmName -TurnOff -Force -Confirm:$false }}\n\
           Remove-VM -Name $vmName -Force -Confirm:$false\n\
         }}\n",
        prelude(vm)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lodge_core::config::{Arch, DiskFormat, NewVm};

    fn bundle(guest: GuestOs, iso: Option<&str>) -> VmBundle {
        let cfg = VmConfig::from_request(
            NewVm {
                name: "test-vm".into(),
                guest,
                cpus: Some(4),
                memory_bytes: Some(8 << 30),
                disk_bytes: Some(64 << 30),
                install_media: iso.map(Into::into),
                drivers_media: None,
                display: None,
                network: NetworkMode::Nat,
                tpm: None,
            },
            Arch::X86_64,
            DiskFormat::Vhdx,
        )
        .unwrap();
        VmBundle {
            dir: r"C:\Users\c\AppData\Local\Lodge\VMs\test-vm".into(),
            config: cfg,
        }
    }

    #[test]
    fn quote_neutralises_injection() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's"), "'it''s'");
        assert_eq!(
            quote("a\u{2019}; Remove-Item C:\\"),
            "'a\u{2019}\u{2019}; Remove-Item C:\\'"
        );
        assert_eq!(quote("$(evil)"), "'$(evil)'", "single quotes don't expand $()");
    }

    #[test]
    fn windows_guest_gets_tpm_and_windows_secure_boot() {
        let s = provision(&bundle(GuestOs::Windows, Some(r"D:\isos\Win11_24H2.iso"))).unwrap();
        assert!(s.contains("New-VM -Name $vmName -Generation 2 -MemoryStartupBytes 8589934592"));
        assert!(s.contains("-SecureBootTemplate 'MicrosoftWindows'"));
        assert!(s.contains("Enable-VMTPM"));
        assert!(s.contains(r"Add-VMDvdDrive -VMName $vmName -Path 'D:\isos\Win11_24H2.iso'"));
        assert!(s.contains("-BootOrder $dvd, $hdd"));
        assert!(s.contains("$vmName = 'lodge-test-vm'"));
    }

    #[test]
    fn linux_guest_uses_third_party_ca_and_no_tpm() {
        let s = apply_settings(&bundle(GuestOs::Linux, None)).unwrap();
        assert!(s.contains("'MicrosoftUEFICertificateAuthority'"));
        assert!(s.contains("Disable-VMTPM"));
        assert!(s.contains("-FirstBootDevice $hdd"));
        assert!(!s.contains("Add-VMDvdDrive"));
    }

    #[test]
    fn odd_memory_is_rejected() {
        let mut b = bundle(GuestOs::Linux, None);
        b.config.memory_bytes = 1025 * MIB;
        assert!(apply_settings(&b).is_err());
    }

    #[test]
    fn scripts_fail_loudly() {
        let s = stop(&bundle(GuestOs::Linux, None), true);
        assert!(s.starts_with("$ErrorActionPreference = 'Stop'"));
        assert!(s.contains("-TurnOff"));
        assert!(s.contains("exit 1"));
    }
}
