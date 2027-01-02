//! VirtIO 1.0 Modern PCI transport (`VirtioPciTransport`) built on
//! [`PciDeviceBase`].
//!
//! Wraps any [`VirtioDevice`] backend (Block, Net, GPU, Input, ...) into a
//! standard VirtIO 1.0 PCIe endpoint (`Vendor 0x1AF4`,
//! `Device 0x1040 + device_id`) exposing the four canonical Vendor Specific
//! PCI capability regions (`COMMON_CFG`, `NOTIFY_CFG`, `ISR_CFG`,
//! `DEVICE_CFG`) inside BAR4.

use std::sync::{Arc, Mutex};

use machina_hw_core::irq::InterruptSource;
use machina_hw_core::pci::{
    MsiSink, PciBarKind, PciBarSpec, PciDevice, PciDeviceBase, PciDeviceId,
};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MmioOps;

use crate::queue::{VirtQueue, MAX_QUEUE_SIZE};
use crate::VirtioDevice;

/// VirtIO PCI Vendor ID (`Red Hat / Qumranet`).
pub const VIRTIO_PCI_VENDOR_ID: u16 = 0x1AF4;
/// Base modern VirtIO 1.0 PCI Device ID (`0x1040 + virtio_device_id`).
pub const VIRTIO_PCI_DEVICE_BASE: u16 = 0x1040;
/// Vendor Specific PCI Capability ID used by VirtIO 1.0 PCI.
pub const PCI_CAP_ID_VNDR: u8 = 0x09;

/// VirtIO 1.0 PCI capability `cfg_type` values.
pub const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
pub const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
pub const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
pub const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

/// BAR index and total MMIO window size holding all four VirtIO PCI regions.
pub const VIRTIO_PCI_BAR_INDEX: usize = 4;
pub const VIRTIO_PCI_BAR_SIZE: u64 = 0x4000;

/// Offsets inside BAR4 for the four standard VirtIO 1.0 regions.
pub const VIRTIO_PCI_COMMON_OFF: u64 = 0x0000;
pub const VIRTIO_PCI_NOTIFY_OFF: u64 = 0x1000;
pub const VIRTIO_PCI_ISR_OFF: u64 = 0x2000;
pub const VIRTIO_PCI_DEVICE_OFF: u64 = 0x3000;
pub const VIRTIO_PCI_NOTIFY_MULTIPLIER: u32 = 4;

// `virtio_pci_common_cfg` field offsets.
pub const COMMON_DFSELECT: u64 = 0x00;
pub const COMMON_DF: u64 = 0x04;
pub const COMMON_GFSELECT: u64 = 0x08;
pub const COMMON_GF: u64 = 0x0C;
pub const COMMON_MSIX_CONFIG: u64 = 0x10;
pub const COMMON_NUM_QUEUES: u64 = 0x12;
pub const COMMON_STATUS: u64 = 0x14;
pub const COMMON_CFGGENERATION: u64 = 0x15;
pub const COMMON_Q_SELECT: u64 = 0x16;
pub const COMMON_Q_SIZE: u64 = 0x18;
pub const COMMON_Q_MSIX: u64 = 0x1A;
pub const COMMON_Q_ENABLE: u64 = 0x1C;
pub const COMMON_Q_NOFF: u64 = 0x1E;
pub const COMMON_Q_DESCLO: u64 = 0x20;
pub const COMMON_Q_DESCHI: u64 = 0x24;
pub const COMMON_Q_AVAILLO: u64 = 0x28;
pub const COMMON_Q_AVAILHI: u64 = 0x2C;
pub const COMMON_Q_USEDLO: u64 = 0x30;
pub const COMMON_Q_USEDHI: u64 = 0x34;

const VIRTIO_F_VERSION_1: u64 = 1u64 << 32;
const VIRTIO_STATUS_DRIVER_OK: u8 = 4;
const VIRTIO_STATUS_FEATURES_OK: u8 = 8;
const COMMON_CFG_SIZE: usize = 0x38;

struct VirtioPciState {
    device: Box<dyn VirtioDevice>,
    dma_space: Option<Arc<AddressSpace>>,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    msix_config: u16,
    device_status: u8,
    config_generation: u8,
    queue_select: u16,
    queues: Vec<VirtQueue>,
    queue_msix: Vec<u16>,
    isr_status: u8,
}

