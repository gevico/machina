//! Devicetree drivers for memory regions, stubs, and miscellaneous MMIO
//! peripherals.

use std::sync::{Arc, Mutex};

use machina_accel::timer::{ClockType, VirtualClock};
use machina_core::address::GPA;
use machina_core::mobject::MObjectInfo;
use machina_hw_core::dt::{
    CpuResetSlot, DtBinding, DtConnectCtx, DtDevice, DtDriver, DtError,
    DtInstance, DtPostBuildCtx, DtProbeCtx, DtPropKind, DtPropSpec,
    PowerRequest,
};
use machina_hw_core::irq::{InterruptSource, IrqLine, IrqSink};
use machina_memory::region::MemoryRegion;
use machina_memory::RamBlock;

pub use crate::clock_dt::FixedClockDt;
use crate::clock_dt::FIXED_CLOCK_DRIVER;
use crate::cpu_reset_ctrl::{
    CpuResetCtrl, CpuResetCtrlMmio, CPU_RESET_CTRL_SIZE,
};
use crate::fault_stub::{
    FaultStubConfig, FaultStubDevice, DEFAULT_FAULT_READ_VALUE,
};
use crate::pl050::{Pl050, Pl050Mmio};
use crate::pvpanic::{
    event as pvpanic_event, Pvpanic, PvpanicMmio, PVPANIC_MMIO_SIZE,
};
use crate::sifive_e_aon::{
    SiFiveEAon, SiFiveEAonMmio, SIFIVE_E_LFCLK_DEFAULT_FREQ,
};
use crate::sifive_e_prci::{SifiveEPRCI, SifiveEPRCIMmio};
use crate::sifive_u_otp::{SiFiveUOtp, SiFiveUOtpMmio};
use crate::sifive_u_prci::{SifiveUPRCI, SifiveUPRCIMmio};
use crate::unimp::{Unimp, UnimpMmio};
use crate::virt_ctrl::{VirtCtrl, VirtCtrlAction, VirtCtrlMmio};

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
    /// Name of the node the regions were instantiated from.
    name: String,
    /// Whether guest writes are accepted (`true` for RAM/SRAM, `false`
    /// for ROM).
    writable: bool,
    /// Regions waiting to be added to the address space.
    pending: Mutex<Vec<(MemoryRegion, GPA)>>,
    /// Backing storage of every entry, in `reg` order.
    blocks: Vec<Arc<RamBlock>>,
    /// `(base, block)` pairs in `reg` order for runtime RAM discovery.
    ranges: Vec<(u64, Arc<RamBlock>)>,
}

impl MemoryDt {
    /// Returns the backing storage of every `reg` entry, in order, so
    /// the boot protocol can fill ROM contents.
    #[must_use]
    pub fn blocks(&self) -> &[Arc<RamBlock>] {
        &self.blocks
    }

    /// Returns whether this memory node accepts guest writes (RAM/SRAM).
    #[must_use]
    pub const fn is_writable(&self) -> bool {
        self.writable
    }

