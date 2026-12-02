//! Hands-free Windows 11 installs.
//!
//! Windows Setup looks for a file called `autounattend.xml` at the top of
//! every drive. If it finds one, it answers its own questions from it:
//! language, which disk, which edition, the user account and so on. Lodge
//! writes that file, plus the drivers Windows needs for QEMU's virtual
//! hardware and a script that runs at the first sign-in, onto a small CD
//! image (`setup.iso`) that it plugs into the VM. It's a CD rather than a
//! disk on purpose: the answer file tells Setup to wipe "disk 0", and a CD
//! never gets a disk number, so Setup can't pick the setup media by mistake.
//!
//! What this replaces, step by step:
//! - Typing `regedit` to skip the Secure Boot check: the answer file sets the
//!   same `LabConfig` value before Setup checks.
//! - Loading the disk driver by hand: drivers in a `$WinPEDriver$` folder are
//!   loaded by Setup automatically, so it can see the fast virtio disk.
//! - `OOBE\BYPASSNRO` and the "I don't have internet" dance: the network
//!   driver is already installed and the account is created from the file.
//! - Installing NetKVM in Device Manager: the first-sign-in script installs
//!   every driver on the setup CD.

use std::fs;
use std::path::Path;
use std::process::Command;

use lodge_core::{Error, Result, VmBundle};

use crate::iso::Iso;

/// Where the guest reports back to Lodge. QEMU's built-in network gives the
/// guest the 10.0.2.x range; Lodge tells QEMU to treat connections to this
/// address as "append what the guest sends to guest-report.log".
pub const REPORT_ADDR: &str = "10.0.2.100";
pub const REPORT_PORT: u16 = 6000;

/// Drivers Setup must have before it can see the disk and the network.
const BOOT_DRIVERS: &[&str] = &["viostor", "NetKVM"];

#[derive(Debug, Clone)]
pub struct Unattend {
    /// The Windows account Lodge creates.
    pub user: String,
    pub password: String,
    /// Windows' language code, e.g. `en-US`. Must match the ISO's language.
    pub language: String,
    /// Windows' name for the time zone, e.g. `Central Standard Time`.
    pub time_zone: String,
    pub computer_name: String,
    /// Turns on Remote Desktop so `lodge rdp` can connect.
    pub remote_desktop: bool,
    /// Makes Windows a better guest: no hibernation file, the high
    /// performance power plan, no screen sleep and no transparency effects.
    pub guest_tweaks: bool,
    /// The person running Lodge has read and accepted Microsoft's license
    /// terms for Windows (`--accept-windows-license`). Without it, Setup
    /// stops at the license page for them to accept by hand, then carries on
    /// by itself.
    pub accept_license: bool,
    /// After the first sign-in, measure the disk, memory and CPU with
    /// Windows' own `winsat` tool, report the numbers and shut down.
    pub benchmark: bool,
}

/// Escapes text for inclusion in XML.
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Windows computer names: at most 15 letters, digits or hyphens.
pub fn computer_name(vm_name: &str) -> String {
    let mut s: String = vm_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(15)
        .collect();
    while s.ends_with('-') {
        s.pop();
    }
    if s.is_empty() || s.chars().all(|c| c.is_ascii_digit()) {
        s = format!("LODGE-{s}");
        s.truncate(15);
    }
    s
}

/// Maps the Mac's time zone (like `America/Chicago`) to Windows' name for
/// it. Only common zones; anything else becomes UTC, which the user can
/// change in Windows' settings.
pub fn windows_time_zone(iana: &str) -> &'static str {
    match iana {
        "America/New_York" | "America/Detroit" | "America/Toronto" => "Eastern Standard Time",
        "America/Chicago" | "America/Winnipeg" => "Central Standard Time",
        "America/Denver" | "America/Edmonton" => "Mountain Standard Time",
        "America/Phoenix" => "US Mountain Standard Time",
        "America/Los_Angeles" | "America/Vancouver" => "Pacific Standard Time",
        "America/Anchorage" => "Alaskan Standard Time",
        "Pacific/Honolulu" => "Hawaiian Standard Time",
        "Europe/London" | "Europe/Dublin" | "Europe/Lisbon" => "GMT Standard Time",
        "Europe/Berlin" | "Europe/Amsterdam" | "Europe/Rome" | "Europe/Stockholm" | "Europe/Vienna"
        | "Europe/Zurich" | "Europe/Oslo" => "W. Europe Standard Time",
        "Europe/Paris" | "Europe/Madrid" | "Europe/Brussels" | "Europe/Copenhagen" => "Romance Standard Time",
        "Asia/Tokyo" => "Tokyo Standard Time",
        "Australia/Sydney" | "Australia/Melbourne" => "AUS Eastern Standard Time",
        _ => "UTC",
    }
}

