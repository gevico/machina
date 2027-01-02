//! Devicetree drivers for PCIe ECAM host bridge (`pci-host-ecam-generic`)
//! and reference PCIe endpoint subclasses (`machina,pci-nic`).

use std::sync::Arc;

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError, DtInstance,
    DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_hw_core::net::{parse_mac, DEFAULT_MAC};
use machina_hw_core::pci::{
    lookup_dt_irq_domain, lookup_dt_msi_target, PciAddress, PciDevice,
    PciHostBridge, PciMsiTarget,
};
use machina_memory::region::MemoryRegion;

use crate::ecam::{PciEcamHost, MIN_ECAM_SIZE};
use crate::nic::PciNic;

static PCI_ECAM_BINDING: DtBinding = DtBinding {
    compatible: &["pci-host-ecam-generic"],
    description: "Generic PCIe ECAM host bridge",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description:
                "ECAM config window, optionally followed by MMIO BAR window",
        },
        DtPropSpec {
            name: "ranges",
            kind: DtPropKind::U32List,
            required: false,
            description: "Outbound PCIe MMIO/PIO address translation ranges",
        },
        DtPropSpec {
            name: "machina,mmio-window",
            kind: DtPropKind::U32List,
            required: false,
            description:
                "Optional 64-bit [base_hi base_lo size_hi size_lo] MMIO window",
        },
        DtPropSpec {
            name: "bus-range",
            kind: DtPropKind::U32List,
            required: false,
            description: "Start and end PCI bus numbers covered by ECAM",
        },
        DtPropSpec {
            name: "#interrupt-cells",
            kind: DtPropKind::U32,
            required: false,
            description: "Number of cells in child PCI interrupt specifiers",
        },
        DtPropSpec {
            name: "interrupt-map",
            kind: DtPropKind::U32List,
            required: false,
            description:
                "PCI INTx swizzle mapping to parent interrupt controller",
        },
        DtPropSpec {
            name: "interrupt-map-mask",
            kind: DtPropKind::U32List,
            required: false,
            description:
                "Bitmask applied to child address and pin for interrupt-map",
        },
        DtPropSpec {
            name: "msi-map",
            kind: DtPropKind::U32List,
            required: false,
            description: "Mapping from PCI requester IDs to MSI controller IDs",
        },
        DtPropSpec {
            name: "msi-map-mask",
            kind: DtPropKind::U32,
            required: false,
            description:
                "Optional requester ID mask applied before msi-map lookup",
        },
        DtPropSpec {
            name: "msi-parent",
            kind: DtPropKind::Phandle,
            required: false,
            description: "MSI controller node for PCIe MSI/MSI-X delivery",
        },
        DtPropSpec {
            name: "interrupts",
            kind: DtPropKind::U32List,
            required: false,
            description:
                "Optional direct INTA..INTD parent interrupt specifiers",
        },
        DtPropSpec {
            name: "interrupt-parent",
            kind: DtPropKind::Phandle,
            required: false,
            description: "Parent interrupt controller for direct INTx lines",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: Some("pci"),
    device_type: Some("pci"),
};

static PCI_NIC_BINDING: DtBinding = DtBinding {
    compatible: &["machina,pci-nic"],
    description: "Machina reference PCIe Ethernet NIC endpoint",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description:
                "PCI BDF [bus device function] on parent PCIe host bridge",
        },
        DtPropSpec {
            name: "local-mac-address",
            kind: DtPropKind::Str,
            required: false,
            description:
                "Optional station MAC address in XX:XX:XX:XX:XX:XX form",
        },
    ],
    phandle_deps: &[],
    on_bus: Some("pci"),
    provides_bus: None,
    device_type: None,
};

struct PciEcamDriver;
struct PciNicDriver;

/// Devicetree wrapper for [`PciEcamHost`].
pub struct PciEcamDt {
    host: Arc<PciEcamHost>,
}

impl PciEcamDt {
    /// Return the probed [`PciEcamHost`].
    #[must_use]
    pub fn host(&self) -> &Arc<PciEcamHost> {
        &self.host
    }
}

/// Devicetree wrapper for [`PciNic`].
pub struct PciNicDt {
    nic: Arc<PciNic>,
}

impl PciNicDt {
    /// Return the probed [`PciNic`].
    #[must_use]
    pub fn device(&self) -> &Arc<PciNic> {
        &self.nic
    }
}

fn device_error(node: String, err: impl std::fmt::Display) -> DtError {
    DtError::Device {
        node,
        reason: err.to_string(),
    }
}

struct PciBusWindow {
    cpu_base: u64,
    pci_base: u64,
    size: u64,
    is_io: bool,
}

fn push_unique_window(windows: &mut Vec<PciBusWindow>, cand: PciBusWindow) {
    if cand.size == 0 {
        return;
    }
    let Some(cand_end) = cand.cpu_base.checked_add(cand.size) else {
        return;
    };
    let overlaps = windows.iter().any(|w| {
        let w_end = w.cpu_base.saturating_add(w.size);
        cand.cpu_base < w_end && w.cpu_base < cand_end
    });
    if !overlaps {
        windows.push(cand);
    }
}

