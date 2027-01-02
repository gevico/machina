//! Canonical PCIe bus, ECAM configuration space, dynamic BAR window dispatch,
//! and endpoint device contract for Machina.
//!
//! PCIe peripherals (PCIe NICs, NVMe controllers, PCIe xHCI, PCIe WiFi)
//! implement [`PciDevice`] using [`PciConfigSpace`] and attach to a
//! [`PciHostBridge`], which serves ECAM configuration accesses and routes
//! BAR MMIO windows, INTx swizzle, MSI doorbells, and DMA address spaces.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use machina_core::address::GPA;
use machina_dt::{DeviceTree, NodeId};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MmioOps;

use crate::bus::MBus;
use crate::dt::IrqDomain;
use crate::irq::InterruptSource;
use crate::mdev::MDeviceState;
use crate::typeinfo::TYPE_PCI_BUS;

/// PCIe extended configuration space size per function (4 KiB).
pub const PCI_CONFIG_SPACE_SIZE: usize = 4096;

/// Standard PCI Type 0 configuration header register offsets.
pub const PCI_VENDOR_ID: usize = 0x00;
pub const PCI_DEVICE_ID: usize = 0x02;
pub const PCI_COMMAND: usize = 0x04;
pub const PCI_STATUS: usize = 0x06;
pub const PCI_REVISION_ID: usize = 0x08;
pub const PCI_CLASS_PROG: usize = 0x09;
pub const PCI_CLASS_SUB: usize = 0x0A;
pub const PCI_CLASS_BASE: usize = 0x0B;
pub const PCI_HEADER_TYPE: usize = 0x0E;
pub const PCI_BAR0: usize = 0x10;
pub const PCI_BAR1: usize = 0x14;
pub const PCI_BAR2: usize = 0x18;
pub const PCI_BAR3: usize = 0x1C;
pub const PCI_BAR4: usize = 0x20;
pub const PCI_BAR5: usize = 0x24;
pub const PCI_SUBSYS_VENDOR_ID: usize = 0x2C;
pub const PCI_SUBSYS_ID: usize = 0x2E;
pub const PCI_CAPABILITY_LIST: usize = 0x34;
pub const PCI_INTERRUPT_LINE: usize = 0x3C;
pub const PCI_INTERRUPT_PIN: usize = 0x3D;

/// PCI Command register bit masks.
pub const PCI_CMD_IO: u16 = 1 << 0;
pub const PCI_CMD_MEMORY: u16 = 1 << 1;
pub const PCI_CMD_BUS_MASTER: u16 = 1 << 2;
pub const PCI_CMD_INTX_DISABLE: u16 = 1 << 10;

/// PCI Status register bit masks.
pub const PCI_STATUS_INTERRUPT: u16 = 1 << 3;
pub const PCI_STATUS_CAP_LIST: u16 = 1 << 4;
const PCI_STATUS_RW1C_MASK: u16 = 0xF900;

/// Standard PCI capability IDs.
pub const PCI_CAP_ID_PM: u8 = 0x01;
pub const PCI_CAP_ID_MSI: u8 = 0x05;
pub const PCI_CAP_ID_EXP: u8 = 0x10;
pub const PCI_CAP_ID_MSIX: u8 = 0x11;

/// Callback invoked when a PCIe endpoint triggers an MSI/MSI-X doorbell write.
pub type MsiSink = Arc<dyn Fn(u64, u32) + Send + Sync>;

/// Callback invoked with `(requester_id, msi_addr, msi_data)` when a PCIe
/// endpoint raises an MSI/MSI-X doorbell write.
pub type PciMsiHandler = Arc<dyn Fn(u32, u64, u32) + Send + Sync>;

/// Target MSI controller registered during devicetree probing for PCIe bridges.
pub trait PciMsiTarget: Send + Sync {
    /// Deliver an MSI write with translated `device_id`, `msi_addr`, and
    /// `msi_data` (event ID).
    fn deliver_msi(&self, device_id: u32, msi_addr: u64, msi_data: u32);
}

type DtIrqDomainTable = HashMap<(usize, usize), Weak<dyn IrqDomain>>;
type DtMsiTargetTable = HashMap<(usize, usize), Weak<dyn PciMsiTarget>>;

fn dt_irq_domains() -> &'static Mutex<DtIrqDomainTable> {
    static TABLE: OnceLock<Mutex<DtIrqDomainTable>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn dt_msi_targets() -> &'static Mutex<DtMsiTargetTable> {
    static TABLE: OnceLock<Mutex<DtMsiTargetTable>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn dt_key(tree: &DeviceTree, node: NodeId) -> (usize, usize) {
    (std::ptr::from_ref(tree) as usize, node.index())
}

/// Register a weak handle to an interrupt domain for `interrupt-map` lookups
/// during the devicetree connect phase.
pub fn register_dt_irq_domain(
    tree: &DeviceTree,
    node: NodeId,
    domain: Weak<dyn IrqDomain>,
) {
    let mut table = dt_irq_domains().lock().unwrap();
    table.retain(|_, v| v.strong_count() > 0);
    table.insert(dt_key(tree, node), domain);
}

/// Look up a previously registered interrupt domain for `(tree, node)`.
#[must_use]
pub fn lookup_dt_irq_domain(
    tree: &DeviceTree,
    node: NodeId,
) -> Option<Arc<dyn IrqDomain>> {
    let table = dt_irq_domains().lock().unwrap();
    table.get(&dt_key(tree, node)).and_then(Weak::upgrade)
}

