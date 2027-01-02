//! Reference PCIe Ethernet NIC subclass (`machina,pci-nic`) built by
//! composing [`PciDeviceBase`], [`NetDeviceBase`], [`MdioBus`], and
//! [`GenericPhy`].
//!
//! Demonstrates the canonical parent-class modeling pattern: PCIe ECAM/BAR/
//! MSI/BME handling comes from [`PciDeviceBase`], L2 MAC filtering and stats
//! come from [`NetDeviceBase`], Clause 22 PHY registers come from
//! [`MdioBus`] + [`GenericPhy`], and this chip implements only its BAR0
//! [`RegisterBank`] and DMA TX/RX registers.

use std::sync::Arc;

use machina_core::device_cell::DeviceRegs;
use machina_hw_core::irq::InterruptSource;
#[cfg(unix)]
use machina_hw_core::net::NetBackend;
use machina_hw_core::net::{
    GenericPhy, MdioBus, MdioPhy, NetDeviceBase, NetStats, DEFAULT_MAC,
};
use machina_hw_core::pci::{
    MsiSink, PciBarKind, PciBarSpec, PciDevice, PciDeviceBase, PciDeviceId,
};
use machina_hw_core::regbank::{
    FieldAccess, FieldSpec, RegWidth, RegisterBank, RegisterSpec,
};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MmioOps;

/// PCIe Vendor/Device ID for the Machina reference PCIe NIC.
pub const PCI_NIC_VENDOR_ID: u16 = 0x1AF4;
pub const PCI_NIC_DEVICE_ID: u16 = 0x1041;
/// BAR0 MMIO window size (4 KiB).
pub const PCI_NIC_BAR0_SIZE: u64 = 0x1000;
/// Default Clause 22 PHY ID advertised on MDIO address 1.
pub const PCI_NIC_PHY_ID: u32 = 0x001C_C916;

// BAR0 register offsets.
pub const REG_CTRL: u64 = 0x00;
pub const REG_STATUS: u64 = 0x04;
pub const REG_MAC_LO: u64 = 0x08;
pub const REG_MAC_HI: u64 = 0x0C;
pub const REG_MDIC: u64 = 0x10;
pub const REG_TX_ADDR_LO: u64 = 0x20;
pub const REG_TX_ADDR_HI: u64 = 0x24;
pub const REG_TX_LEN: u64 = 0x28;
pub const REG_TX_CMD: u64 = 0x2C;
pub const REG_RX_ADDR_LO: u64 = 0x30;
pub const REG_RX_ADDR_HI: u64 = 0x34;
pub const REG_RX_LEN: u64 = 0x38;
pub const REG_RX_CMD: u64 = 0x3C;
pub const REG_ISR: u64 = 0x40;
pub const REG_IER: u64 = 0x44;

/// CTRL bits.
pub const CTRL_TX_EN: u32 = 1 << 0;
pub const CTRL_RX_EN: u32 = 1 << 1;
pub const CTRL_PROMISC: u32 = 1 << 2;
pub const CTRL_RST: u32 = 1 << 31;

/// STATUS bits.
pub const STATUS_LINK_UP: u32 = 1 << 0;
pub const STATUS_TX_DONE: u32 = 1 << 1;
pub const STATUS_RX_READY: u32 = 1 << 2;

/// MDIC register bit fields (compatible with standard MDIO control word).
pub const MDIC_DATA_MASK: u32 = 0xFFFF;
pub const MDIC_REG_SHIFT: u32 = 16;
pub const MDIC_PHY_SHIFT: u32 = 21;
pub const MDIC_OP_WRITE: u32 = 1 << 26;
pub const MDIC_OP_READ: u32 = 2 << 26;
pub const MDIC_READY: u32 = 1 << 28;

/// ISR/IER bits.
pub const IRQ_TX_DONE: u32 = 1 << 0;
pub const IRQ_RX_DONE: u32 = 1 << 1;

const MAX_FRAME_LEN: usize = 2048;

struct PciNicRegs {
    bank: RegisterBank,
    last_tx_frame: Vec<u8>,
}