fn resolve_mmio_windows(ctx: &DtProbeCtx<'_>) -> Vec<PciBusWindow> {
    let mut windows = Vec::new();
    if let Ok((base, size)) = ctx.mmio(1) {
        push_unique_window(
            &mut windows,
            PciBusWindow {
                cpu_base: base,
                pci_base: base,
                size,
                is_io: false,
            },
        );
    }
    if let Ok(cells) = ctx.u32_list("machina,mmio-window") {
        if cells.len() == 4 {
            let base = (u64::from(cells[0]) << 32) | u64::from(cells[1]);
            let size = (u64::from(cells[2]) << 32) | u64::from(cells[3]);
            push_unique_window(
                &mut windows,
                PciBusWindow {
                    cpu_base: base,
                    pci_base: base,
                    size,
                    is_io: false,
                },
            );
        }
    }
    // Parse standard 7-cell PCI `ranges` entries:
    // <pci_hi pci_mid pci_lo cpu_hi cpu_lo size_hi size_lo>.
    // Space codes: 1 = PIO, 2 = 32-bit MMIO, 3 = 64-bit MMIO.
    if let Ok(cells) = ctx.u32_list("ranges") {
        for chunk in cells.as_chunks::<7>().0 {
            let space_code = (chunk[0] >> 24) & 0x3;
            if space_code == 1 || space_code == 2 || space_code == 3 {
                let pci_base =
                    (u64::from(chunk[1]) << 32) | u64::from(chunk[2]);
                let cpu_base =
                    (u64::from(chunk[3]) << 32) | u64::from(chunk[4]);
                let size = (u64::from(chunk[5]) << 32) | u64::from(chunk[6]);
                push_unique_window(
                    &mut windows,
                    PciBusWindow {
                        cpu_base,
                        pci_base,
                        size,
                        is_io: space_code == 1,
                    },
                );
            }
        }
    }
    windows
}

impl DtDriver for PciEcamDriver {
    fn binding(&self) -> &'static DtBinding {
        &PCI_ECAM_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let (ecam_base, ecam_size) = ctx.mmio_min(0, MIN_ECAM_SIZE)?;
        let host = PciEcamHost::new(&path);
        host.attach_to_bus(ctx.sysbus())
            .map_err(|e| device_error(path.clone(), e))?;
        host.register_mmio(
            MemoryRegion::io(
                &format!("{path}-ecam"),
                ecam_size,
                Arc::new(host.ecam_mmio()),
            ),
            GPA::new(ecam_base),
        )
        .map_err(|e| device_error(path.clone(), e))?;

        for (idx, win) in resolve_mmio_windows(ctx).into_iter().enumerate() {
            let (name, ops) = if win.is_io {
                (
                    format!("{path}-io-{idx}"),
                    Arc::new(host.bridge().io_window(win.pci_base)),
                )
            } else {
                let label = if idx == 0 {
                    format!("{path}-mmio")
                } else {
                    format!("{path}-mmio-{idx}")
                };
                (label, Arc::new(host.mmio_window(win.pci_base)))
            };
            host.register_mmio(
                MemoryRegion::io(&name, win.size, ops),
                GPA::new(win.cpu_base),
            )
            .map_err(|e| device_error(path.clone(), e))?;
        }

        ctx.provide_bus(Arc::clone(host.bridge()))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(PciEcamDt { host }),
        })
    }
}

struct LineSink(IrqLine);

impl IrqSink for LineSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.0.set(level);
    }
}

fn connect_intx_from_interrupt_map(
    host: &PciEcamHost,
    ctx: &DtConnectCtx<'_>,
) -> Result<(), DtError> {
    let Ok(cells) = ctx.tree.get_u32_list(ctx.node, "interrupt-map") else {
        return Ok(());
    };
    let child_addr_cells = ctx.tree.address_cells(ctx.node) as usize;
    let child_irq_cells =
        ctx.tree.get_u32(ctx.node, "#interrupt-cells").unwrap_or(1) as usize;
    let prefix = child_addr_cells + child_irq_cells;
    let mut wired = [false; 4];
    let mut pos = 0usize;

    while pos + prefix < cells.len() {
        let pci_hi = if child_addr_cells > 0 { cells[pos] } else { 0 };
        let dev = ((pci_hi >> 11) & 0x1F) as u8;
        let pin = if child_irq_cells > 0 {
            cells[pos + child_addr_cells]
        } else {
            0
        } as u8;
        let parent_phandle = cells[pos + prefix];
        pos += prefix + 1;

        let Some(parent_node) = ctx.tree.node_by_phandle(parent_phandle) else {
            break;
        };
        // Per devicetree specification, parent unit address cells come from
        // the controller node's own `#address-cells` (0 when absent).
        let parent_addr_cells =
            ctx.tree.get_u32(parent_node, "#address-cells").unwrap_or(0)
                as usize;
        let parent_irq_cells = ctx
            .tree
            .get_u32(parent_node, "#interrupt-cells")
            .unwrap_or(1) as usize;
        let parent_total = parent_addr_cells + parent_irq_cells;
        if pos + parent_total > cells.len() {
            break;
        }
        let spec_start = pos + parent_addr_cells;
        let spec = &cells[spec_start..spec_start + parent_irq_cells];
        pos += parent_total;

        if !(1..=4).contains(&pin) {
            continue;
        }
        let slot = PciHostBridge::swizzle_intx(dev, pin);
        if wired[slot] {
            continue;
        }
        if let Some(domain) = lookup_dt_irq_domain(ctx.tree, parent_node) {
            let line = domain.map(spec)?;
            let src = InterruptSource::new(Arc::new(LineSink(line)), 0);
            host.connect_intx(slot, src);
            wired[slot] = true;
        }
    }
    Ok(())
}

