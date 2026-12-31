use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use memmap2::{MmapMut, MmapRaw};

/// Anonymous memory allocation backed by the OS.
///
/// On Unix uses `mmap(MAP_PRIVATE | MAP_ANONYMOUS)`.
/// On Windows uses `VirtualAlloc`.
/// Both paths are handled transparently by `memmap2`.
///
/// Stores [`MmapRaw`] rather than `MmapMut` so every shared guest-RAM pointer
/// originates from a raw mutable mapping pointer (`MmapRaw::as_mut_ptr`)
/// without creating `&[u8]` slices over concurrently mutated memory.
///
/// Every access operates exclusively on 8-byte aligned [`AtomicU64`] words
/// (backed by a length rounded up to a multiple of 8 bytes), providing both
/// single-copy atomicity for aligned 1/2/4/8-byte accesses and freedom from
/// mixed-width atomic data races across concurrent vCPUs and DMA.
static NEXT_RAM_BLOCK_VERSION: AtomicU64 = AtomicU64::new(1);

pub struct RamBlock {
    version: AtomicU64,
    mmap: MmapRaw,
    logical_size: usize,
}

#[inline]
fn width_mask(len: usize) -> u64 {
    if len == 8 {
        u64::MAX
    } else {
        (1u64 << (len * 8)) - 1
    }
}

impl RamBlock {
    pub fn new(size: u64) -> Self {
        let logical_size = usize::try_from(size)
            .unwrap_or_else(|_| panic!("RAM size {size} exceeds usize"));
        let alloc_len = logical_size.max(8).next_multiple_of(8);
        let anon = MmapMut::map_anon(alloc_len).unwrap_or_else(|e| {
            panic!("failed to allocate {size} bytes of RAM: {e}")
        });
        Self {
            version: AtomicU64::new(
                NEXT_RAM_BLOCK_VERSION.fetch_add(1, Ordering::Relaxed),
            ),
            mmap: MmapRaw::from(anon),
            logical_size,
        }
    }

    /// Non-zero version identifier for this guest RAM allocation.
    ///
    /// Shared SMP harts initialized with the same `Arc<RamBlock>` observe the
    /// same version; rebinding an existing CPU to a `RamBlock` via `set_ram`
    /// bumps this version so offline edits cannot match pre-detach TBs.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Assign a fresh globally unique version to this RAM block.
    pub fn bump_version(&self) {
        self.version.store(
            NEXT_RAM_BLOCK_VERSION.fetch_add(1, Ordering::Relaxed),
            Ordering::Release,
        );
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.mmap.as_mut_ptr()
    }

    #[must_use]
    pub fn host_addr(&self) -> usize {
        self.mmap.as_mut_ptr() as usize
    }

    pub fn size(&self) -> u64 {
        self.logical_size as u64
    }

    #[inline]
    fn check_range(&self, offset: u64, len: usize) -> Option<usize> {
        let off = usize::try_from(offset).ok()?;
        let end = off.checked_add(len)?;
        (end <= self.logical_size).then_some(off)
    }

    #[inline]
    fn load_word(&self, word_off: usize, order: Ordering) -> u64 {
        debug_assert!(word_off.is_multiple_of(8));
        debug_assert!(word_off + 8 <= self.mmap.len());
        // SAFETY: `self.mmap` is OS-page-aligned (hence 8-byte aligned) and
        // its length is rounded up to a multiple of 8 bytes; every word is
        // accessed solely via `AtomicU64`.
        unsafe {
            let ptr = self.mmap.as_mut_ptr().add(word_off).cast::<AtomicU64>();
            (*ptr).load(order)
        }
    }

    #[inline]
    fn store_word(&self, word_off: usize, val: u64, order: Ordering) {
        debug_assert!(word_off.is_multiple_of(8));
        debug_assert!(word_off + 8 <= self.mmap.len());
        // SAFETY: `self.mmap` is 8-byte aligned and word-sized.
        unsafe {
            let ptr = self.mmap.as_mut_ptr().add(word_off).cast::<AtomicU64>();
            (*ptr).store(val, order);
        }
    }