/// Register a weak handle to an MSI controller target for `msi-map` /
/// `msi-parent` wiring during the devicetree connect phase.
pub fn register_dt_msi_target(
    tree: &DeviceTree,
    node: NodeId,
    target: Weak<dyn PciMsiTarget>,
) {
    let mut table = dt_msi_targets().lock().unwrap();
    table.retain(|_, v| v.strong_count() > 0);
    table.insert(dt_key(tree, node), target);
}

/// Look up a previously registered MSI controller target for `(tree, node)`.
#[must_use]
pub fn lookup_dt_msi_target(
    tree: &DeviceTree,
    node: NodeId,
) -> Option<Arc<dyn PciMsiTarget>> {
    let table = dt_msi_targets().lock().unwrap();
    table.get(&dt_key(tree, node)).and_then(Weak::upgrade)
}

/// Bus/Device/Function (BDF) address on a PCIe hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PciAddress {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciAddress {
    /// Construct a validated BDF address (`device < 32`, `function < 8`).
    #[must_use]
    pub const fn new(bus: u8, device: u8, function: u8) -> Option<Self> {
        if device >= 32 || function >= 8 {
            return None;
        }
        Some(Self {
            bus,
            device,
            function,
        })
    }

    /// Decode an ECAM byte offset into `(PciAddress, reg_offset)`.
    #[must_use]
    pub const fn from_ecam_offset(offset: u64) -> Option<(Self, usize)> {
        let bus = (offset >> 20) & 0xFF;
        let device = (offset >> 15) & 0x1F;
        let function = (offset >> 12) & 0x07;
        let reg = (offset & 0xFFF) as usize;
        if (offset >> 28) != 0 {
            return None;
        }
        Some((
            Self {
                bus: bus as u8,
                device: device as u8,
                function: function as u8,
            },
            reg,
        ))
    }

    /// Encode this address and `reg_offset` into an ECAM byte offset.
    #[must_use]
    pub const fn ecam_offset(self, reg_offset: usize) -> u64 {
        ((self.bus as u64) << 20)
            | ((self.device as u64) << 15)
            | ((self.function as u64) << 12)
            | ((reg_offset as u64) & 0xFFF)
    }

    /// Encode this BDF into a 16-bit PCIe Requester ID
    /// (`bus << 8 | device << 3 | function`).
    #[must_use]
    pub const fn requester_id(self) -> u32 {
        ((self.bus as u32) << 8)
            | ((self.device as u32) << 3)
            | (self.function as u32)
    }
}

/// PCI Base Address Register (BAR) decoding type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PciBarKind {
    /// 32-bit non-prefetchable MMIO BAR.
    Mem32,
    /// 64-bit non-prefetchable MMIO BAR (occupies two consecutive slots).
    Mem64,
    /// 64-bit prefetchable MMIO BAR (occupies two consecutive slots).
    Mem64Prefetch,
    /// 32-bit I/O port BAR.
    Io,
}

impl PciBarKind {
    #[must_use]
    const fn flags(self) -> u32 {
        match self {
            Self::Mem32 => 0x0,
            Self::Mem64 => 0x4,
            Self::Mem64Prefetch => 0xC,
            Self::Io => 0x1,
        }
    }

    #[must_use]
    pub const fn is_64bit(self) -> bool {
        matches!(self, Self::Mem64 | Self::Mem64Prefetch)
    }

    #[must_use]
    pub const fn is_io(self) -> bool {
        matches!(self, Self::Io)
    }
}

/// Static PCI identification fields placed into Type 0 config header.
#[derive(Debug, Clone, Copy)]
pub struct PciDeviceId {
    pub vendor_id: u16,
    pub device_id: u16,
    pub revision: u8,
    pub prog_if: u8,
    pub subclass: u8,
    pub class_code: u8,
    pub subsys_vendor_id: u16,
    pub subsys_id: u16,
    /// 0 = none, 1 = INTA#, 2 = INTB#, 3 = INTC#, 4 = INTD#.
    pub interrupt_pin: u8,
}

/// Concrete BAR registration passed from an endpoint to [`PciHostBridge`].
#[derive(Clone)]
pub struct PciBarSpec {
    pub index: usize,
    pub size: u64,
    pub kind: PciBarKind,
    pub ops: Arc<dyn MmioOps>,
}

#[derive(Debug, Clone, Copy)]
struct BarSlot {
    size: u64,
    kind: PciBarKind,
    is_upper: bool,
}

/// Standard 4 KiB PCIe Type 0 configuration space helper.
///
/// Enforces read only ID/class/capability header fields, BAR `0xFFFF_FFFF`
/// size probing (both 32-bit and 64-bit BAR pairs), Command/Status rules,
/// and clean hardware reset.
pub struct PciConfigSpace {
    id: PciDeviceId,
    data: [u8; PCI_CONFIG_SPACE_SIZE],
    bars: [Option<BarSlot>; 6],
    bar_probing: [bool; 6],
    cap_tail: Option<u8>,
    next_cap_offset: u8,
    msi_cap_offset: Option<u8>,
    msi_64bit: bool,
    msix_cap_offset: Option<u8>,
}

impl PciConfigSpace {
    /// Construct a fresh Type 0 PCIe configuration space initialized with `id`.
    #[must_use]
    pub fn new(id: PciDeviceId) -> Self {
        let mut cfg = Self {
            id,
            data: [0; PCI_CONFIG_SPACE_SIZE],
            bars: [None; 6],
            bar_probing: [false; 6],
            cap_tail: None,
            next_cap_offset: 0x40,
            msi_cap_offset: None,
            msi_64bit: false,
            msix_cap_offset: None,
        };
        cfg.init_header();
        cfg
    }

