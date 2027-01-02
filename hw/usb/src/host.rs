//! Generic DMA-capable USB host controller (`machina,usb-host`) built on
//! [`UsbBus`] and [`RegisterBank`].

use std::sync::Arc;

use machina_core::address::GPA;
use machina_core::device_cell::DeviceRegs;
use machina_hw_core::bus::SysBusDeviceState;
use machina_hw_core::irq::InterruptSource;
use machina_hw_core::regbank::{
    FieldAccess, FieldSpec, RegWidth, RegisterBank, RegisterSpec,
};
use machina_hw_core::usb::{
    UsbBus, UsbDirection, UsbSetupPacket, UsbSpeed, UsbStatus, UsbTransferType,
};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MmioOps;

/// Minimum MMIO size (256 bytes).
pub const USB_HOST_MMIO_SIZE: u64 = 0x100;
/// Controller identification/version value.
pub const USB_HOST_VERSION: u32 = 0x0001_0020;

// MMIO register offsets.
pub const REG_VERSION: u64 = 0x00;
pub const REG_CAP_PORTS: u64 = 0x04;
pub const REG_CMD: u64 = 0x08;
pub const REG_STATUS: u64 = 0x0C;
pub const REG_DEV_ADDR: u64 = 0x10;
pub const REG_EP_CTRL: u64 = 0x14;
pub const REG_SETUP_LO: u64 = 0x18;
pub const REG_SETUP_HI: u64 = 0x1C;
pub const REG_BUF_ADDR_LO: u64 = 0x20;
pub const REG_BUF_ADDR_HI: u64 = 0x24;
pub const REG_BUF_LEN: u64 = 0x28;
pub const REG_XFER_LEN: u64 = 0x2C;
pub const REG_PORT_SEL: u64 = 0x30;
pub const REG_PORT_STATUS: u64 = 0x34;
pub const REG_ISR: u64 = 0x38;
pub const REG_IER: u64 = 0x3C;

/// CMD register actions.
pub const CMD_CONTROL: u32 = 1 << 0;
pub const CMD_DATA: u32 = 1 << 1;
pub const CMD_PORT_RESET: u32 = 1 << 2;
pub const CMD_HOST_RESET: u32 = 1 << 31;

/// STATUS result codes.
pub const STATUS_ACK: u32 = 0;
pub const STATUS_NAK: u32 = 1;
pub const STATUS_STALL: u32 = 2;
pub const STATUS_BABBLE: u32 = 3;
pub const STATUS_NO_DEVICE: u32 = 4;

/// EP_CTRL bit fields: `[3:0]=ep`, `[4]=dir_in`, `[6:5]=xfer_type`.
pub const EP_CTRL_DIR_IN: u32 = 1 << 4;
pub const EP_CTRL_TYPE_SHIFT: u32 = 5;

/// PORT_STATUS bits.
pub const PORT_CONNECTED: u32 = 1 << 0;
pub const PORT_ENABLED: u32 = 1 << 1;
pub const PORT_POWERED: u32 = 1 << 2;
pub const PORT_SPEED_SHIFT: u32 = 4;

/// ISR/IER bits.
pub const IRQ_XFER_DONE: u32 = 1 << 0;

const MAX_USB_BUF: usize = 4096;

struct UsbHostRegs {
    bank: RegisterBank,
}

impl UsbHostRegs {
    fn new(name: &str, num_ports: usize) -> Self {
        let specs = vec![
            RegisterSpec::new("VERSION", REG_VERSION, RegWidth::U32)
                .reset(u64::from(USB_HOST_VERSION))
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Ro)),
            RegisterSpec::new("CAP_PORTS", REG_CAP_PORTS, RegWidth::U32)
                .reset(num_ports as u64)
                .field(FieldSpec::new("PORTS", 0, 8, FieldAccess::Ro)),
            RegisterSpec::new("CMD", REG_CMD, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Wo)),
            RegisterSpec::new("STATUS", REG_STATUS, RegWidth::U32)
                .field(FieldSpec::new("CODE", 0, 8, FieldAccess::Ro)),
            RegisterSpec::new("DEV_ADDR", REG_DEV_ADDR, RegWidth::U32)
                .field(FieldSpec::new("ADDR", 0, 7, FieldAccess::Rw)),
            RegisterSpec::new("EP_CTRL", REG_EP_CTRL, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 8, FieldAccess::Rw)),
            RegisterSpec::new("SETUP_LO", REG_SETUP_LO, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("SETUP_HI", REG_SETUP_HI, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("BUF_ADDR_LO", REG_BUF_ADDR_LO, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("BUF_ADDR_HI", REG_BUF_ADDR_HI, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Rw)),
            RegisterSpec::new("BUF_LEN", REG_BUF_LEN, RegWidth::U32)
                .field(FieldSpec::new("LEN", 0, 16, FieldAccess::Rw)),
            RegisterSpec::new("XFER_LEN", REG_XFER_LEN, RegWidth::U32)
                .field(FieldSpec::new("LEN", 0, 16, FieldAccess::Ro)),
            RegisterSpec::new("PORT_SEL", REG_PORT_SEL, RegWidth::U32)
                .field(FieldSpec::new("PORT", 0, 8, FieldAccess::Rw)),
            RegisterSpec::new("PORT_STATUS", REG_PORT_STATUS, RegWidth::U32)
                .field(FieldSpec::new("VAL", 0, 32, FieldAccess::Ro)),
            RegisterSpec::new("ISR", REG_ISR, RegWidth::U32)
                .field(FieldSpec::new("BITS", 0, 32, FieldAccess::W1c)),
            RegisterSpec::new("IER", REG_IER, RegWidth::U32)
                .field(FieldSpec::new("BITS", 0, 32, FieldAccess::Rw)),
        ];
        Self {
            bank: RegisterBank::new(name, specs),
        }
    }
}

