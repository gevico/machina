//! Devicetree driver for the VirtIO MMIO transport.

use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};

use crate::block::VirtioBlk;
use crate::input::VirtioInput;
use crate::mmio::VirtioMmio;
use crate::VirtioDevice;

const DRIVE_PROP: &str = "machina,drive";
const NETDEV_PROP: &str = "machina,netdev";

static BINDING: DtBinding = DtBinding {
    compatible: &["virtio,mmio"],
    description: "VirtIO MMIO transport",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the transport registers",
        },
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description: "Interrupt specifier of the transport",
        },
        DtPropSpec {
            name: DRIVE_PROP,
            kind: DtPropKind::U32,
            required: false,
            description: "Index of the drive; makes this a block device",
        },
        DtPropSpec {
            name: NETDEV_PROP,
            kind: DtPropKind::U32,
            required: false,
            description: "Index of the netdev; makes this a network device",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

/// The transport registers end before the device config space at 0x100.
const REG_BLOCK_LEN: u64 = 0x100;

struct VirtioMmioDriver;

struct VirtioMmioDt {
    mmio: Mutex<VirtioMmio>,
}

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

fn device_error(path: String, reason: impl Into<String>) -> DtError {
    DtError::Device {
        node: path,
        reason: reason.into(),
    }
}

fn has_prop(ctx: &DtProbeCtx<'_>, prop: &'static str) -> bool {
    !matches!(ctx.u32(prop), Err(DtError::MissingProperty { .. }))
}

/// Builds the network device named by `machina,netdev`.
#[cfg(target_os = "linux")]
fn net_device(
    path: &str,
    opts: &machina_core::machine::NetdevOpts,
) -> Result<Box<dyn VirtioDevice>, DtError> {
    use crate::net::VirtioNet;
    use machina_hw_core::net::{parse_mac, TapBackend, DEFAULT_MAC};

    let tap = TapBackend::new(&opts.ifname)
        .map_err(|e| device_error(path.to_string(), e.to_string()))?;
    let mac = match &opts.mac {
        Some(mac) => parse_mac(mac).map_err(|e| {
            device_error(path.to_string(), format!("bad MAC: {e}"))
        })?,
        None => DEFAULT_MAC,
    };
    Ok(Box::new(VirtioNet::new(Arc::new(tap), mac)))
}

/// The TAP backend needs `/dev/net/tun`, which only Linux provides.
#[cfg(not(target_os = "linux"))]
fn net_device(
    path: &str,
    _opts: &machina_core::machine::NetdevOpts,
) -> Result<Box<dyn VirtioDevice>, DtError> {
    Err(device_error(
        path.to_string(),
        "virtio-net requires a Linux host (the TAP backend uses /dev/net/tun)",
    ))
}

impl DtDriver for VirtioMmioDriver {
    fn binding(&self) -> &'static DtBinding {
        &BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, REG_BLOCK_LEN)?;

        let device: Box<dyn VirtioDevice> =
            match (has_prop(ctx, DRIVE_PROP), has_prop(ctx, NETDEV_PROP)) {
                (true, true) => {
                    return Err(device_error(
                        path,
                        format!(
                            "{DRIVE_PROP} and {NETDEV_PROP} are mutually \
                             exclusive"
                        ),
                    ));
                }
                (false, false) => {
                    return Err(device_error(
                        path,
                        format!(
                            "needs {DRIVE_PROP} or {NETDEV_PROP} to choose \
                             a device"
                        ),
                    ));
                }
                (true, false) => {
                    let drive = ctx.drive()?.ok_or_else(|| {
                        device_error(path.clone(), "drive is not available")
                    })?;
                    Box::new(VirtioBlk::from_backend(drive).map_err(|e| {
                        device_error(path.clone(), e.to_string())
                    })?)
                }
                (false, true) => {
                    let opts = ctx.netdev()?.ok_or_else(|| {
                        device_error(path.clone(), "netdev is not available")
                    })?;
                    net_device(&path, &opts)?
                }
            };

        let mut mmio = VirtioMmio::new_unwired(&name, device);
        mmio.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = mmio.make_mmio_region(&name, size);
        mmio.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(VirtioMmioDt {
                mmio: Mutex::new(mmio),
            }),
        })
    }
}