    fn init_header(&mut self) {
        self.write_u16_raw(PCI_VENDOR_ID, self.id.vendor_id);
        self.write_u16_raw(PCI_DEVICE_ID, self.id.device_id);
        self.data[PCI_REVISION_ID] = self.id.revision;
        self.data[PCI_CLASS_PROG] = self.id.prog_if;
        self.data[PCI_CLASS_SUB] = self.id.subclass;
        self.data[PCI_CLASS_BASE] = self.id.class_code;
        self.data[PCI_HEADER_TYPE] = 0x00;
        self.write_u16_raw(PCI_SUBSYS_VENDOR_ID, self.id.subsys_vendor_id);
        self.write_u16_raw(PCI_SUBSYS_ID, self.id.subsys_id);
        self.data[PCI_INTERRUPT_PIN] = self.id.interrupt_pin;
    }

    /// Declare a power of two BAR at `index` (`0..6`).
    ///
    /// Returns `false` if `index` is invalid, overlaps an existing slot, or
    /// `size` is not a power of two of at least 16 bytes (4 bytes for I/O).
    pub fn register_bar(
        &mut self,
        index: usize,
        size: u64,
        kind: PciBarKind,
    ) -> bool {
        let min_size = if kind.is_io() { 4 } else { 16 };
        if index >= 6 || size < min_size || !size.is_power_of_two() {
            return false;
        }
        if self.bars[index].is_some() {
            return false;
        }
        if kind.is_64bit() {
            if index + 1 >= 6 || self.bars[index + 1].is_some() {
                return false;
            }
            self.bars[index] = Some(BarSlot {
                size,
                kind,
                is_upper: false,
            });
            self.bars[index + 1] = Some(BarSlot {
                size,
                kind,
                is_upper: true,
            });
        } else {
            self.bars[index] = Some(BarSlot {
                size,
                kind,
                is_upper: false,
            });
        }
        self.write_u32_raw(PCI_BAR0 + index * 4, kind.flags());
        true
    }

    /// Append a PCI capability structure with `cap_id` and `payload` bytes
    /// (excluding the 2-byte `[cap_id, next_ptr]` header).
    pub fn add_capability(&mut self, cap_id: u8, payload: &[u8]) -> Option<u8> {
        let total = 2usize.checked_add(payload.len())?;
        let aligned = (total + 3) & !3;
        let offset = usize::from(self.next_cap_offset);
        if offset + aligned > 0x100 {
            return None;
        }

        self.data[offset] = cap_id;
        self.data[offset + 1] = 0;
        self.data[offset + 2..offset + 2 + payload.len()]
            .copy_from_slice(payload);

        if let Some(prev) = self.cap_tail {
            self.data[usize::from(prev) + 1] = offset as u8;
        } else {
            self.data[PCI_CAPABILITY_LIST] = offset as u8;
            let status = self.read_u16_raw(PCI_STATUS) | PCI_STATUS_CAP_LIST;
            self.write_u16_raw(PCI_STATUS, status);
        }
        self.cap_tail = Some(offset as u8);
        self.next_cap_offset = (offset + aligned) as u8;
        Some(offset as u8)
    }

    /// Append a standard MSI capability (32-bit or 64-bit message address).
    pub fn add_msi_capability(&mut self, support_64bit: bool) -> Option<u8> {
        let ctrl: u16 = if support_64bit { 1 << 7 } else { 0 };
        let payload_len = if support_64bit { 14 } else { 10 };
        let mut payload = vec![0u8; payload_len];
        payload[0..2].copy_from_slice(&ctrl.to_le_bytes());
        let off = self.add_capability(PCI_CAP_ID_MSI, &payload)?;
        self.msi_cap_offset = Some(off);
        self.msi_64bit = support_64bit;
        Some(off)
    }

    /// Append a standard MSI-X capability descriptor.
    pub fn add_msix_capability(
        &mut self,
        table_entries: u16,
        table_bar: u8,
        table_offset: u32,
        pba_bar: u8,
        pba_offset: u32,
    ) -> Option<u8> {
        let ctrl = table_entries.saturating_sub(1) & 0x07FF;
        let table_reg = (table_offset & !0x7) | u32::from(table_bar & 0x7);
        let pba_reg = (pba_offset & !0x7) | u32::from(pba_bar & 0x7);
        let mut payload = [0u8; 10];
        payload[0..2].copy_from_slice(&ctrl.to_le_bytes());
        payload[2..6].copy_from_slice(&table_reg.to_le_bytes());
        payload[6..10].copy_from_slice(&pba_reg.to_le_bytes());
        let off = self.add_capability(PCI_CAP_ID_MSIX, &payload)?;
        self.msix_cap_offset = Some(off);
        Some(off)
    }

    /// Append a minimal PCI Express Capability (version 2, endpoint type).
    pub fn add_pcie_capability(&mut self, device_type: u8) -> Option<u8> {
        let pcie_caps: u16 = 2 | (u16::from(device_type & 0xF) << 4);
        let mut payload = [0u8; 34];
        payload[0..2].copy_from_slice(&pcie_caps.to_le_bytes());
        self.add_capability(PCI_CAP_ID_EXP, &payload)
    }

    /// Read 1, 2, or 4 bytes from configuration space.
    #[must_use]
    pub fn read(&self, offset: usize, size: u32) -> u64 {
        if offset >= PCI_CONFIG_SPACE_SIZE {
            return mask_for_size(size);
        }
        // Return BAR size mask when a slot is currently being probed.
        if (PCI_BAR0..PCI_BAR0 + 24).contains(&offset)
            && offset.is_multiple_of(4)
            && size == 4
        {
            let slot = (offset - PCI_BAR0) / 4;
            if self.bar_probing[slot] {
                if let Some(bar) = self.bars[slot] {
                    let size_mask = !(bar.size - 1);
                    let word = if bar.is_upper {
                        (size_mask >> 32) as u32
                    } else {
                        (size_mask as u32) | bar.kind.flags()
                    };
                    return u64::from(word);
                }
                return 0;
            }
        }
        let mut val = 0u64;
        let len = usize::try_from(size).unwrap_or(0).min(4);
        for i in 0..len {
            let byte = self.data.get(offset + i).copied().unwrap_or(0);
            val |= u64::from(byte) << (i * 8);
        }
        val
    }

