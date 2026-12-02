//! Raw disk images.
//!
//! A raw image is a byte-for-byte copy of a disk. We create it *sparse*: we
//! set the file's length without writing any data, so the filesystem (APFS
//! on a Mac) only stores blocks the guest actually writes. A "64 GB" disk
//! starts out using almost no space. VHDX files for Hyper-V are created by
//! the Windows backend with Hyper-V's own tools instead.

use std::fs::OpenOptions;
use std::path::Path;

use crate::error::{IoContext, Result};

pub fn create_sparse_raw(path: &Path, size_bytes: u64) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .ctx(|| format!("creating disk image {}", path.display()))?;
    file.set_len(size_bytes)
        .ctx(|| format!("sizing disk image {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_file_of_requested_length_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("disk.img");
        create_sparse_raw(&p, 8 << 30).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 8 << 30);
        assert!(
            create_sparse_raw(&p, 1 << 30).is_err(),
            "must never clobber an existing disk"
        );
    }
}