impl VirtioPciState {
    fn reset_queues(queues: &mut [VirtQueue]) {
        for q in queues {
            q.reset();
            q.num = MAX_QUEUE_SIZE;
        }
    }

    fn reset(&mut self) {
        self.device_feature_select = 0;
        self.driver_feature_select = 0;
        self.driver_features = 0;
        self.msix_config = 0xFFFF;
        self.device_status = 0;
        self.queue_select = 0;
        Self::reset_queues(&mut self.queues);
        self.queue_msix.fill(0xFFFF);
        self.isr_status = 0;
        self.device.reset();
    }

    fn snapshot_common(&self) -> [u8; COMMON_CFG_SIZE] {
        let mut buf = [0u8; COMMON_CFG_SIZE];
        let feats = self.device.features() | VIRTIO_F_VERSION_1;
        let df_word = match self.device_feature_select {
            0 => (feats & 0xFFFF_FFFF) as u32,
            1 => ((feats >> 32) & 0xFFFF_FFFF) as u32,
            _ => 0,
        };
        let gf_word = match self.driver_feature_select {
            0 => (self.driver_features & 0xFFFF_FFFF) as u32,
            1 => ((self.driver_features >> 32) & 0xFFFF_FFFF) as u32,
            _ => 0,
        };
        buf[0x00..0x04]
            .copy_from_slice(&self.device_feature_select.to_le_bytes());
        buf[0x04..0x08].copy_from_slice(&df_word.to_le_bytes());
        buf[0x08..0x0C]
            .copy_from_slice(&self.driver_feature_select.to_le_bytes());
        buf[0x0C..0x10].copy_from_slice(&gf_word.to_le_bytes());
        buf[0x10..0x12].copy_from_slice(&self.msix_config.to_le_bytes());
        buf[0x12..0x14]
            .copy_from_slice(&(self.queues.len() as u16).to_le_bytes());
        buf[0x14] = self.device_status;
        buf[0x15] = self.config_generation;
        buf[0x16..0x18].copy_from_slice(&self.queue_select.to_le_bytes());

        let qsel = usize::from(self.queue_select);
        if let Some(q) = self.queues.get(qsel) {
            let msix = self.queue_msix.get(qsel).copied().unwrap_or(0xFFFF);
            buf[0x18..0x1A].copy_from_slice(&(q.num as u16).to_le_bytes());
            buf[0x1A..0x1C].copy_from_slice(&msix.to_le_bytes());
            buf[0x1C..0x1E].copy_from_slice(&u16::from(q.ready).to_le_bytes());
            buf[0x1E..0x20].copy_from_slice(&self.queue_select.to_le_bytes());
            buf[0x20..0x28].copy_from_slice(&q.desc_addr.to_le_bytes());
            buf[0x28..0x30].copy_from_slice(&q.avail_addr.to_le_bytes());
            buf[0x30..0x38].copy_from_slice(&q.used_addr.to_le_bytes());
        } else {
            buf[0x1A..0x1C].copy_from_slice(&0xFFFFu16.to_le_bytes());
        }
        buf
    }