    /// Write 1, 2, or 4 bytes into configuration space with PCI RO/RW1C rules.
    pub fn write(&mut self, offset: usize, size: u32, val: u64) {
        if offset >= PCI_CONFIG_SPACE_SIZE {
            return;
        }
        // Handle 32-bit BAR writes directly to support size probing.
        if (PCI_BAR0..PCI_BAR0 + 24).contains(&offset)
            && offset.is_multiple_of(4)
            && size == 4
        {
            let slot = (offset - PCI_BAR0) / 4;
            self.write_bar_dword(slot, val as u32);
            return;
        }

        let len = usize::try_from(size).unwrap_or(0).min(4);
        for i in 0..len {
            let pos = offset + i;
            if pos >= PCI_CONFIG_SPACE_SIZE {
                break;
            }
            let byte = ((val >> (i * 8)) & 0xFF) as u8;
            self.write_byte(pos, byte);
        }
    }

    fn write_bar_dword(&mut self, slot: usize, raw: u32) {
        let Some(bar) = self.bars[slot] else {
            return;
        };
        let probe_mask = if bar.is_upper {
            0xFFFF_FFFFu32
        } else if bar.kind.is_io() {
            0xFFFF_FFFCu32
        } else {
            0xFFFF_FFF0u32
        };
        if (raw & probe_mask) == probe_mask {
            self.bar_probing[slot] = true;
            return;
        }
        self.bar_probing[slot] = false;
        let size_mask = !(bar.size - 1);
        let latched = if bar.is_upper {
            raw & ((size_mask >> 32) as u32)
        } else {
            (raw & (size_mask as u32)) | bar.kind.flags()
        };
        self.write_u32_raw(PCI_BAR0 + slot * 4, latched);
    }

    fn write_byte(&mut self, pos: usize, byte: u8) {
        match pos {
            // Vendor/Device ID, Revision/Class, Header Type, Subsystem IDs,
            // Capability Pointer, Interrupt Pin are read only.
            0x00..=0x03 | 0x08..=0x0F | 0x28..=0x3B | 0x3D..=0x3F => {}
            // Command register (low byte: IO/MEM/BME; high byte: INTx disable).
            0x04 => {
                self.data[pos] = byte & 0x07;
            }
            0x05 => {
                self.data[pos] = byte & 0x04;
            }
            // Status register: RW1C on upper error/abort status bits.
            0x06 => {
                let clear = byte & (PCI_STATUS_RW1C_MASK as u8);
                self.data[pos] &= !clear;
            }
            0x07 => {
                let clear = byte & ((PCI_STATUS_RW1C_MASK >> 8) as u8);
                self.data[pos] &= !clear;
            }
            // Interrupt line is freely writable by firmware/OS.
            0x3C => {
                self.data[pos] = byte;
            }
            // Capabilities and extended config space: keep cap ID/next RO.
            _ => {
                if self.is_cap_header_byte(pos) {
                    return;
                }
                if let Some(off) = self.msi_cap_offset {
                    if pos == usize::from(off) + 2 && self.msi_64bit {
                        self.data[pos] = byte | 0x80;
                        return;
                    }
                }
                self.data[pos] = byte;
            }
        }
    }

    fn is_cap_header_byte(&self, pos: usize) -> bool {
        let mut ptr = self.data[PCI_CAPABILITY_LIST];
        let mut guard = 0;
        while ptr >= 0x40 && guard < 48 {
            let off = usize::from(ptr);
            if pos == off || pos == off + 1 {
                return true;
            }
            ptr = self.data[off + 1];
            guard += 1;
        }
        false
    }

    /// Return the current PCI Command register value.
    #[must_use]
    pub fn command(&self) -> u16 {
        self.read_u16_raw(PCI_COMMAND)
    }

    /// Return `true` when MMIO space decoding (`COMMAND.MSE`) is enabled.
    #[must_use]
    pub fn mem_enabled(&self) -> bool {
        (self.command() & PCI_CMD_MEMORY) != 0
    }

    /// Return `true` when I/O space decoding (`COMMAND.IOSE`) is enabled.
    #[must_use]
    pub fn io_enabled(&self) -> bool {
        (self.command() & PCI_CMD_IO) != 0
    }

    /// Return `true` when DMA bus mastering (`COMMAND.BME`) is enabled.
    #[must_use]
    pub fn bus_master_enabled(&self) -> bool {
        (self.command() & PCI_CMD_BUS_MASTER) != 0
    }

    /// Return `true` when legacy INTx delivery is masked (`COMMAND.INTX_DIS`).
    #[must_use]
    pub fn intx_disabled(&self) -> bool {
        (self.command() & PCI_CMD_INTX_DISABLE) != 0
    }