    /// Returns `(guest_base, block)` pairs for every `reg` entry, in order.
    #[must_use]
    pub fn ranges(&self) -> &[(u64, Arc<RamBlock>)] {
        &self.ranges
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
        let mut ranges = Vec::with_capacity(count);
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
            ranges.push((base, Arc::clone(&block)));
            blocks.push(block);
        }
        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(MemoryDt {
                name,
                writable: matches!(self.access, Access::ReadWrite),
                pending: Mutex::new(pending),
                blocks,
                ranges,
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

    fn object_info(&self) -> Option<MObjectInfo> {
        Some(MObjectInfo {
            local_id: self.name.clone(),
            object_path: None,
            parent_path: None,
            child_paths: Vec::new(),
        })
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

/// Forwards a level to a resolved devicetree interrupt line.
struct LineSink(IrqLine);

impl IrqSink for LineSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.0.set(level);
    }
}

/// SiFive E310 AON register space covers WDT, RTC, and PMU up to 0x150.
const SIFIVE_E_AON_MIN_SIZE: u64 = 0x150;
/// SiFive E310 PRCI registers end with PLLOUTDIV at 0x0c (4 bytes).
const SIFIVE_E_PRCI_MIN_SIZE: u64 = 0x10;
/// SiFive FU540 PRCI registers end with CLKMUXSTATUS at 0x2c (4 bytes).
const SIFIVE_U_PRCI_MIN_SIZE: u64 = 0x30;
/// SiFive FU540 OTP registers end with PWE at 0x38 (4 bytes).
const SIFIVE_U_OTP_MIN_SIZE: u64 = 0x3c;
/// ARM PL050 PrimeCell ID registers occupy 0xfe0..0x1000.
const PL050_MIN_SIZE: u64 = 0x1000;
/// Virt system controller registers are FEATURES (0x00) and CMD (0x04).
const VIRT_CTRL_MIN_SIZE: u64 = 0x8;
/// Default pvpanic supported events bitmask.
const PVPANIC_DEFAULT_EVENTS: u8 = pvpanic_event::PANICKED
    | pvpanic_event::CRASH_LOADED
    | pvpanic_event::SHUTDOWN;

const REG_SPEC: DtPropSpec = DtPropSpec {
    name: "reg",
    kind: DtPropKind::U32List,
    required: true,
    description: "MMIO window of the register block",
};

const IRQ_SPEC: DtPropSpec = DtPropSpec {
    name: "interrupts",
    kind: DtPropKind::U32List,
    required: false,
    description: "Interrupt specifier of the device",
};

static SIFIVE_E_AON_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,e310-aon"],
    description: "SiFive E310 Always-On block (watchdog)",
    properties: &[
        REG_SPEC,
        IRQ_SPEC,
        DtPropSpec {
            name: "clock-frequency",
            kind: DtPropKind::U32,
            required: false,
            description: "Watchdog clock frequency in Hz (default 32768)",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct SifiveEAonDriver;

/// A SiFive E310 AON instance built from a devicetree node.
pub struct SifiveEAonDt {
    aon: Arc<SiFiveEAon>,
    clock: Arc<VirtualClock>,
}

impl SifiveEAonDt {
    /// Returns the probed SiFive E310 AON device.
    #[must_use]
    pub fn device(&self) -> &Arc<SiFiveEAon> {
        &self.aon
    }

    /// Returns the virtual clock driving the AON watchdog counter.
    #[must_use]
    pub fn clock(&self) -> &Arc<VirtualClock> {
        &self.clock
    }
}

impl DtDriver for SifiveEAonDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_E_AON_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let freq =
            ctx.u32_or("clock-frequency", SIFIVE_E_LFCLK_DEFAULT_FREQ as u32)?;
        if freq == 0 {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("clock-frequency"),
                reason: String::from("clock-frequency must be non-zero"),
            });
        }
        let (base, size) = ctx.mmio_min(0, SIFIVE_E_AON_MIN_SIZE)?;

        let clock = Arc::new(VirtualClock::new(ClockType::Virtual));
        let aon = Arc::new(SiFiveEAon::new_named_with_freq(
            &name,
            Arc::clone(&clock),
            u64::from(freq),
        ));
        aon.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SiFiveEAonMmio(Arc::clone(&aon))),
        );
        aon.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifiveEAonDt { aon, clock }),
        })
    }
}

impl DtDevice for SifiveEAonDt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.aon
            .connect_irq(InterruptSource::new(Arc::new(LineSink(line)), irq));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.aon
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.aon.reset_runtime();
    }
}

