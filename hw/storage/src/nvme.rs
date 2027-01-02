//! NVMe 1.4 PCIe SSD controller (`NvmeController`) built on
//! [`PciDeviceBase`] and [`BlockBackend`].
//!
//! Exposes a standard PCIe Non-Volatile Memory Express controller
//! (`Vendor 0x1B36`, `Device 0x0010`, Class `0x01/0x08/0x02`) with a 16 KiB
//! 64-bit BAR0, MSI and PCIe capabilities, Admin Queue commands, NVM I/O
//! Queue read/write/flush commands, and full PRP1/PRP2/PRP-list DMA
//! transfers.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use machina_hw_core::block::BlockBackend;
use machina_hw_core::irq::InterruptSource;
use machina_hw_core::pci::{
    MsiSink, PciBarKind, PciBarSpec, PciDevice, PciDeviceBase, PciDeviceId,
};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MmioOps;

/// Standard PCI identification for the NVMe 1.4 controller.
pub const NVME_PCI_VENDOR_ID: u16 = 0x1B36;
pub const NVME_PCI_DEVICE_ID: u16 = 0x0010;
pub const NVME_PCI_REVISION: u8 = 0x02;
pub const NVME_PCI_CLASS_CODE: u8 = 0x01;
pub const NVME_PCI_SUBCLASS: u8 = 0x08;
pub const NVME_PCI_PROG_IF: u8 = 0x02;

/// BAR0 MMIO window size (16 KiB).
pub const NVME_BAR0_SIZE: u64 = 0x4000;

/// NVMe controller register offsets in BAR0.
pub const NVME_REG_CAP: u64 = 0x00;
pub const NVME_REG_CAP_HI: u64 = 0x04;
pub const NVME_REG_VS: u64 = 0x08;
pub const NVME_REG_INTMS: u64 = 0x0C;
pub const NVME_REG_INTMC: u64 = 0x10;
pub const NVME_REG_CC: u64 = 0x14;
pub const NVME_REG_CSTS: u64 = 0x1C;
pub const NVME_REG_NSSR: u64 = 0x20;
pub const NVME_REG_AQA: u64 = 0x24;
pub const NVME_REG_ASQ: u64 = 0x28;
pub const NVME_REG_ASQ_HI: u64 = 0x2C;
pub const NVME_REG_ACQ: u64 = 0x30;
pub const NVME_REG_ACQ_HI: u64 = 0x34;
pub const NVME_REG_DOORBELL_BASE: u64 = 0x1000;

/// NVMe 1.4.0 specification version register value.
pub const NVME_VS_1_4: u32 = 0x0001_0400;

/// Controller Capabilities:
/// MQES=63 (64 entries), CQR=1, TO=15, DSTRD=0, CSS=1 (NVM), MPSMIN=0,
/// MPSMAX=0.
pub const NVME_CAP_VALUE: u64 =
    63 | (1u64 << 16) | (15u64 << 24) | (1u64 << 37);

/// Maximum number of entries per queue (MQES + 1).
pub const NVME_MAX_QUEUE_ENTRIES: u16 = 64;
/// Maximum number of I/O submission/completion queues (QIDs 1..=16).
pub const NVME_MAX_IO_QUEUES: u16 = 16;

// CC / CSTS bit masks.
const NVME_CC_EN: u32 = 1 << 0;
const NVME_CC_MPS_SHIFT: u32 = 7;
const NVME_CC_MPS_MASK: u32 = 0xF;
const NVME_CC_SHN_SHIFT: u32 = 14;
const NVME_CC_SHN_MASK: u32 = 0x3;

const NVME_CSTS_RDY: u32 = 1 << 0;
const NVME_CSTS_SHST_COMPLETE: u32 = 2 << 2;

// Admin opcodes.
const NVME_ADM_CMD_DELETE_SQ: u8 = 0x00;
const NVME_ADM_CMD_CREATE_SQ: u8 = 0x01;
const NVME_ADM_CMD_GET_LOG_PAGE: u8 = 0x02;
const NVME_ADM_CMD_DELETE_CQ: u8 = 0x04;
const NVME_ADM_CMD_CREATE_CQ: u8 = 0x05;
const NVME_ADM_CMD_IDENTIFY: u8 = 0x06;
const NVME_ADM_CMD_ABORT: u8 = 0x08;
const NVME_ADM_CMD_SET_FEATURES: u8 = 0x09;
const NVME_ADM_CMD_GET_FEATURES: u8 = 0x0A;
const NVME_ADM_CMD_ASYNC_EVENT: u8 = 0x0C;