    /// Return the active `(base_addr, size, kind)` of BAR `index` when its
    /// decode bit is enabled and a non zero base address has been programmed.
    #[must_use]
    pub fn active_bar(&self, index: usize) -> Option<(u64, u64, PciBarKind)> {
        let bar = self.bars.get(index).copied().flatten()?;
        if bar.is_upper {
            return None;
        }
        let decode_enabled = if bar.kind.is_io() {
            self.io_enabled()
        } else {
            self.mem_enabled()
        };
        if !decode_enabled || self.bar_probing[index] {
            return None;
        }
        let low = self.read_u32_raw(PCI_BAR0 + index * 4);
        let addr_mask = if bar.kind.is_io() { !0x3u32 } else { !0xFu32 };
        let mut base = u64::from(low & addr_mask);
        if bar.kind.is_64bit() {
            if self.bar_probing[index + 1] {
                return None;
            }
            let high = self.read_u32_raw(PCI_BAR0 + (index + 1) * 4);
            base |= u64::from(high) << 32;
        }
        if base == 0 {
            return None;
        }
        Some((base, bar.size, bar.kind))
    }

    /// Return active `(msi_address, msi_data)` when MSI is enabled.
    #[must_use]
    pub fn active_msi(&self) -> Option<(u64, u32)> {
        let off = usize::from(self.msi_cap_offset?);
        let ctrl = self.read_u16_raw(off + 2);
        if (ctrl & 1) == 0 {
            return None;
        }
        let addr_lo = self.read_u32_raw(off + 4);
        if self.msi_64bit {
            let addr_hi = self.read_u32_raw(off + 8);
            let data = self.read_u16_raw(off + 12);
            let addr = u64::from(addr_lo) | (u64::from(addr_hi) << 32);
            Some((addr, u32::from(data)))
        } else {
            let data = self.read_u16_raw(off + 8);
            Some((u64::from(addr_lo), u32::from(data)))
        }
    }

    /// Update the `Interrupt Status` bit in the PCI Status register.
    pub fn set_interrupt_status(&mut self, asserted: bool) {
        let mut status = self.read_u16_raw(PCI_STATUS);
        if asserted {
            status |= PCI_STATUS_INTERRUPT;
        } else {
            status &= !PCI_STATUS_INTERRUPT;
        }
        self.write_u16_raw(PCI_STATUS, status);
    }

    /// Reset dynamic config state (Command, BAR addresses, Interrupt Line,
    /// MSI enable) while preserving static IDs, BAR definitions, and
    /// capability headers.
    pub fn reset(&mut self) {
        self.write_u16_raw(PCI_COMMAND, 0);
        let status = self.read_u16_raw(PCI_STATUS)
            & !(PCI_STATUS_INTERRUPT | PCI_STATUS_RW1C_MASK);
        self.write_u16_raw(PCI_STATUS, status);
        self.data[PCI_INTERRUPT_LINE] = 0;
        self.bar_probing = [false; 6];
        let bars = self.bars;
        for (i, slot) in bars.iter().enumerate() {
            if let Some(bar) = slot {
                let val = if bar.is_upper { 0 } else { bar.kind.flags() };
                self.write_u32_raw(PCI_BAR0 + i * 4, val);
            }
        }
        if let Some(off) = self.msi_cap_offset {
            let off = usize::from(off);
            let ctrl = self.read_u16_raw(off + 2) & !1;
            self.write_u16_raw(off + 2, ctrl);
        }
        if let Some(off) = self.msix_cap_offset {
            let off = usize::from(off);
            let ctrl = self.read_u16_raw(off + 2) & !0xC000;
            self.write_u16_raw(off + 2, ctrl);
        }
    }

    fn read_u16_raw(&self, off: usize) -> u16 {
        u16::from_le_bytes([self.data[off], self.data[off + 1]])
    }

    fn read_u32_raw(&self, off: usize) -> u32 {
        u32::from_le_bytes([
            self.data[off],
            self.data[off + 1],
            self.data[off + 2],
            self.data[off + 3],
        ])
    }

    fn write_u16_raw(&mut self, off: usize, val: u16) {
        self.data[off..off + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u32_raw(&mut self, off: usize, val: u32) {
        self.data[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }
}

/// Trait implemented by every PCIe endpoint device model.
pub trait PciDevice: Send + Sync {
    /// Human readable device name for diagnostics and tracing.
    fn name(&self) -> &str;

    /// Read 1, 2, or 4 bytes from PCIe configuration space.
    fn config_read(&self, offset: usize, size: u32) -> u64;

    /// Write 1, 2, or 4 bytes to PCIe configuration space.
    fn config_write(&self, offset: usize, size: u32, val: u64);

    /// Return the static BAR specifications exposed by this endpoint.
    fn bars(&self) -> Vec<PciBarSpec>;

    /// Return the currently decoded `(base, size, kind)` of BAR `index`.
    fn active_bar(&self, index: usize) -> Option<(u64, u64, PciBarKind)>;

    /// Return the interrupt pin (`1..=4` for INTA..INTD, `0` for none).
    fn interrupt_pin(&self) -> u8 {
        self.config_read(PCI_INTERRUPT_PIN, 1) as u8
    }

    /// Attach the host DMA address space used when `COMMAND.BME` is set.
    fn attach_dma(&self, _space: Arc<AddressSpace>) {}

    /// Attach the swizzled legacy INTx line routed by [`PciHostBridge`].
    fn attach_intx(&self, _irq: InterruptSource) {}

    /// Attach the MSI/MSI-X doorbell callback routed by [`PciHostBridge`].
    fn attach_msi(&self, _sink: MsiSink) {}

    /// Reset endpoint registers, DMA queues, interrupts, and config space.
    fn reset(&self);
}

#[derive(Clone)]
struct ActiveBarRegion {
    base: u64,
    size: u64,
    ops: Arc<dyn MmioOps>,
}

/// PCIe Root Complex / Host Bridge managing ECAM config accesses, live BAR
/// MMIO/PIO routing, INTx swizzle, MSI doorbells, and DMA binding.
pub struct PciHostBridge {
    name: String,
    devices: RwLock<BTreeMap<PciAddress, Arc<dyn PciDevice>>>,
    active_mmio: RwLock<Vec<ActiveBarRegion>>,
    active_io: RwLock<Vec<ActiveBarRegion>>,
    intx_lines: Mutex<[Option<InterruptSource>; 4]>,
    msi_sink: Mutex<Option<MsiSink>>,
    msi_rid_handler: Mutex<Option<PciMsiHandler>>,
    dma_space: Mutex<Option<Arc<AddressSpace>>>,
}

impl PciHostBridge {
    /// Create a new PCIe host bridge named `name`.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            devices: RwLock::new(BTreeMap::new()),
            active_mmio: RwLock::new(Vec::new()),
            active_io: RwLock::new(Vec::new()),
            intx_lines: Mutex::new([None, None, None, None]),
            msi_sink: Mutex::new(None),
            msi_rid_handler: Mutex::new(None),
            dma_space: Mutex::new(None),
        })
    }

