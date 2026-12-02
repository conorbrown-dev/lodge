//! Runs a PowerShell script and returns what it printed.

use lodge_core::{Error, Result};

#[cfg(windows)]
pub fn run(script: &str) -> Result<String> {
    use base64::Engine;
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    // Don't flash a console window when called from a future GUI.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if std::env::var_os("LODGE_DEBUG").is_some() {
        eprintln!("--- PowerShell ---\n{script}------------------");
    }
    // -EncodedCommand takes base64 of UTF-16LE text. Passing the script this
    // way avoids every command-line quoting problem.
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let out = Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
        ])
        .arg(&encoded)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| Error::Backend(format!("couldn't start powershell.exe: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        Err(Error::Backend(clean_stderr(&String::from_utf8_lossy(
            &out.stderr,
        ))))
    }
}

#[cfg(not(windows))]
pub fn run(_script: &str) -> Result<String> {
    Err(Error::Unsupported("Hyper-V is only available on Windows".into()))
}

/// When stderr is redirected, PowerShell sometimes wraps messages in an XML
/// format called CLIXML. Pull the readable text back out.
pub fn clean_stderr(stderr: &str) -> String {
    let s = stderr.trim();
    if !s.starts_with("#< CLIXML") {
        return if s.is_empty() {
            "PowerShell failed without a message".into()
        } else {
            s.to_string()
        };
    }
    let mut msg = String::new();
    for part in s.split("<S S=\"Error\">").skip(1) {
        if let Some(end) = part.find("</S>") {
            msg.push_str(&part[..end].replace("_x000D__x000A_", "\n"));
        }
    }
    let msg = msg
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    if msg.trim().is_empty() {
        "PowerShell failed (no readable message)".into()
    } else {
        msg.trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_clixml() {
        let raw = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\"><S S=\"Error\">Hyper-V was unable to find a virtual machine_x000D__x000A_</S></Objs>";
        assert_eq!(clean_stderr(raw), "Hyper-V was unable to find a virtual machine");
        assert_eq!(clean_stderr("plain error\n"), "plain error");
    }
}
