use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use memmap2::MmapMut;

/// Anonymous memory allocation backed by the OS.
///
/// On Unix uses `mmap(MAP_PRIVATE | MAP_ANONYMOUS)`.
/// On Windows uses `VirtualAlloc`.
/// Both paths are handled transparently by `memmap2`.
///
/// Together with `AddressSpace`, this type encapsulates guest RAM raw-pointer
/// access inside `machina-memory` so upper-layer crates enforce
/// `#![forbid(unsafe_code)]`.
pub struct RamBlock {
    mmap: MmapMut,
}

impl RamBlock {
    pub fn new(size: u64) -> Self {
        let mmap = MmapMut::map_anon(size as usize).unwrap_or_else(|e| {
            panic!("failed to allocate {size} bytes of RAM: {e}")
        });
        Self { mmap }
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.mmap.as_ptr() as *mut u8
    }

    #[must_use]
    pub fn host_addr(&self) -> usize {
        self.mmap.as_ptr() as usize
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.mmap.len() as u64
    }

    #[inline]
    fn check_range(&self, offset: u64, len: usize) -> Option<usize> {
        let off = usize::try_from(offset).ok()?;
        let end = off.checked_add(len)?;
        (end <= self.mmap.len()).then_some(off)
    }

    /// Atomically load 1, 2, 4, or 8 little-endian bytes at `offset` using
    /// uniform byte-atomic loads to prevent mixed-width atomic UB across vCPUs.
    #[inline]
    #[must_use]
    pub fn read_atomic(&self, offset: u64, size: u32) -> Option<u64> {
        let len = usize::try_from(size).ok()?;
        if !matches!(len, 1 | 2 | 4 | 8) {
            return None;
        }
        let off = self.check_range(offset, len)?;
        // SAFETY: `[off, off + len)` is within `self.mmap` and uses uniform
        // `AtomicU8` loads so concurrent mixed-width vCPU/DMA accesses stay
        // free of Rust data races.
        let ptr = unsafe { self.mmap.as_ptr().add(off) };
        let mut val = 0u64;
        for i in 0..len {
            let b = unsafe {
                (&*ptr.add(i).cast::<AtomicU8>()).load(Ordering::Relaxed)
            };
            val |= u64::from(b) << (i * 8);
        }
        Some(val)
    }

    /// Atomically store 1, 2, 4, or 8 little-endian bytes at `offset` using
    /// uniform byte-atomic Release stores.
    #[inline]
    pub fn write_atomic(&self, offset: u64, size: u32, val: u64) -> bool {
        let Ok(len) = usize::try_from(size) else {
            return false;
        };
        if !matches!(len, 1 | 2 | 4 | 8) {
            return false;
        }
        let Some(off) = self.check_range(offset, len) else {
            return false;
        };
        // SAFETY: `[off, off + len)` is within `self.mmap` and uses uniform
        // `AtomicU8` stores so concurrent mixed-width vCPU/DMA accesses stay
        // free of Rust data races.
        let ptr = unsafe { self.as_ptr().add(off) };
        for i in 0..len {
            let b = ((val >> (i * 8)) & 0xff) as u8;
            unsafe {
                (&*ptr.add(i).cast::<AtomicU8>()).store(b, Ordering::Release);
            }
        }
        true
    }

    /// Atomically copy `dst.len()` bytes starting at `offset`.
    #[inline]
    pub fn read_bytes(&self, offset: u64, dst: &mut [u8]) -> bool {
        let Some(off) = self.check_range(offset, dst.len()) else {
            return false;
        };
        // SAFETY: `[off, off + dst.len())` is within `self.mmap`.
        let ptr = unsafe { self.mmap.as_ptr().add(off) };
        for (i, slot) in dst.iter_mut().enumerate() {
            *slot = unsafe {
                (&*ptr.add(i).cast::<AtomicU8>()).load(Ordering::Relaxed)
            };
        }
        true
    }

    /// Atomically copy `src.len()` bytes into RAM starting at `offset`.
    #[inline]
    pub fn write_bytes(&self, offset: u64, src: &[u8]) -> bool {
        let Some(off) = self.check_range(offset, src.len()) else {
            return false;
        };
        // SAFETY: `[off, off + src.len())` is within `self.mmap`.
        let ptr = unsafe { self.as_ptr().add(off) };
        for (i, &b) in src.iter().enumerate() {
            unsafe {
                (&*ptr.add(i).cast::<AtomicU8>()).store(b, Ordering::Relaxed);
            }
        }
        true
    }