/// SysBus USB host controller wrapping [`UsbBus`].
#[derive(machina_hw_core::SysBusDevice)]
#[mom(
    state = state,
    lock = "parking_lot",
    irq = "manual",
    before_unrealize = lower_irq
)]
pub struct GenericUsbHost {
    state: parking_lot::Mutex<SysBusDeviceState>,
    bus: Arc<UsbBus>,
    regs: DeviceRegs<UsbHostRegs>,
    dma: parking_lot::Mutex<Option<Arc<AddressSpace>>>,
    irq: parking_lot::Mutex<Option<InterruptSource>>,
}

impl GenericUsbHost {
    /// Create a new USB host controller with `num_ports` root hub ports.
    #[must_use]
    pub fn new(name: &str, num_ports: usize) -> Arc<Self> {
        Arc::new(Self {
            state: parking_lot::Mutex::new(SysBusDeviceState::new(name)),
            bus: UsbBus::new(name, num_ports),
            regs: DeviceRegs::new(UsbHostRegs::new(name, num_ports)),
            dma: parking_lot::Mutex::new(None),
            irq: parking_lot::Mutex::new(None),
        })
    }

    /// Return the underlying [`UsbBus`] shared with child USB functions.
    #[must_use]
    pub fn bus(&self) -> &Arc<UsbBus> {
        &self.bus
    }

    /// Attach guest DMA address space for control/data buffer transfers.
    pub fn attach_dma_space(&self, space: Arc<AddressSpace>) {
        *self.dma.lock() = Some(space);
    }

    /// Connect outbound completion interrupt.
    pub fn connect_irq(&self, irq: InterruptSource) {
        *self.irq.lock() = Some(irq);
    }

    fn lower_irq(&self) {
        if let Some(irq) = self.irq.lock().as_ref() {
            irq.lower();
        }
    }

    fn update_irq(&self) {
        let level = {
            let r = self.regs.borrow();
            (r.bank.raw(REG_ISR) & r.bank.raw(REG_IER)) != 0
        };
        if let Some(irq) = self.irq.lock().as_ref() {
            irq.set(level);
        }
    }

    /// Reset registers, lower IRQ, and reset all ports on [`UsbBus`].
    pub fn reset_runtime(&self) {
        self.regs.borrow().bank.reset();
        self.lower_irq();
        self.bus.reset_all();
    }

    fn finish_xfer(&self, status: u32, xfer_len: usize) {
        {
            let mut r = self.regs.borrow();
            r.bank.set_raw(REG_STATUS, u64::from(status));
            r.bank.set_raw(REG_XFER_LEN, xfer_len as u64);
            let isr = r.bank.raw(REG_ISR) | u64::from(IRQ_XFER_DONE);
            r.bank.set_raw(REG_ISR, isr);
        }
        self.update_irq();
    }

    fn execute_control(&self) {
        let (addr, setup, buf_addr, buf_len) = {
            let r = self.regs.borrow();
            let addr = r.bank.raw(REG_DEV_ADDR) as u8;
            let lo = (r.bank.raw(REG_SETUP_LO) as u32).to_le_bytes();
            let hi = (r.bank.raw(REG_SETUP_HI) as u32).to_le_bytes();
            let setup = UsbSetupPacket::from_bytes([
                lo[0], lo[1], lo[2], lo[3], hi[0], hi[1], hi[2], hi[3],
            ]);
            let buf_addr = r.bank.raw(REG_BUF_ADDR_LO)
                | (r.bank.raw(REG_BUF_ADDR_HI) << 32);
            let buf_len = (r.bank.raw(REG_BUF_LEN) as usize).min(MAX_USB_BUF);
            (addr, setup, buf_addr, buf_len)
        };
        let dma = self.dma.lock().clone();
        let mut out_data = Vec::new();
        if setup.direction() == UsbDirection::Out && buf_len > 0 {
            out_data.resize(buf_len, 0);
            if let Some(space) = &dma {
                let _ = space.read_bytes(GPA::new(buf_addr), &mut out_data);
            }
        }
        match self.bus.submit_control(addr, &setup, &out_data) {
            Ok(in_data) => {
                let n = in_data.len().min(buf_len);
                if setup.direction() == UsbDirection::In && n > 0 {
                    if let Some(space) = &dma {
                        let _ = space
                            .write_bytes(GPA::new(buf_addr), &in_data[..n]);
                    }
                }
                self.finish_xfer(
                    STATUS_ACK,
                    if setup.direction() == UsbDirection::In {
                        n
                    } else {
                        out_data.len()
                    },
                );
            }
            Err(st) => self.finish_xfer(status_code(st), 0),
        }
    }