static SIFIVE_E_PRCI_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,e310-prci", "sifive,e-prci0"],
    description: "SiFive E310 Power, Reset, Clock, Interrupt controller",
    properties: &[REG_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct SifiveEPrciDriver;

/// A SiFive E310 PRCI instance built from a devicetree node.
pub struct SifiveEPrciDt {
    prci: Arc<SifiveEPRCI>,
}

impl SifiveEPrciDt {
    /// Returns the probed SiFive E310 PRCI device.
    #[must_use]
    pub fn device(&self) -> &Arc<SifiveEPRCI> {
        &self.prci
    }
}

impl DtDriver for SifiveEPrciDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_E_PRCI_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, SIFIVE_E_PRCI_MIN_SIZE)?;

        let prci = SifiveEPRCI::new_named(&name);
        prci.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SifiveEPRCIMmio(Arc::clone(&prci))),
        );
        prci.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifiveEPrciDt { prci }),
        })
    }
}

impl DtDevice for SifiveEPrciDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.prci
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.prci.reset_runtime();
    }
}

static SIFIVE_U_PRCI_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,fu540-c000-prci"],
    description: "SiFive FU540-C000 Power, Reset, Clock, Interrupt controller",
    properties: &[REG_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct SifiveUPrciDriver;

/// A SiFive FU540 PRCI instance built from a devicetree node.
pub struct SifiveUPrciDt {
    prci: Arc<SifiveUPRCI>,
}

impl SifiveUPrciDt {
    /// Returns the probed SiFive FU540 PRCI device.
    #[must_use]
    pub fn device(&self) -> &Arc<SifiveUPRCI> {
        &self.prci
    }
}

impl DtDriver for SifiveUPrciDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_U_PRCI_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, SIFIVE_U_PRCI_MIN_SIZE)?;

        let prci = SifiveUPRCI::new_named(&name);
        prci.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SifiveUPRCIMmio(Arc::clone(&prci))),
        );
        prci.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifiveUPrciDt { prci }),
        })
    }
}

impl DtDevice for SifiveUPrciDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.prci
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.prci.reset_runtime();
    }
}

static SIFIVE_U_OTP_BINDING: DtBinding = DtBinding {
    compatible: &["sifive,fu540-c000-otp"],
    description: "SiFive FU540-C000 one-time programmable memory",
    properties: &[
        REG_SPEC,
        DtPropSpec {
            name: "machina,serial",
            kind: DtPropKind::U32,
            required: false,
            description: "Board serial number preloaded into OTP fuses",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct SifiveUOtpDriver;

/// A SiFive FU540 OTP instance built from a devicetree node.
pub struct SifiveUOtpDt {
    otp: Arc<SiFiveUOtp>,
}

impl SifiveUOtpDt {
    /// Returns the probed SiFive FU540 OTP device.
    #[must_use]
    pub fn device(&self) -> &Arc<SiFiveUOtp> {
        &self.otp
    }
}

impl DtDriver for SifiveUOtpDriver {
    fn binding(&self) -> &'static DtBinding {
        &SIFIVE_U_OTP_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let serial = ctx.u32_or("machina,serial", 0)?;
        let (base, size) = ctx.mmio_min(0, SIFIVE_U_OTP_MIN_SIZE)?;

        let otp = Arc::new(SiFiveUOtp::new_named_with_serial(&name, serial));
        otp.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(SiFiveUOtpMmio(Arc::clone(&otp))),
        );
        otp.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(SifiveUOtpDt { otp }),
        })
    }
}

impl DtDevice for SifiveUOtpDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.otp
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.otp.reset_runtime();
    }
}