struct MsiMapEntry {
    rid_base: u32,
    msi_base: u32,
    length: u32,
    target: Arc<dyn PciMsiTarget>,
}

fn connect_msi_from_dt(host: &PciEcamHost, ctx: &DtConnectCtx<'_>) {
    if let Ok(cells) = ctx.tree.get_u32_list(ctx.node, "msi-map") {
        let mask = ctx.tree.get_u32(ctx.node, "msi-map-mask").unwrap_or(0xFFFF);
        let mut entries = Vec::new();
        for chunk in cells.as_chunks::<4>().0 {
            let rid_base = chunk[0];
            let phandle = chunk[1];
            let msi_base = chunk[2];
            let length = chunk[3];
            let Some(ctrl) = ctx.tree.node_by_phandle(phandle) else {
                continue;
            };
            let Some(target) = lookup_dt_msi_target(ctx.tree, ctrl) else {
                continue;
            };
            entries.push(MsiMapEntry {
                rid_base,
                msi_base,
                length,
                target,
            });
        }
        if !entries.is_empty() {
            host.bridge().connect_msi_with_rid(Arc::new(
                move |rid, addr, data| {
                    let masked = rid & mask;
                    for entry in &entries {
                        if masked >= entry.rid_base
                            && (entry.length == 0
                                || masked
                                    < entry
                                        .rid_base
                                        .saturating_add(entry.length))
                        {
                            let dev_id = (masked - entry.rid_base)
                                .wrapping_add(entry.msi_base);
                            entry.target.deliver_msi(dev_id, addr, data);
                            return;
                        }
                    }
                },
            ));
            return;
        }
    }
    if let Ok(phandle) = ctx.tree.get_u32(ctx.node, "msi-parent") {
        if let Some(ctrl) = ctx.tree.node_by_phandle(phandle) {
            if let Some(target) = lookup_dt_msi_target(ctx.tree, ctrl) {
                host.bridge().connect_msi_with_rid(Arc::new(
                    move |rid, addr, data| {
                        target.deliver_msi(rid, addr, data);
                    },
                ));
            }
        }
    }
}

impl DtDevice for PciEcamDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        let count = ctx.irq_count()?;
        if count > 0 {
            for slot in 0..count.min(4) {
                if let Ok(line) = ctx.irq(slot) {
                    let src = InterruptSource::new(Arc::new(LineSink(line)), 0);
                    self.host.connect_intx(slot, src);
                }
            }
        } else {
            connect_intx_from_interrupt_map(&self.host, ctx)?;
        }
        connect_msi_from_dt(&self.host, ctx);
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let dma = ctx.dma_address_space();
        self.host.attach_dma_space(dma);
        let (bus, space) = ctx.bus_and_space();
        self.host
            .realize_onto(bus, space)
            .map_err(|e| device_error(path, e))
    }

    fn reset(&self) {
        self.host.reset_runtime();
    }
}

impl DtDriver for PciNicDriver {
    fn binding(&self) -> &'static DtBinding {
        &PCI_NIC_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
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
        let addr = PciAddress::new(reg[0] as u8, reg[1] as u8, reg[2] as u8)
            .ok_or_else(|| DtError::InvalidProperty {
                node: path.clone(),
                prop: "reg".into(),
                reason: "invalid PCI BDF (device < 32, function < 8)".into(),
            })?;
        let mac = match ctx.str("local-mac-address") {
            Ok(s) => {
                parse_mac(s).map_err(|reason| DtError::InvalidProperty {
                    node: path.clone(),
                    prop: "local-mac-address".into(),
                    reason,
                })?
            }
            Err(DtError::MissingProperty { .. }) => DEFAULT_MAC,
            Err(err) => return Err(err),
        };
        let nic = PciNic::new(&path, mac);
        bridge
            .attach_device(addr, Arc::clone(&nic) as Arc<dyn PciDevice>)
            .map_err(|e| device_error(path, e))?;
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(PciNicDt { nic }),
        })
    }
}

impl DtDevice for PciNicDt {
    fn reset(&self) {
        self.nic.reset();
    }
}

/// Devicetree drivers exported by `machina-hw-pci`.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    static DRIVERS: [&'static dyn DtDriver; 2] =
        [&PciEcamDriver, &PciNicDriver];
    &DRIVERS
}