    fn execute_data(&self) {
        let (addr, ep_ctrl, buf_addr, buf_len) = {
            let r = self.regs.borrow();
            let addr = r.bank.raw(REG_DEV_ADDR) as u8;
            let ep_ctrl = r.bank.raw(REG_EP_CTRL) as u32;
            let buf_addr = r.bank.raw(REG_BUF_ADDR_LO)
                | (r.bank.raw(REG_BUF_ADDR_HI) << 32);
            let buf_len = (r.bank.raw(REG_BUF_LEN) as usize).min(MAX_USB_BUF);
            (addr, ep_ctrl, buf_addr, buf_len)
        };
        let ep = (ep_ctrl & 0x0F) as u8;
        let dir = if (ep_ctrl & EP_CTRL_DIR_IN) != 0 {
            UsbDirection::In
        } else {
            UsbDirection::Out
        };
        let xfer = match (ep_ctrl >> EP_CTRL_TYPE_SHIFT) & 0x3 {
            0 => UsbTransferType::Control,
            1 => UsbTransferType::Isochronous,
            2 => UsbTransferType::Bulk,
            _ => UsbTransferType::Interrupt,
        };
        let dma = self.dma.lock().clone();
        let mut buf = vec![0u8; buf_len];
        if dir == UsbDirection::Out && buf_len > 0 {
            if let Some(space) = &dma {
                let _ = space.read_bytes(GPA::new(buf_addr), &mut buf);
            }
        }
        match self.bus.submit_data(addr, ep, dir, xfer, &mut buf) {
            Ok(n) => {
                if dir == UsbDirection::In && n > 0 {
                    if let Some(space) = &dma {
                        let _ =
                            space.write_bytes(GPA::new(buf_addr), &buf[..n]);
                    }
                }
                self.finish_xfer(STATUS_ACK, n);
            }
            Err(st) => self.finish_xfer(status_code(st), 0),
        }
    }

    fn read_port_status(&self) -> u64 {
        let port = self.regs.borrow().bank.raw(REG_PORT_SEL) as usize;
        let Some(st) = self.bus.port_status(port) else {
            return 0;
        };
        let mut bits = 0u32;
        if st.connected {
            bits |= PORT_CONNECTED;
        }
        if st.enabled {
            bits |= PORT_ENABLED;
        }
        if st.powered {
            bits |= PORT_POWERED;
        }
        let spd = match st.speed {
            Some(UsbSpeed::Low) => 1,
            Some(UsbSpeed::Full) => 2,
            Some(UsbSpeed::High) => 3,
            Some(UsbSpeed::Super) => 4,
            None => 0,
        };
        bits |= spd << PORT_SPEED_SHIFT;
        u64::from(bits)
    }
}

const fn status_code(st: UsbStatus) -> u32 {
    match st {
        UsbStatus::Ack => STATUS_ACK,
        UsbStatus::Nak => STATUS_NAK,
        UsbStatus::Stall => STATUS_STALL,
        UsbStatus::Babble => STATUS_BABBLE,
        UsbStatus::NoDevice => STATUS_NO_DEVICE,
    }
}

/// MMIO wrapper for [`GenericUsbHost`].
pub struct GenericUsbHostMmio(pub Arc<GenericUsbHost>);

impl MmioOps for GenericUsbHostMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        if offset == REG_PORT_STATUS {
            return self.0.read_port_status();
        }
        self.0.regs.borrow().bank.read(offset, size).unwrap_or(0)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        if offset == REG_CMD {
            let cmd = val as u32;
            if (cmd & CMD_HOST_RESET) != 0 {
                self.0.reset_runtime();
            } else if (cmd & CMD_PORT_RESET) != 0 {
                let port = self.0.regs.borrow().bank.raw(REG_PORT_SEL) as usize;
                let _ = self.0.bus.reset_port(port);
            } else if (cmd & CMD_CONTROL) != 0 {
                self.0.execute_control();
            } else if (cmd & CMD_DATA) != 0 {
                self.0.execute_data();
            }
            return;
        }
        let _ = self.0.regs.borrow().bank.write(offset, size, val);
        if offset == REG_ISR || offset == REG_IER {
            self.0.update_irq();
        }
    }
}