static PVPANIC_BINDING: DtBinding = DtBinding {
    compatible: &["qemu,pvpanic-mmio"],
    description: "Paravirtualized panic MMIO device",
    properties: &[REG_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct PvpanicDriver;

/// A pvpanic MMIO instance built from a devicetree node.
pub struct PvpanicDt {
    pvpanic: Arc<Pvpanic>,
}

impl PvpanicDt {
    /// Returns the probed pvpanic device.
    #[must_use]
    pub fn device(&self) -> &Arc<Pvpanic> {
        &self.pvpanic
    }
}

impl DtDriver for PvpanicDriver {
    fn binding(&self) -> &'static DtBinding {
        &PVPANIC_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, PVPANIC_MMIO_SIZE)?;

        let pvpanic = Pvpanic::new_named(&name, PVPANIC_DEFAULT_EVENTS);
        match ctx.power() {
            Ok(power) => pvpanic.set_event_handler(Box::new(move |ev| {
                let req = if ev == pvpanic_event::SHUTDOWN {
                    PowerRequest::Shutdown
                } else {
                    PowerRequest::Fail(u32::from(ev))
                };
                power(req);
            })),
            Err(DtError::MissingBackend { .. }) => {}
            Err(err) => return Err(err),
        }
        pvpanic
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(PvpanicMmio(Arc::clone(&pvpanic))),
        );
        pvpanic
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(PvpanicDt { pvpanic }),
        })
    }
}

impl DtDevice for PvpanicDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.pvpanic
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.pvpanic.reset_runtime();
    }
}

static PL050_BINDING: DtBinding = DtBinding {
    compatible: &["arm,pl050"],
    description: "ARM PrimeCell PL050 PS/2 keyboard and mouse interface",
    properties: &[REG_SPEC, IRQ_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct Pl050Driver;

/// An ARM PL050 instance built from a devicetree node.
pub struct Pl050Dt {
    pl050: Arc<Pl050>,
}

impl Pl050Dt {
    /// Returns the probed PL050 device.
    #[must_use]
    pub fn device(&self) -> &Arc<Pl050> {
        &self.pl050
    }
}

impl DtDriver for Pl050Driver {
    fn binding(&self) -> &'static DtBinding {
        &PL050_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, PL050_MIN_SIZE)?;

        let pl050 = Arc::new(Pl050::new_named(&name));
        pl050
            .attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(Pl050Mmio(Arc::clone(&pl050))),
        );
        pl050
            .register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(Pl050Dt { pl050 }),
        })
    }
}

impl DtDevice for Pl050Dt {
    fn connect(&self, ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        if ctx.irq_count()? == 0 {
            return Ok(());
        }
        let line = ctx.irq(0)?;
        let irq = line.irq_num();
        self.pl050
            .connect_irq(InterruptSource::new(Arc::new(LineSink(line)), irq));
        Ok(())
    }

    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.pl050
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.pl050.reset_runtime();
    }
}

static VIRT_CTRL_BINDING: DtBinding = DtBinding {
    compatible: &["machina,virt-ctrl"],
    description: "Machina virtual system power controller",
    properties: &[REG_SPEC],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct VirtCtrlDriver;

/// A virtual system controller instance built from a devicetree node.
pub struct VirtCtrlDt {
    ctrl: Arc<VirtCtrl>,
}

impl VirtCtrlDt {
    /// Returns the probed virtual system controller device.
    #[must_use]
    pub fn device(&self) -> &Arc<VirtCtrl> {
        &self.ctrl
    }
}

impl DtDriver for VirtCtrlDriver {
    fn binding(&self) -> &'static DtBinding {
        &VIRT_CTRL_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, VIRT_CTRL_MIN_SIZE)?;
        let power = ctx.power()?;

        let ctrl = VirtCtrl::new_named(&name);
        ctrl.set_action_handler(Box::new(move |action| {
            power(match action {
                VirtCtrlAction::Reset => PowerRequest::Reset,
                VirtCtrlAction::Halt => PowerRequest::Shutdown,
                VirtCtrlAction::Panic => PowerRequest::Fail(1),
            });
        }));
        ctrl.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(VirtCtrlMmio(Arc::clone(&ctrl))),
        );
        ctrl.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(VirtCtrlDt { ctrl }),
        })
    }
}

impl DtDevice for VirtCtrlDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.ctrl
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.ctrl.reset_runtime();
    }
}

