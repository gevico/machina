use std::sync::{Arc, RwLock};

use machina_core::address::GPA;

use crate::fault_inject::FaultInjector;
use crate::flat_view::{FlatRangeKind, FlatView};
use crate::region::MemoryRegion;

/// Observer notified after RAM/ROM writes (`(guest_phys_addr, byte_len)`).
pub type WriteObserver = Arc<dyn Fn(u64, usize) + Send + Sync>;

/// Top-level address space built from a `MemoryRegion` tree.
///
/// Holds the root region and a cached `FlatView` for fast
/// dispatch.  Call `update_flat_view` after modifying the
/// tree to rebuild the cache.
// COUPLED: scripts/gdb/helper/constants.py, scripts/gdb/helper/runtime.py
pub struct AddressSpace {
    root: MemoryRegion,
    flat_view: RwLock<FlatView>,
    write_observer: Arc<RwLock<Option<WriteObserver>>>,
    fault_injector: Arc<FaultInjector>,
}

impl AddressSpace {
    pub fn new(root: MemoryRegion) -> Self {
        let flat_view = FlatView::from_region(&root);
        Self {
            root,
            flat_view: RwLock::new(flat_view),
            write_observer: Arc::new(RwLock::new(None)),
            fault_injector: Arc::new(FaultInjector::new()),
        }
    }

    /// Return the shared MMIO fault injector attached to this address space.
    pub fn fault_injector(&self) -> Arc<FaultInjector> {
        Arc::clone(&self.fault_injector)
    }

    /// Install a callback invoked after RAM/ROM writes through this address
    /// space (and any DMA address space derived via [`Self::dma_memory_space`]).
    pub fn set_write_observer(&self, observer: WriteObserver) {
        *self.write_observer.write().unwrap() = Some(observer);
    }

    /// Remove any active write observer.
    pub fn clear_write_observer(&self) {
        *self.write_observer.write().unwrap() = None;
    }

    #[inline]
    fn notify_write(&self, gpa: u64, len: usize) {
        if len == 0 {
            return;
        }
        let obs = self.write_observer.read().unwrap().clone();
        if let Some(cb) = obs {
            cb(gpa, len);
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
                block.read_atomic(region_off, size).unwrap_or(0)
            }
            FlatRangeKind::Io { ops } => {
                let mut val = ops.read(region_off, size);
                if self.fault_injector.is_active() {
                    val = self
                        .fault_injector
                        .apply_read(&fr.name, region_off, val);
                }
                machina_util::trace::trace_mmio(addr.0, size, val, false);
                machina_util::trace::trace_device_mmio(
                    &fr.name, addr.0, region_off, size, val, false,
                );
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
        let wrote_ram = {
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
                    block.write_atomic(region_off, size, val)
                }
                FlatRangeKind::Rom { .. } => {
                    // Writes to ROM are silently dropped.
                    false
                }
                FlatRangeKind::Io { ops } => {
                    let effective = if self.fault_injector.is_active() {
                        self.fault_injector
                            .apply_write(&fr.name, region_off, val)
                    } else {
                        Some(val)
                    };
                    if let Some(effective_val) = effective {
                        machina_util::trace::trace_mmio(
                            addr.0,
                            size,
                            effective_val,
                            true,
                        );
                        machina_util::trace::trace_device_mmio(
                            &fr.name,
                            addr.0,
                            region_off,
                            size,
                            effective_val,
                            true,
                        );
                        ops.write(region_off, size, effective_val);
                    } else {
                        machina_util::trace::trace_device_mmio(
                            &fr.name, addr.0, region_off, size, val, true,
                        );
                        machina_util::trace::trace_reg_diag(
                            &fr.name,
                            region_off,
                            size,
                            val,
                            true,
                            "fault_drop_write",
                        );
                    }
                    false
                }
            }
        };
        if wrote_ram {
            self.notify_write(addr.0, size as usize);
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

    /// Return whether `[addr, addr + size)` hits a non-RAM mapped region
    /// (MMIO or ROM) rather than plain RAM.
    pub fn is_non_ram_mapped(&self, addr: GPA, size: u32) -> bool {
        debug_assert!(
            matches!(size, 1 | 2 | 4 | 8),
            "unsupported access size {size}"
        );
        let fv = self.flat_view.read().unwrap();
        let Some(fr) = fv.lookup(addr) else {
            return false;
        };
        !matches!(fr.kind, FlatRangeKind::Ram { .. })
            && addr
                .0
                .checked_add(size as u64)
                .is_some_and(|end| end <= fr.addr.0 + fr.size)
    }

    /// Return whether any flat range overlapping `[addr, addr + size)` is a
    /// non-RAM region (MMIO or ROM). Used before installing a whole-page fast
    /// TLB RAM mapping so mixed RAM/MMIO pages always trap to slow helpers.
    pub fn has_non_ram_in_range(&self, addr: GPA, size: u64) -> bool {
        let Some(end) = addr.0.checked_add(size) else {
            return true;
        };
        if size == 0 {
            return false;
        }
        let fv = self.flat_view.read().unwrap();
        fv.ranges.iter().any(|fr| {
            let fr_start = fr.addr.0;
            let fr_end = fr_start.saturating_add(fr.size);
            fr_start < end
                && fr_end > addr.0
                && !matches!(fr.kind, FlatRangeKind::Ram { .. })
        })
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
            if !block.write_bytes(region_off, &data[offset..offset + step]) {
                return false;
            }
            cur += step as u64;
            offset += step;
        }
        drop(fv);
        self.notify_write(addr.0, data.len());
        true
    }