    /// Return the bridge name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Standard PCI INTx pin swizzle (`pin` in `1..=4` -> bridge slot `0..4`).
    #[must_use]
    pub const fn swizzle_intx(device: u8, pin: u8) -> usize {
        ((device as usize) + (pin.saturating_sub(1) as usize)) % 4
    }

    /// Connect bridge legacy interrupt line `slot` (`0..4` = INTA#..INTD#) and
    /// propagate to any already attached endpoints routed to `slot`.
    pub fn connect_intx(&self, slot: usize, irq: InterruptSource) {
        if slot >= 4 {
            return;
        }
        self.intx_lines.lock().unwrap()[slot] = Some(irq.clone());
        for (&addr, dev) in self.devices.read().unwrap().iter() {
            let pin = dev.interrupt_pin();
            if (1..=4).contains(&pin)
                && Self::swizzle_intx(addr.device, pin) == slot
            {
                dev.attach_intx(irq.clone());
            }
        }
    }

    /// Connect the MSI/MSI-X doorbell sink and propagate to attached endpoints.
    pub fn connect_msi(&self, sink: MsiSink) {
        *self.msi_rid_handler.lock().unwrap() = None;
        *self.msi_sink.lock().unwrap() = Some(Arc::clone(&sink));
        for dev in self.devices.read().unwrap().values() {
            dev.attach_msi(Arc::clone(&sink));
        }
    }

    /// Connect a requester-ID aware MSI/MSI-X handler and propagate per-BDF
    /// doorbell sinks to all attached endpoints.
    pub fn connect_msi_with_rid(&self, handler: PciMsiHandler) {
        *self.msi_sink.lock().unwrap() = None;
        *self.msi_rid_handler.lock().unwrap() = Some(Arc::clone(&handler));
        for (&addr, dev) in self.devices.read().unwrap().iter() {
            let rid = addr.requester_id();
            let cb = Arc::clone(&handler);
            dev.attach_msi(Arc::new(move |msi_addr, msi_data| {
                cb(rid, msi_addr, msi_data);
            }));
        }
    }

    /// Attach the machine DMA address space and propagate to all endpoints.
    pub fn attach_dma_space(&self, space: Arc<AddressSpace>) {
        *self.dma_space.lock().unwrap() = Some(Arc::clone(&space));
        for dev in self.devices.read().unwrap().values() {
            dev.attach_dma(Arc::clone(&space));
        }
    }

    /// Attach `device` at `addr` on this PCIe hierarchy.
    ///
    /// # Errors
    ///
    /// Returns an error if another device is already registered at `addr`.
    pub fn attach_device(
        &self,
        addr: PciAddress,
        device: Arc<dyn PciDevice>,
    ) -> Result<(), String> {
        {
            let mut devs = self.devices.write().unwrap();
            if devs.contains_key(&addr) {
                return Err(format!(
                    "PCI address {:02x}:{:02x}.{} is already occupied",
                    addr.bus, addr.device, addr.function
                ));
            }
            devs.insert(addr, Arc::clone(&device));
        }
        if let Some(space) = self.dma_space.lock().unwrap().clone() {
            device.attach_dma(space);
        }
        if let Some(handler) = self.msi_rid_handler.lock().unwrap().clone() {
            let rid = addr.requester_id();
            device.attach_msi(Arc::new(move |msi_addr, msi_data| {
                handler(rid, msi_addr, msi_data);
            }));
        } else if let Some(sink) = self.msi_sink.lock().unwrap().clone() {
            device.attach_msi(sink);
        }
        let pin = device.interrupt_pin();
        if (1..=4).contains(&pin) {
            let slot = Self::swizzle_intx(addr.device, pin);
            if let Some(irq) = self.intx_lines.lock().unwrap()[slot].clone() {
                device.attach_intx(irq);
            }
        }
        self.refresh_bar_mappings();
        Ok(())
    }

    /// Rebuild active MMIO and I/O BAR routing tables from all endpoints.
    pub fn refresh_bar_mappings(&self) {
        let mut mmio = Vec::new();
        let mut io = Vec::new();
        let devs = self.devices.read().unwrap();
        for dev in devs.values() {
            for spec in dev.bars() {
                if let Some((base, size, kind)) = dev.active_bar(spec.index) {
                    let region = ActiveBarRegion {
                        base,
                        size,
                        ops: spec.ops,
                    };
                    if kind.is_io() {
                        io.push(region);
                    } else {
                        mmio.push(region);
                    }
                }
            }
        }
        *self.active_mmio.write().unwrap() = mmio;
        *self.active_io.write().unwrap() = io;
    }

    /// Reset all attached PCIe endpoints and clear active BAR windows.
    pub fn reset_all(&self) {
        for dev in self.devices.read().unwrap().values() {
            dev.reset();
        }
        self.refresh_bar_mappings();
    }