static CPU_RESET_CTRL_BINDING: DtBinding = DtBinding {
    compatible: &["machina,cpu-reset-ctrl"],
    description: "Machina cross-cluster CPU reset/power controller",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO window of the CPU reset controller registers",
        },
        DtPropSpec {
            name: "cpus",
            kind: DtPropKind::U32List,
            required: true,
            description: "Phandles of the target CPUs controlled by CPU_SEL",
        },
    ],
    phandle_deps: &["cpus"],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct CpuResetCtrlDriver;

/// A `machina,cpu-reset-ctrl` instantiated from a devicetree node.
pub struct CpuResetCtrlDt {
    ctrl: Arc<CpuResetCtrl>,
}

impl CpuResetCtrlDt {
    /// Returns the underlying CPU reset controller device.
    #[must_use]
    pub fn device(&self) -> &Arc<CpuResetCtrl> {
        &self.ctrl
    }
}

impl DtDriver for CpuResetCtrlDriver {
    fn binding(&self) -> &'static DtBinding {
        &CPU_RESET_CTRL_BINDING
    }

    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError> {
        let path = ctx.path();
        let name = ctx.tree.name(ctx.node)?.to_string();
        let (base, size) = ctx.mmio_min(0, CPU_RESET_CTRL_SIZE)?;
        let cpu_nodes = ctx.phandle_nodes("cpus")?;
        if cpu_nodes.is_empty() {
            return Err(DtError::InvalidProperty {
                node: path,
                prop: String::from("cpus"),
                reason: String::from("must list at least one CPU phandle"),
            });
        }
        let mut slots: Vec<Option<Arc<CpuResetSlot>>> =
            Vec::with_capacity(cpu_nodes.len());
        for cpu_node in cpu_nodes {
            if !ctx.tree.is_enabled(cpu_node) {
                slots.push(None);
                continue;
            }
            let dev = ctx.device(cpu_node)?;
            let Some(slot) = dev.cpu_reset_slot() else {
                let target_path = ctx.tree.path(cpu_node).unwrap_or("?");
                return Err(DtError::InvalidProperty {
                    node: path,
                    prop: String::from("cpus"),
                    reason: format!(
                        "{target_path} is not a CPU with reset control"
                    ),
                });
            };
            slots.push(Some(slot));
        }

        let ctrl = CpuResetCtrl::new_named(&name, slots);
        ctrl.attach_to_bus(ctx.sysbus())
            .map_err(|e| bus_error(path.clone(), e))?;
        let region = MemoryRegion::io(
            &name,
            size,
            Arc::new(CpuResetCtrlMmio(Arc::clone(&ctrl))),
        );
        ctrl.register_mmio(region, GPA::new(base))
            .map_err(|e| bus_error(path, e))?;

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(CpuResetCtrlDt { ctrl }),
        })
    }
}

impl DtDevice for CpuResetCtrlDt {
    fn post_build(&self, ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        let path = ctx.path();
        let (sysbus, space) = ctx.bus_and_space();
        self.ctrl
            .realize_onto(sysbus, space)
            .map_err(|e| bus_error(path, e))
    }

    fn reset(&self) {
        self.ctrl.reset_runtime();
    }
}

static FAULT_STUB_BINDING: DtBinding = DtBinding {
    compatible: &["machina,fault-stub"],
    description: "Configurable MMIO fault injection stub device",
    properties: &[
        DtPropSpec {
            name: "reg",
            kind: DtPropKind::U32List,
            required: true,
            description: "MMIO windows of the fault stub device",
        },
        DtPropSpec {
            name: "machina,read-value",
            kind: DtPropKind::U32,
            required: false,
            description: "Default 32 bit value returned on MMIO reads",
        },
        DtPropSpec {
            name: "machina,sticky-read",
            kind: DtPropKind::Bool,
            required: false,
            description: "Always return read value even after guest writes",
        },
        DtPropSpec {
            name: "machina,ignore-writes",
            kind: DtPropKind::Bool,
            required: false,
            description: "Drop all writes while still recording counters",
        },
        DtPropSpec {
            name: "machina,log-access",
            kind: DtPropKind::Bool,
            required: false,
            description: "Emit diagnostic trace records for every MMIO access",
        },
    ],
    phandle_deps: &[],
    on_bus: None,
    provides_bus: None,
    device_type: None,
};

