//! Small helpers the header parsers share: positioned reads and integer fields.

use std::fs::File;
use std::path::{Path, PathBuf};

use baud_core::Result;

/// A file opened for positioned reads, with its path for error messages.
#[derive(Debug)]
pub(crate) struct Src {
    file: File,
    pub path: PathBuf,
    pub len: u64,
}

impl Src {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| crate::io(path, e))?;
        let len = file.metadata().map_err(|e| crate::io(path, e))?.len();
        Ok(Self {
            file,
            path: path.to_owned(),
            len,
        })
    }

    /// Reads as much of `buf` as the file holds from `offset`; the rest is zeroed. Returns how
    /// many bytes came from the file.
    pub fn read_upto(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            match pread(&self.file, &mut buf[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(crate::io(&self.path, e)),
            }
        }
        buf[done..].fill(0);
        Ok(done)
    }

    /// Reads all of `buf` from `offset`, failing when the file ends first.
    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if self.read_upto(offset, buf)? < buf.len() {
            return Err(self.truncated());
        }
        Ok(())
    }

    pub fn read_vec(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut v = vec![0; len];
        self.read_exact_at(offset, &mut v)?;
        Ok(v)
    }

    pub fn truncated(&self) -> baud_core::Error {
        crate::local(format!(
            "{} ends early: it looks truncated (an incomplete download or copy?).",
            self.path.display()
        ))
    }

    /// An error saying the file is damaged, with `what` saying where.
    pub fn bad(&self, what: impl std::fmt::Display) -> baud_core::Error {
        crate::local(format!("{} is damaged ({what}).", self.path.display()))
    }
}

#[cfg(unix)]
fn pread(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(windows)]
fn pread(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

pub(crate) fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().expect("2 bytes"))
}
pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}
pub(crate) fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}
pub(crate) fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}
pub(crate) fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}
