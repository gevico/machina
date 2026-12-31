//! Safe positional file I/O wrapper for disk image backing files.
//!
//! Uses OS positional reads/writes (`pread`/`pwrite` on Unix,
//! `seek_read`/`seek_write` on Windows) rather than exposing `&[u8]`/`&mut [u8]`
//! slices over file-backed `mmap`, avoiding aliasing UB and `SIGBUS` if the
//! backing file is concurrently modified or truncated.

use std::fs::File;
use std::io;

/// Positional read-write backing file with fixed logical length.
pub struct MappedFile {
    file: File,
    len: u64,
}

impl MappedFile {
    /// Wrap an already-opened read-write `file` with its current byte length.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if querying file metadata or cloning the handle
    /// fails.
    pub fn open_file(file: &File) -> io::Result<Self> {
        let len = file.metadata()?.len();
        let cloned = file.try_clone()?;
        Ok(Self { file: cloned, len })
    }

    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Read `dst.len()` bytes starting at byte offset `off`.
    ///
    /// # Errors
    ///
    /// Returns an error if the range exceeds `self.len()` or the OS read fails.
    pub fn read_exact_at(&self, off: u64, dst: &mut [u8]) -> io::Result<()> {
        let end = off
            .checked_add(dst.len() as u64)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if end > self.len {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(dst, off)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut pos = 0usize;
            while pos < dst.len() {
                let n =
                    self.file.seek_read(&mut dst[pos..], off + pos as u64)?;
                if n == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                pos += n;
            }
            Ok(())
        }
    }

    /// Write `src.len()` bytes starting at byte offset `off`.
    ///
    /// # Errors
    ///
    /// Returns an error if the range exceeds `self.len()` or the OS write
    /// fails.
    pub fn write_all_at(&self, off: u64, src: &[u8]) -> io::Result<()> {
        let end = off
            .checked_add(src.len() as u64)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if end > self.len {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.write_all_at(src, off)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut pos = 0usize;
            while pos < src.len() {
                let n = self.file.seek_write(&src[pos..], off + pos as u64)?;
                if n == 0 {
                    return Err(io::Error::from(io::ErrorKind::WriteZero));
                }
                pos += n;
            }
            Ok(())
        }
    }

    /// Flush dirty file data to the host OS.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `sync_data` fails.
    pub fn flush(&self) -> io::Result<()> {
        self.file.sync_data()
    }
}