// NVM I/O opcodes.
const NVME_CMD_FLUSH: u8 = 0x00;
const NVME_CMD_WRITE: u8 = 0x01;
const NVME_CMD_READ: u8 = 0x02;

// NVMe status codes ((SCT << 8) | SC).
const NVME_SC_SUCCESS: u16 = 0x0000;
const NVME_SC_INVALID_OPCODE: u16 = 0x0001;
const NVME_SC_INVALID_FIELD: u16 = 0x0002;
const NVME_SC_INTERNAL: u16 = 0x0006;
const NVME_SC_INVALID_NS: u16 = 0x000B;
const NVME_SC_LBA_RANGE: u16 = 0x0080;
const NVME_SC_CQ_INVALID: u16 = 0x0100;
const NVME_SC_QID_INVALID: u16 = 0x0101;
const NVME_SC_QUEUE_SIZE: u16 = 0x0102;
const NVME_SC_AER_LIMIT: u16 = 0x0105;
const NVME_SC_INVALID_QUEUE_DEL: u16 = 0x010C;
const NVME_SC_READ_ONLY: u16 = 0x0182;

const NVME_FEAT_NUM_QUEUES: u8 = 0x07;
const NVME_AER_LIMIT: usize = 4;

const SQE_SIZE: u64 = 64;
const CQE_SIZE: u64 = 16;
const SECTOR_SIZE: u64 = 512;

#[derive(Clone, Copy)]
struct NvmeSqe {
    opcode: u8,
    cid: u16,
    nsid: u32,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
}

impl NvmeSqe {
    fn from_bytes(raw: &[u8; 64]) -> Self {
        let cdw0 = u32::from_le_bytes(raw[0..4].try_into().unwrap());
        Self {
            opcode: (cdw0 & 0xFF) as u8,
            cid: ((cdw0 >> 16) & 0xFFFF) as u16,
            nsid: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            prp1: u64::from_le_bytes(raw[24..32].try_into().unwrap()),
            prp2: u64::from_le_bytes(raw[32..40].try_into().unwrap()),
            cdw10: u32::from_le_bytes(raw[40..44].try_into().unwrap()),
            cdw11: u32::from_le_bytes(raw[44..48].try_into().unwrap()),
            cdw12: u32::from_le_bytes(raw[48..52].try_into().unwrap()),
        }
    }
}

struct NvmeSq {
    cqid: u16,
    dma_addr: u64,
    size: u16,
    head: u16,
    tail: u16,
}

struct NvmeCq {
    dma_addr: u64,
    size: u16,
    head: u16,
    tail: u16,
    phase: u16,
    irq_enabled: bool,
    irq_vector: u16,
}

struct NvmeState {
    backend: Arc<dyn BlockBackend>,
    intms: u32,
    cc: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    sqs: BTreeMap<u16, NvmeSq>,
    cqs: BTreeMap<u16, NvmeCq>,
    features: [u32; 256],
    pending_aer: Vec<u16>,
}

impl NvmeState {
    fn new(backend: Arc<dyn BlockBackend>) -> Self {
        Self {
            backend,
            intms: 0,
            cc: 0,
            aqa: 0,
            asq: 0,
            acq: 0,
            sqs: BTreeMap::new(),
            cqs: BTreeMap::new(),
            features: [0; 256],
            pending_aer: Vec::new(),
        }
    }

    fn reset_controller(&mut self) {
        self.intms = 0;
        self.cc = 0;
        self.sqs.clear();
        self.cqs.clear();
        self.pending_aer.clear();
    }

    fn full_reset(&mut self) {
        self.reset_controller();
        self.aqa = 0;
        self.asq = 0;
        self.acq = 0;
        self.features = [0; 256];
    }

    fn enabled(&self) -> bool {
        (self.cc & NVME_CC_EN) != 0
    }

    fn page_size(&self) -> u64 {
        let mps = (self.cc >> NVME_CC_MPS_SHIFT) & NVME_CC_MPS_MASK;
        1u64 << (12 + mps.min(4))
    }

    fn csts(&self) -> u32 {
        let mut v = 0u32;
        if self.enabled() {
            v |= NVME_CSTS_RDY;
        }
        let shn = (self.cc >> NVME_CC_SHN_SHIFT) & NVME_CC_SHN_MASK;
        if shn != 0 {
            v |= NVME_CSTS_SHST_COMPLETE;
        }
        v
    }

