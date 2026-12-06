//! Block backend abstraction shared by storage models and the
//! devicetree driver framework.

use std::fmt;
use std::sync::Arc;

/// Typed storage error returned by all backend operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    /// The backend is read-only and a write / program / erase was
    /// attempted.
    ReadOnly,
    /// Offset + length overflowed u64.
    Overflow,
    /// Offset or the span [offset, offset+len) is out of range.
    OutOfRange,
    /// Fewer bytes were transferred than requested.
    ShortIO {
        /// Number of bytes requested.
        expected: usize,
        /// Number of bytes actually transferred.
        actual: usize,
    },
    /// A caller-supplied argument is invalid (e.g. zero block size).
    InvalidInput(String),
    /// A backend-specific I/O failure.
    Backend(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadOnly => f.write_str("backend is read-only"),
            Self::Overflow => f.write_str("offset + length overflow"),
            Self::OutOfRange => f.write_str("access out of range"),
            Self::ShortIO { expected, actual } => {
                write!(f, "short I/O: expected {expected} bytes, got {actual}")
            }
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::Backend(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for StorageError {}

/// A block storage backend providing raw byte-level read/write access.
pub trait BlockBackend: Send + Sync {
    /// Read up to `buf.len()` bytes at `offset` into `buf`.
    ///
    /// Returns the number of bytes actually read. Fewer than `buf.len()`
    /// bytes indicates end-of-medium was reached. Returns an error for
    /// overflow or backend failures.
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError>;

    /// Write `buf` at `offset`.
    ///
    /// Returns the number of bytes actually written. Returns an error
    /// for read-only backends, overflow, or backend failures.
    fn write(&self, offset: u64, buf: &[u8]) -> Result<usize, StorageError>;

    /// Flush any pending writes to the backing medium.
    fn flush(&self) -> Result<(), StorageError>;

    /// Total size of the backend in bytes.
    fn size(&self) -> u64;

    /// Return true if the backend is read-only.
    fn readonly(&self) -> bool;

    /// Read exactly `buf.len()` bytes at `offset`.
    ///
    /// Returns `StorageError::ShortIO` if fewer bytes are available,
    /// `StorageError::Overflow` if the span wraps around, and
    /// `StorageError::OutOfRange` if offset is past the end.
    fn read_exact(
        &self,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), StorageError> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(StorageError::Overflow)?;
        let size = self.size();
        if offset > size || end > size {
            return Err(StorageError::OutOfRange);
        }
        let n = self.read(offset, buf)?;
        if n != buf.len() {
            return Err(StorageError::ShortIO {
                expected: buf.len(),
                actual: n,
            });
        }
        Ok(())
    }

    /// Write exactly `buf.len()` bytes at `offset`.
    ///
    /// Returns `StorageError::ShortIO` if fewer bytes were written,
    /// `StorageError::ReadOnly` on read-only backends, and
    /// `StorageError::Overflow` if the span wraps around.
    fn write_exact(&self, offset: u64, buf: &[u8]) -> Result<(), StorageError> {
        if self.readonly() {
            return Err(StorageError::ReadOnly);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(StorageError::Overflow)?;
        // write may extend the backend, so we only check offset overflow
        let _ = end;
        let n = self.write(offset, buf)?;
        if n != buf.len() {
            return Err(StorageError::ShortIO {
                expected: buf.len(),
                actual: n,
            });
        }
        Ok(())
    }
}

/// A shared backend is itself a backend, so a model can be built over
/// a backend that several owners hold.
impl<T: BlockBackend + ?Sized> BlockBackend for Arc<T> {
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        (**self).read(offset, buf)
    }

    fn write(&self, offset: u64, buf: &[u8]) -> Result<usize, StorageError> {
        (**self).write(offset, buf)
    }

    fn flush(&self) -> Result<(), StorageError> {
        (**self).flush()
    }

    fn size(&self) -> u64 {
        (**self).size()
    }

    fn readonly(&self) -> bool {
        (**self).readonly()
    }
}