impl PciNicRegs {
    fn new(name: &str, mac: [u8; 6]) -> Self {
        let mac_lo =
            u64::from(u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]));
        let mac_hi = u64::from(u16::from_le_bytes([mac[4], mac[5]]));
        let specs = vec![
            RegisterSpec::new("CTRL", REG_CTRL, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("STATUS", REG_STATUS, RegWidth::U32)
                .reset(u64::from(STATUS_LINK_UP))
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Ro)),
            RegisterSpec::new("MAC_LO", REG_MAC_LO, RegWidth::U32)
                .reset(mac_lo)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("MAC_HI", REG_MAC_HI, RegWidth::U32)
                .reset(mac_hi)
                .field(FieldSpec::new("VAL", 0, 16, FieldAccess::Rw)),
            RegisterSpec::new("MDIC", REG_MDIC, RegWidth::U32)
                .reset(u64::from(MDIC_READY))
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("TX_ADDR_LO", REG_TX_ADDR_LO, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("TX_ADDR_HI", REG_TX_ADDR_HI, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("TX_LEN", REG_TX_LEN, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("TX_CMD", REG_TX_CMD, RegWidth::U32)
                .field(FieldSpec::new("GO", 0, 1, FieldAccess::Wo)),
            RegisterSpec::new("RX_ADDR_LO", REG_RX_ADDR_LO, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("RX_ADDR_HI", REG_RX_ADDR_HI, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("RX_LEN", REG_RX_LEN, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("RX_CMD", REG_RX_CMD, RegWidth::U32)
                .field(FieldSpec::new("GO", 0, 1, FieldAccess::Wo)),
            RegisterSpec::new("ISR", REG_ISR, RegWidth::U32)
                .field(FieldSpec::new("BITS", 0, 32, FieldAccess::W1c)),
            RegisterSpec::new("IER", REG_IER, RegWidth::U32)
                .field(FieldSpec::new("BITS", 0, 32, FieldAccess::Rw)),
        ];
        Self {
            bank: RegisterBank::new(name, specs),
            last_tx_frame: Vec::new(),
        }
    }
}

/// Concrete PCIe Ethernet NIC subclass combining [`PciDeviceBase`],
/// [`NetDeviceBase`], and [`MdioBus`] + [`GenericPhy`].
pub struct PciNic {
    pci: PciDeviceBase,
    net: NetDeviceBase,
    mdio: Arc<MdioBus>,
    phy: Arc<GenericPhy>,
    regs: DeviceRegs<PciNicRegs>,
}

impl PciNic {
    /// Construct a new PCIe NIC endpoint with `name` and `mac`.
    #[must_use]
    pub fn new(name: &str, mac: [u8; 6]) -> Arc<Self> {
        let id = PciDeviceId {
            vendor_id: PCI_NIC_VENDOR_ID,
            device_id: PCI_NIC_DEVICE_ID,
            revision: 0x01,
            prog_if: 0x00,
            subclass: 0x00,
            class_code: 0x02, // Network controller
            subsys_vendor_id: PCI_NIC_VENDOR_ID,
            subsys_id: 0x0001,
            interrupt_pin: 1,
        };
        let pci = PciDeviceBase::new(name, id);
        let _ = pci.add_msi_capability(true);
        let _ = pci.add_pcie_capability(0);

        let mdio = MdioBus::new(format!("{name}-mdio"));
        let phy = GenericPhy::new(1, PCI_NIC_PHY_ID);
        let _ = mdio.attach_phy(Arc::clone(&phy) as _);

        let dev = Arc::new(Self {
            pci,
            net: NetDeviceBase::new(name, mac),
            mdio,
            phy,
            regs: DeviceRegs::new(PciNicRegs::new(name, mac)),
        });
        let _ = dev.pci.register_bar(
            0,
            PCI_NIC_BAR0_SIZE,
            PciBarKind::Mem32,
            Arc::new(PciNicBar0(Arc::clone(&dev))),
        );
        dev
    }

    /// Construct a PCIe NIC using [`DEFAULT_MAC`].
    #[must_use]
    pub fn new_default(name: &str) -> Arc<Self> {
        Self::new(name, DEFAULT_MAC)
    }

    /// Attach a [`NetBackend`] (such as `HubNetBackend` or `TapBackend`).
    #[cfg(unix)]
    pub fn attach_backend(&self, backend: Arc<dyn NetBackend>) {
        self.net.attach_backend(backend);
    }

    /// Return current MAC address.
    #[must_use]
    pub fn mac(&self) -> [u8; 6] {
        self.net.mac()
    }

    /// Return TX/RX statistics snapshot from [`NetDeviceBase`].
    #[must_use]
    pub fn stats(&self) -> NetStats {
        self.net.stats()
    }

    /// Return a copy of the last frame transmitted by DMA TX.
    #[must_use]
    pub fn last_tx_frame(&self) -> Vec<u8> {
        self.regs.borrow().last_tx_frame.clone()
    }

    /// Access the internal MDIO bus.
    #[must_use]
    pub fn mdio(&self) -> &Arc<MdioBus> {
        &self.mdio
    }

    fn update_irq(&self) {
        let pending = {
            let r = self.regs.borrow();
            (r.bank.raw(REG_ISR) & r.bank.raw(REG_IER)) != 0
        };
        if pending {
            self.pci.raise_irq();
        } else {
            self.pci.lower_irq();
        }
    }

    fn sync_mac_from_regs(&self) {
        let r = self.regs.borrow();
        let lo = (r.bank.raw(REG_MAC_LO) as u32).to_le_bytes();
        let hi = (r.bank.raw(REG_MAC_HI) as u16).to_le_bytes();
        self.net.set_mac([lo[0], lo[1], lo[2], lo[3], hi[0], hi[1]]);
    }

    fn handle_mdic_write(&self, val: u32) {
        let phy_addr = ((val >> MDIC_PHY_SHIFT) & 0x1F) as u8;
        let reg_addr = ((val >> MDIC_REG_SHIFT) & 0x1F) as u8;
        let op = val & (3 << 26);
        let result = if op == MDIC_OP_READ {
            let data = self.mdio.read(phy_addr, reg_addr);
            (val & !MDIC_DATA_MASK) | u32::from(data) | MDIC_READY
        } else if op == MDIC_OP_WRITE {
            self.mdio
                .write(phy_addr, reg_addr, (val & MDIC_DATA_MASK) as u16);
            val | MDIC_READY
        } else {
            val | MDIC_READY
        };
        self.regs.borrow().bank.set_raw(REG_MDIC, u64::from(result));
    }

    fn execute_tx_dma(&self) {
        let (enabled, addr, len) = {
            let r = self.regs.borrow();
            let ctrl = r.bank.raw(REG_CTRL) as u32;
            let lo = r.bank.raw(REG_TX_ADDR_LO);
            let hi = r.bank.raw(REG_TX_ADDR_HI);
            let len = (r.bank.raw(REG_TX_LEN) as usize).min(MAX_FRAME_LEN);
            ((ctrl & CTRL_TX_EN) != 0, lo | (hi << 32), len)
        };
        if !enabled || len == 0 {
            return;
        }
        let mut frame = vec![0u8; len];
        if !self.pci.dma_read_bytes(addr, &mut frame) {
            return;
        }
        #[cfg(unix)]
        let _ = self.net.tx_frame(&frame);
        {
            let mut r = self.regs.borrow();
            r.last_tx_frame = frame;
            let status = r.bank.raw(REG_STATUS) | u64::from(STATUS_TX_DONE);
            r.bank.set_raw(REG_STATUS, status);
            let isr = r.bank.raw(REG_ISR) | u64::from(IRQ_TX_DONE);
            r.bank.set_raw(REG_ISR, isr);
        }
        self.update_irq();
    }

    fn execute_rx_dma(&self) {
        let (enabled, addr, max_len) = {
            let r = self.regs.borrow();
            let ctrl = r.bank.raw(REG_CTRL) as u32;
            let lo = r.bank.raw(REG_RX_ADDR_LO);
            let hi = r.bank.raw(REG_RX_ADDR_HI);
            let len = (r.bank.raw(REG_RX_LEN) as usize).min(MAX_FRAME_LEN);
            ((ctrl & CTRL_RX_EN) != 0, lo | (hi << 32), len)
        };
        if !enabled || max_len == 0 {
            return;
        }
        #[cfg(unix)]
        {
            let mut buf = vec![0u8; max_len];
            let Ok(n) = self.net.rx_frame(&mut buf) else {
                return;
            };
            if !self.pci.dma_write_bytes(addr, &buf[..n]) {
                return;
            }
            {
                let mut r = self.regs.borrow();
                r.bank.set_raw(REG_RX_LEN, n as u64);
                let status =
                    r.bank.raw(REG_STATUS) | u64::from(STATUS_RX_READY);
                r.bank.set_raw(REG_STATUS, status);
                let isr = r.bank.raw(REG_ISR) | u64::from(IRQ_RX_DONE);
                r.bank.set_raw(REG_ISR, isr);
            }
            self.update_irq();
        }
    }

    fn bar0_read(&self, offset: u64, size: u32) -> u64 {
        let mut r = self.regs.borrow();
        if offset == REG_STATUS {
            let mut st = r.bank.raw(REG_STATUS) as u32;
            if self.phy.link_up() && self.net.link_up() {
                st |= STATUS_LINK_UP;
            } else {
                st &= !STATUS_LINK_UP;
            }
            return u64::from(st);
        }
        r.bank.read(offset, size).unwrap_or(0)
    }

    fn bar0_write(&self, offset: u64, size: u32, val: u64) {
        if offset == REG_CTRL && ((val as u32) & CTRL_RST) != 0 {
            self.reset_registers_only();
            return;
        }
        let _ = self.regs.borrow().bank.write(offset, size, val);
        match offset {
            REG_CTRL => {
                self.net.set_promiscuous(((val as u32) & CTRL_PROMISC) != 0);
            }
            REG_MAC_LO | REG_MAC_HI => self.sync_mac_from_regs(),
            REG_MDIC => self.handle_mdic_write(val as u32),
            REG_TX_CMD if (val & 1) != 0 => self.execute_tx_dma(),
            REG_RX_CMD if (val & 1) != 0 => self.execute_rx_dma(),
            REG_ISR | REG_IER => self.update_irq(),
            _ => {}
        }
    }

    fn reset_registers_only(&self) {
        let mut r = self.regs.borrow();
        r.bank.reset();
        r.last_tx_frame.clear();
        drop(r);
        self.net.reset();
        self.phy.reset();
        self.pci.lower_irq();
    }
}

struct PciNicBar0(Arc<PciNic>);

impl MmioOps for PciNicBar0 {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.bar0_read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        self.0.bar0_write(offset, size, val);
    }
}

impl PciDevice for PciNic {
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
        self.reset_registers_only();
        self.pci.reset();
    }
}