    fn setup_admin_queues(&mut self) {
        self.sqs.clear();
        self.cqs.clear();
        self.pending_aer.clear();
        let asqs = ((self.aqa & 0x0FFF) as u16).saturating_add(1).max(2);
        let acqs = (((self.aqa >> 16) & 0x0FFF) as u16)
            .saturating_add(1)
            .max(2);
        let page_mask = self.page_size() - 1;
        self.sqs.insert(
            0,
            NvmeSq {
                cqid: 0,
                dma_addr: self.asq & !page_mask,
                size: asqs,
                head: 0,
                tail: 0,
            },
        );
        self.cqs.insert(
            0,
            NvmeCq {
                dma_addr: self.acq & !page_mask,
                size: acqs,
                head: 0,
                tail: 0,
                phase: 1,
                irq_enabled: true,
                irq_vector: 0,
            },
        );
    }

    fn has_pending_irq(&self) -> bool {
        self.cqs.values().any(|cq| {
            let bit = 1u32 << (cq.irq_vector & 31);
            cq.irq_enabled && cq.tail != cq.head && (self.intms & bit) == 0
        })
    }
}

struct NvmeCqe {
    sqid: u16,
    sq_head: u16,
    cid: u16,
    status: u16,
    dw0: u32,
}

/// Standard NVMe 1.4 PCIe SSD controller backed by [`BlockBackend`].
pub struct NvmeController {
    pci: PciDeviceBase,
    state: Mutex<NvmeState>,
}

impl NvmeController {
    /// Construct a new NVMe 1.4 PCIe endpoint with `name` and `backend`.
    #[must_use]
    pub fn new(name: &str, backend: Arc<dyn BlockBackend>) -> Arc<Self> {
        let id = PciDeviceId {
            vendor_id: NVME_PCI_VENDOR_ID,
            device_id: NVME_PCI_DEVICE_ID,
            revision: NVME_PCI_REVISION,
            prog_if: NVME_PCI_PROG_IF,
            subclass: NVME_PCI_SUBCLASS,
            class_code: NVME_PCI_CLASS_CODE,
            subsys_vendor_id: NVME_PCI_VENDOR_ID,
            subsys_id: 0x0010,
            interrupt_pin: 1,
        };
        let pci = PciDeviceBase::new(name, id);
        let _ = pci.add_msi_capability(true);
        let _ = pci.add_pcie_capability(0);

        let dev = Arc::new(Self {
            pci,
            state: Mutex::new(NvmeState::new(backend)),
        });
        let _ = dev.pci.register_bar(
            0,
            NVME_BAR0_SIZE,
            PciBarKind::Mem64,
            Arc::new(NvmeBar0(Arc::clone(&dev))),
        );
        dev
    }

    /// Return the underlying [`BlockBackend`].
    #[must_use]
    pub fn backend(&self) -> Arc<dyn BlockBackend> {
        Arc::clone(&self.state.lock().unwrap().backend)
    }

    fn post_cqe(&self, st: &mut NvmeState, cqid: u16, entry: NvmeCqe) -> bool {
        let Some(cq) = st.cqs.get_mut(&cqid) else {
            return false;
        };
        let mut cqe = [0u8; 16];
        cqe[0..4].copy_from_slice(&entry.dw0.to_le_bytes());
        cqe[8..10].copy_from_slice(&entry.sq_head.to_le_bytes());
        cqe[10..12].copy_from_slice(&entry.sqid.to_le_bytes());
        cqe[12..14].copy_from_slice(&entry.cid.to_le_bytes());
        let sf = ((entry.status & 0x7FFF) << 1) | (cq.phase & 1);
        cqe[14..16].copy_from_slice(&sf.to_le_bytes());

        let addr = cq.dma_addr + u64::from(cq.tail) * CQE_SIZE;
        if !self.pci.dma_write_bytes(addr, &cqe) {
            return false;
        }
        cq.tail = cq.tail.wrapping_add(1);
        if cq.tail >= cq.size {
            cq.tail = 0;
            cq.phase ^= 1;
        }
        let bit = 1u32 << (cq.irq_vector & 31);
        cq.irq_enabled && (st.intms & bit) == 0
    }

