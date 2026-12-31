//! Safe wrapper around memory-mapped host files.

use std::fs::File;
use std::io;

use memmap2::MmapMut;

/// Read-write memory-mapped backing file.
pub struct MappedFile {
    mmap: MmapMut,
}

impl MappedFile {
    /// Map `file` read-write for its current length.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the host `mmap` call fails.
    pub fn map_mut(file: &File) -> io::Result<Self> {
        // SAFETY: `file` is opened read-write and the caller maintains
        // exclusive emulator access to the disk image backing it.
        let mmap = unsafe { MmapMut::map_mut(file)? };
        Ok(Self { mmap })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.mmap.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.mmap.is_empty()
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.mmap
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.mmap
    }

    /// Flush dirty pages back to the backing file.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `msync` / `FlushViewOfFile` fails.
    pub fn flush(&self) -> io::Result<()> {
        self.mmap.flush()
    }
}