    #[inline]
    fn update_word(&self, word_off: usize, mask: u64, bits: u64) {
        debug_assert!(word_off.is_multiple_of(8));
        debug_assert!(word_off + 8 <= self.mmap.len());
        // SAFETY: `self.mmap` is 8-byte aligned and word-sized.
        let atom = unsafe {
            &*self.mmap.as_mut_ptr().add(word_off).cast::<AtomicU64>()
        };
        let mut cur = atom.load(Ordering::Acquire);
        loop {
            let next = (cur & !mask) | (bits & mask);
            match atom.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Atomically load 1, 2, 4, or 8 little-endian bytes at `offset` using
    /// uniform 8-byte aligned `AtomicU64` words. Aligned 1/2/4/8-byte loads
    /// are single-copy atomic and free of mixed-width races.
    #[inline]
    #[must_use]
    pub fn read_atomic(&self, offset: u64, size: u32) -> Option<u64> {
        let len = usize::try_from(size).ok()?;
        if !matches!(len, 1 | 2 | 4 | 8) {
            return None;
        }
        let off = self.check_range(offset, len)?;
        let word_off = off & !7;
        let shift = (off & 7) * 8;
        if (off & 7) + len <= 8 {
            let word = self.load_word(word_off, Ordering::Acquire);
            return Some((word >> shift) & width_mask(len));
        }
        let lo_bytes = 8 - (off & 7);
        let hi_bytes = len - lo_bytes;
        let w0 = self.load_word(word_off, Ordering::Acquire);
        let w1 = self.load_word(word_off + 8, Ordering::Acquire);
        let lo = (w0 >> shift) & width_mask(lo_bytes);
        let hi = w1 & width_mask(hi_bytes);
        Some(lo | (hi << (lo_bytes * 8)))
    }

    /// Atomically store 1, 2, 4, or 8 little-endian bytes at `offset` using
    /// uniform 8-byte aligned `AtomicU64` words. Aligned 8-byte stores use a
    /// single `AtomicU64::store`; sub-word stores use a CAS update.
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
        let word_off = off & !7;
        let byte_in_word = off & 7;
        if len == 8 && byte_in_word == 0 {
            self.store_word(word_off, val, Ordering::Release);
            return true;
        }
        if byte_in_word + len <= 8 {
            let shift = byte_in_word * 8;
            let mask = width_mask(len) << shift;
            self.update_word(word_off, mask, val << shift);
            return true;
        }
        let lo_bytes = 8 - byte_in_word;
        let hi_bytes = len - lo_bytes;
        let lo_shift = byte_in_word * 8;
        let lo_mask = width_mask(lo_bytes) << lo_shift;
        self.update_word(word_off, lo_mask, val << lo_shift);
        let hi_mask = width_mask(hi_bytes);
        self.update_word(word_off + 8, hi_mask, val >> (lo_bytes * 8));
        true
    }

    /// Atomically copy `dst.len()` bytes starting at `offset`.
    #[inline]
    pub fn read_bytes(&self, offset: u64, dst: &mut [u8]) -> bool {
        let Some(off) = self.check_range(offset, dst.len()) else {
            return false;
        };
        let mut pos = 0usize;
        while pos < dst.len() {
            let cur = off + pos;
            let word_off = cur & !7;
            let byte_in_word = cur & 7;
            let chunk = (8 - byte_in_word).min(dst.len() - pos);
            let word =
                self.load_word(word_off, Ordering::Acquire).to_le_bytes();
            dst[pos..pos + chunk]
                .copy_from_slice(&word[byte_in_word..byte_in_word + chunk]);
            pos += chunk;
        }
        true
    }

    /// Atomically copy `src.len()` bytes into RAM starting at `offset`.
    #[inline]
    pub fn write_bytes(&self, offset: u64, src: &[u8]) -> bool {
        let Some(off) = self.check_range(offset, src.len()) else {
            return false;
        };
        let mut pos = 0usize;
        while pos < src.len() {
            let cur = off + pos;
            let word_off = cur & !7;
            let byte_in_word = cur & 7;
            let chunk = (8 - byte_in_word).min(src.len() - pos);
            if chunk == 8 {
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&src[pos..pos + 8]);
                self.store_word(
                    word_off,
                    u64::from_le_bytes(raw),
                    Ordering::Relaxed,
                );
            } else {
                let mut bits = 0u64;
                for i in 0..chunk {
                    bits |= u64::from(src[pos + i]) << ((byte_in_word + i) * 8);
                }
                let mask = width_mask(chunk) << (byte_in_word * 8);
                self.update_word(word_off, mask, bits);
            }
            pos += chunk;
        }
        std::sync::atomic::fence(Ordering::Release);
        true
    }

    /// Atomically zero `len` bytes starting at `offset`.
    #[inline]
    pub fn zero_range(&self, offset: u64, len: usize) -> bool {
        let Some(off) = self.check_range(offset, len) else {
            return false;
        };
        let mut pos = 0usize;
        while pos < len {
            let cur = off + pos;
            let word_off = cur & !7;
            let byte_in_word = cur & 7;
            let chunk = (8 - byte_in_word).min(len - pos);
            if chunk == 8 {
                self.store_word(word_off, 0, Ordering::Release);
            } else {
                let mask = width_mask(chunk) << (byte_in_word * 8);
                self.update_word(word_off, mask, 0);
            }
            pos += chunk;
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

/// Safe guest-code memory view backed by an owned [`Arc<RamBlock>`].
///
/// Maps guest addresses `[base, base + len)` onto
/// `block[block_offset .. block_offset + len]` using bounds-checked atomic
/// loads without exposing any raw-pointer constructors.
#[derive(Clone)]
pub struct GuestCodeView {
    block: Arc<RamBlock>,
    block_offset: u64,
    base: u64,
    len: u64,
}

impl GuestCodeView {
    #[must_use]
    pub fn from_ram(block: Arc<RamBlock>, base: u64) -> Self {
        let len = block.size();
        Self {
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
        Self {
            block,
            block_offset,
            base,
            len: clamped_len,
        }
    }

    /// Construct a safe view from an owned byte buffer mapped at `base`.
    #[must_use]
    pub fn from_bytes(base: u64, bytes: &[u8]) -> Self {
        let len = bytes.len() as u64;
        let block = Arc::new(RamBlock::new(bytes.len().max(1) as u64));
        let _ = block.write_bytes(0, bytes);
        Self {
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
        let rel = pc.checked_sub(self.base)?;
        if rel.checked_add(2)? > self.len {
            return None;
        }
        self.block.read_u16_le(self.block_offset.checked_add(rel)?)
    }

    /// Fetch a little-endian 32-bit instruction word at guest address `pc`.
    #[inline]
    #[must_use]
    pub fn fetch_u32(&self, pc: u64) -> Option<u32> {
        let rel = pc.checked_sub(self.base)?;
        if rel.checked_add(4)? > self.len {
            return None;
        }
        self.block.read_u32_le(self.block_offset.checked_add(rel)?)
    }
}

// SAFETY: The anonymous `MmapRaw` mapping is exclusively owned by this
// `RamBlock` and every concurrent access goes through uniform `AtomicU8`
// operations.
unsafe impl Send for RamBlock {}
unsafe impl Sync for RamBlock {}
