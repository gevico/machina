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