/// The Mac's (or Linux host's) time zone, from where `/etc/localtime`
/// points.
pub fn host_time_zone() -> String {
    fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| {
            let s = p.to_string_lossy().into_owned();
            s.split_once("zoneinfo/").map(|(_, z)| z.to_string())
        })
        .unwrap_or_default()
}

/// Microsoft's published "KMS client setup key" for Windows 11 Pro. It
/// only tells Setup which edition to install, so it doesn't stop and ask;
/// it does not activate Windows. Pro, rather than Home, because Home has no
/// Remote Desktop.
const PRO_SETUP_KEY: &str = "W269N-WFGWX-YVC9B-4J6C9-T83GX";

/// The command that finds Lodge's setup CD, whatever drive letter Windows
/// gave it, and runs a file from it.
fn on_setup_disk(file: &str, then: &str) -> String {
    format!(r#"cmd /c for %d in (D E F G H I J K L M N) do @if exist %d:\lodge\{file} {then}"#)
}

pub fn answer_file(u: &Unattend) -> String {
    let lang = xml(&u.language);
    let user = xml(&u.user);
    let pass = xml(&u.password);
    let intl = |pass: &str| {
        format!(
            r#"    <component name="Microsoft-Windows-International-Core{pass}" processorArchitecture="arm64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      {setup_lang}<InputLocale>{lang}</InputLocale>
      <SystemLocale>{lang}</SystemLocale>
      <UILanguage>{lang}</UILanguage>
      <UserLocale>{lang}</UserLocale>
    </component>
"#,
            setup_lang = if pass == "-WinPE" {
                format!("<SetupUILanguage><UILanguage>{lang}</UILanguage></SetupUILanguage>\n      ")
            } else {
                String::new()
            }
        )
    };
    let comp = |name: &str| {
        format!(
            r#"<component name="{name}" processorArchitecture="arm64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">"#
        )
    };
    // Setup refuses Windows 11 on a PC without Secure Boot (Lodge's
    // firmware has none) and with less than 4 GB of memory. These are the
    // switches Microsoft's own Setup reads to skip those two checks.
    let lab = |n: u32, value: &str| {
        format!(
            r#"          <RunSynchronousCommand wcm:action="add">
            <Order>{n}</Order>
            <Path>reg add HKLM\SYSTEM\Setup\LabConfig /v {value} /t REG_DWORD /d 1 /f</Path>
          </RunSynchronousCommand>
"#
        )
    };
    let first_logon = xml(&on_setup_disk(
        "firstlogon.ps1",
        r"powershell -NoProfile -ExecutionPolicy Bypass -File %d:\lodge\firstlogon.ps1",
    ));
    let add_drivers = xml(&on_setup_disk(
        "firstlogon.ps1",
        r"pnputil /add-driver %d:\drivers\*.inf /subdirs /install",
    ));
    let rdp = if u.remote_desktop {
        format!(
            r#"    {}
      <fDenyTSConnections>false</fDenyTSConnections>
    </component>
"#,
            comp("Microsoft-Windows-TerminalServices-LocalSessionManager")
        )
    } else {
        String::new()
    };
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<!-- Written by Lodge. Answers Windows Setup's questions so the install needs no typing. -->
<unattend xmlns="urn:schemas-microsoft-com:unattend" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">
  <settings pass="windowsPE">
{intl_pe}    {setup}
      <RunSynchronous>
{lab1}{lab2}      </RunSynchronous>
      <DiskConfiguration>
        <Disk wcm:action="add">
          <DiskID>0</DiskID>
          <WillWipeDisk>true</WillWipeDisk>
          <CreatePartitions>
            <CreatePartition wcm:action="add"><Order>1</Order><Type>EFI</Type><Size>260</Size></CreatePartition>
            <CreatePartition wcm:action="add"><Order>2</Order><Type>MSR</Type><Size>16</Size></CreatePartition>
            <CreatePartition wcm:action="add"><Order>3</Order><Type>Primary</Type><Extend>true</Extend></CreatePartition>
          </CreatePartitions>
          <ModifyPartitions>
            <ModifyPartition wcm:action="add"><Order>1</Order><PartitionID>1</PartitionID><Format>FAT32</Format><Label>System</Label></ModifyPartition>
            <ModifyPartition wcm:action="add"><Order>2</Order><PartitionID>3</PartitionID><Format>NTFS</Format><Label>Windows</Label><Letter>C</Letter></ModifyPartition>
          </ModifyPartitions>
        </Disk>
      </DiskConfiguration>
      <ImageInstall>
        <OSImage>
          <InstallTo><DiskID>0</DiskID><PartitionID>3</PartitionID></InstallTo>
          <InstallFrom>
            <MetaData wcm:action="add"><Key>/IMAGE/NAME</Key><Value>Windows 11 Pro</Value></MetaData>
          </InstallFrom>
        </OSImage>
      </ImageInstall>
      <UserData>
        <ProductKey><Key>{key}</Key><WillShowUI>Never</WillShowUI></ProductKey>
        <AcceptEula>{eula}</AcceptEula>
        <FullName>{user}</FullName>
      </UserData>
    </component>
  </settings>
  <settings pass="specialize">
    {deploy}
      <RunSynchronous>
        <RunSynchronousCommand wcm:action="add">
          <Order>1</Order>
          <Path>{add_drivers}</Path>
        </RunSynchronousCommand>
        <RunSynchronousCommand wcm:action="add">
          <Order>2</Order>
          <Path>reg add HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\OOBE /v BypassNRO /t REG_DWORD /d 1 /f</Path>
        </RunSynchronousCommand>
      </RunSynchronous>
    </component>
    {shell_spec}
      <ComputerName>{computer}</ComputerName>
      <TimeZone>{tz}</TimeZone>
    </component>
{rdp}  </settings>
  <settings pass="oobeSystem">
{intl_oobe}    {shell_oobe}
      <OOBE>
        <HideEULAPage>{eula}</HideEULAPage>
        <HideLocalAccountScreen>true</HideLocalAccountScreen>
        <HideOEMRegistrationScreen>true</HideOEMRegistrationScreen>
        <HideOnlineAccountScreens>true</HideOnlineAccountScreens>
        <HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>
        <ProtectYourPC>3</ProtectYourPC>
      </OOBE>
      <UserAccounts>
        <LocalAccounts>
          <LocalAccount wcm:action="add">
            <Name>{user}</Name>
            <Group>Administrators</Group>
            <Password><Value>{pass}</Value><PlainText>true</PlainText></Password>
          </LocalAccount>
        </LocalAccounts>
      </UserAccounts>
      <AutoLogon>
        <Enabled>true</Enabled>
        <Username>{user}</Username>
        <Password><Value>{pass}</Value><PlainText>true</PlainText></Password>
        <LogonCount>1</LogonCount>
      </AutoLogon>
      <FirstLogonCommands>
        <SynchronousCommand wcm:action="add">
          <Order>1</Order>
          <CommandLine>{first_logon}</CommandLine>
          <Description>Lodge: drivers, settings and report</Description>
        </SynchronousCommand>
      </FirstLogonCommands>
    </component>
  </settings>
</unattend>
"#,
        intl_pe = intl("-WinPE"),
        intl_oobe = intl(""),
        setup = comp("Microsoft-Windows-Setup"),
        lab1 = lab(1, "BypassSecureBootCheck"),
        lab2 = lab(2, "BypassRAMCheck"),
        key = PRO_SETUP_KEY,
        eula = u.accept_license,
        deploy = comp("Microsoft-Windows-Deployment"),
        shell_spec = comp("Microsoft-Windows-Shell-Setup"),
        shell_oobe = comp("Microsoft-Windows-Shell-Setup"),
        computer = xml(&u.computer_name),
        tz = xml(&u.time_zone),
    )
}