    fn walk_prp<F>(
        &self,
        page_size: u64,
        prp1: u64,
        prp2: u64,
        total_len: usize,
        mut xfer: F,
    ) -> bool
    where
        F: FnMut(u64, usize, usize) -> bool,
    {
        if total_len == 0 {
            return true;
        }
        let page_mask = page_size - 1;
        let off1 = prp1 & page_mask;
        let first_max = (page_size - off1) as usize;
        let n1 = total_len.min(first_max);
        if !xfer(prp1, 0, n1) {
            return false;
        }
        let mut done = n1;
        let mut remaining = total_len - done;
        if remaining == 0 {
            return true;
        }
        if remaining <= page_size as usize {
            return xfer(prp2, done, remaining);
        }

        // PRP2 points to a PRP list (possibly chained across multiple pages).
        let mut list_addr = prp2;
        let mut list_end = (list_addr & !page_mask).saturating_add(page_size);
        let max_steps = total_len.div_ceil(page_size as usize) + 64;
        let mut steps = 0usize;
        while remaining > 0 {
            if steps >= max_steps || list_addr >= list_end {
                return false;
            }
            steps += 1;
            let mut raw = [0u8; 8];
            if !self.pci.dma_read_bytes(list_addr, &mut raw) {
                return false;
            }
            let entry = u64::from_le_bytes(raw);
            let entries_left = (list_end - list_addr) / 8;
            if entries_left == 1 && remaining > page_size as usize {
                list_addr = entry;
                list_end = (entry & !page_mask).saturating_add(page_size);
                continue;
            }
            let chunk = remaining.min(page_size as usize);
            if !xfer(entry, done, chunk) {
                return false;
            }
            done += chunk;
            remaining -= chunk;
            list_addr = list_addr.saturating_add(8);
        }
        true
    }

    fn dma_write_prp(
        &self,
        page_size: u64,
        prp1: u64,
        prp2: u64,
        src: &[u8],
    ) -> bool {
        self.walk_prp(page_size, prp1, prp2, src.len(), |gpa, off, len| {
            self.pci.dma_write_bytes(gpa, &src[off..off + len])
        })
    }

    fn handle_identify(&self, st: &NvmeState, sqe: &NvmeSqe) -> (u16, u32) {
        let cns = sqe.cdw10 & 0xFF;
        let mut buf = [0u8; 4096];
        match cns {
            // Identify Controller.
            0x01 => {
                buf[0..2].copy_from_slice(&NVME_PCI_VENDOR_ID.to_le_bytes());
                buf[2..4].copy_from_slice(&NVME_PCI_VENDOR_ID.to_le_bytes());
                write_ascii_padded(&mut buf[4..24], b"MACHINA-NVME-0001");
                write_ascii_padded(&mut buf[24..64], b"Machina NVMe");
                write_ascii_padded(&mut buf[64..72], b"1.4");
                buf[77] = 5; // MDTS = 2^5 * 4 KiB = 128 KiB
                buf[78..80].copy_from_slice(&1u16.to_le_bytes()); // CNTLID
                buf[80..84].copy_from_slice(&NVME_VS_1_4.to_le_bytes());
                buf[256..258].copy_from_slice(&0u16.to_le_bytes()); // OACS
                buf[258] = 3; // ACL
                buf[259] = 3; // AERL
                buf[260] = 0x02; // FRMW (1 RO slot)
                buf[512] = 0x66; // SQES: 64 bytes
                buf[513] = 0x44; // CQES: 16 bytes
                buf[514..516]
                    .copy_from_slice(&NVME_MAX_QUEUE_ENTRIES.to_le_bytes());
                buf[516..520].copy_from_slice(&1u32.to_le_bytes()); // NN = 1
                buf[525] = 0x01; // VWC present
                let nqn = b"nqn.2024-01.org.machina:nvme0";
                buf[768..768 + nqn.len()].copy_from_slice(nqn);
            }
            // Identify Namespace 1.
            0x00 => {
                if sqe.nsid != 1 {
                    return (NVME_SC_INVALID_NS, 0);
                }
                let sectors = st.backend.size() / SECTOR_SIZE;
                buf[0..8].copy_from_slice(&sectors.to_le_bytes()); // NSZE
                buf[8..16].copy_from_slice(&sectors.to_le_bytes()); // NCAP
                buf[16..24].copy_from_slice(&sectors.to_le_bytes()); // NUSE
                buf[25] = 0; // NLBAF = 0 (1 format)
                buf[26] = 0; // FLBAS = 0
                             // LBAF0: DS = 9 (512-byte sectors).
                buf[128..132].copy_from_slice(&(9u32 << 16).to_le_bytes());
            }
            // Active Namespace ID List.
            0x02 => {
                if sqe.nsid >= 0xFFFF_FFFE {
                    return (NVME_SC_INVALID_NS, 0);
                }
                if sqe.nsid == 0 {
                    buf[0..4].copy_from_slice(&1u32.to_le_bytes());
                }
            }
            // Namespace Identification Descriptor List.
            0x03 => {
                if sqe.nsid != 1 {
                    return (NVME_SC_INVALID_NS, 0);
                }
                buf[0] = 3; // NIDT = UUID
                buf[1] = 16; // NIDL = 16 bytes
                buf[4..20].copy_from_slice(&[
                    0x4D, 0x41, 0x43, 0x48, 0x49, 0x4E, 0x41, 0x00, 0x4E, 0x56,
                    0x4D, 0x45, 0x00, 0x00, 0x00, 0x01,
                ]);
            }
            _ => return (NVME_SC_INVALID_FIELD, 0),
        }
        if !self.dma_write_prp(st.page_size(), sqe.prp1, sqe.prp2, &buf) {
            return (NVME_SC_INTERNAL, 0);
        }
        (NVME_SC_SUCCESS, 0)
    }

