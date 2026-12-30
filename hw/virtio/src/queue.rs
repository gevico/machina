// VirtIO split virtqueue: descriptor table, available
// ring, and used ring in guest physical memory.

use machina_core::address::GPA;
use machina_memory::address_space::AddressSpace;

/// Maximum queue size.
pub const MAX_QUEUE_SIZE: u32 = 256;

/// Descriptor flags.
pub const VRING_DESC_F_NEXT: u16 = 1;
pub const VRING_DESC_F_WRITE: u16 = 2;

/// A single vring descriptor (16 bytes in guest memory).
#[derive(Clone, Copy, Debug)]
pub struct Desc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

/// Per-queue state managed by the transport.
pub struct VirtQueue {
    pub ready: bool,
    pub num: u32,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    pub last_avail_idx: u16,
}

impl Default for VirtQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtQueue {
    pub fn new() -> Self {
        Self {
            ready: false,
            num: 0,
            desc_addr: 0,
            avail_addr: 0,
            used_addr: 0,
            last_avail_idx: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Read a descriptor from the descriptor table.
    fn read_desc(
        &self,
        idx: u16,
        ram: *const u8,
        ram_base: u64,
        ram_size: u64,
    ) -> Option<Desc> {
        let addr = self.desc_addr.checked_add((idx as u64) * 16)?;
        let off = addr.checked_sub(ram_base)?;
        if off.checked_add(16)? > ram_size {
            return None;
        }
        let p = unsafe { ram.add(off as usize) };
        Some(unsafe {
            Desc {
                addr: (p as *const u64).read_unaligned(),
                len: (p.add(8) as *const u32).read_unaligned(),
                flags: (p.add(12) as *const u16).read_unaligned(),
                next: (p.add(14) as *const u16).read_unaligned(),
            }
        })
    }

    /// Read the available ring index (avail.idx).
    ///
    /// # Safety
    /// Caller must ensure `ram` is valid for the range
    /// [`ram_base`, `ram_base + ram_size`).
    pub unsafe fn read_avail_idx(
        &self,
        ram: *const u8,
        ram_base: u64,
        ram_size: u64,
    ) -> u16 {
        let addr = match self.avail_addr.checked_add(2) {
            Some(a) => a,
            None => return self.last_avail_idx,
        };
        let off = match addr.checked_sub(ram_base) {
            Some(o) => o,
            None => return self.last_avail_idx,
        };
        if off + 2 > ram_size {
            return self.last_avail_idx;
        }
        unsafe { (ram.add(off as usize) as *const u16).read_unaligned() }
    }

    /// Translate a ring offset to a host-RAM offset, returning
    /// `None` if any of the additions or subtractions wrap or
    /// the resulting `[off, off + len)` window leaves
    /// `[0, ram_size)`. Used by every ring access path so a
    /// malicious or stale guest address can never reach the
    /// raw pointer arithmetic below.
    fn ring_off(
        base_addr: u64,
        offset: u64,
        len: u64,
        ram_base: u64,
        ram_size: u64,
    ) -> Option<u64> {
        let addr = base_addr.checked_add(offset)?;
        let off = addr.checked_sub(ram_base)?;
        let end = off.checked_add(len)?;
        if end > ram_size {
            return None;
        }
        Some(off)
    }

    /// Read an entry from the available ring.
    ///
    /// # Safety
    /// Caller must ensure `ram` is valid for the range
    /// [`ram_base`, `ram_base + ram_size`).
    pub unsafe fn read_avail_ring(
        &self,
        ring_idx: u16,
        ram: *const u8,
        ram_base: u64,
        ram_size: u64,
    ) -> u16 {
        if self.num == 0 {
            return 0;
        }
        let i = (ring_idx as u64) % (self.num as u64);
        // avail.ring[i] at avail_addr + 4 + i*2.
        let entry_offset = match i.checked_mul(2).and_then(|e| e.checked_add(4))
        {
            Some(o) => o,
            None => return 0,
        };
        let off = match Self::ring_off(
            self.avail_addr,
            entry_offset,
            2,
            ram_base,
            ram_size,
        ) {
            Some(o) => o,
            None => return 0,
        };
        unsafe { (ram.add(off as usize) as *const u16).read_unaligned() }
    }

    /// Read the used ring index (used.idx). Returns `None` if
    /// the configured `used_addr` is out of range.
    ///
    /// # Safety
    /// Caller must ensure `ram` is valid for the range
    /// [`ram_base`, `ram_base + ram_size`).
    pub unsafe fn read_used_idx(
        &self,
        ram: *const u8,
        ram_base: u64,
        ram_size: u64,
    ) -> Option<u16> {
        let off = Self::ring_off(self.used_addr, 2, 2, ram_base, ram_size)?;
        Some(unsafe { (ram.add(off as usize) as *const u16).read_unaligned() })
    }

    /// Write an entry to the used ring.
    ///
    /// # Safety
    /// Caller must ensure `ram` is valid for the range
    /// [`ram_base`, `ram_base + ram_size`).
    pub unsafe fn write_used(
        &self,
        used_idx: u16,
        desc_id: u32,
        len: u32,
        ram: *mut u8,
        ram_base: u64,
        ram_size: u64,
    ) {
        if self.num == 0 {
            return;
        }
        let i = (used_idx as u64) % (self.num as u64);
        // used.ring[i] at used_addr + 4 + i*8.
        let entry_offset = match i.checked_mul(8).and_then(|e| e.checked_add(4))
        {
            Some(o) => o,
            None => return,
        };
        let off = match Self::ring_off(
            self.used_addr,
            entry_offset,
            8,
            ram_base,
            ram_size,
        ) {
            Some(o) => o,
            None => return,
        };
        unsafe {
            let p = ram.add(off as usize);
            (p as *mut u32).write_unaligned(desc_id);
            (p.add(4) as *mut u32).write_unaligned(len);
        }
    }

    /// Write the used ring index (used.idx).
    ///
    /// # Safety
    /// Caller must ensure `ram` is valid for the range
    /// [`ram_base`, `ram_base + ram_size`).
    pub unsafe fn write_used_idx(
        &self,
        idx: u16,
        ram: *mut u8,
        ram_base: u64,
        ram_size: u64,
    ) {
        let off = match Self::ring_off(self.used_addr, 2, 2, ram_base, ram_size)
        {
            Some(o) => o,
            None => return,
        };
        unsafe {
            (ram.add(off as usize) as *mut u16).write_unaligned(idx);
        }
    }

    /// Walk a descriptor chain starting at `head`.
    /// Returns a Vec of descriptors. Bounded by queue
    /// size to prevent infinite loops.
    pub fn walk_chain(
        &self,
        head: u16,
        ram: *const u8,
        ram_base: u64,
        ram_size: u64,
    ) -> Vec<Desc> {
        let mut chain = Vec::new();
        let mut idx = head;
        let limit = self.num as usize;
        for _ in 0..limit {
            let desc = match self.read_desc(idx, ram, ram_base, ram_size) {
                Some(d) => d,
                None => break,
            };
            chain.push(desc);
            if desc.flags & VRING_DESC_F_NEXT == 0 {
                break;
            }
            idx = desc.next;
        }
        chain
    }

    // -- Multi-range AddressSpace helpers (safe, atomic) --

    fn read_desc_space(&self, idx: u16, space: &AddressSpace) -> Option<Desc> {
        if u32::from(idx) >= self.num {
            return None;
        }
        let addr = self.desc_addr.checked_add(u64::from(idx) * 16)?;
        let mut raw = [0u8; 16];
        if !space.read_bytes(GPA::new(addr), &mut raw) {
            return None;
        }
        Some(Desc {
            addr: u64::from_le_bytes(raw[0..8].try_into().unwrap()),
            len: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            flags: u16::from_le_bytes(raw[12..14].try_into().unwrap()),
            next: u16::from_le_bytes(raw[14..16].try_into().unwrap()),
        })
    }

    /// Read `avail.idx` via `space`. Returns `None` if `avail_addr` is invalid.
    pub fn read_avail_idx_space(&self, space: &AddressSpace) -> Option<u16> {
        let addr = self.avail_addr.checked_add(2)?;
        let mut raw = [0u8; 2];
        if !space.read_bytes(GPA::new(addr), &mut raw) {
            return None;
        }
        Some(u16::from_le_bytes(raw))
    }

    /// Read `avail.ring[ring_idx % num]` via `space`.
    pub fn read_avail_ring_space(
        &self,
        ring_idx: u16,
        space: &AddressSpace,
    ) -> Option<u16> {
        if self.num == 0 {
            return None;
        }
        let i = u64::from(ring_idx) % u64::from(self.num);
        let addr = i
            .checked_mul(2)
            .and_then(|e| e.checked_add(4))
            .and_then(|o| self.avail_addr.checked_add(o))?;
        let mut raw = [0u8; 2];
        if !space.read_bytes(GPA::new(addr), &mut raw) {
            return None;
        }
        let desc_id = u16::from_le_bytes(raw);
        (u32::from(desc_id) < self.num).then_some(desc_id)
    }

    /// Read `used.idx` via `space`.
    pub fn read_used_idx_space(&self, space: &AddressSpace) -> Option<u16> {
        let addr = self.used_addr.checked_add(2)?;
        let mut raw = [0u8; 2];
        if !space.read_bytes(GPA::new(addr), &mut raw) {
            return None;
        }
        Some(u16::from_le_bytes(raw))
    }

    /// Write an entry to the used ring via `space`.
    #[must_use]
    pub fn write_used_space(
        &self,
        used_idx: u16,
        desc_id: u32,
        len: u32,
        space: &AddressSpace,
    ) -> bool {
        if self.num == 0 {
            return false;
        }
        let i = u64::from(used_idx) % u64::from(self.num);
        let Some(addr) = i
            .checked_mul(8)
            .and_then(|e| e.checked_add(4))
            .and_then(|o| self.used_addr.checked_add(o))
        else {
            return false;
        };
        let mut raw = [0u8; 8];
        raw[0..4].copy_from_slice(&desc_id.to_le_bytes());
        raw[4..8].copy_from_slice(&len.to_le_bytes());
        space.write_bytes(GPA::new(addr), &raw)
    }

    /// Write `used.idx` via `space`.
    #[must_use]
    pub fn write_used_idx_space(&self, idx: u16, space: &AddressSpace) -> bool {
        let Some(addr) = self.used_addr.checked_add(2) else {
            return false;
        };
        space.write_bytes(GPA::new(addr), &idx.to_le_bytes())
    }

    /// Walk a descriptor chain starting at `head` via `space`.
    /// Returns `None` on out-of-range descriptor indices, unmapped reads,
    /// or cyclic chains.
    pub fn walk_chain_space(
        &self,
        head: u16,
        space: &AddressSpace,
    ) -> Option<Vec<Desc>> {
        let limit = self.num as usize;
        if limit == 0 || usize::from(head) >= limit {
            return None;
        }
        let mut visited = vec![false; limit];
        let mut chain = Vec::new();
        let mut idx = head;
        loop {
            let slot = usize::from(idx);
            if slot >= limit || visited[slot] {
                return None;
            }
            visited[slot] = true;
            let desc = self.read_desc_space(idx, space)?;
            chain.push(desc);
            if desc.flags & VRING_DESC_F_NEXT == 0 {
                return Some(chain);
            }
            idx = desc.next;
        }
    }
}