/// The PowerShell script that runs once, at the first sign-in.
pub fn first_logon_script(u: &Unattend) -> String {
    let mut s = String::from(
        r#"# Written by Lodge. Runs once, at the first sign-in after Windows installs.
$ErrorActionPreference = 'Continue'
$here = Split-Path -Parent $PSScriptRoot
$started = Get-Date

# Sends one line of JSON to Lodge. QEMU turns a connection to this address
# into "append to guest-report.log" on the Mac, so no server is needed.
function Report($data) {
    $data.time = (Get-Date).ToUniversalTime().ToString('o')
    $line = ($data | ConvertTo-Json -Compress -Depth 4) + "`n"
    for ($i = 0; $i -lt 10; $i++) {
        try {
            $c = New-Object Net.Sockets.TcpClient('__ADDR__', __PORT__)
            $s = $c.GetStream()
            $b = [Text.Encoding]::UTF8.GetBytes($line)
            $s.Write($b, 0, $b.Length)
            $s.Flush()
            $c.Close()
            return
        } catch { Start-Sleep -Seconds 3 }
    }
}

# Every driver on the setup CD: disk, network, display, memory balloon
# and anything else virtio-win ships for ARM64.
pnputil /add-driver "$here\drivers\*.inf" /subdirs /install | Out-Null
"#,
    )
    .replace("__ADDR__", REPORT_ADDR)
    .replace("__PORT__", &REPORT_PORT.to_string());

    if u.remote_desktop {
        s.push_str(
            r#"
# Remote Desktop: let it through the firewall. The group is named by its
# resource id so this works whatever language Windows is in.
Enable-NetFirewallRule -Group '@FirewallAPI.dll,-28752' -ErrorAction SilentlyContinue
Set-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server' fDenyTSConnections 0
"#,
        );
    }
    if u.guest_tweaks {
        s.push_str(
            r#"
# Guest tweaks. Each one saves work a VM doesn't need:
# - Hibernation writes all of memory to a file as big as the VM's memory.
#   Lodge's suspend saves the whole VM from the outside instead.
powercfg /hibernate off
# - The high performance plan stops Windows parking virtual CPUs, which
#   adds a delay each time one has to wake up.
powercfg /setactive 8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c
# - A sleeping screen looks like a frozen VM.
powercfg /change monitor-timeout-ac 0
# - Transparency means blending layers in software, because the VM has no
#   3D graphics; switching it off makes windows redraw faster.
Set-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize' EnableTransparency 0 -ErrorAction SilentlyContinue
"#,
        );
    }
    s.push_str(
        r#"
$os = Get-CimInstance Win32_OperatingSystem
$problems = @(Get-PnpDevice -PresentOnly | Where-Object { $_.Status -ne 'OK' } |
    ForEach-Object { $_.FriendlyName })
$drivers = @(Get-CimInstance Win32_PnPSignedDriver |
    Where-Object { $_.InfName -and $_.Manufacturer -match 'Red Hat' } |
    ForEach-Object { $_.DeviceName })
Report @{
    stage = 'ready'
    windows = "$($os.Caption) $($os.Version)"
    boot_seconds = [int]((Get-Date) - $os.LastBootUpTime).TotalSeconds
    virtio_drivers = $drivers
    devices_without_driver = $problems
    display_driver = [bool]($drivers -match 'GPU|Display')
}
"#,
    );
    if u.benchmark {
        s.push_str(
            r#"
# Benchmarks with Windows' own tool. Each line of winsat's summary that
# starts with ">" is a measurement ("Disk Sequential 64.0 Read 812.34 MB/s").
function Bench($name, $wargs) {
    $t = Get-Date
    $lines = & winsat @wargs 2>&1 | Where-Object { "$_" -match '^>' } | ForEach-Object { "$_".Trim() }
    Report @{ stage = 'benchmark'; test = $name; seconds = [int]((Get-Date) - $t).TotalSeconds; results = @($lines) }
}
Bench 'disk sequential read'  @('disk', '-seq', '-read', '-drive', 'c')
Bench 'disk sequential write' @('disk', '-seq', '-write', '-drive', 'c')
Bench 'disk random read'      @('disk', '-ran', '-read', '-drive', 'c')
Bench 'disk random write'     @('disk', '-ran', '-write', '-drive', 'c')
Bench 'memory'                @('mem')
Bench 'cpu'                   @('cpu', '-encryption')
Report @{ stage = 'done'; script_seconds = [int]((Get-Date) - $started).TotalSeconds }
shutdown /s /t 5 /c "Lodge benchmark finished"
"#,
        );
    } else {
        s.push_str(
            "\nReport @{ stage = 'done'; script_seconds = [int]((Get-Date) - $started).TotalSeconds }\n",
        );
    }
    s
}

