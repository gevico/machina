use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::RwLock;

use machina_core::address::GPA;

use crate::flat_view::{FlatRangeKind, FlatView};
use crate::region::MemoryRegion;

/// Top-level address space built from a `MemoryRegion` tree.
///
/// Holds the root region and a cached `FlatView` for fast
/// dispatch.  Call `update_flat_view` after modifying the
/// tree to rebuild the cache.
pub struct AddressSpace {
    root: MemoryRegion,
    flat_view: RwLock<FlatView>,
}

impl AddressSpace {
    pub fn new(root: MemoryRegion) -> Self {
        let flat_view = FlatView::from_region(&root);
        Self {
            root,
            flat_view: RwLock::new(flat_view),
        }
    }

    /// Rebuild the flat view after the region tree changes.
    pub fn update_flat_view(&mut self) {
        let fv = FlatView::from_region(&self.root);
        *self.flat_view.write().unwrap() = fv;
    }

    /// Mutable access to the root region (e.g. to add/remove
    /// subregions).  Caller must call `update_flat_view`
    /// afterwards.
    pub fn root_mut(&mut self) -> &mut MemoryRegion {
        &mut self.root
    }

    /// Remove one direct child region from the root memory
    /// container and rebuild the flat view if successful.
    pub fn remove_subregion(
        &mut self,
        offset: GPA,
        name: &str,
    ) -> Option<MemoryRegion> {
        let removed = self.root.remove_subregion(offset, name);
        if removed.is_some() {
            self.update_flat_view();
        }
        removed
    }