impl DtDevice for VirtioMmioDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        self.mmio
            .lock()
            .unwrap()
            .wire_irq(line)
            .map_err(|e| bus_error(ctx.path(), e))
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        if ctx.dma_view().is_none() {
            return Err(device_error(path, "the machine has no RAM to share"));
        }
        let dma_space = ctx.dma_address_space();
        let (sysbus, space) = ctx.bus_and_space();
        let mut mmio = self.mmio.lock().unwrap();
        mmio.set_dma_address_space(dma_space);
        mmio.realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.mmio.lock().unwrap().reset_runtime();
    }
}

static PCI_BLK_BINDING: DtBinding = DtBinding {
    compatible: &["virtio,pci-blk"],
    description: "VirtIO 1.0 Modern PCI block device",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "PCI BDF [bus device function] on parent PCIe bridge",
        },
        DtPropSpec {
            name: "machina,drive",
            kind: DtPropKind::U32,
            required: false,
            description: "Optional host -drive index; falls back to RAM disk",
        },
        DtPropSpec {
            name: "machina,size-bytes",
            kind: DtPropKind::U32,
            required: false,
            description: "In-memory disk size when machina,drive is omitted",
        },
    ],
    phandle_deps: &[],
    on_bus: Some("pci"),
    provides_bus: None,
    device_type: None,
};

struct VirtioPciBlkDriver;

/// A `virtio-blk-pci` endpoint instantiated from devicetree.
pub struct VirtioPciBlkDt {
    transport: Arc<crate::pci::VirtioPciTransport>,
}

impl VirtioPciBlkDt {
    /// Return the probed [`crate::pci::VirtioPciTransport`].
    #[must_use]
    pub fn transport(&self) -> &Arc<crate::pci::VirtioPciTransport> {
        &self.transport
    }
}

struct InMemBlockBackend {
    data: Mutex<Vec<u8>>,
}

impl InMemBlockBackend {
    fn new(size: usize) -> Self {
        Self {
            data: Mutex::new(vec![0u8; size]),
        }
    }
}

impl machina_hw_core::block::BlockBackend for InMemBlockBackend {
    fn read(
        &self,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, machina_hw_core::block::StorageError> {
        let data = self.data.lock().unwrap();
        let off = offset as usize;
        if off >= data.len() {
            return Err(machina_hw_core::block::StorageError::OutOfRange);
        }
        let n = buf.len().min(data.len() - off);
        buf[..n].copy_from_slice(&data[off..off + n]);
        Ok(n)
    }

    fn write(
        &self,
        offset: u64,
        buf: &[u8],
    ) -> Result<usize, machina_hw_core::block::StorageError> {
        let mut data = self.data.lock().unwrap();
        let off = offset as usize;
        if off >= data.len() {
            return Err(machina_hw_core::block::StorageError::OutOfRange);
        }
        let n = buf.len().min(data.len() - off);
        data[off..off + n].copy_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&self) -> Result<(), machina_hw_core::block::StorageError> {
        Ok(())
    }

    fn size(&self) -> u64 {
        self.data.lock().unwrap().len() as u64
    }

    fn readonly(&self) -> bool {
        false
    }
}

impl DtDriver for VirtioPciBlkDriver {
    fn binding(&self) -> &'static DtBinding {
        &PCI_BLK_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        use machina_hw_core::pci::{PciAddress, PciDevice, PciHostBridge};