/// Driver folders on the virtio-win ISO that have a Windows 11 ARM64 build.
pub fn arm64_driver_folders(iso: &mut Iso) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in iso.list(&iso.root())? {
        if entry.is_dir && iso.find(&format!("{}/w11/ARM64", entry.name))?.is_some() {
            out.push(entry.name);
        }
    }
    out.sort();
    Ok(out)
}

pub fn setup_disk_path(vm: &VmBundle) -> std::path::PathBuf {
    vm.dir.join("setup.iso")
}

/// Makes an ISO (CD image, with Joliet names so Windows sees `$WinPEDriver$`
/// and long names as they are) from a folder. Macs have `hdiutil` built in;
/// elsewhere (Lodge's tests on Linux) xorriso, genisoimage or mkisofs.
fn make_iso(folder: &Path, out: &Path) -> Result<()> {
    let _ = fs::remove_file(out);
    let mut tries: Vec<Command> = Vec::new();
    if cfg!(target_os = "macos") {
        let mut c = Command::new("/usr/bin/hdiutil");
        c.args([
            "makehybrid",
            "-iso",
            "-joliet",
            "-default-volume-name",
            "LODGESETUP",
            "-o",
        ])
        .arg(out)
        .arg(folder);
        tries.push(c);
    }
    for tool in ["xorriso", "genisoimage", "mkisofs"] {
        let mut c = Command::new(tool);
        if tool == "xorriso" {
            c.args(["-as", "mkisofs"]);
        }
        c.args(["-quiet", "-J", "-joliet-long", "-r", "-V", "LODGESETUP", "-o"])
            .arg(out)
            .arg(folder);
        tries.push(c);
    }
    let mut last = String::from("no ISO tool found (hdiutil, xorriso, genisoimage or mkisofs)");
    for mut c in tries {
        match c.output() {
            Ok(o) if o.status.success() && out.is_file() => return Ok(()),
            Ok(o) => {
                last = format!(
                    "{} failed: {}",
                    c.get_program().to_string_lossy(),
                    String::from_utf8_lossy(&o.stderr).trim()
                )
            }
            Err(_) => {}
        }
    }
    Err(Error::Backend(format!("couldn't make {}: {last}", out.display())))
}