    fn handle_admin_cmd(
        &self,
        st: &mut NvmeState,
        sqe: &NvmeSqe,
    ) -> Option<(u16, u32)> {
        let res = match sqe.opcode {
            NVME_ADM_CMD_IDENTIFY => self.handle_identify(st, sqe),
            NVME_ADM_CMD_CREATE_CQ => {
                let qid = (sqe.cdw10 & 0xFFFF) as u16;
                let qsize = ((sqe.cdw10 >> 16) & 0xFFFF) as u16;
                let pc = (sqe.cdw11 & 1) != 0;
                let ien = (sqe.cdw11 & 2) != 0;
                let iv = ((sqe.cdw11 >> 16) & 0xFFFF) as u16;
                if qid == 0
                    || qid > NVME_MAX_IO_QUEUES
                    || st.cqs.contains_key(&qid)
                {
                    (NVME_SC_QID_INVALID, 0)
                } else if qsize == 0 || qsize >= NVME_MAX_QUEUE_ENTRIES {
                    (NVME_SC_QUEUE_SIZE, 0)
                } else if !pc {
                    (NVME_SC_INVALID_FIELD, 0)
                } else {
                    let page_mask = st.page_size() - 1;
                    st.cqs.insert(
                        qid,
                        NvmeCq {
                            dma_addr: sqe.prp1 & !page_mask,
                            size: qsize + 1,
                            head: 0,
                            tail: 0,
                            phase: 1,
                            irq_enabled: ien,
                            irq_vector: iv,
                        },
                    );
                    (NVME_SC_SUCCESS, 0)
                }
            }
            NVME_ADM_CMD_CREATE_SQ => {
                let qid = (sqe.cdw10 & 0xFFFF) as u16;
                let qsize = ((sqe.cdw10 >> 16) & 0xFFFF) as u16;
                let pc = (sqe.cdw11 & 1) != 0;
                let cqid = ((sqe.cdw11 >> 16) & 0xFFFF) as u16;
                if qid == 0
                    || qid > NVME_MAX_IO_QUEUES
                    || st.sqs.contains_key(&qid)
                {
                    (NVME_SC_QID_INVALID, 0)
                } else if qsize == 0 || qsize >= NVME_MAX_QUEUE_ENTRIES {
                    (NVME_SC_QUEUE_SIZE, 0)
                } else if !pc {
                    (NVME_SC_INVALID_FIELD, 0)
                } else if cqid == 0 || !st.cqs.contains_key(&cqid) {
                    (NVME_SC_CQ_INVALID, 0)
                } else {
                    let page_mask = st.page_size() - 1;
                    st.sqs.insert(
                        qid,
                        NvmeSq {
                            cqid,
                            dma_addr: sqe.prp1 & !page_mask,
                            size: qsize + 1,
                            head: 0,
                            tail: 0,
                        },
                    );
                    (NVME_SC_SUCCESS, 0)
                }
            }
            NVME_ADM_CMD_DELETE_SQ => {
                let qid = (sqe.cdw10 & 0xFFFF) as u16;
                if qid == 0 || st.sqs.remove(&qid).is_none() {
                    (NVME_SC_QID_INVALID, 0)
                } else {
                    (NVME_SC_SUCCESS, 0)
                }
            }
            NVME_ADM_CMD_DELETE_CQ => {
                let qid = (sqe.cdw10 & 0xFFFF) as u16;
                if qid == 0 || !st.cqs.contains_key(&qid) {
                    (NVME_SC_QID_INVALID, 0)
                } else if st.sqs.values().any(|sq| sq.cqid == qid) {
                    (NVME_SC_INVALID_QUEUE_DEL, 0)
                } else {
                    st.cqs.remove(&qid);
                    (NVME_SC_SUCCESS, 0)
                }
            }
            NVME_ADM_CMD_SET_FEATURES => {
                let fid = (sqe.cdw10 & 0xFF) as u8;
                if fid == NVME_FEAT_NUM_QUEUES {
                    let max_q = u32::from(NVME_MAX_IO_QUEUES - 1);
                    let dw0 = max_q | (max_q << 16);
                    st.features[usize::from(fid)] = dw0;
                    (NVME_SC_SUCCESS, dw0)
                } else {
                    st.features[usize::from(fid)] = sqe.cdw11;
                    (NVME_SC_SUCCESS, sqe.cdw11)
                }
            }
            NVME_ADM_CMD_GET_FEATURES => {
                let fid = (sqe.cdw10 & 0xFF) as u8;
                if fid == NVME_FEAT_NUM_QUEUES {
                    let max_q = u32::from(NVME_MAX_IO_QUEUES - 1);
                    (NVME_SC_SUCCESS, max_q | (max_q << 16))
                } else {
                    (NVME_SC_SUCCESS, st.features[usize::from(fid)])
                }
            }
            NVME_ADM_CMD_GET_LOG_PAGE => {
                let numdl = (sqe.cdw10 >> 16) & 0xFFFF;
                let numdu = sqe.cdw11 & 0xFFFF;
                let numd = (u64::from(numdu) << 16) | u64::from(numdl);
                let byte_len =
                    usize::try_from((numd + 1).saturating_mul(4)).unwrap_or(0);
                let len = byte_len.min(4096);
                let zeros = vec![0u8; len];
                if self.dma_write_prp(
                    st.page_size(),
                    sqe.prp1,
                    sqe.prp2,
                    &zeros,
                ) {
                    (NVME_SC_SUCCESS, 0)
                } else {
                    (NVME_SC_INTERNAL, 0)
                }
            }
            NVME_ADM_CMD_ABORT => {
                // Commands execute synchronously, so nothing is in flight.
                (NVME_SC_SUCCESS, 1)
            }
            NVME_ADM_CMD_ASYNC_EVENT => {
                if st.pending_aer.len() >= NVME_AER_LIMIT {
                    (NVME_SC_AER_LIMIT, 0)
                } else {
                    st.pending_aer.push(sqe.cid);
                    return None;
                }
            }
            _ => (NVME_SC_INVALID_OPCODE, 0),
        };
        Some(res)
    }