    /// Dispatch a full 64-bit PCI MMIO read or write against active endpoint
    /// BAR mappings.
    #[must_use]
    pub fn dispatch_mmio(
        &self,
        addr: u64,
        size: u32,
        write_val: Option<u64>,
    ) -> u64 {
        match self.lookup_bar(addr, false) {
            Some((ops, rel)) => {
                if let Some(val) = write_val {
                    ops.write(rel, size, val);
                    0
                } else {
                    ops.read(rel, size)
                }
            }
            None => {
                if write_val.is_some() {
                    0
                } else {
                    mask_for_size(size)
                }
            }
        }
    }

    fn lookup_bar(
        &self,
        addr: u64,
        is_io: bool,
    ) -> Option<(Arc<dyn MmioOps>, u64)> {
        let table = if is_io {
            self.active_io.read().unwrap()
        } else {
            self.active_mmio.read().unwrap()
        };
        for region in table.iter() {
            if addr >= region.base
                && addr < region.base.saturating_add(region.size)
            {
                return Some((Arc::clone(&region.ops), addr - region.base));
            }
        }
        None
    }

    /// Create an [`MmioOps`] view for the ECAM configuration space region.
    #[must_use]
    pub fn ecam_mmio(self: &Arc<Self>) -> PciEcamMmio {
        PciEcamMmio {
            bridge: Arc::clone(self),
        }
    }

    /// Create an [`MmioOps`] view for a host PCI MMIO window mapped at
    /// `window_base`.
    #[must_use]
    pub fn mmio_window(self: &Arc<Self>, window_base: u64) -> PciBarWindowMmio {
        PciBarWindowMmio {
            bridge: Arc::clone(self),
            window_base,
            is_io: false,
        }
    }

    /// Create an [`MmioOps`] view for a host PCI I/O window mapped at
    /// `window_base`.
    #[must_use]
    pub fn io_window(self: &Arc<Self>, window_base: u64) -> PciBarWindowMmio {
        PciBarWindowMmio {
            bridge: Arc::clone(self),
            window_base,
            is_io: true,
        }
    }
}

impl MBus for PciHostBridge {
    fn bus_name(&self) -> &str {
        &self.name
    }

    fn bus_type(&self) -> &'static str {
        TYPE_PCI_BUS
    }

    fn child_count(&self) -> usize {
        self.devices.read().unwrap().len()
    }

    fn reset_bus(&self) {
        self.reset_all();
    }
}

/// Reusable parent base class (`TYPE_PCI_DEVICE`) for PCIe endpoint models.
///
/// Concrete PCIe chip IPs (such as `e1000e`, `rtl8169`, NVMe, PCIe xHCI, or
/// PCIe WiFi) embed `PciDeviceBase` to inherit standard ECAM config space,
/// BAR probing, `COMMAND.BME` gated DMA helpers, and automatic MSI/INTx
/// interrupt delivery, leaving only chip specific BAR registers and vendor
/// extensions for the subclass.
pub struct PciDeviceBase {
    name: String,
    device: Mutex<MDeviceState>,
    config: Mutex<PciConfigSpace>,
    bars: Mutex<Vec<PciBarSpec>>,
    dma: Mutex<Option<Arc<AddressSpace>>>,
    intx: Mutex<Option<InterruptSource>>,
    msi: Mutex<Option<MsiSink>>,
}

impl PciDeviceBase {
    /// Construct a fresh PCIe endpoint base class with static `id`.
    #[must_use]
    pub fn new(name: impl Into<String>, id: PciDeviceId) -> Self {
        let name = name.into();
        Self {
            device: Mutex::new(MDeviceState::new(&name)),
            name,
            config: Mutex::new(PciConfigSpace::new(id)),
            bars: Mutex::new(Vec::new()),
            dma: Mutex::new(None),
            intx: Mutex::new(None),
            msi: Mutex::new(None),
        }
    }

    /// Return the endpoint instance name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Borrow the underlying MOM device state under lock.
    pub fn with_device_state<T>(
        &self,
        f: impl FnOnce(&MDeviceState) -> T,
    ) -> T {
        f(&self.device.lock().unwrap())
    }

    /// Register a BAR both in PCI configuration space and in the host bridge
    /// dispatch table.
    pub fn register_bar(
        &self,
        index: usize,
        size: u64,
        kind: PciBarKind,
        ops: Arc<dyn MmioOps>,
    ) -> bool {
        if !self.config.lock().unwrap().register_bar(index, size, kind) {
            return false;
        }
        self.bars.lock().unwrap().push(PciBarSpec {
            index,
            size,
            kind,
            ops,
        });
        true
    }

    /// Append a standard MSI capability to this endpoint's config space.
    pub fn add_msi_capability(&self, support_64bit: bool) -> Option<u8> {
        self.config
            .lock()
            .unwrap()
            .add_msi_capability(support_64bit)
    }

    /// Append a standard MSI-X capability to this endpoint's config space.
    pub fn add_msix_capability(
        &self,
        table_entries: u16,
        table_bar: u8,
        table_offset: u32,
        pba_bar: u8,
        pba_offset: u32,
    ) -> Option<u8> {
        self.config.lock().unwrap().add_msix_capability(
            table_entries,
            table_bar,
            table_offset,
            pba_bar,
            pba_offset,
        )
    }

    /// Append a PCI Express capability structure.
    pub fn add_pcie_capability(&self, device_type: u8) -> Option<u8> {
        self.config.lock().unwrap().add_pcie_capability(device_type)
    }

