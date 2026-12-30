// VirtIO block device backend: mmap'd raw file.

use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::block::BlockBackend;
use machina_memory::address_space::AddressSpace;
use memmap2::MmapMut;

use crate::queue::{Desc, VirtQueue, MAX_QUEUE_SIZE, VRING_DESC_F_WRITE};
use crate::VirtioDevice;

const SECTOR_SIZE: u64 = 512;

// Block request types.
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;

// Block request status.
const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

// Feature bit.
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_TOPOLOGY: u64 = 1 << 10;
const VIRTIO_BLK_SEG_MAX: u32 = MAX_QUEUE_SIZE - 2;

/// Where the disk contents live.
enum Storage {
    /// A raw image mapped into the host address space.
    Mmap(MmapMut),
    /// A block backend supplied by the embedder.
    Backend(Arc<dyn BlockBackend>),
}

impl Storage {
    fn read_at(&self, off: u64, dst: &mut [u8]) -> bool {
        match self {
            Self::Mmap(mmap) => {
                let Some(src) = usize::try_from(off)
                    .ok()
                    .and_then(|o| mmap.get(o..o.checked_add(dst.len())?))
                else {
                    return false;
                };
                dst.copy_from_slice(src);
                true
            }
            Self::Backend(backend) => backend.read_exact(off, dst).is_ok(),
        }
    }

    fn write_at(&mut self, off: u64, src: &[u8]) -> bool {
        match self {
            Self::Mmap(mmap) => {
                let Some(dst) = usize::try_from(off)
                    .ok()
                    .and_then(|o| mmap.get_mut(o..o.checked_add(src.len())?))
                else {
                    return false;
                };
                dst.copy_from_slice(src);
                true
            }
            Self::Backend(backend) => backend.write_exact(off, src).is_ok(),
        }
    }
}

/// VirtIO block device backed by a raw file or a block backend.
pub struct VirtioBlk {
    storage: Storage,
    capacity: u64,
}

// SAFETY: MmapMut pointer is stable for the file's lifetime.
unsafe impl Send for VirtioBlk {}