    fn handle_io_cmd(&self, st: &NvmeState, sqe: &NvmeSqe) -> (u16, u32) {
        if sqe.opcode == NVME_CMD_FLUSH {
            if sqe.nsid != 1 && sqe.nsid != 0xFFFF_FFFF {
                return (NVME_SC_INVALID_NS, 0);
            }
            return match st.backend.flush() {
                Ok(()) => (NVME_SC_SUCCESS, 0),
                Err(_) => (NVME_SC_INTERNAL, 0),
            };
        }
        if sqe.nsid != 1 {
            return (NVME_SC_INVALID_NS, 0);
        }
        let slba = u64::from(sqe.cdw10) | (u64::from(sqe.cdw11) << 32);
        let nlb = u64::from(sqe.cdw12 & 0xFFFF) + 1;
        let Some(disk_off) = slba.checked_mul(SECTOR_SIZE) else {
            return (NVME_SC_LBA_RANGE, 0);
        };
        let Some(byte_len_u64) = nlb.checked_mul(SECTOR_SIZE) else {
            return (NVME_SC_LBA_RANGE, 0);
        };
        let Some(disk_end) = disk_off.checked_add(byte_len_u64) else {
            return (NVME_SC_LBA_RANGE, 0);
        };
        if disk_end > st.backend.size() {
            return (NVME_SC_LBA_RANGE, 0);
        }
        let Ok(byte_len) = usize::try_from(byte_len_u64) else {
            return (NVME_SC_LBA_RANGE, 0);
        };
        let page_size = st.page_size();
        let mut scratch = vec![0u8; page_size as usize];

        match sqe.opcode {
            NVME_CMD_READ => {
                let ok = self.walk_prp(
                    page_size,
                    sqe.prp1,
                    sqe.prp2,
                    byte_len,
                    |gpa, off, len| {
                        let buf = &mut scratch[..len];
                        st.backend
                            .read_exact(disk_off + off as u64, buf)
                            .is_ok()
                            && self.pci.dma_write_bytes(gpa, buf)
                    },
                );
                if ok {
                    (NVME_SC_SUCCESS, 0)
                } else {
                    (NVME_SC_INTERNAL, 0)
                }
            }
            NVME_CMD_WRITE => {
                if st.backend.readonly() {
                    return (NVME_SC_READ_ONLY, 0);
                }
                let ok = self.walk_prp(
                    page_size,
                    sqe.prp1,
                    sqe.prp2,
                    byte_len,
                    |gpa, off, len| {
                        let buf = &mut scratch[..len];
                        self.pci.dma_read_bytes(gpa, buf)
                            && st
                                .backend
                                .write_exact(disk_off + off as u64, buf)
                                .is_ok()
                    },
                );
                if ok {
                    (NVME_SC_SUCCESS, 0)
                } else {
                    (NVME_SC_INTERNAL, 0)
                }
            }
            _ => (NVME_SC_INVALID_OPCODE, 0),
        }
    }