    /// Append a custom or vendor specific PCI capability structure.
    pub fn add_capability(&self, cap_id: u8, payload: &[u8]) -> Option<u8> {
        self.config.lock().unwrap().add_capability(cap_id, payload)
    }

    /// Read from configuration space.
    #[must_use]
    pub fn config_read(&self, offset: usize, size: u32) -> u64 {
        self.config.lock().unwrap().read(offset, size)
    }

    /// Write to configuration space.
    pub fn config_write(&self, offset: usize, size: u32, val: u64) {
        self.config.lock().unwrap().write(offset, size, val);
    }

    /// Return all registered BAR specifications.
    #[must_use]
    pub fn bars(&self) -> Vec<PciBarSpec> {
        self.bars.lock().unwrap().clone()
    }

    /// Return the currently decoded `(base, size, kind)` of BAR `index`.
    #[must_use]
    pub fn active_bar(&self, index: usize) -> Option<(u64, u64, PciBarKind)> {
        self.config.lock().unwrap().active_bar(index)
    }

    /// Return `true` when `COMMAND.BME` enables Bus Master DMA.
    #[must_use]
    pub fn bus_master_enabled(&self) -> bool {
        self.config.lock().unwrap().bus_master_enabled()
    }

    /// Attach guest DMA address space.
    pub fn attach_dma(&self, space: Arc<AddressSpace>) {
        *self.dma.lock().unwrap() = Some(space);
    }

    /// Attach swizzled INTx output line.
    pub fn attach_intx(&self, irq: InterruptSource) {
        *self.intx.lock().unwrap() = Some(irq);
    }

    /// Attach MSI doorbell callback.
    pub fn attach_msi(&self, sink: MsiSink) {
        *self.msi.lock().unwrap() = Some(sink);
    }

    /// Read guest memory over DMA; returns `false` when `COMMAND.BME == 0`
    /// or no DMA address space is attached.
    #[must_use]
    pub fn dma_read_bytes(&self, addr: u64, dst: &mut [u8]) -> bool {
        if !self.bus_master_enabled() {
            return false;
        }
        let Some(space) = self.dma.lock().unwrap().clone() else {
            return false;
        };
        space.read_bytes(GPA::new(addr), dst)
    }

    /// Write guest memory over DMA; returns `false` when `COMMAND.BME == 0`
    /// or no DMA address space is attached.
    #[must_use]
    pub fn dma_write_bytes(&self, addr: u64, src: &[u8]) -> bool {
        if !self.bus_master_enabled() {
            return false;
        }
        let Some(space) = self.dma.lock().unwrap().clone() else {
            return false;
        };
        space.write_bytes(GPA::new(addr), src)
    }

    /// Assert an endpoint interrupt: fires an MSI doorbell if MSI is enabled
    /// and a sink is attached, otherwise updates `STATUS.INTERRUPT` and drives
    /// INTx unless masked by `COMMAND.INTX_DIS`.
    pub fn raise_irq(&self) {
        let (msi_cfg, intx_dis) = {
            let mut cfg = self.config.lock().unwrap();
            let msi = cfg.active_msi();
            let dis = cfg.intx_disabled();
            if msi.is_none() {
                cfg.set_interrupt_status(true);
            }
            (msi, dis)
        };
        if let Some((addr, data)) = msi_cfg {
            if let Some(sink) = self.msi.lock().unwrap().clone() {
                sink(addr, data);
                return;
            }
        }
        if !intx_dis {
            if let Some(irq) = self.intx.lock().unwrap().clone() {
                irq.raise();
            }
        }
    }

    /// Deassert legacy INTx and clear `STATUS.INTERRUPT`.
    pub fn lower_irq(&self) {
        self.config.lock().unwrap().set_interrupt_status(false);
        if let Some(irq) = self.intx.lock().unwrap().clone() {
            irq.lower();
        }
    }

    /// Lower interrupts and reset PCI configuration space back to power on
    /// defaults.
    pub fn reset(&self) {
        self.lower_irq();
        self.config.lock().unwrap().reset();
    }
}

/// ECAM configuration space MMIO handler backed by [`PciHostBridge`].
pub struct PciEcamMmio {
    bridge: Arc<PciHostBridge>,
}

impl MmioOps for PciEcamMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        let Some((addr, reg)) = PciAddress::from_ecam_offset(offset) else {
            return mask_for_size(size);
        };
        let dev = self.bridge.devices.read().unwrap().get(&addr).cloned();
        match dev {
            Some(dev) => dev.config_read(reg, size),
            None => mask_for_size(size),
        }
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        let Some((addr, reg)) = PciAddress::from_ecam_offset(offset) else {
            return;
        };
        let dev = self.bridge.devices.read().unwrap().get(&addr).cloned();
        if let Some(dev) = dev {
            dev.config_write(reg, size, val);
            if reg <= PCI_BAR5 + 3 {
                self.bridge.refresh_bar_mappings();
            }
        }
    }
}

/// Outbound PCI BAR MMIO/PIO window dispatcher backed by [`PciHostBridge`].
pub struct PciBarWindowMmio {
    bridge: Arc<PciHostBridge>,
    window_base: u64,
    is_io: bool,
}

impl PciBarWindowMmio {
    fn lookup(&self, offset: u64) -> Option<(Arc<dyn MmioOps>, u64)> {
        let addr = self.window_base.checked_add(offset)?;
        self.bridge.lookup_bar(addr, self.is_io)
    }
}

impl MmioOps for PciBarWindowMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        match self.lookup(offset) {
            Some((ops, rel)) => ops.read(rel, size),
            None => mask_for_size(size),
        }
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        if let Some((ops, rel)) = self.lookup(offset) {
            ops.write(rel, size, val);
        }
    }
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
