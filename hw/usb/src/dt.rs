//! Devicetree drivers for [`GenericUsbHost`] (`machina,usb-host`) and
//! [`UsbBtHci`] (`machina,usb-bt-hci`).

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_hw_core::usb::{UsbBus, UsbDevice};
use machina_hw_core::wireless::BtAddress;
use machina_memory::region::MemoryRegion;

use crate::bt_hci::UsbBtHci;
use crate::host::{GenericUsbHost, GenericUsbHostMmio, USB_HOST_MMIO_SIZE};

const DEFAULT_PORTS: u32 = 4;
const DEFAULT_BD_ADDR: BtAddress =
    BtAddress([0x52, 0x54, 0x00, 0xB7, 0x00, 0x01]);

static USB_HOST_BINDING: DtBinding = DtBinding {
    compatible: &["machina,usb-host"],
    description: "Machina generic DMA USB host controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO register window (>= 0x100 bytes)",
        },
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description: "Optional transfer completion interrupt line",
        },
        DtPropSpec {
            name: "machina,num-ports",
            kind: DtPropKind::U32,
            required: false,
            description: "Number of root hub ports (default 4)",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: Some("usb"),
    device_type: None,
};

static USB_BT_HCI_BINDING: DtBinding = DtBinding {
    compatible: &["machina,usb-bt-hci"],
    description: "Machina USB Bluetooth HCI controller function",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32,
            required: true,
            description: "Zero indexed root hub port number on parent USB bus",
        },
        DtPropSpec {
            name: "local-bd-address",
            kind: DtPropKind::Str,
            required: false,
            description: "Optional Bluetooth BD_ADDR in AA:BB:CC:DD:EE:FF form",
        },
    ],
    phandle_deps: &[],
    on_bus: Some("usb"),
    provides_bus: None,
    device_type: None,
};

struct UsbHostDriver;
struct UsbBtHciDriver;

/// Devicetree wrapper for [`GenericUsbHost`].
pub struct UsbHostDt {
    host: Arc<GenericUsbHost>,
}

impl UsbHostDt {
    /// Return the probed [`GenericUsbHost`].
    #[must_use]
    pub fn host(&self) -> &Arc<GenericUsbHost> {
        &self.host
    }
}

/// Devicetree wrapper for [`UsbBtHci`].
pub struct UsbBtHciDt {
    dev: Arc<UsbBtHci>,
}

impl UsbBtHciDt {
    /// Return the probed [`UsbBtHci`].
    #[must_use]
    pub fn device(&self) -> &Arc<UsbBtHci> {
        &self.dev
    }
}

fn device_error(node: String, err: impl std::fmt::Display) -> DtError {
    DtError::Device {
        node,
        reason: err.to_string(),
    }
}

impl DtDriver for UsbHostDriver {
    fn binding(&self) -> &'static DtBinding {
        &USB_HOST_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let (base, size) = ctx.mmio_min(0, USB_HOST_MMIO_SIZE)?;
        let num_ports = ctx.u32_or("machina,num-ports", DEFAULT_PORTS)?;
        if num_ports == 0 || num_ports > 32 {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: "machina,num-ports".into(),
                reason: "expected port count in 1..=32".into(),
            });
        }
        let host = GenericUsbHost::new(&path, num_ports as usize);
        host.attach_to_bus(ctx.sysbus())
            .map_err(|e| device_error(path.clone(), e))?;
        host.register_mmio(
            MemoryRegion::io(
                &path,
                size,
                Arc::new(GenericUsbHostMmio(Arc::clone(&host))),
            ),
            GPA::new(base),
        )
        .map_err(|e| device_error(path, e))?;
        ctx.provide_bus(Arc::clone(host.bus()))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(UsbHostDt { host }),
        })
    }
}

struct LineSink(IrqLine);

impl IrqSink for LineSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.0.set(level);
    }
}

impl DtDevice for UsbHostDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? > 0 {
            let line = ctx.irq(0)?;
            let src = InterruptSource::new(Arc::new(LineSink(line)), 0);
            self.host.connect_irq(src);
        }
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        self.host.attach_dma_space(ctx.dma_address_space());
        let (bus, space) = ctx.bus_and_space();
        self.host
            .realize_onto(bus, space)
            .map_err(|e| device_error(path, e))
    }

    fn reset(&self) {
        self.host.reset_runtime();
    }
}

impl DtDriver for UsbBtHciDriver {
    fn binding(&self) -> &'static DtBinding {
        &USB_BT_HCI_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let bus = ctx.parent_bus::<UsbBus>()?;
        let port = ctx.u32("reg")? as usize;
        let addr = match ctx.str("local-bd-address") {
            Ok(s) => BtAddress::parse(s).map_err(|reason| {
                DtError::InvalidProperty {
                    node: path.clone(),
                    prop: "local-bd-address".into(),
                    reason,
                }
            })?,
            Err(DtError::MissingProperty { .. }) => DEFAULT_BD_ADDR,
            Err(err) => return Err(err),
        };
        let dev = UsbBtHci::new(&path, addr);
        bus.attach(port, Arc::clone(&dev) as Arc<dyn UsbDevice>)
            .map_err(|e| device_error(path, e))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(UsbBtHciDt { dev }),
        })
    }
}

impl DtDevice for UsbBtHciDt {
    fn reset(&self) {
        self.dev.reset();
    }
}

/// Devicetree drivers exported by `machina-hw-usb`.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    static DRIVERS: [&'static dyn DtDriver; 2] =
        [&UsbHostDriver, &UsbBtHciDriver];
    &DRIVERS
}