    fn apply_common_field(
        &mut self,
        field_off: usize,
        raw: u32,
        should_lower_irq: &mut bool,
    ) {
        let qsel = usize::from(self.queue_select);
        match field_off as u64 {
            COMMON_DFSELECT => self.device_feature_select = raw,
            COMMON_GFSELECT => self.driver_feature_select = raw,
            COMMON_GF => {
                if self.driver_feature_select == 0 {
                    self.driver_features = (self.driver_features
                        & 0xFFFF_FFFF_0000_0000)
                        | u64::from(raw);
                } else if self.driver_feature_select == 1 {
                    self.driver_features = (self.driver_features & 0xFFFF_FFFF)
                        | (u64::from(raw) << 32);
                }
                let acked = self.driver_features;
                self.device.ack_features(acked);
            }
            COMMON_MSIX_CONFIG => self.msix_config = raw as u16,
            COMMON_STATUS => {
                let s = raw as u8;
                if s == 0 {
                    self.reset();
                    *should_lower_irq = true;
                } else {
                    let prev = self.device_status;
                    self.device_status = s;
                    if (s & VIRTIO_STATUS_FEATURES_OK) != 0
                        && (prev & VIRTIO_STATUS_FEATURES_OK) == 0
                    {
                        let acked = self.driver_features;
                        self.device.ack_features(acked);
                    }
                }
            }
            COMMON_Q_SELECT => self.queue_select = raw as u16,
            COMMON_Q_SIZE => {
                if let Some(q) = self.queues.get_mut(qsel) {
                    let v = raw & 0xFFFF;
                    if v == 0 {
                        q.num = 0;
                    } else if v.is_power_of_two() {
                        q.num = v.min(MAX_QUEUE_SIZE);
                    }
                }
            }
            COMMON_Q_MSIX => {
                if let Some(v) = self.queue_msix.get_mut(qsel) {
                    *v = raw as u16;
                }
            }
            COMMON_Q_ENABLE => {
                if let Some(q) = self.queues.get_mut(qsel) {
                    q.ready = (raw & 1) != 0;
                }
            }
            COMMON_Q_DESCLO => {
                if let Some(q) = self.queues.get_mut(qsel) {
                    q.desc_addr =
                        (q.desc_addr & 0xFFFF_FFFF_0000_0000) | u64::from(raw);
                }
            }
            COMMON_Q_DESCHI => {
                if let Some(q) = self.queues.get_mut(qsel) {
                    q.desc_addr =
                        (q.desc_addr & 0xFFFF_FFFF) | (u64::from(raw) << 32);
                }
            }
            COMMON_Q_AVAILLO => {
                if let Some(q) = self.queues.get_mut(qsel) {
                    q.avail_addr =
                        (q.avail_addr & 0xFFFF_FFFF_0000_0000) | u64::from(raw);
                }
            }
            COMMON_Q_AVAILHI => {
                if let Some(q) = self.queues.get_mut(qsel) {
                    q.avail_addr =
                        (q.avail_addr & 0xFFFF_FFFF) | (u64::from(raw) << 32);
                }
            }
            COMMON_Q_USEDLO => {
                if let Some(q) = self.queues.get_mut(qsel) {
                    q.used_addr =
                        (q.used_addr & 0xFFFF_FFFF_0000_0000) | u64::from(raw);
                }
            }
            COMMON_Q_USEDHI => {
                if let Some(q) = self.queues.get_mut(qsel) {
                    q.used_addr =
                        (q.used_addr & 0xFFFF_FFFF) | (u64::from(raw) << 32);
                }
            }
            _ => {}
        }
    }
}

/// Writable fields inside `virtio_pci_common_cfg` as `(offset, byte_len)`.
const COMMON_WRITABLE_FIELDS: &[(usize, usize)] = &[
    (COMMON_DFSELECT as usize, 4),
    (COMMON_GFSELECT as usize, 4),
    (COMMON_GF as usize, 4),
    (COMMON_MSIX_CONFIG as usize, 2),
    (COMMON_STATUS as usize, 1),
    (COMMON_Q_SELECT as usize, 2),
    (COMMON_Q_SIZE as usize, 2),
    (COMMON_Q_MSIX as usize, 2),
    (COMMON_Q_ENABLE as usize, 2),
    (COMMON_Q_DESCLO as usize, 4),
    (COMMON_Q_DESCHI as usize, 4),
    (COMMON_Q_AVAILLO as usize, 4),
    (COMMON_Q_AVAILHI as usize, 4),
    (COMMON_Q_USEDLO as usize, 4),
    (COMMON_Q_USEDHI as usize, 4),
];

/// VirtIO 1.0 Modern PCIe endpoint wrapping any [`VirtioDevice`].
pub struct VirtioPciTransport {
    pci: PciDeviceBase,
    state: Mutex<VirtioPciState>,
}