    /// Return a standalone `Arc<AddressSpace>` containing only the RAM and ROM
    /// windows of this address space (no MMIO regions), sharing the exact same
    /// backing `RamBlock` allocations and write observer slot.
    ///
    /// Because MMIO regions are excluded, DMA devices can hold the returned
    /// `Arc<AddressSpace>` without creating reference cycles back into device
    /// models.
    pub fn dma_memory_space(&self) -> Arc<AddressSpace> {
        let mut root = MemoryRegion::container("dma", u64::MAX);
        let fv = self.flat_view.read().unwrap();
        for (idx, fr) in fv.ranges.iter().enumerate() {
            let region = match &fr.kind {
                FlatRangeKind::Ram { block } => {
                    let base = MemoryRegion::ram_from_block(
                        &format!("dma.ram{idx}"),
                        Arc::clone(block),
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
                        Arc::clone(block),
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
        let dma_fv = FlatView::from_region(&root);
        Arc::new(AddressSpace {
            root,
            flat_view: RwLock::new(dma_fv),
            write_observer: Arc::clone(&self.write_observer),
            fault_injector: Arc::clone(&self.fault_injector),
        })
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
            if !block.read_bytes(region_off, &mut dst[offset..offset + step]) {
                return false;
            }
            cur += step as u64;
            offset += step;
        }
        true
    }

    /// Write a contiguous byte slice into writable RAM ranges starting at
    /// `addr` using uniform byte-atomic stores. Returns `false` without
    /// writing if any byte lies outside writable RAM.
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
            let FlatRangeKind::Ram { block } = &fr.kind else {
                return false;
            };
            let range_off = cur - fr.addr.0;
            let avail = fr.size - range_off;
            let step = remaining.min(avail);
            let region_off = fr.offset_in_region + range_off;
            if region_off
                .checked_add(step)
                .is_none_or(|end| end > block.size())
            {
                return false;
            }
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
            if !block.write_bytes(region_off, &src[offset..offset + step]) {
                return false;
            }
            cur += step as u64;
            offset += step;
        }
        drop(fv);
        self.notify_write(addr.0, src.len());
        true
    }

    /// Return the safe RAM or ROM backing window containing
    /// `[addr, addr + min_size)` as
    /// `(block, block_offset_of_range, range_base_gpa, range_size)`.
    pub fn code_window(
        &self,
        addr: GPA,
        min_size: u64,
    ) -> Option<(Arc<crate::ram::RamBlock>, u64, u64, u64)> {
        let fv = self.flat_view.read().unwrap();
        let fr = fv.lookup(addr)?;
        let end = addr.0.checked_add(min_size)?;
        if end > fr.addr.0 + fr.size {
            return None;
        }
        match &fr.kind {
            FlatRangeKind::Ram { block } | FlatRangeKind::Rom { block } => {
                Some((
                    Arc::clone(block),
                    fr.offset_in_region,
                    fr.addr.0,
                    fr.size,
                ))
            }
            FlatRangeKind::Io { .. } => None,
        }
    }

    /// Atomically zero `len` bytes in writable RAM starting at `addr`.
    /// Validates the full range under a single flat-view lock and returns
    /// `false` without modifying any byte if any part lies outside writable
    /// RAM.
    pub fn zero_bytes(&self, addr: GPA, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let fv = self.flat_view.read().unwrap();
        let mut cur = addr.0;
        let mut remaining = len as u64;
        while remaining > 0 {
            let Some(fr) = fv.lookup(GPA::new(cur)) else {
                return false;
            };
            let FlatRangeKind::Ram { block } = &fr.kind else {
                return false;
            };
            let range_off = cur - fr.addr.0;
            let avail = fr.size - range_off;
            let step = remaining.min(avail);
            let region_off = fr.offset_in_region + range_off;
            if region_off
                .checked_add(step)
                .is_none_or(|end| end > block.size())
            {
                return false;
            }
            let Some(next) = cur.checked_add(step) else {
                return false;
            };
            cur = next;
            remaining -= step;
        }

        let mut cur = addr.0;
        let mut remaining = len;
        while remaining > 0 {
            let fr = fv.lookup(GPA::new(cur)).expect("validated range");
            let region_off = fr.offset_in_region + (cur - fr.addr.0);
            let avail = ((fr.addr.0 + fr.size) - cur) as usize;
            let step = remaining.min(avail);
            let FlatRangeKind::Ram { block } = &fr.kind else {
                unreachable!("validated RAM");
            };
            if !block.zero_range(region_off, step) {
                return false;
            }
            cur += step as u64;
            remaining -= step;
        }
        drop(fv);
        self.notify_write(addr.0, len);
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
