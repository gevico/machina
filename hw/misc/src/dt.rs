//! Devicetree drivers for SRAM, ROM, system memory and unimplemented stubs.

use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_hw_core::dt::{
    DtBinding, DtDevice, DtDriver, DtError, DtInstance, DtPostBuildCtx,
    DtProbeCtx, DtPropKind, DtPropSpec,
};
use machina_memory::region::MemoryRegion;
use machina_memory::RamBlock;

use crate::unimp::{Unimp, UnimpMmio};

static SRAM_BINDING: DtBinding = DtBinding {
    compatible: &["mmio-sram"],
    description: "On-chip SRAM",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32List,
        required: true,
        description: "Windows of the memory, one RAM region per entry",
    }],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static ROM_BINDING: DtBinding = DtBinding {
    compatible: &["machina,rom"],
    description: "Read-only memory filled in by the boot protocol",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32List,
        required: true,
        description: "Windows of the memory, one ROM region per entry",
    }],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

static MEMORY_BINDING: DtBinding = DtBinding {
    compatible: &[],
    description: "System memory, matched by device_type = \"memory\"",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32List,
        required: true,
        description: "Windows of the memory, one RAM region per entry",
    }],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: Some("memory"),
};

/// How the guest may access a memory node.
#[derive(Clone, Copy)]
enum Access {
    ReadWrite,
    ReadOnly,
}

struct MemoryDriver {
    binding: &'static DtBinding,
    access: Access,
}

/// Memory regions instantiated from the `reg` entries of one node.
pub struct MemoryDt {
    /// Regions waiting to be added to the address space.
    pending: Mutex<Vec<(MemoryRegion, GPA)>>,
    /// Backing storage of every entry, in `reg` order.
    blocks: Vec<Arc<RamBlock>>,
}

impl MemoryDt {
    /// Returns the backing storage of every `reg` entry, in order, so
    /// the boot protocol can fill ROM contents.
    #[must_use]
    pub fn blocks(&self) -> &[Arc<RamBlock>] {
        &self.blocks
    }
}

impl DtDriver for MemoryDriver {
    fn binding(&self) -> &'static DtBinding {
        self.binding
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let name = ctx.tree.name(ctx.node)?.to_string();
        let count = ctx.mmio_count()?;
        if count == 0 {
            return Err(DtError::InvalidProperty {
                node: ctx.path(),
                prop: String::from("reg"),
                reason: String::from("no memory window is listed"),
            });
        }
        let mut pending = Vec::with_capacity(count);
        let mut blocks = Vec::with_capacity(count);
        for index in 0..count {
            let (base, size) = ctx.mmio(index)?;
            if size == 0 {
                return Err(DtError::InvalidProperty {
                    node: ctx.path(),
                    prop: String::from("reg"),
                    reason: format!("entry {index} has a zero size"),
                });
            }
            // Entries of one node must not share a region name.
            let region_name = format!("{name}.{index}");
            let (region, block) = match self.access {
                Access::ReadWrite => MemoryRegion::ram(&region_name, size),
                Access::ReadOnly => MemoryRegion::rom(&region_name, size),
            };
            pending.push((region, GPA::new(base)));
            blocks.push(block);
        }
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(MemoryDt {
                pending: Mutex::new(pending),
                blocks,
            }),
        })
    }
}

impl DtDevice for MemoryDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        let space = ctx.address_space();
        for (region, base) in pending {
            space.root_mut().add_subregion(region, base);
        }
        space.update_flat_view();
        Ok(())
    }
}

static UNIMP_BINDING: DtBinding = DtBinding {
    compatible: &["machina,unimplemented-device"],
    description: "Unimplemented MMIO stub returning zero on reads",
    properties: &[DtPropSpec {
        name: "reg",
        kind: DtPropKind::U32List,
        required: true,
        description: "MMIO windows of the stubbed device",
    }],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct UnimpDriver;

/// Unimplemented MMIO stub(s) instantiated from one devicetree node.
pub struct UnimpDt {
    devices: Vec<Arc<Unimp>>,
}

impl UnimpDt {
    /// Returns the stub devices instantiated for the node's `reg` entries.
    #[must_use]
    pub fn devices(&self) -> &[Arc<Unimp>] {
        &self.devices
    }
}

fn bus_error(path: String, err: impl std::fmt::Display) -> DtError {
    DtError::Bus {
        node: path,
        reason: err.to_string(),
    }
}

impl DtDriver for UnimpDriver {
    fn binding(&self) -> &'static DtBinding {
        &UNIMP_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let count = ctx.mmio_count()?;
        if count == 0 {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("reg"),
                reason: String::from("no MMIO window is listed"),
            });
        }
        let mut devices = Vec::with_capacity(count);
        for index in 0..count {
            let (base, size) = ctx.mmio(index)?;
            if size == 0 {
                return Err(DtError::InvalidProperty {
                    node: path,
                    prop: String::from("reg"),
                    reason: format!("entry {index} has a zero size"),
                });
            }
            let dev_name = if count == 1 {
                name.clone()
            } else {
                format!("{name}.{index}")
            };
            let dev = Unimp::new(&dev_name, size);
            dev.attach_to_bus(ctx.sysbus())
                .map_err(|e| bus_error(path.clone(), e))?;
            let region = MemoryRegion::io(
                &dev_name,
                size,
                Arc::new(UnimpMmio(Arc::clone(&dev))),
            );
            dev.register_mmio(region, GPA::new(base))
                .map_err(|e| bus_error(path.clone(), e))?;
            devices.push(dev);
        }
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(UnimpDt { devices }),
        })
    }
}

impl DtDevice for UnimpDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        for dev in &self.devices {
            dev.realize_onto(sysbus, space)
                .map_err(|e| bus_error(path.clone(), e))?;
        }
        Ok(())
    }

    fn reset(&self) {
        for dev in &self.devices {
            dev.reset_runtime();
        }
    }
}

static SRAM_DRIVER: MemoryDriver = MemoryDriver {
    binding: &SRAM_BINDING,
    access: Access::ReadWrite,
};
static ROM_DRIVER: MemoryDriver = MemoryDriver {
    binding: &ROM_BINDING,
    access: Access::ReadOnly,
};
static MEMORY_DRIVER: MemoryDriver = MemoryDriver {
    binding: &MEMORY_BINDING,
    access: Access::ReadWrite,
};
static UNIMP_DRIVER: UnimpDriver = UnimpDriver;
static DRIVERS: [&dyn DtDriver; 4] =
    [&SRAM_DRIVER, &ROM_DRIVER, &MEMORY_DRIVER, &UNIMP_DRIVER];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