    /// Atomically load 1/2/4/8 bytes from `ptr` so concurrent vCPU threads
    /// sharing guest RAM/SRAM do not incur Rust non-atomic data races.
    ///
    /// # Safety
    /// `ptr` must point to `size` readable bytes of backing RAM/ROM memory.
    unsafe fn atomic_read_bytes(ptr: *const u8, size: u32) -> u64 {
        let addr = ptr as usize;
        match size {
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
                for (i, slot) in buf.iter_mut().take(size as usize).enumerate()
                {
                    *slot = unsafe {
                        (&*ptr.add(i).cast::<AtomicU8>())
                            .load(Ordering::Relaxed)
                    };
                }
                u64::from_le_bytes(buf)
            }
        }
    }

    /// Atomically store 1/2/4/8 bytes to `ptr` so concurrent vCPU threads
    /// sharing guest RAM/SRAM do not incur Rust non-atomic data races.
    ///
    /// # Safety
    /// `ptr` must point to `size` writable bytes of backing RAM memory.
    unsafe fn atomic_write_bytes(ptr: *mut u8, size: u32, val: u64) {
        let addr = ptr as usize;
        match size {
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
                for (i, &b) in bytes.iter().take(size as usize).enumerate() {
                    unsafe {
                        (&*ptr.add(i).cast::<AtomicU8>())
                            .store(b, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    // ----- sized read / write -----

    /// Read 1/2/4/8 bytes from guest physical address `addr`.
    /// Returns the value zero-extended to `u64`.
    pub fn read(&self, addr: GPA, size: u32) -> u64 {
        debug_assert!(
            matches!(size, 1 | 2 | 4 | 8),
            "unsupported read size {size}"
        );
        let fv = self.flat_view.read().unwrap();
        let fr = match fv.lookup(addr) {
            Some(fr) => fr,
            None => return 0, // Unmapped read returns 0.
        };

        let range_off = addr.0 - fr.addr.0;
        let region_off = fr.offset_in_region + range_off;

        match &fr.kind {
            FlatRangeKind::Ram { block } | FlatRangeKind::Rom { block } => {
                if range_off
                    .checked_add(u64::from(size))
                    .is_none_or(|end| end > fr.size)
                {
                    return 0;
                }
                // SAFETY: range_off + size <= fr.size lies within the
                // mmap'd backing block; atomic access avoids Rust data
                // races across concurrent vCPU threads.
                let src = unsafe { block.as_ptr().add(region_off as usize) };
                unsafe { Self::atomic_read_bytes(src, size) }
            }
            FlatRangeKind::Io { ops } => {
                let val = ops.read(region_off, size);
                machina_util::trace::trace_mmio(addr.0, size, val, false);
                val
            }
        }
    }

    /// Write 1/2/4/8 bytes to guest physical address `addr`.
    /// Writes to ROM regions are silently dropped.
    pub fn write(&self, addr: GPA, size: u32, val: u64) {
        debug_assert!(
            matches!(size, 1 | 2 | 4 | 8),
            "unsupported write size {size}"
        );
        let fv = self.flat_view.read().unwrap();
        let fr = match fv.lookup(addr) {
            Some(fr) => fr,
            None => return, // Silently drop unmapped writes.
        };

        let range_off = addr.0 - fr.addr.0;
        let region_off = fr.offset_in_region + range_off;

        match &fr.kind {
            FlatRangeKind::Ram { block } => {
                if range_off
                    .checked_add(u64::from(size))
                    .is_none_or(|end| end > fr.size)
                {
                    return;
                }
                // SAFETY: range_off + size <= fr.size lies within the
                // mmap'd backing block; atomic access avoids Rust data
                // races across concurrent vCPU threads.
                let dst = unsafe { block.as_ptr().add(region_off as usize) };
                unsafe { Self::atomic_write_bytes(dst, size, val) };
            }
            FlatRangeKind::Rom { .. } => {
                // Writes to ROM are silently dropped.
            }
            FlatRangeKind::Io { ops } => {
                machina_util::trace::trace_mmio(addr.0, size, val, true);
                ops.write(region_off, size, val);
            }
        }
    }

    /// Return the host window containing `[addr, addr + min_size)` if
    /// backed by RAM or ROM, as `(host_ptr, range_base_gpa, range_size)`.
    pub fn host_window(
        &self,
        addr: GPA,
        min_size: u64,
    ) -> Option<(*const u8, u64, u64)> {
        let fv = self.flat_view.read().unwrap();
        let fr = fv.lookup(addr)?;
        let end = addr.0.checked_add(min_size)?;
        if end > fr.addr.0 + fr.size {
            return None;
        }
        match &fr.kind {
            FlatRangeKind::Ram { block } | FlatRangeKind::Rom { block } => {
                // SAFETY: `offset_in_region` lies within `block`.
                let ptr =
                    unsafe { block.as_ptr().add(fr.offset_in_region as usize) };
                Some((ptr, fr.addr.0, fr.size))
            }
            FlatRangeKind::Io { .. } => None,
        }
    }

    /// Return the host window of the largest RAM range as
    /// `(host pointer, guest base, size)`.
    ///
    /// The pointer stays valid for as long as the region tree holds the
    /// backing block. Returns `None` when no RAM is mapped.
    pub fn largest_ram(&self) -> Option<(*mut u8, GPA, u64)> {
        let fv = self.flat_view.read().unwrap();
        fv.ranges
            .iter()
            .filter_map(|fr| match &fr.kind {
                FlatRangeKind::Ram { block } => {
                    // SAFETY: offset_in_region lies within the block.
                    let ptr = unsafe {
                        block.as_ptr().add(fr.offset_in_region as usize)
                    };
                    Some((ptr, fr.addr, fr.size))
                }
                _ => None,
            })
            .max_by_key(|(_, _, size)| *size)
    }

    /// Return whether `[addr, addr + size)` lies completely within a writable
    /// RAM region (rejecting ROM, MMIO, and unmapped addresses).
    pub fn is_writable_ram(&self, addr: GPA, size: u64) -> bool {
        let Some(end) = addr.0.checked_add(size) else {
            return false;
        };
        let fv = self.flat_view.read().unwrap();
        let Some(fr) = fv.lookup(addr) else {
            return false;
        };
        matches!(fr.kind, FlatRangeKind::Ram { .. })
            && end <= fr.addr.0.saturating_add(fr.size)
    }

    /// Return whether the full byte range `[addr, addr + size)`
    /// is mapped by some region.
    pub fn is_mapped(&self, addr: GPA, size: u32) -> bool {
        debug_assert!(
            matches!(size, 1 | 2 | 4 | 8),
            "unsupported access size {size}"
        );
        let fv = self.flat_view.read().unwrap();
        let Some(fr) = fv.lookup(addr) else {
            return false;
        };
        addr.0
            .checked_add(size as u64)
            .is_some_and(|end| end <= fr.addr.0 + fr.size)
    }

    /// Write raw bytes into guest RAM or ROM starting at `addr`,
    /// bypassing ROM write protection.
    ///
    /// Used by boot protocols to populate boot ROMs (reset vectors,
    /// `fw_dynamic_info`, halt stubs). Returns `false` without writing
    /// if any byte in `[addr, addr + data.len())` is unmapped or backed
    /// by MMIO.
    pub fn write_rom(&self, addr: GPA, data: &[u8]) -> bool {
        if data.is_empty() {
            return true;
        }
        let fv = self.flat_view.read().unwrap();
        // Pass 1: verify every byte lies in a RAM or ROM flat range.
        let mut cur = addr.0;
        let mut remaining = data.len() as u64;
        while remaining > 0 {
            let Some(fr) = fv.lookup(GPA::new(cur)) else {
                return false;
            };
            if !matches!(
                fr.kind,
                FlatRangeKind::Ram { .. } | FlatRangeKind::Rom { .. }
            ) {
                return false;
            }
            let avail = (fr.addr.0 + fr.size) - cur;
            let step = remaining.min(avail);
            cur = match cur.checked_add(step) {
                Some(next) => next,
                None => return false,
            };
            remaining -= step;
        }

        // Pass 2: copy bytes into the validated RAM/ROM blocks.
        let mut cur = addr.0;
        let mut offset = 0usize;
        while offset < data.len() {
            let fr = fv.lookup(GPA::new(cur)).expect("validated range");
            let region_off = fr.offset_in_region + (cur - fr.addr.0);
            let avail = ((fr.addr.0 + fr.size) - cur) as usize;
            let step = (data.len() - offset).min(avail);
            let block = match &fr.kind {
                FlatRangeKind::Ram { block } | FlatRangeKind::Rom { block } => {
                    block
                }
                FlatRangeKind::Io { .. } => unreachable!("validated RAM/ROM"),
            };
            // SAFETY: Pass 1 verified [cur, cur + step) lies within `fr`,
            // so `region_off + step` is within the mmap'd `block`.
            unsafe {
                let dst = block.as_ptr().add(region_off as usize);
                std::ptr::copy_nonoverlapping(
                    data.as_ptr().add(offset),
                    dst,
                    step,
                );
            }
            cur += step as u64;
            offset += step;
        }
        true
    }

    /// Return a standalone `Arc<AddressSpace>` containing only the RAM and ROM
    /// windows of this address space (no MMIO regions), sharing the exact same
    /// backing `RamBlock` allocations.
    ///
    /// Because MMIO regions are excluded, DMA devices can hold the returned
    /// `Arc<AddressSpace>` without creating reference cycles back into device
    /// models.
    pub fn dma_memory_space(&self) -> std::sync::Arc<AddressSpace> {
        let mut root = MemoryRegion::container("dma", u64::MAX);
        let fv = self.flat_view.read().unwrap();
        for (idx, fr) in fv.ranges.iter().enumerate() {
            let region = match &fr.kind {
                FlatRangeKind::Ram { block } => {
                    let base = MemoryRegion::ram_from_block(
                        &format!("dma.ram{idx}"),
                        std::sync::Arc::clone(block),
                    );
                    if fr.offset_in_region == 0 && fr.size == block.size() {
                        base
                    } else {
                        MemoryRegion::alias(
                            &format!("dma.ram{idx}.slice"),
                            base,
                            fr.offset_in_region,
                            fr.size,
                        )
                    }
                }
                FlatRangeKind::Rom { block } => {
                    let base = MemoryRegion::rom_from_block(
                        &format!("dma.rom{idx}"),
                        std::sync::Arc::clone(block),
                    );
                    if fr.offset_in_region == 0 && fr.size == block.size() {
                        base
                    } else {
                        MemoryRegion::alias(
                            &format!("dma.rom{idx}.slice"),
                            base,
                            fr.offset_in_region,
                            fr.size,
                        )
                    }
                }
                FlatRangeKind::Io { .. } => continue,
            };
            root.add_subregion(region, fr.addr);
        }
        std::sync::Arc::new(AddressSpace::new(root))
    }

    /// Read a contiguous byte slice from RAM or ROM ranges starting at `addr`
    /// using atomic byte loads so concurrent vCPUs do not trigger Rust data
    /// races. Returns `false` if any byte lies outside RAM/ROM.
    pub fn read_bytes(&self, addr: GPA, dst: &mut [u8]) -> bool {
        if dst.is_empty() {
            return true;
        }
        let fv = self.flat_view.read().unwrap();
        let mut cur = addr.0;
        let mut remaining = dst.len() as u64;
        while remaining > 0 {
            let Some(fr) = fv.lookup(GPA::new(cur)) else {
                return false;
            };
            if !matches!(
                fr.kind,
                FlatRangeKind::Ram { .. } | FlatRangeKind::Rom { .. }
            ) {
                return false;
            }
            let avail = (fr.addr.0 + fr.size) - cur;
            let step = remaining.min(avail);
            let Some(next) = cur.checked_add(step) else {
                return false;
            };
            cur = next;
            remaining -= step;
        }

        let mut cur = addr.0;
        let mut offset = 0usize;
        while offset < dst.len() {
            let fr = fv.lookup(GPA::new(cur)).expect("validated range");
            let region_off = fr.offset_in_region + (cur - fr.addr.0);
            let avail = ((fr.addr.0 + fr.size) - cur) as usize;
            let step = (dst.len() - offset).min(avail);
            let block = match &fr.kind {
                FlatRangeKind::Ram { block } | FlatRangeKind::Rom { block } => {
                    block
                }
                FlatRangeKind::Io { .. } => unreachable!("validated RAM/ROM"),
            };
            if region_off
                .checked_add(step as u64)
                .is_none_or(|end| end > block.size())
            {
                return false;
            }
            // SAFETY: Both flat-range bounds and `block.size()` were verified
            // above, so `[region_off, region_off + step)` lies within `block`.
            unsafe {
                let src_ptr = block.as_ptr().add(region_off as usize);
                for (i, slot) in
                    dst[offset..offset + step].iter_mut().enumerate()
                {
                    *slot = (&*src_ptr.add(i).cast::<AtomicU8>())
                        .load(Ordering::Relaxed);
                }
            }
            cur += step as u64;
            offset += step;
        }
        true
    }

    /// Write a contiguous byte slice into writable RAM ranges starting at
    /// `addr` using atomic byte stores. Returns `false` without writing if any
    /// byte lies outside writable RAM.
    pub fn write_bytes(&self, addr: GPA, src: &[u8]) -> bool {
        if src.is_empty() {
            return true;
        }
        let fv = self.flat_view.read().unwrap();
        let mut cur = addr.0;
        let mut remaining = src.len() as u64;
        while remaining > 0 {
            let Some(fr) = fv.lookup(GPA::new(cur)) else {
                return false;
            };
            if !matches!(fr.kind, FlatRangeKind::Ram { .. }) {
                return false;
            }
            let avail = (fr.addr.0 + fr.size) - cur;
            let step = remaining.min(avail);
            let Some(next) = cur.checked_add(step) else {
                return false;
            };
            cur = next;
            remaining -= step;
        }

        let mut cur = addr.0;
        let mut offset = 0usize;
        while offset < src.len() {
            let fr = fv.lookup(GPA::new(cur)).expect("validated range");
            let region_off = fr.offset_in_region + (cur - fr.addr.0);
            let avail = ((fr.addr.0 + fr.size) - cur) as usize;
            let step = (src.len() - offset).min(avail);
            let FlatRangeKind::Ram { block } = &fr.kind else {
                unreachable!("validated RAM");
            };
            if region_off
                .checked_add(step as u64)
                .is_none_or(|end| end > block.size())
            {
                return false;
            }
            // SAFETY: Both flat-range bounds and `block.size()` were verified
            // above, so `[region_off, region_off + step)` lies within `block`.
            unsafe {
                let dst_ptr = block.as_ptr().add(region_off as usize);
                for (i, &byte) in src[offset..offset + step].iter().enumerate()
                {
                    (&*dst_ptr.add(i).cast::<AtomicU8>())
                        .store(byte, Ordering::Relaxed);
                }
            }
            cur += step as u64;
            offset += step;
        }
        true
    }

    /// Return the safe RAM or ROM backing window containing
    /// `[addr, addr + min_size)` as
    /// `(block, block_offset_of_range, range_base_gpa, range_size)`.
    pub fn code_window(
        &self,
        addr: GPA,
        min_size: u64,
    ) -> Option<(std::sync::Arc<crate::ram::RamBlock>, u64, u64, u64)> {
        let fv = self.flat_view.read().unwrap();
        let fr = fv.lookup(addr)?;
        let end = addr.0.checked_add(min_size)?;
        if end > fr.addr.0 + fr.size {
            return None;
        }
        match &fr.kind {
            FlatRangeKind::Ram { block } | FlatRangeKind::Rom { block } => {
                Some((
                    std::sync::Arc::clone(block),
                    fr.offset_in_region,
                    fr.addr.0,
                    fr.size,
                ))
            }
            FlatRangeKind::Io { .. } => None,
        }
    }

    /// Atomically zero `len` bytes in writable RAM starting at `addr`.
    /// Returns `false` without writing if any byte lies outside writable RAM.
    pub fn zero_bytes(&self, addr: GPA, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let zeros = vec![0u8; len.min(4096)];
        let mut cur = addr.0;
        let mut remaining = len;
        while remaining > 0 {
            let step = remaining.min(zeros.len());
            if !self.write_bytes(GPA::new(cur), &zeros[..step]) {
                return false;
            }
            cur = match cur.checked_add(step as u64) {
                Some(n) => n,
                None => return false,
            };
            remaining -= step;
        }
        true
    }

    /// Look up the backing `RamBlock` and byte offset covering `[addr, addr + len)`
    /// in any RAM or ROM flat range.
    pub fn find_ram_block(
        &self,
        addr: GPA,
        len: u64,
    ) -> Option<(std::sync::Arc<crate::ram::RamBlock>, u64, bool)> {
        let fv = self.flat_view.read().unwrap();
        let fr = fv.lookup(addr)?;
        let range_off = addr.0.checked_sub(fr.addr.0)?;
        if range_off.checked_add(len)? > fr.size {
            return None;
        }
        let off = fr.offset_in_region.checked_add(range_off)?;
        match &fr.kind {
            FlatRangeKind::Ram { block } => (off.checked_add(len)?
                <= block.size())
            .then(|| (std::sync::Arc::clone(block), off, true)),
            FlatRangeKind::Rom { block } => (off.checked_add(len)?
                <= block.size())
            .then(|| (std::sync::Arc::clone(block), off, false)),
            FlatRangeKind::Io { .. } => None,
        }
    }

    // ----- convenience accessors -----

    pub fn read_u32(&self, addr: GPA) -> u32 {
        self.read(addr, 4) as u32
    }

    pub fn write_u32(&self, addr: GPA, val: u32) {
        self.write(addr, 4, val as u64);
    }
}