impl VirtioPciTransport {
    /// Wrap `device` into a VirtIO 1.0 Modern PCI endpoint named `name`.
    #[must_use]
    pub fn new(name: &str, device: Box<dyn VirtioDevice>) -> Arc<Self> {
        let virtio_id = device.device_id() as u16;
        let (class_code, subclass) = match virtio_id {
            1 => (0x02, 0x00),  // Network controller
            2 => (0x01, 0x00),  // Mass storage (SCSI/Block)
            16 => (0x03, 0x80), // Display controller
            18 => (0x09, 0x80), // Input controller
            _ => (0x00, 0xFF),
        };
        let pci = PciDeviceBase::new(
            name,
            PciDeviceId {
                vendor_id: VIRTIO_PCI_VENDOR_ID,
                device_id: VIRTIO_PCI_DEVICE_BASE + virtio_id,
                revision: 0x01,
                prog_if: 0x00,
                subclass,
                class_code,
                subsys_vendor_id: VIRTIO_PCI_VENDOR_ID,
                subsys_id: 0x0040 + virtio_id,
                interrupt_pin: 1,
            },
        );
        // Append standard VirtIO 1.0 Vendor Specific capabilities + MSI + PCIe.
        append_virtio_cap(
            &pci,
            VIRTIO_PCI_CAP_COMMON_CFG,
            VIRTIO_PCI_BAR_INDEX as u8,
            VIRTIO_PCI_COMMON_OFF as u32,
            0x1000,
            None,
        );
        append_virtio_cap(
            &pci,
            VIRTIO_PCI_CAP_NOTIFY_CFG,
            VIRTIO_PCI_BAR_INDEX as u8,
            VIRTIO_PCI_NOTIFY_OFF as u32,
            0x1000,
            Some(VIRTIO_PCI_NOTIFY_MULTIPLIER),
        );
        append_virtio_cap(
            &pci,
            VIRTIO_PCI_CAP_ISR_CFG,
            VIRTIO_PCI_BAR_INDEX as u8,
            VIRTIO_PCI_ISR_OFF as u32,
            0x1000,
            None,
        );
        append_virtio_cap(
            &pci,
            VIRTIO_PCI_CAP_DEVICE_CFG,
            VIRTIO_PCI_BAR_INDEX as u8,
            VIRTIO_PCI_DEVICE_OFF as u32,
            0x1000,
            None,
        );
        let _ = pci.add_msi_capability(true);
        let _ = pci.add_pcie_capability(0);

        let nq = device.num_queues().max(1);
        let mut queues: Vec<VirtQueue> =
            (0..nq).map(|_| VirtQueue::new()).collect();
        VirtioPciState::reset_queues(&mut queues);
        let state = VirtioPciState {
            device,
            dma_space: None,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            msix_config: 0xFFFF,
            device_status: 0,
            config_generation: 0,
            queue_select: 0,
            queues,
            queue_msix: vec![0xFFFF; nq],
            isr_status: 0,
        };

        let transport = Arc::new(Self {
            pci,
            state: Mutex::new(state),
        });
        let _ = transport.pci.register_bar(
            VIRTIO_PCI_BAR_INDEX,
            VIRTIO_PCI_BAR_SIZE,
            PciBarKind::Mem32,
            Arc::new(VirtioPciBar(Arc::clone(&transport))),
        );
        transport
    }

    fn read_common(&self, offset: u64, size: u32) -> u64 {
        let len = usize::try_from(size).unwrap_or(0).min(8);
        if len == 0 || offset >= COMMON_CFG_SIZE as u64 {
            return 0;
        }
        let snap = self.state.lock().unwrap().snapshot_common();
        let off = offset as usize;
        let mut out = 0u64;
        for i in 0..len {
            let b = snap.get(off + i).copied().unwrap_or(0);
            out |= u64::from(b) << (i * 8);
        }
        out
    }

    fn write_common(&self, offset: u64, size: u32, val: u64) {
        let len = usize::try_from(size).unwrap_or(0).min(8);
        if len == 0 || offset >= COMMON_CFG_SIZE as u64 {
            return;
        }
        let w_start = offset as usize;
        let w_end = w_start.saturating_add(len);
        let val_bytes = val.to_le_bytes();
        let mut should_lower_irq = false;
        {
            let mut st = self.state.lock().unwrap();
            for &(f_off, f_len) in COMMON_WRITABLE_FIELDS {
                let f_end = f_off + f_len;
                let ov_start = w_start.max(f_off);
                let ov_end = w_end.min(f_end);
                if ov_start >= ov_end {
                    continue;
                }
                let snap = st.snapshot_common();
                let mut field_bytes = [0u8; 4];
                field_bytes[..f_len].copy_from_slice(&snap[f_off..f_end]);
                field_bytes[(ov_start - f_off)..(ov_end - f_off)]
                    .copy_from_slice(
                        &val_bytes[(ov_start - w_start)..(ov_end - w_start)],
                    );
                let raw = u32::from_le_bytes(field_bytes);
                st.apply_common_field(f_off, raw, &mut should_lower_irq);
            }
        }
        if should_lower_irq {
            self.pci.lower_irq();
        }
    }