    /// Atomically zero `len` bytes starting at `offset`.
    #[inline]
    pub fn zero_range(&self, offset: u64, len: usize) -> bool {
        let Some(off) = self.check_range(offset, len) else {
            return false;
        };
        // SAFETY: `[off, off + len)` is within `self.mmap`.
        let ptr = unsafe { self.as_ptr().add(off) };
        for i in 0..len {
            unsafe {
                (&*ptr.add(i).cast::<AtomicU8>()).store(0, Ordering::Relaxed);
            }
        }
        true
    }

    /// Read a little-endian `u16` at `offset` (for instruction fetch).
    #[inline]
    #[must_use]
    pub fn read_u16_le(&self, offset: u64) -> Option<u16> {
        self.read_atomic(offset, 2).map(|v| v as u16)
    }

    /// Read a little-endian `u32` at `offset` (for instruction fetch).
    #[inline]
    #[must_use]
    pub fn read_u32_le(&self, offset: u64) -> Option<u32> {
        self.read_atomic(offset, 4).map(|v| v as u32)
    }
}

/// Safe guest-code memory view used by architecture translators during TB
/// decoding without raw-pointer dereferences outside `machina-memory`.
#[derive(Clone)]
pub enum GuestCodeView {
    /// Contiguous RAM/ROM slice `[block_offset, block_offset + len)` mapped
    /// starting at guest virtual/physical address `base`.
    Ram {
        block: Arc<RamBlock>,
        block_offset: u64,
        base: u64,
        len: u64,
    },
    /// Raw host-pointer window for legacy unit tests that translate directly
    /// from stack/Vec byte buffers without a `RamBlock`.
    Raw { guest_base: usize },
}

impl GuestCodeView {
    #[must_use]
    pub fn from_ram(block: Arc<RamBlock>, base: u64) -> Self {
        let len = block.size();
        Self::Ram {
            block,
            block_offset: 0,
            base,
            len,
        }
    }

    /// Construct a view mapping `[base, base + len)` onto
    /// `block[block_offset..block_offset + len]`.
    #[must_use]
    pub fn from_ram_window(
        block: Arc<RamBlock>,
        block_offset: u64,
        base: u64,
        len: u64,
    ) -> Self {
        let clamped_len = block.size().saturating_sub(block_offset).min(len);
        Self::Ram {
            block,
            block_offset,
            base,
            len: clamped_len,
        }
    }

    /// Construct a view over an existing guest-base pointer (`ptr.wrapping_sub(base)`).
    ///
    /// # Safety
    /// Every `pc` later passed to [`Self::fetch_u16`] / [`Self::fetch_u32`]
    /// must map to readable memory at `guest_base + pc`.
    #[must_use]
    pub unsafe fn from_raw(guest_base: *const u8) -> Self {
        Self::Raw {
            guest_base: guest_base as usize,
        }
    }

    /// Construct a safe view from an owned byte buffer mapped at `base`.
    #[must_use]
    pub fn from_bytes(base: u64, bytes: &[u8]) -> Self {
        let len = bytes.len() as u64;
        let block = Arc::new(RamBlock::new(bytes.len().max(1) as u64));
        let _ = block.write_bytes(0, bytes);
        Self::Ram {
            block,
            block_offset: 0,
            base,
            len,
        }
    }

    /// Fetch a little-endian 16-bit halfword at guest address `pc`.
    #[inline]
    #[must_use]
    pub fn fetch_u16(&self, pc: u64) -> Option<u16> {
        match self {
            Self::Ram {
                block,
                block_offset,
                base,
                len,
            } => {
                let rel = pc.checked_sub(*base)?;
                if rel.checked_add(2)? > *len {
                    return None;
                }
                block.read_u16_le(block_offset.checked_add(rel)?)
            }
            Self::Raw { guest_base } => {
                let ptr = (*guest_base).wrapping_add(pc as usize) as *const u16;
                // SAFETY: caller upheld `from_raw` readability contract.
                Some(unsafe { ptr.read_unaligned() })
            }
        }
    }

    /// Fetch a little-endian 32-bit instruction word at guest address `pc`.
    #[inline]
    #[must_use]
    pub fn fetch_u32(&self, pc: u64) -> Option<u32> {
        match self {
            Self::Ram {
                block,
                block_offset,
                base,
                len,
            } => {
                let rel = pc.checked_sub(*base)?;
                if rel.checked_add(4)? > *len {
                    return None;
                }
                block.read_u32_le(block_offset.checked_add(rel)?)
            }
            Self::Raw { guest_base } => {
                let ptr = (*guest_base).wrapping_add(pc as usize) as *const u32;
                // SAFETY: caller upheld `from_raw` readability contract.
                Some(unsafe { ptr.read_unaligned() })
            }
        }
    }
}

// SAFETY: The anonymous mapping is exclusively owned by this
// RamBlock; concurrent accesses go through atomic operations.
unsafe impl Send for RamBlock {}
unsafe impl Sync for RamBlock {}