    fn process_sq_doorbell(&self, qid: u16, new_tail: u16) {
        if !self.pci.bus_master_enabled() {
            return;
        }
        let raise = {
            let mut st = self.state.lock().unwrap();
            if !st.enabled() {
                return;
            }
            let Some(sq) = st.sqs.get_mut(&qid) else {
                return;
            };
            if new_tail >= sq.size {
                return;
            }
            sq.tail = new_tail;
            let mut should_raise = false;
            loop {
                let (sq_addr, sq_head, sq_tail, sq_size, cqid) = {
                    let Some(sq) = st.sqs.get(&qid) else {
                        break;
                    };
                    (sq.dma_addr, sq.head, sq.tail, sq.size, sq.cqid)
                };
                if sq_head == sq_tail {
                    break;
                }
                let mut raw = [0u8; 64];
                let entry_addr = sq_addr + u64::from(sq_head) * SQE_SIZE;
                if !self.pci.dma_read_bytes(entry_addr, &mut raw) {
                    break;
                }
                let next_head = if sq_head + 1 >= sq_size {
                    0
                } else {
                    sq_head + 1
                };
                if let Some(sq) = st.sqs.get_mut(&qid) {
                    sq.head = next_head;
                }
                let sqe = NvmeSqe::from_bytes(&raw);
                let completion = if qid == 0 {
                    self.handle_admin_cmd(&mut st, &sqe)
                } else {
                    Some(self.handle_io_cmd(&st, &sqe))
                };
                if let Some((status, dw0)) = completion {
                    let cqe = NvmeCqe {
                        sqid: qid,
                        sq_head: next_head,
                        cid: sqe.cid,
                        status,
                        dw0,
                    };
                    if self.post_cqe(&mut st, cqid, cqe) {
                        should_raise = true;
                    }
                }
            }
            should_raise
        };
        if raise {
            self.pci.raise_irq();
        }
    }

    fn process_cq_doorbell(&self, qid: u16, new_head: u16) {
        let lower = {
            let mut st = self.state.lock().unwrap();
            if !st.enabled() {
                return;
            }
            if let Some(cq) = st.cqs.get_mut(&qid) {
                if new_head < cq.size {
                    cq.head = new_head;
                }
            }
            !st.has_pending_irq()
        };
        if lower {
            self.pci.lower_irq();
        }
    }

    fn bar0_read(&self, offset: u64, size: u32) -> u64 {
        let st = self.state.lock().unwrap();
        let val = match offset {
            NVME_REG_CAP => {
                if size == 8 {
                    NVME_CAP_VALUE
                } else {
                    NVME_CAP_VALUE & 0xFFFF_FFFF
                }
            }
            NVME_REG_CAP_HI => NVME_CAP_VALUE >> 32,
            NVME_REG_VS => u64::from(NVME_VS_1_4),
            NVME_REG_INTMS | NVME_REG_INTMC => u64::from(st.intms),
            NVME_REG_CC => u64::from(st.cc),
            NVME_REG_CSTS => u64::from(st.csts()),
            NVME_REG_NSSR => 0,
            NVME_REG_AQA => u64::from(st.aqa),
            NVME_REG_ASQ => {
                if size == 8 {
                    st.asq
                } else {
                    st.asq & 0xFFFF_FFFF
                }
            }
            NVME_REG_ASQ_HI => st.asq >> 32,
            NVME_REG_ACQ => {
                if size == 8 {
                    st.acq
                } else {
                    st.acq & 0xFFFF_FFFF
                }
            }
            NVME_REG_ACQ_HI => st.acq >> 32,
            _ => 0,
        };
        val & mask_for_size(size)
    }

