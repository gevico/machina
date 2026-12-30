//! Devicetree driver for the VirtIO MMIO transport.

use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};

use crate::block::VirtioBlk;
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
    use crate::net::{parse_mac, TapBackend, VirtioNet, DEFAULT_MAC};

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
        let (ptr, base, size) = ctx.dma_view().ok_or_else(|| {
            device_error(path.clone(), "the machine has no RAM to share")
        })?;
        let dma_space = ctx.dma_address_space();
        let (sysbus, space) = ctx.bus_and_space();
        let mut mmio = self.mmio.lock().unwrap();
        mmio.set_ram(ptr, base, size);
        mmio.set_dma_address_space(dma_space);
        mmio.realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.mmio.lock().unwrap().reset_runtime();
    }
}

static DRIVER: VirtioMmioDriver = VirtioMmioDriver;
static DRIVERS: [&dyn DtDriver; 1] = [&DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