impl VirtioBlk {
    /// Open a raw disk image and mmap it.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let len = file.metadata()?.len() as usize;
        if len == 0 || !len.is_multiple_of(SECTOR_SIZE as usize) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "disk image size {} not aligned \
                     to {}",
                    len, SECTOR_SIZE
                ),
            ));
        }
        // SAFETY: file is opened read-write and remains
        // alive for the lifetime of the mmap.
        let mmap = unsafe { MmapMut::map_mut(&file)? };
        Ok(Self {
            capacity: len as u64 / SECTOR_SIZE,
            storage: Storage::Mmap(mmap),
        })
    }

    /// Serve the disk from a block backend.
    pub fn from_backend(backend: Arc<dyn BlockBackend>) -> io::Result<Self> {
        let len = backend.size();
        if len == 0 || !len.is_multiple_of(SECTOR_SIZE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("disk size {len} not aligned to {SECTOR_SIZE}"),
            ));
        }
        Ok(Self {
            capacity: len / SECTOR_SIZE,
            storage: Storage::Backend(backend),
        })
    }

    /// Device capacity in 512-byte sectors.
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Process a single block request from a descriptor
    /// chain. Returns total bytes written to
    /// device-writable descriptors.
    fn process_request(
        &mut self,
        chain: &[Desc],
        ram: *mut u8,
        ram_base: u64,
        ram_size: u64,
    ) -> u32 {
        if chain.len() < 2 {
            return 0;
        }

        // First descriptor: header (16 bytes,
        // device-readable).
        let hdr = &chain[0];
        let hdr_off = match hdr.addr.checked_sub(ram_base) {
            Some(o) if o + 16 <= ram_size => o,
            _ => return 0,
        };
        if hdr.len < 16 {
            return 0;
        }
        let (req_type, sector) = unsafe {
            let p = ram.add(hdr_off as usize);
            let t = (p as *const u32).read_unaligned();
            let s = (p.add(8) as *const u64).read_unaligned();
            (t, s)
        };

        // Last descriptor: status (1 byte,
        // device-writable).
        let status_desc = &chain[chain.len() - 1];
        let status_off =
            status_desc.addr.checked_sub(ram_base).unwrap_or(u64::MAX);
        let status_valid = status_off < ram_size
            && status_desc.flags & VRING_DESC_F_WRITE != 0;

        let mut total_written = 0u32;
        let status = match req_type {
            VIRTIO_BLK_T_IN => self.do_read(
                sector,
                &chain[1..chain.len() - 1],
                ram,
                ram_base,
                ram_size,
                &mut total_written,
            ),
            VIRTIO_BLK_T_OUT => self.do_write(
                sector,
                &chain[1..chain.len() - 1],
                ram,
                ram_base,
                ram_size,
            ),
            _ => VIRTIO_BLK_S_UNSUPP,
        };

        // Write status byte.
        if status_valid {
            unsafe {
                *ram.add(status_off as usize) = status;
            }
            total_written += 1;
        }
        total_written
    }

    fn do_read(
        &self,
        sector: u64,
        data_descs: &[Desc],
        ram: *mut u8,
        ram_base: u64,
        ram_size: u64,
        total_written: &mut u32,
    ) -> u8 {
        let mut disk_off = match sector.checked_mul(SECTOR_SIZE) {
            Some(o) => o,
            None => return VIRTIO_BLK_S_IOERR,
        };
        let disk_cap = self.capacity * SECTOR_SIZE;
        for desc in data_descs {
            if desc.flags & VRING_DESC_F_WRITE == 0 {
                continue;
            }
            let guest_off = match desc.addr.checked_sub(ram_base) {
                Some(o) => o,
                None => return VIRTIO_BLK_S_IOERR,
            };
            let len = desc.len as u64;
            if guest_off + len > ram_size {
                return VIRTIO_BLK_S_IOERR;
            }
            if disk_off + len > disk_cap {
                return VIRTIO_BLK_S_IOERR;
            }
            // SAFETY: guest_off + len was checked against ram_size above.
            let dst = unsafe {
                std::slice::from_raw_parts_mut(
                    ram.add(guest_off as usize),
                    len as usize,
                )
            };
            if !self.storage.read_at(disk_off, dst) {
                return VIRTIO_BLK_S_IOERR;
            }
            disk_off += len;
            *total_written += desc.len;
        }
        VIRTIO_BLK_S_OK
    }

    fn do_write(
        &mut self,
        sector: u64,
        data_descs: &[Desc],
        ram: *mut u8,
        ram_base: u64,
        ram_size: u64,
    ) -> u8 {
        let mut disk_off = match sector.checked_mul(SECTOR_SIZE) {
            Some(o) => o,
            None => return VIRTIO_BLK_S_IOERR,
        };
        let disk_cap = self.capacity * SECTOR_SIZE;
        for desc in data_descs {
            if desc.flags & VRING_DESC_F_WRITE != 0 {
                continue;
            }
            let guest_off = match desc.addr.checked_sub(ram_base) {
                Some(o) => o,
                None => return VIRTIO_BLK_S_IOERR,
            };
            let len = desc.len as u64;
            if guest_off + len > ram_size {
                return VIRTIO_BLK_S_IOERR;
            }
            if disk_off + len > disk_cap {
                return VIRTIO_BLK_S_IOERR;
            }
            // SAFETY: guest_off + len was checked against ram_size above.
            let src = unsafe {
                std::slice::from_raw_parts(
                    ram.add(guest_off as usize),
                    len as usize,
                )
            };
            if !self.storage.write_at(disk_off, src) {
                return VIRTIO_BLK_S_IOERR;
            }
            disk_off += len;
        }
        VIRTIO_BLK_S_OK
    }

    fn process_request_space(
        &mut self,
        chain: &[Desc],
        space: &AddressSpace,
    ) -> u32 {
        if chain.len() < 2 {
            return 0;
        }
        let hdr = &chain[0];
        if hdr.len < 16 {
            return 0;
        }
        let mut hdr_bytes = [0u8; 16];
        if !space.read_bytes(GPA::new(hdr.addr), &mut hdr_bytes) {
            return 0;
        }
        let req_type = u32::from_le_bytes(hdr_bytes[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(hdr_bytes[8..16].try_into().unwrap());

        let status_desc = &chain[chain.len() - 1];
        let mut total_written = 0u32;
        let status = match req_type {
            VIRTIO_BLK_T_IN => self.do_read_space(
                sector,
                &chain[1..chain.len() - 1],
                space,
                &mut total_written,
            ),
            VIRTIO_BLK_T_OUT => {
                self.do_write_space(sector, &chain[1..chain.len() - 1], space)
            }
            _ => VIRTIO_BLK_S_UNSUPP,
        };

        if status_desc.flags & VRING_DESC_F_WRITE != 0
            && status_desc.len >= 1
            && space.write_bytes(GPA::new(status_desc.addr), &[status])
        {
            total_written = total_written.saturating_add(1);
        }
        total_written
    }

    fn do_read_space(
        &self,
        sector: u64,
        data_descs: &[Desc],
        space: &AddressSpace,
        total_written: &mut u32,
    ) -> u8 {
        const DMA_CHUNK: usize = 64 * 1024;
        let Some(mut disk_off) = sector.checked_mul(SECTOR_SIZE) else {
            return VIRTIO_BLK_S_IOERR;
        };
        let disk_cap = self.capacity.saturating_mul(SECTOR_SIZE);
        let mut buf = [0u8; DMA_CHUNK];
        for desc in data_descs {
            if desc.flags & VRING_DESC_F_WRITE == 0 {
                continue;
            }
            let total_len = u64::from(desc.len);
            if disk_off
                .checked_add(total_len)
                .is_none_or(|end| end > disk_cap)
            {
                return VIRTIO_BLK_S_IOERR;
            }
            if desc.addr.checked_add(total_len).is_none() {
                return VIRTIO_BLK_S_IOERR;
            }
            let mut copied = 0u64;
            while copied < total_len {
                let step =
                    usize::try_from((total_len - copied).min(DMA_CHUNK as u64))
                        .unwrap();
                let chunk = &mut buf[..step];
                if !self.storage.read_at(disk_off + copied, chunk) {
                    return VIRTIO_BLK_S_IOERR;
                }
                if !space.write_bytes(GPA::new(desc.addr + copied), chunk) {
                    return VIRTIO_BLK_S_IOERR;
                }
                copied += step as u64;
            }
            disk_off += total_len;
            let Some(next_written) = total_written.checked_add(desc.len) else {
                return VIRTIO_BLK_S_IOERR;
            };
            *total_written = next_written;
        }
        VIRTIO_BLK_S_OK
    }

    fn do_write_space(
        &mut self,
        sector: u64,
        data_descs: &[Desc],
        space: &AddressSpace,
    ) -> u8 {
        const DMA_CHUNK: usize = 64 * 1024;
        let Some(mut disk_off) = sector.checked_mul(SECTOR_SIZE) else {
            return VIRTIO_BLK_S_IOERR;
        };
        let disk_cap = self.capacity.saturating_mul(SECTOR_SIZE);
        let mut buf = [0u8; DMA_CHUNK];
        for desc in data_descs {
            if desc.flags & VRING_DESC_F_WRITE != 0 {
                continue;
            }
            let total_len = u64::from(desc.len);
            if disk_off
                .checked_add(total_len)
                .is_none_or(|end| end > disk_cap)
            {
                return VIRTIO_BLK_S_IOERR;
            }
            if desc.addr.checked_add(total_len).is_none() {
                return VIRTIO_BLK_S_IOERR;
            }
            let mut copied = 0u64;
            while copied < total_len {
                let step =
                    usize::try_from((total_len - copied).min(DMA_CHUNK as u64))
                        .unwrap();
                let chunk = &mut buf[..step];
                if !space.read_bytes(GPA::new(desc.addr + copied), chunk) {
                    return VIRTIO_BLK_S_IOERR;
                }
                if !self.storage.write_at(disk_off + copied, chunk) {
                    return VIRTIO_BLK_S_IOERR;
                }
                copied += step as u64;
            }
            disk_off += total_len;
        }
        VIRTIO_BLK_S_OK
    }
}

const VIRTIO_DEVICE_BLK: u32 = 2;

impl VirtioDevice for VirtioBlk {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_BLK
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
            | VIRTIO_BLK_F_SEG_MAX
            | VIRTIO_BLK_F_BLK_SIZE
            | VIRTIO_BLK_F_TOPOLOGY
    }

    fn ack_features(&mut self, _features: u64) {}

    fn num_queues(&self) -> usize {
        1
    }

    fn config_read(&self, offset: u64, size: u32) -> u64 {
        match offset {
            // capacity (u64 at offset 0)
            0..=7 => {
                let bytes = self.capacity.to_le_bytes();
                read_sub(&bytes, offset as usize, size)
            }
            // seg_max (u32 at offset 12)
            12..=15 => {
                let bytes = VIRTIO_BLK_SEG_MAX.to_le_bytes();
                read_sub(&bytes, (offset - 12) as usize, size)
            }
            // blk_size (u32 at offset 20)
            20..=23 => {
                let bytes = 512u32.to_le_bytes();
                read_sub(&bytes, (offset - 20) as usize, size)
            }
            _ => 0,
        }
    }

    fn handle_queue_space(
        &mut self,
        _idx: u32,
        queue: &mut VirtQueue,
        space: &AddressSpace,
    ) -> u32 {
        let Some(avail_idx) = queue.read_avail_idx_space(space) else {
            return 0;
        };
        let mut processed = 0u32;
        let Some(mut used_idx) = queue.read_used_idx_space(space) else {
            return 0;
        };

        while queue.last_avail_idx != avail_idx {
            let Some(desc_head) =
                queue.read_avail_ring_space(queue.last_avail_idx, space)
            else {
                break;
            };
            let Some(chain) = queue.walk_chain_space(desc_head, space) else {
                break;
            };
            let written = self.process_request_space(&chain, space);
            if !queue.write_used_space(
                used_idx,
                u32::from(desc_head),
                written,
                space,
            ) {
                break;
            }
            used_idx = used_idx.wrapping_add(1);
            queue.last_avail_idx = queue.last_avail_idx.wrapping_add(1);
            processed += 1;
        }

        if processed > 0 {
            let _ = queue.write_used_idx_space(used_idx, space);
        }
        processed
    }

    unsafe fn handle_queue(
        &mut self,
        _idx: u32,
        queue: &mut VirtQueue,
        ram: *mut u8,
        ram_base: u64,
        ram_size: u64,
    ) -> u32 {
        let avail_idx = queue.read_avail_idx(ram, ram_base, ram_size);
        let mut processed = 0u32;
        // Delegate the used.idx read to VirtQueue so the bounds
        // checks live next to the rest of the ring arithmetic
        // and a bad guest used_addr cannot wrap into a huge
        // host-side offset here.
        let mut used_idx = match queue.read_used_idx(ram, ram_base, ram_size) {
            Some(v) => v,
            None => return 0,
        };

        while queue.last_avail_idx != avail_idx {
            let desc_head = queue.read_avail_ring(
                queue.last_avail_idx,
                ram,
                ram_base,
                ram_size,
            );
            let chain = queue.walk_chain(desc_head, ram, ram_base, ram_size);
            let written = self.process_request(&chain, ram, ram_base, ram_size);
            queue.write_used(
                used_idx,
                desc_head as u32,
                written,
                ram,
                ram_base,
                ram_size,
            );
            used_idx = used_idx.wrapping_add(1);
            queue.last_avail_idx = queue.last_avail_idx.wrapping_add(1);
            processed += 1;
        }

        queue.write_used_idx(used_idx, ram, ram_base, ram_size);
        processed
    }
}

fn read_sub(bytes: &[u8], off: usize, size: u32) -> u64 {
    match size {
        1 => bytes.get(off).copied().unwrap_or(0) as u64,
        2 => {
            let b = [
                bytes.get(off).copied().unwrap_or(0),
                bytes.get(off + 1).copied().unwrap_or(0),
            ];
            u16::from_le_bytes(b) as u64
        }
        4 => {
            let mut b = [0u8; 4];
            for (i, item) in b.iter_mut().enumerate() {
                *item = bytes.get(off + i).copied().unwrap_or(0);
            }
            u32::from_le_bytes(b) as u64
        }
        8 => {
            let mut b = [0u8; 8];
            for (i, item) in b.iter_mut().enumerate() {
                *item = bytes.get(off + i).copied().unwrap_or(0);
            }
            u64::from_le_bytes(b)
        }
        _ => 0,
    }
}
