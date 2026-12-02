//! Reads files out of an ISO image (CD/DVD format), without mounting it.
//!
//! Lodge copies the ARM64 drivers out of the virtio-win ISO onto its small
//! setup CD, so Windows Setup finds them by itself. Mounting the ISO would
//! need `hdiutil` on a Mac and root on Linux; reading the format directly is
//! a few dozen lines and works the same everywhere.
//!
//! An ISO is a list of 2048-byte sectors. Sector 16 onward holds "volume
//! descriptors", which say where the root folder is. A folder is a run of
//! records, one per file or subfolder: where its data starts, how long it is
//! and its name. Windows-friendly ISOs (virtio-win included) carry a second
//! "Joliet" copy of the folder tree whose names keep their real case and
//! length, written as UTF-16; we prefer that and fall back to the plain one.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use lodge_core::{Error, Result};

const SECTOR: u64 = 2048;

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    lba: u32,
    len: u32,
}

pub struct Iso {
    file: File,
    root: Entry,
    joliet: bool,
}

fn bad(msg: impl Into<String>) -> Error {
    Error::Backend(format!("not a readable ISO image: {}", msg.into()))
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

impl Iso {
    pub fn open(path: &Path) -> Result<Iso> {
        let mut file =
            File::open(path).map_err(|e| Error::Backend(format!("opening {}: {e}", path.display())))?;
        let mut primary = None;
        let mut joliet = None;
        for i in 16..64u64 {
            let mut vd = [0u8; 2048];
            file.seek(SeekFrom::Start(i * SECTOR))
                .and_then(|_| file.read_exact(&mut vd))
                .map_err(|e| bad(e.to_string()))?;
            if &vd[1..6] != b"CD001" {
                return Err(bad("no volume descriptor"));
            }
            match vd[0] {
                // Primary descriptor.
                1 => primary = Some(vd),
                // Supplementary descriptor; Joliet marks itself with an
                // "escape sequence" naming the UCS-2 character set.
                2 if vd[88] == 0x25 && vd[89] == 0x2f && matches!(vd[90], 0x40 | 0x43 | 0x45) => {
                    joliet = Some(vd)
                }
                255 => break,
                _ => {}
            }
        }
        let (vd, is_joliet) = match (joliet, primary) {
            (Some(j), _) => (j, true),
            (None, Some(p)) => (p, false),
            (None, None) => return Err(bad("no primary volume descriptor")),
        };
        // The root folder's own record sits at byte 156 of the descriptor.
        let rec = &vd[156..190];
        let root = Entry {
            name: String::new(),
            is_dir: true,
            lba: u32le(&rec[2..6]),
            len: u32le(&rec[10..14]),
        };
        Ok(Iso {
            file,
            root,
            joliet: is_joliet,
        })
    }

    fn read_extent(&mut self, e: &Entry) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; e.len as usize];
        self.file
            .seek(SeekFrom::Start(e.lba as u64 * SECTOR))
            .and_then(|_| self.file.read_exact(&mut buf))
            .map_err(|err| bad(format!("reading {}: {err}", e.name)))?;
        Ok(buf)
    }

    /// The files and folders directly inside `dir`.
    pub fn list(&mut self, dir: &Entry) -> Result<Vec<Entry>> {
        let data = self.read_extent(dir)?;
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            let len = data[pos] as usize;
            if len == 0 {
                // Records never cross a sector boundary; skip the padding.
                pos = (pos / SECTOR as usize + 1) * SECTOR as usize;
                continue;
            }
            if pos + len > data.len() || len < 34 {
                return Err(bad("damaged folder record"));
            }
            let r = &data[pos..pos + len];
            let name_len = r[32] as usize;
            let raw = &r[33..(33 + name_len).min(len)];
            pos += len;
            // Names 0x00 and 0x01 are "." and "..".
            if name_len == 1 && raw[0] <= 1 {
                continue;
            }
            let mut name = if self.joliet {
                let units: Vec<u16> = raw
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&units)
            } else {
                String::from_utf8_lossy(raw).into_owned()
            };
            // Plain ISO names end in ";1" (a version number) and files
            // without an extension end in a lone ".".
            if let Some(i) = name.find(';') {
                name.truncate(i);
            }
            if name.ends_with('.') && r[25] & 2 == 0 {
                name.pop();
            }
            out.push(Entry {
                name,
                is_dir: r[25] & 2 != 0,
                lba: u32le(&r[2..6]),
                len: u32le(&r[10..14]),
            });
        }
        Ok(out)
    }

    /// Finds a folder or file by a path like `viostor/w11/ARM64`, ignoring
    /// upper and lower case.
    pub fn find(&mut self, path: &str) -> Result<Option<Entry>> {
        let mut cur = self.root.clone();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if !cur.is_dir {
                return Ok(None);
            }
            match self
                .list(&cur)?
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(part))
            {
                Some(e) => cur = e,
                None => return Ok(None),
            }
        }
        Ok(Some(cur))
    }

    pub fn root(&self) -> Entry {
        self.root.clone()
    }

    pub fn read(&mut self, file: &Entry) -> Result<Vec<u8>> {
        self.read_extent(file)
    }
}
