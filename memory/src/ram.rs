use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};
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

    /// Atomically load 1, 2, 4, or 8 little-endian bytes at `offset`.
    #[inline]
    #[must_use]
    pub fn read_atomic(&self, offset: u64, size: u32) -> Option<u64> {
        let len = usize::try_from(size).ok()?;
        if !matches!(len, 1 | 2 | 4 | 8) {
            return None;
        }
        let off = self.check_range(offset, len)?;
        // SAFETY: `[off, off + len)` is within `self.mmap` and uses atomic
        // loads so concurrent vCPU/DMA threads incur no Rust data race.
        let ptr = unsafe { self.mmap.as_ptr().add(off) };
        let addr = ptr as usize;
        let val = match len {
            1 => u64::from(unsafe {
                (&*ptr.cast::<AtomicU8>()).load(Ordering::Relaxed)
            }),
            2 if addr.is_multiple_of(2) => u64::from(unsafe {
                (&*ptr.cast::<AtomicU16>()).load(Ordering::Relaxed)
            }),
            4 if addr.is_multiple_of(4) => u64::from(unsafe {
                (&*ptr.cast::<AtomicU32>()).load(Ordering::Relaxed)
            }),
            8 if addr.is_multiple_of(8) => unsafe {
                (&*ptr.cast::<AtomicU64>()).load(Ordering::Relaxed)
            },
            _ => {
                let mut buf = [0u8; 8];
                for (i, slot) in buf.iter_mut().take(len).enumerate() {
                    *slot = unsafe {
                        (&*ptr.add(i).cast::<AtomicU8>())
                            .load(Ordering::Relaxed)
                    };
                }
                u64::from_le_bytes(buf)
            }
        };
        Some(val)
    }

    /// Atomically store 1, 2, 4, or 8 little-endian bytes at `offset`.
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
        // SAFETY: `[off, off + len)` is within `self.mmap` and uses atomic
        // stores so concurrent vCPU/DMA threads incur no Rust data race.
        let ptr = unsafe { self.as_ptr().add(off) };
        let addr = ptr as usize;
        match len {
            1 => unsafe {
                (&*ptr.cast::<AtomicU8>()).store(val as u8, Ordering::Relaxed);
            },
            2 if addr.is_multiple_of(2) => unsafe {
                (&*ptr.cast::<AtomicU16>())
                    .store(val as u16, Ordering::Relaxed);
            },
            4 if addr.is_multiple_of(4) => unsafe {
                (&*ptr.cast::<AtomicU32>())
                    .store(val as u32, Ordering::Relaxed);
            },
            8 if addr.is_multiple_of(8) => unsafe {
                (&*ptr.cast::<AtomicU64>()).store(val, Ordering::Relaxed);
            },
            _ => {
                let bytes = val.to_le_bytes();
                for (i, &b) in bytes.iter().take(len).enumerate() {
                    unsafe {
                        (&*ptr.add(i).cast::<AtomicU8>())
                            .store(b, Ordering::Relaxed);
                    }
                }
            }
        }
        true
    }

    /// Atomic 64-bit compare-and-swap at an 8-byte aligned `offset`.
    /// Returns `None` if out of bounds or unaligned, `Some(true)` on success.
    #[inline]
    #[must_use]
    pub fn cas_u64(
        &self,
        offset: u64,
        expected: u64,
        new: u64,
    ) -> Option<bool> {
        if !offset.is_multiple_of(8) {
            return None;
        }
        let off = self.check_range(offset, 8)?;
        // SAFETY: `off` is 8-byte aligned and `[off, off + 8)` is in bounds.
        let ptr = unsafe { self.as_ptr().add(off) };
        debug_assert!((ptr as usize).is_multiple_of(8));
        let atom = unsafe { &*ptr.cast::<AtomicU64>() };
        Some(
            atom.compare_exchange(
                expected,
                new,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok(),
        )
    }

    /// Atomically load an 8-byte aligned `u64` with Acquire ordering.
    #[inline]
    #[must_use]
    pub fn load_acquire_u64(&self, offset: u64) -> Option<u64> {
        if !offset.is_multiple_of(8) {
            return None;
        }
        let off = self.check_range(offset, 8)?;
        // SAFETY: `off` is 8-byte aligned and `[off, off + 8)` is in bounds.
        let ptr = unsafe { self.mmap.as_ptr().add(off) };
        Some(unsafe { (&*ptr.cast::<AtomicU64>()).load(Ordering::Acquire) })
    }

    /// Atomically store an 8-byte aligned `u64` with Release ordering.
    #[inline]
    pub fn store_release_u64(&self, offset: u64, val: u64) -> bool {
        if !offset.is_multiple_of(8) {
            return false;
        }
        let Some(off) = self.check_range(offset, 8) else {
            return false;
        };
        // SAFETY: `off` is 8-byte aligned and `[off, off + 8)` is in bounds.
        let ptr = unsafe { self.as_ptr().add(off) };
        unsafe {
            (&*ptr.cast::<AtomicU64>()).store(val, Ordering::Release);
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
    /// Contiguous RAM/ROM block mapped at `[base, base + block.size())`.
    Ram { block: Arc<RamBlock>, base: u64 },
    /// Raw host-pointer window for legacy unit tests that translate directly
    /// from stack/Vec byte buffers without a `RamBlock`.
    Raw { guest_base: usize },
}

impl GuestCodeView {
    #[must_use]
    pub fn from_ram(block: Arc<RamBlock>, base: u64) -> Self {
        Self::Ram { block, base }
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
        let block = Arc::new(RamBlock::new(bytes.len().max(1) as u64));
        let _ = block.write_bytes(0, bytes);
        Self::Ram { block, base }
    }

    /// Fetch a little-endian 16-bit halfword at guest address `pc`.
    #[inline]
    #[must_use]
    pub fn fetch_u16(&self, pc: u64) -> Option<u16> {
        match self {
            Self::Ram { block, base } => {
                let off = pc.checked_sub(*base)?;
                block.read_u16_le(off)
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
            Self::Ram { block, base } => {
                let off = pc.checked_sub(*base)?;
                block.read_u32_le(off)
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