        let path = ctx.path();
        let bridge = ctx.parent_bus::<PciHostBridge>()?;
        let reg = ctx.u32_list("reg")?;
        if reg.len() < 3 {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: "reg".into(),
                reason: "expected [bus device function]".into(),
            });
        }
        let bdf = PciAddress::new(reg[0] as u8, reg[1] as u8, reg[2] as u8)
            .ok_or_else(|| DtError::InvalidProperty {
                node: path.clone(),
                prop: "reg".into(),
                reason: "invalid PCI BDF".into(),
            })?;
        let backend: Arc<dyn machina_hw_core::block::BlockBackend> =
            if let Some(drive) = ctx.drive()? {
                drive
            } else {
                let sz = ctx.u32_or("machina,size-bytes", 65536)? as usize;
                Arc::new(InMemBlockBackend::new(sz.max(512)))
            };
        let blk = Box::new(
            VirtioBlk::from_backend(backend)
                .map_err(|e| device_error(path.clone(), e.to_string()))?,
        );
        let transport = crate::pci::VirtioPciTransport::new(&path, blk);
        bridge
            .attach_device(bdf, Arc::clone(&transport) as Arc<dyn PciDevice>)
            .map_err(|e| device_error(path, e))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(VirtioPciBlkDt { transport }),
        })
    }
}

impl DtDevice for VirtioPciBlkDt {
    fn reset(&self) {
        machina_hw_core::pci::PciDevice::reset(self.transport.as_ref());
    }
}

static PCI_INPUT_BINDING: DtBinding = DtBinding {
    compatible: &["virtio,pci-input"],
    description: "VirtIO 1.0 Modern PCI keyboard/tablet input device",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32List,
        required: true,
        description: "PCI BDF [bus device function]",
    }],
    phandle_deps: &[],
    on_bus: Some("pci"),
    provides_bus: None,
    device_type: None,
};

struct VirtioPciInputDriver;

/// Devicetree-probed VirtIO Input PCI device instance.
pub struct VirtioPciInputDt {
    transport: Arc<crate::pci::VirtioPciTransport>,
    input: Arc<machina_hw_core::input::InputDeviceBase>,
}

impl VirtioPciInputDt {
    /// Returns the underlying VirtIO PCI transport.
    #[must_use]
    pub fn transport(&self) -> &Arc<crate::pci::VirtioPciTransport> {
        &self.transport
    }

    /// Returns the shared [`InputDeviceBase`] for host UI event injection.
    #[must_use]
    pub fn input(&self) -> &Arc<machina_hw_core::input::InputDeviceBase> {
        &self.input
    }
}

impl DtDriver for VirtioPciInputDriver {
    fn binding(&self) -> &'static DtBinding {
        &PCI_INPUT_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        use machina_hw_core::input::InputDeviceBase;
        use machina_hw_core::pci::{PciAddress, PciDevice, PciHostBridge};

        let path = ctx.path();
        let bridge = ctx.parent_bus::<PciHostBridge>()?;
        let reg = ctx.u32_list("reg")?;
        if reg.len() < 3 {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: "reg".into(),
                reason: "expected [bus device function]".into(),
            });
        }
        let bdf = PciAddress::new(reg[0] as u8, reg[1] as u8, reg[2] as u8)
            .ok_or_else(|| DtError::InvalidProperty {
                node: path.clone(),
                prop: "reg".into(),
                reason: "invalid PCI BDF".into(),
            })?;
        let base = Arc::new(InputDeviceBase::new("Machina VirtIO Input", 256));
        let dev = Box::new(VirtioInput::new(
            "Machina VirtIO Keyboard/Tablet",
            Arc::clone(&base),
        ));
        let transport = crate::pci::VirtioPciTransport::new(&path, dev);
        let weak_transport = Arc::downgrade(&transport);
        base.set_notify_callback(move || {
            if let Some(t) = weak_transport.upgrade() {
                t.kick_queue(0);
            }
        });
        bridge
            .attach_device(bdf, Arc::clone(&transport) as Arc<dyn PciDevice>)
            .map_err(|e| device_error(path, e))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(VirtioPciInputDt {
                transport,
                input: base,
            }),
        })
    }
}

impl DtDevice for VirtioPciInputDt {
    fn reset(&self) {
        machina_hw_core::pci::PciDevice::reset(self.transport.as_ref());
    }
}

static DRIVER: VirtioMmioDriver = VirtioMmioDriver;
static PCI_BLK_DRIVER: VirtioPciBlkDriver = VirtioPciBlkDriver;
static PCI_INPUT_DRIVER: VirtioPciInputDriver = VirtioPciInputDriver;
static DRIVERS: [&dyn DtDriver; 3] =
    [&DRIVER, &PCI_BLK_DRIVER, &PCI_INPUT_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