    fn handle_notify(&self, queue_idx: u32) {
        if !self.pci.bus_master_enabled() {
            return;
        }
        let raise = {
            let mut st = self.state.lock().unwrap();
            if (st.device_status & VIRTIO_STATUS_DRIVER_OK) == 0 {
                return;
            }
            let Some(space) = st.dma_space.clone() else {
                return;
            };
            let idx = queue_idx as usize;
            if idx >= st.queues.len()
                || !st.queues[idx].ready
                || st.queues[idx].num == 0
            {
                return;
            }
            let VirtioPciState {
                ref mut device,
                ref mut queues,
                ref mut isr_status,
                ..
            } = *st;
            let used_before = queues[idx].read_used_idx_space(&space);
            let processed =
                device.handle_queue_space(queue_idx, &mut queues[idx], &space);
            let used_after = queues[idx].read_used_idx_space(&space);
            if processed > 0 || used_after != used_before {
                *isr_status |= 1;
                true
            } else {
                false
            }
        };
        if raise {
            self.pci.raise_irq();
        }
    }

    /// Trigger queue processing from a host-side event producer (for example,
    /// keyboard or pointer input injection) and signal the guest when the used
    /// ring advances.
    pub fn kick_queue(&self, queue_idx: u32) {
        self.handle_notify(queue_idx);
    }

    fn bar_read(&self, offset: u64, size: u32) -> u64 {
        if offset < VIRTIO_PCI_NOTIFY_OFF {
            self.read_common(offset - VIRTIO_PCI_COMMON_OFF, size)
        } else if offset < VIRTIO_PCI_ISR_OFF {
            0
        } else if offset < VIRTIO_PCI_DEVICE_OFF {
            if offset != VIRTIO_PCI_ISR_OFF {
                return 0;
            }
            let isr = {
                let mut st = self.state.lock().unwrap();
                let v = st.isr_status;
                st.isr_status = 0;
                v
            };
            self.pci.lower_irq();
            u64::from(isr) & mask_for_size(size)
        } else {
            let dev_off = offset - VIRTIO_PCI_DEVICE_OFF;
            let st = self.state.lock().unwrap();
            st.device.config_read(dev_off, size) & mask_for_size(size)
        }
    }

    fn bar_write(&self, offset: u64, size: u32, val: u64) {
        if offset < VIRTIO_PCI_NOTIFY_OFF {
            self.write_common(offset - VIRTIO_PCI_COMMON_OFF, size, val);
        } else if offset < VIRTIO_PCI_ISR_OFF {
            let rel = offset - VIRTIO_PCI_NOTIFY_OFF;
            let queue_idx = if rel == 0 {
                (val & 0xFFFF) as u32
            } else {
                (rel / u64::from(VIRTIO_PCI_NOTIFY_MULTIPLIER)) as u32
            };
            self.handle_notify(queue_idx);
        } else if offset >= VIRTIO_PCI_DEVICE_OFF {
            let dev_off = offset - VIRTIO_PCI_DEVICE_OFF;
            self.state.lock().unwrap().device.config_write(
                dev_off,
                size,
                val & mask_for_size(size),
            );
        }
    }
}

struct VirtioPciBar(Arc<VirtioPciTransport>);

impl MmioOps for VirtioPciBar {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.bar_read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        self.0.bar_write(offset, size, val);
    }
}

impl PciDevice for VirtioPciTransport {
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
        self.pci.attach_dma(Arc::clone(&space));
        self.state.lock().unwrap().dma_space = Some(space);
    }

    fn attach_intx(&self, irq: InterruptSource) {
        self.pci.attach_intx(irq);
    }

    fn attach_msi(&self, sink: MsiSink) {
        self.pci.attach_msi(sink);
    }

    fn reset(&self) {
        self.state.lock().unwrap().reset();
        self.pci.reset();
    }
}

fn append_virtio_cap(
    pci: &PciDeviceBase,
    cfg_type: u8,
    bar: u8,
    offset: u32,
    length: u32,
    notify_multiplier: Option<u32>,
) {
    let cap_len: u8 = if notify_multiplier.is_some() { 20 } else { 16 };
    let mut payload = Vec::with_capacity(usize::from(cap_len) - 2);
    payload.push(cap_len);
    payload.push(cfg_type);
    payload.push(bar);
    payload.push(0); // id
    payload.extend_from_slice(&[0, 0]); // padding
    payload.extend_from_slice(&offset.to_le_bytes());
    payload.extend_from_slice(&length.to_le_bytes());
    if let Some(mult) = notify_multiplier {
        payload.extend_from_slice(&mult.to_le_bytes());
    }
    let _ = pci.add_capability(PCI_CAP_ID_VNDR, &payload);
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