/// Builds `setup.iso`, holding the answer file, the drivers and the
/// first-sign-in script. Returns the driver folders it copied.
pub fn build_setup_disk(vm: &VmBundle, u: &Unattend, virtio_win: &Path) -> Result<Vec<String>> {
    let mut iso = Iso::open(virtio_win)?;
    let folders = arm64_driver_folders(&mut iso)?;
    for needed in BOOT_DRIVERS {
        if !folders.iter().any(|f| f.eq_ignore_ascii_case(needed)) {
            return Err(Error::Invalid(format!(
                "{} has no Windows 11 ARM64 build of the {needed} driver; download the latest virtio-win.iso",
                virtio_win.display()
            )));
        }
    }

    // Read the ARM64 drivers out of the virtio-win ISO.
    let mut files: Vec<(String, String, Vec<u8>)> = Vec::new();
    for folder in &folders {
        let dir = iso
            .find(&format!("{folder}/w11/ARM64"))?
            .ok_or_else(|| Error::Backend(format!("{folder} vanished from the ISO")))?;
        for f in iso.list(&dir)? {
            if !f.is_dir {
                let data = iso.read(&f)?;
                files.push((folder.clone(), f.name, data));
            }
        }
    }
    // Lay the files out in a folder, turn it into an ISO, then delete the
    // folder: it holds the account password in the answer file.
    let staging = vm.dir.join("setup-files");
    let _ = fs::remove_dir_all(&staging);
    struct Cleanup<'a>(&'a Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0);
        }
    }
    let _cleanup = Cleanup(&staging);
    let write = |rel: &str, data: &[u8]| -> Result<()> {
        let p = staging.join(rel);
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir)
                .map_err(|e| Error::Backend(format!("creating {}: {e}", dir.display())))?;
        }
        fs::write(&p, data).map_err(|e| Error::Backend(format!("writing {}: {e}", p.display())))
    };
    write("autounattend.xml", answer_file(u).as_bytes())?;
    write("lodge/firstlogon.ps1", first_logon_script(u).as_bytes())?;
    for (folder, name, data) in &files {
        write(&format!("drivers/{folder}/{name}"), data)?;
        if BOOT_DRIVERS.iter().any(|b| b.eq_ignore_ascii_case(folder)) {
            write(&format!("$WinPEDriver$/{folder}/{name}"), data)?;
        }
    }
    let out = setup_disk_path(vm);
    make_iso(&staging, &out)?;
    // Only you can read it: it holds the Windows password until the install
    // finishes and Lodge deletes it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&out, fs::Permissions::from_mode(0o600));
    }
    Ok(folders)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Unattend {
        Unattend {
            user: "sam & co".into(),
            password: "p<w>\"d".into(),
            language: "en-US".into(),
            time_zone: "Central Standard Time".into(),
            computer_name: computer_name("win11"),
            remote_desktop: true,
            guest_tweaks: true,
            accept_license: false,
            benchmark: false,
        }
    }

    #[test]
    fn answer_file_escapes_and_bypasses() {
        let x = answer_file(&opts());
        assert!(x.contains("<Name>sam &amp; co</Name>"));
        assert!(x.contains("<Value>p&lt;w&gt;&quot;d</Value>"));
        assert!(x.contains("BypassSecureBootCheck"));
        assert!(x.contains("BypassNRO"));
        assert!(x.contains("processorArchitecture=\"arm64\""));
        assert!(x.contains("<fDenyTSConnections>false</fDenyTSConnections>"));
        assert!(x.contains("<TimeZone>Central Standard Time</TimeZone>"));
        // Without the user's say-so, Setup shows the license page.
        assert!(x.contains("<AcceptEula>false</AcceptEula>"));
        // Every element that opens also closes.
        assert_eq!(
            x.matches("<component ").count(),
            x.matches("</component>").count()
        );
        assert_eq!(x.matches("<settings ").count(), x.matches("</settings>").count());
    }

    #[test]
    fn computer_names_fit_windows_rules() {
        assert_eq!(computer_name("win11"), "win11");
        assert_eq!(computer_name("my.very-long_vm-name-here"), "my-very-long-vm");
        assert_eq!(computer_name("123"), "LODGE-123");
    }

    #[test]
    fn time_zones() {
        assert_eq!(windows_time_zone("America/Chicago"), "Central Standard Time");
        assert_eq!(windows_time_zone("Mars/Olympus"), "UTC");
    }

    #[test]
    fn script_reports_to_lodge() {
        let mut o = opts();
        o.benchmark = true;
        let s = first_logon_script(&o);
        assert!(s.contains("TcpClient('10.0.2.100', 6000)"));
        assert!(s.contains("winsat"));
        assert!(s.contains("shutdown /s"));
        assert!(!first_logon_script(&opts()).contains("shutdown"));
    }
}