    fn bar0_write(&self, offset: u64, size: u32, val: u64) {
        if offset >= NVME_REG_DOORBELL_BASE {
            let rel = offset - NVME_REG_DOORBELL_BASE;
            if !rel.is_multiple_of(4) {
                return;
            }
            let db_idx = rel / 4;
            let qid = (db_idx / 2) as u16;
            let is_cq = (db_idx & 1) != 0;
            let ptr = (val & 0xFFFF) as u16;
            if is_cq {
                self.process_cq_doorbell(qid, ptr);
            } else {
                self.process_sq_doorbell(qid, ptr);
            }
            return;
        }

        let mut irq_action: Option<bool> = None;
        {
            let mut st = self.state.lock().unwrap();
            match offset {
                NVME_REG_INTMS => {
                    st.intms |= val as u32;
                    if !st.has_pending_irq() {
                        irq_action = Some(false);
                    }
                }
                NVME_REG_INTMC => {
                    st.intms &= !(val as u32);
                    if st.has_pending_irq() {
                        irq_action = Some(true);
                    }
                }
                NVME_REG_CC => {
                    let prev_en = st.enabled();
                    let next_cc = val as u32;
                    let next_en = (next_cc & NVME_CC_EN) != 0;
                    if prev_en && !next_en {
                        st.reset_controller();
                        st.cc = next_cc;
                        irq_action = Some(false);
                    } else {
                        st.cc = next_cc;
                        if !prev_en && next_en {
                            st.setup_admin_queues();
                        }
                    }
                }
                NVME_REG_AQA => {
                    st.aqa = (val as u32) & 0x0FFF_0FFF;
                }
                NVME_REG_ASQ => {
                    if size == 8 {
                        st.asq = val & !0xFFF;
                    } else {
                        st.asq = (st.asq & 0xFFFF_FFFF_0000_0000)
                            | ((val & 0xFFFF_FFFF) & !0xFFF);
                    }
                }
                NVME_REG_ASQ_HI => {
                    st.asq =
                        (st.asq & 0xFFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32);
                }
                NVME_REG_ACQ => {
                    if size == 8 {
                        st.acq = val & !0xFFF;
                    } else {
                        st.acq = (st.acq & 0xFFFF_FFFF_0000_0000)
                            | ((val & 0xFFFF_FFFF) & !0xFFF);
                    }
                }
                NVME_REG_ACQ_HI => {
                    st.acq =
                        (st.acq & 0xFFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32);
                }
                _ => {}
            }
        }
        match irq_action {
            Some(true) => self.pci.raise_irq(),
            Some(false) => self.pci.lower_irq(),
            None => {}
        }
    }
}

struct NvmeBar0(Arc<NvmeController>);

impl MmioOps for NvmeBar0 {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.bar0_read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        self.0.bar0_write(offset, size, val);
    }
}

impl PciDevice for NvmeController {
    fn name(&self) -> &str {
        self.pci.name()
    }

    fn config_read(&self, offset: usize, size: u32) -> u64 {
        self.pci.config_read(offset, size)
    }

    fn config_write(&self, offset: usize, size: u32, val: u64) {
        self.pci.config_write(offset, size, val);
    }

    fn bars(&self) -> Vec<PciBarSpec> {
        self.pci.bars()
    }

    fn active_bar(&self, index: usize) -> Option<(u64, u64, PciBarKind)> {
        self.pci.active_bar(index)
    }

    fn attach_dma(&self, space: Arc<AddressSpace>) {
        self.pci.attach_dma(space);
    }

    fn attach_intx(&self, irq: InterruptSource) {
        self.pci.attach_intx(irq);
    }

    fn attach_msi(&self, sink: MsiSink) {
        self.pci.attach_msi(sink);
    }

    fn reset(&self) {
        self.state.lock().unwrap().full_reset();
        self.pci.reset();
    }
}

fn write_ascii_padded(dst: &mut [u8], src: &[u8]) {
    dst.fill(b' ');
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
}

const fn mask_for_size(size: u32) -> u64 {
    match size {
        1 => 0xFF,
        2 => 0xFFFF,
        4 => 0xFFFF_FFFF,
        8 => u64::MAX,
        _ => 0,
    }
}