struct FaultStubDriver;

/// Fault injection stub instance(s) instantiated from one devicetree node.
pub struct FaultStubDt {
    devices: Vec<Arc<FaultStubDevice>>,
}

impl FaultStubDt {
    /// Returns the primary fault stub device for the first `reg` entry.
    #[must_use]
    pub fn device(&self) -> &Arc<FaultStubDevice> {
        &self.devices[0]
    }

    /// Returns all fault stub devices instantiated for the node `reg` entries.
    #[must_use]
    pub fn devices(&self) -> &[Arc<FaultStubDevice>] {
        &self.devices
    }
}

impl DtDriver for FaultStubDriver {
    fn binding(&self) -> &'static DtBinding {
        &FAULT_STUB_BINDING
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

        let read_value =
            ctx.u32_or("machina,read-value", DEFAULT_FAULT_READ_VALUE)?;
        let sticky_read = ctx.bool("machina,sticky-read");
        let ignore_writes = ctx.bool("machina,ignore-writes");
        let log_access =
            match ctx.tree.get_bytes(ctx.node, "machina,log-access") {
                Ok(bytes) => bytes.is_empty() || bytes.iter().any(|b| *b != 0),
                Err(_) => true,
            };
        let config = FaultStubConfig {
            read_value,
            sticky_read,
            ignore_writes,
            log_access,
        };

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
            let dev = FaultStubDevice::new(&dev_name, size, config);
            dev.attach_to_bus(ctx.sysbus())
                .map_err(|e| bus_error(path.clone(), e))?;
            let region = dev.memory_region();
            dev.register_mmio(region, GPA::new(base))
                .map_err(|e| bus_error(path.clone(), e))?;
            devices.push(dev);
        }

        Ok(DtInstance {
            node: ctx.node,
            device: Arc::new(FaultStubDt { devices }),
        })
    }
}

impl DtDevice for FaultStubDt {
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
static SIFIVE_E_AON_DRIVER: SifiveEAonDriver = SifiveEAonDriver;
static SIFIVE_E_PRCI_DRIVER: SifiveEPrciDriver = SifiveEPrciDriver;
static SIFIVE_U_PRCI_DRIVER: SifiveUPrciDriver = SifiveUPrciDriver;
static SIFIVE_U_OTP_DRIVER: SifiveUOtpDriver = SifiveUOtpDriver;
static PVPANIC_DRIVER: PvpanicDriver = PvpanicDriver;
static PL050_DRIVER: Pl050Driver = Pl050Driver;
static VIRT_CTRL_DRIVER: VirtCtrlDriver = VirtCtrlDriver;
static CPU_RESET_CTRL_DRIVER: CpuResetCtrlDriver = CpuResetCtrlDriver;
static FAULT_STUB_DRIVER: FaultStubDriver = FaultStubDriver;
static DRIVERS: [&dyn DtDriver; 14] = [
    &FIXED_CLOCK_DRIVER,
    &SRAM_DRIVER,
    &ROM_DRIVER,
    &MEMORY_DRIVER,
    &UNIMP_DRIVER,
    &SIFIVE_E_AON_DRIVER,
    &SIFIVE_E_PRCI_DRIVER,
    &SIFIVE_U_PRCI_DRIVER,
    &SIFIVE_U_OTP_DRIVER,
    &PVPANIC_DRIVER,
    &PL050_DRIVER,
    &VIRT_CTRL_DRIVER,
    &CPU_RESET_CTRL_DRIVER,
    &FAULT_STUB_DRIVER,
];

/// Returns the devicetree drivers provided by this crate.
#[must_use]
pub fn dt_drivers() -> &'static [&'static dyn DtDriver] {
    &DRIVERS
}
