//! A minimal client for QMP, QEMU's JSON control protocol.
//!
//! The conversation is one JSON object per line: QEMU says hello, we switch
//! command mode on with `qmp_capabilities`, then send commands and read
//! replies. QEMU may slip unrelated "event" lines in between; we skip those.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use lodge_core::{Error, Result};

pub struct Qmp {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

fn io_err(what: &str, e: std::io::Error) -> Error {
    Error::Backend(format!("QEMU control socket: {what}: {e}"))
}

impl Qmp {
    pub fn connect(socket: &Path) -> Result<Qmp> {
        let stream = UnixStream::connect(socket).map_err(|e| io_err("connecting", e))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| io_err("setting a timeout", e))?;
        let writer = stream.try_clone().map_err(|e| io_err("cloning", e))?;
        let mut qmp = Qmp {
            reader: BufReader::new(stream),
            writer,
        };
        let greeting = qmp.read_message()?;
        if greeting.get("QMP").is_none() {
            return Err(Error::Backend(format!("unexpected QEMU greeting: {greeting}")));
        }
        qmp.execute("qmp_capabilities", None)?;
        Ok(qmp)
    }

    fn read_message(&mut self) -> Result<Value> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .map_err(|e| io_err("reading", e))?;
        if n == 0 {
            return Err(Error::Backend("QEMU closed its control socket".into()));
        }
        serde_json::from_str(&line).map_err(|e| Error::Backend(format!("bad reply from QEMU: {e}")))
    }

    /// Runs one command and returns its `return` value.
    pub fn execute(&mut self, command: &str, arguments: Option<Value>) -> Result<Value> {
        let mut msg = json!({ "execute": command });
        if let Some(args) = arguments {
            msg["arguments"] = args;
        }
        let mut text = msg.to_string();
        text.push('\n');
        self.writer
            .write_all(text.as_bytes())
            .map_err(|e| io_err("sending", e))?;
        loop {
            let reply = self.read_message()?;
            if let Some(ret) = reply.get("return") {
                return Ok(ret.clone());
            }
            if let Some(err) = reply.get("error") {
                let desc = err.get("desc").and_then(Value::as_str).unwrap_or("unknown error");
                return Err(Error::Backend(format!("QEMU refused '{command}': {desc}")));
            }
            // Anything else is an asynchronous event; keep reading.
        }
    }
}

/// Connects, runs one command and disconnects.
pub fn command(socket: &Path, command: &str) -> Result<Value> {
    Qmp::connect(socket)?.execute(command, None)
}
