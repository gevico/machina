//! ARM Generic Interrupt Controller v3 (GICv3) and Interrupt Translation
//! Service (ITS).
//!
//! Models the GICv3 Distributor (GICD), per-CPU Redistributors (GICR),
//! CPU interface operations (`ack_irq`, `eoi_irq`, `send_sgi`), LPI delivery,
//! and the GICv3 ITS for PCIe MSI/MSI-X translation.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use machina_core::address::GPA;
use machina_core::device_cell::DeviceRegs;
use machina_hw_core::bus::SysBusDeviceState;
use machina_hw_core::irq::{InterruptSource, IrqSink};
use machina_memory::address_space::AddressSpace;
use machina_memory::region::MmioOps;

/// Standard GICD register window size (64 KiB).
pub const GICD_SIZE: u64 = 0x1_0000;
/// Standard GICR per-CPU frame stride (128 KiB: RD_base + SGI_base).
pub const GICR_STRIDE: u64 = 0x2_0000;
/// Offset of SGI_base within a single CPU's Redistributor frame.
pub const GICR_SGI_BASE: u64 = 0x1_0000;
/// Standard GICv3 ITS register window size (128 KiB: control + translation).
pub const GITS_SIZE: u64 = 0x2_0000;
/// Offset of `GITS_TRANSLATER` within the ITS register window.
pub const GITS_TRANSLATER_OFFSET: u64 = 0x1_0040;
/// Spurious interrupt ID returned when no pending enabled interrupt exists.
pub const GIC_SPURIOUS_INTID: u32 = 1023;
/// First Shared Peripheral Interrupt (SPI) ID.
pub const GIC_SPI_BASE: u32 = 32;
/// First Private Peripheral Interrupt (PPI) ID.
pub const GIC_PPI_BASE: u32 = 16;
/// First Locality-specific Peripheral Interrupt (LPI) ID.
pub const GIC_LPI_BASE: u32 = 8192;

// Distributor register offsets.
const GICD_CTLR: u64 = 0x0000;
const GICD_TYPER: u64 = 0x0004;
const GICD_IIDR: u64 = 0x0008;
const GICD_IGROUPR_BASE: u64 = 0x0080;
const GICD_ISENABLER_BASE: u64 = 0x0100;
const GICD_ICENABLER_BASE: u64 = 0x0180;
const GICD_ISPENDR_BASE: u64 = 0x0200;
const GICD_ICPENDR_BASE: u64 = 0x0280;
const GICD_ISACTIVER_BASE: u64 = 0x0300;
const GICD_ICACTIVER_BASE: u64 = 0x0380;
const GICD_IPRIORITYR_BASE: u64 = 0x0400;
const GICD_ICFGR_BASE: u64 = 0x0C00;
const GICD_IROUTER_BASE: u64 = 0x6100;
const GICD_PIDR2: u64 = 0xFFE8;

// Redistributor RD_base register offsets.
const GICR_CTLR: u64 = 0x0000;
const GICR_IIDR: u64 = 0x0004;
const GICR_TYPER: u64 = 0x0008;
const GICR_WAKER: u64 = 0x0014;
const GICR_PROPBASER: u64 = 0x0070;
const GICR_PENDBASER: u64 = 0x0078;
const GICR_PIDR2: u64 = 0xFFE8;

// Redistributor SGI_base register offsets (relative to GICR_SGI_BASE).
const GICR_IGROUPR0: u64 = 0x0080;
const GICR_ISENABLER0: u64 = 0x0100;
const GICR_ICENABLER0: u64 = 0x0180;
const GICR_ISPENDR0: u64 = 0x0200;
const GICR_ICPENDR0: u64 = 0x0280;
const GICR_ISACTIVER0: u64 = 0x0300;
const GICR_ICACTIVER0: u64 = 0x0380;
const GICR_IPRIORITYR_BASE: u64 = 0x0400;
const GICR_ICFGR0: u64 = 0x0C00;
const GICR_ICFGR1: u64 = 0x0C04;

// GICD_CTLR bits.
const GICD_CTLR_ENABLE_GRP0: u32 = 1 << 0;
const GICD_CTLR_ENABLE_GRP1_NS: u32 = 1 << 1;
const GICD_CTLR_ARE_NS: u32 = 1 << 5;

// GICD_TYPER bits.
const GICD_TYPER_LPIS: u32 = 1 << 17;
/// `IDbits = 15` advertises 16-bit interrupt IDs (up to 65535 for LPIs).
const GICD_TYPER_ID_BITS: u32 = 15 << 19;

// GICR bits.
const GICR_CTLR_ENABLE_LPIS: u32 = 1 << 0;
const GICR_TYPER_PLPIS: u64 = 1 << 0;
const GICR_PROPBASER_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

// GICR_WAKER bits.
const GICR_WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
const GICR_WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;

/// Architecture revision 3 encoded in PIDR2[7:4].
const GICV3_PIDR2: u32 = 0x30;
/// Implementer ID for Machina virtual GICv3.
const GICV3_IIDR: u32 = 0x0000_043B;

fn read_reg64(val: u64, sub_off: u64, size: u32) -> u64 {
    if size == 4 {
        if (sub_off & 4) != 0 {
            val >> 32
        } else {
            val & 0xFFFF_FFFF
        }
    } else {
        val
    }
}

fn write_reg64(slot: &mut u64, sub_off: u64, value: u64, size: u32) {
    if size == 8 {
        *slot = value;
    } else if (sub_off & 4) == 0 {
        *slot = (*slot & 0xFFFF_FFFF_0000_0000) | (value & 0xFFFF_FFFF);
    } else {
        *slot = (*slot & 0xFFFF_FFFF) | ((value & 0xFFFF_FFFF) << 32);
    }
}

/// Per-CPU redistributor and CPU interface state (SGIs, PPIs, and LPIs).
#[derive(Clone, Debug)]
struct RedistState {
    ctlr: u32,
    waker: u32,
    propbaser: u64,
    pendbaser: u64,
    group0: u32,
    enabled: u32,
    pending: u32,
    active: u32,
    level: u32,
    priority: [u8; 32],
    icfgr0: u32,
    icfgr1: u32,
    /// Pending LPIs (`>= 8192`) targeting this redistributor.
    lpi_pending: BTreeSet<u32>,
    /// CPU interface priority mask (`ICC_PMR_EL1`).
    pmr: u8,
    /// CPU interface Group 1 enable (`ICC_IGRPEN1_EL1`).
    igrpen1: bool,
    /// CPU interface Group 0 enable (`ICC_IGRPEN0_EL1`).
    igrpen0: bool,
}

impl RedistState {
    fn new() -> Self {
        Self {
            ctlr: 0,
            waker: GICR_WAKER_PROCESSOR_SLEEP | GICR_WAKER_CHILDREN_ASLEEP,
            propbaser: 0,
            pendbaser: 0,
            group0: 0xFFFF_FFFF,
            enabled: 0,
            pending: 0,
            active: 0,
            level: 0,
            priority: [0; 32],
            icfgr0: 0xAAAA_AAAA,
            icfgr1: 0,
            lpi_pending: BTreeSet::new(),
            pmr: 0xFF,
            igrpen1: true,
            igrpen0: false,
        }
    }
}

fn lpi_config(
    rd: &RedistState,
    lpi: u32,
    dma: Option<&AddressSpace>,
) -> (bool, u8) {
    let prop_base = rd.propbaser & GICR_PROPBASER_ADDR_MASK;
    if prop_base != 0 {
        if let Some(space) = dma {
            let offset = u64::from(lpi - GIC_LPI_BASE);
            let mut byte = [0u8; 1];
            if space.read_bytes(GPA::new(prop_base + offset), &mut byte)
                && byte[0] != 0
            {
                let enabled = (byte[0] & 0x1) != 0;
                let prio = byte[0] & 0xFC;
                return (enabled, prio);
            }
        }
    }
    (true, 0)
}

struct GicV3Regs {
    ctlr: u32,
    /// Total interrupt lines including SGIs/PPIs (multiple of 32, >= 64).
    num_irqs: u32,
    /// SPI group bitmap (bit per INTID, word 0 unused).
    group: Vec<u32>,
    enabled: Vec<u32>,
    pending: Vec<u32>,
    active: Vec<u32>,
    level: Vec<u32>,
    priority: Vec<u8>,
    icfgr: Vec<u32>,
    irouter: Vec<u64>,
    redists: Vec<RedistState>,
}

impl GicV3Regs {
    fn new(num_cpus: u32, num_irqs: u32) -> Self {
        let num_cpus = num_cpus.max(1) as usize;
        let num_irqs = num_irqs.max(64).next_multiple_of(32).min(1020);
        let words = (num_irqs as usize).div_ceil(32);
        Self {
            ctlr: GICD_CTLR_ARE_NS,
            num_irqs,
            group: vec![0xFFFF_FFFF; words],
            enabled: vec![0; words],
            pending: vec![0; words],
            active: vec![0; words],
            level: vec![0; words],
            priority: vec![0; num_irqs as usize],
            icfgr: vec![0; (num_irqs as usize).div_ceil(16)],
            irouter: vec![0; num_irqs as usize],
            redists: vec![RedistState::new(); num_cpus],
        }
    }

    fn reset(&mut self) {
        let num_cpus = self.redists.len() as u32;
        let num_irqs = self.num_irqs;
        *self = Self::new(num_cpus, num_irqs);
    }

    fn dist_enabled(&self) -> bool {
        (self.ctlr & (GICD_CTLR_ENABLE_GRP0 | GICD_CTLR_ENABLE_GRP1_NS)) != 0
    }

    fn highest_pending_for_cpu(
        &self,
        cpu: usize,
        dma: Option<&AddressSpace>,
    ) -> Option<(u32, u8)> {
        let rd = self.redists.get(cpu)?;
        if !rd.igrpen1 && !rd.igrpen0 {
            return None;
        }
        let mut best: Option<(u32, u8)> = None;
        // 1. Check local SGIs (0..15) and PPIs (16..31).
        let local_mask = (rd.pending | rd.level) & rd.enabled & !rd.active;
        if local_mask != 0 {
            for intid in 0..32u32 {
                if (local_mask & (1u32 << intid)) != 0 {
                    let prio = rd.priority[intid as usize];
                    if prio < rd.pmr && best.is_none_or(|(_, p)| prio < p) {
                        best = Some((intid, prio));
                    }
                }
            }
        }
        // 2. Check Shared Peripheral Interrupts (SPIs, 32..num_irqs).
        if self.dist_enabled() {
            let words = (self.num_irqs as usize) / 32;
            for w in 1..words {
                let mask = (self.pending[w] | self.level[w])
                    & self.enabled[w]
                    & !self.active[w];
                if mask == 0 {
                    continue;
                }
                for bit in 0..32u32 {
                    if (mask & (1u32 << bit)) == 0 {
                        continue;
                    }
                    let intid = (w as u32) * 32 + bit;
                    if intid >= self.num_irqs {
                        break;
                    }
                    let route = self.irouter[intid as usize];
                    let target_cpu = (route & 0xFF) as usize;
                    let any_cpu = (route & (1 << 31)) != 0;
                    if !any_cpu && target_cpu != cpu {
                        continue;
                    }
                    let prio = self.priority[intid as usize];
                    if prio < rd.pmr && best.is_none_or(|(_, p)| prio < p) {
                        best = Some((intid, prio));
                    }
                }
            }
        }
        // 3. Check pending Locality-specific Peripheral Interrupts (>= 8192).
        if (rd.ctlr & GICR_CTLR_ENABLE_LPIS) != 0 && rd.igrpen1 {
            for &lpi in &rd.lpi_pending {
                let (enabled, prio) = lpi_config(rd, lpi, dma);
                if enabled
                    && prio < rd.pmr
                    && best.is_none_or(|(_, p)| prio < p)
                {
                    best = Some((lpi, prio));
                }
            }
        }
        best
    }
}

/// ARM GICv3 interrupt controller device model.
#[derive(machina_hw_core::SysBusDevice)]
#[mom(state = state, lock = "parking_lot", before_unrealize = lower_outputs)]
pub struct GicV3 {
    state: parking_lot::Mutex<SysBusDeviceState>,
    regs: DeviceRegs<GicV3Regs>,
    num_cpus: u32,
    num_irqs: u32,
    cpu_outputs: parking_lot::Mutex<Vec<Option<InterruptSource>>>,
    dma: parking_lot::Mutex<Option<Arc<AddressSpace>>>,
}

impl GicV3 {
    /// Create a new GICv3 supporting `num_cpus` redistributors and `num_irqs`
    /// total interrupt IDs (SGIs + PPIs + SPIs).
    #[must_use]
    pub fn new(num_cpus: u32, num_irqs: u32) -> Self {
        Self::new_named("gicv3", num_cpus, num_irqs)
    }

    /// Create a named GICv3 instance.
    #[must_use]
    pub fn new_named(
        name: impl Into<String>,
        num_cpus: u32,
        num_irqs: u32,
    ) -> Self {
        let num_cpus = num_cpus.max(1);
        let num_irqs = num_irqs.max(64).next_multiple_of(32).min(1020);
        let name = name.into();
        Self {
            state: parking_lot::Mutex::new(SysBusDeviceState::new(&name)),
            regs: DeviceRegs::new(GicV3Regs::new(num_cpus, num_irqs)),
            num_cpus,
            num_irqs,
            cpu_outputs: parking_lot::Mutex::new(vec![None; num_cpus as usize]),
            dma: parking_lot::Mutex::new(None),
        }
    }

    /// Attach guest memory space for reading LPI configuration tables.
    pub fn attach_dma_space(&self, space: Arc<AddressSpace>) {
        *self.dma.lock() = Some(space);
    }

    /// Number of configured CPU redistributors.
    #[must_use]
    pub fn num_cpus(&self) -> u32 {
        self.num_cpus
    }

    /// Total number of interrupt IDs (including SGIs and PPIs).
    #[must_use]
    pub fn num_irqs(&self) -> u32 {
        self.num_irqs
    }

    /// Connect CPU `cpu_idx` IRQ output line.
    pub fn connect_cpu_output(&self, cpu_idx: usize, source: InterruptSource) {
        let mut outs = self.cpu_outputs.lock();
        if cpu_idx >= outs.len() {
            outs.resize(cpu_idx + 1, None);
        }
        outs[cpu_idx] = Some(source);
    }

    /// Reset all distributor and redistributor state and lower CPU IRQ lines.
    pub fn reset_runtime(&self) {
        self.regs.borrow_mut().reset();
        self.lower_outputs();
    }

    fn lower_outputs(&self) {
        let outs = self.cpu_outputs.lock();
        for out in outs.iter().flatten() {
            out.lower();
        }
    }

    fn update_cpu_line(&self, cpu: usize) {
        let dma = self.dma.lock().clone();
        let pending = {
            let r = self.regs.borrow();
            r.highest_pending_for_cpu(cpu, dma.as_deref()).is_some()
        };
        let outs = self.cpu_outputs.lock();
        if let Some(Some(src)) = outs.get(cpu) {
            src.set(pending);
        }
    }

    fn update_all_cpu_lines(&self) {
        let dma = self.dma.lock().clone();
        let levels: Vec<bool> = {
            let r = self.regs.borrow();
            (0..r.redists.len())
                .map(|cpu| {
                    r.highest_pending_for_cpu(cpu, dma.as_deref()).is_some()
                })
                .collect()
        };
        let outs = self.cpu_outputs.lock();
        for (cpu, level) in levels.into_iter().enumerate() {
            if let Some(Some(src)) = outs.get(cpu) {
                src.set(level);
            }
        }
    }

    /// Re-evaluate pending interrupts across all CPUs (used after ITS
    /// LPI configuration invalidations).
    pub fn refresh_cpu_lines(&self) {
        self.update_all_cpu_lines();
    }

    /// Inject a Locality-specific Peripheral Interrupt (`lpi >= 8192`) into
    /// redistributor `cpu`.
    pub fn inject_lpi(&self, cpu: usize, lpi: u32) {
        if lpi < GIC_LPI_BASE {
            return;
        }
        {
            let mut r = self.regs.borrow_mut();
            let Some(rd) = r.redists.get_mut(cpu) else {
                return;
            };
            rd.lpi_pending.insert(lpi);
        }
        self.update_cpu_line(cpu);
    }

    /// Clear a pending LPI (`lpi >= 8192`) on redistributor `cpu`.
    pub fn clear_lpi(&self, cpu: usize, lpi: u32) {
        if lpi < GIC_LPI_BASE {
            return;
        }
        {
            let mut r = self.regs.borrow_mut();
            let Some(rd) = r.redists.get_mut(cpu) else {
                return;
            };
            rd.lpi_pending.remove(&lpi);
        }
        self.update_cpu_line(cpu);
    }

    /// Assert or deassert an SPI (`intid >= 32`).
    pub fn set_spi(&self, intid: u32, level: bool) {
        if intid < GIC_SPI_BASE || intid >= self.num_irqs {
            return;
        }
        {
            let mut r = self.regs.borrow_mut();
            let w = (intid / 32) as usize;
            let bit = 1u32 << (intid % 32);
            let is_edge = ((r.icfgr[(intid / 16) as usize]
                >> ((intid % 16) * 2 + 1))
                & 1)
                != 0;
            let prev = (r.level[w] & bit) != 0;
            if level {
                r.level[w] |= bit;
                if !is_edge || !prev {
                    r.pending[w] |= bit;
                }
            } else {
                r.level[w] &= !bit;
                if !is_edge {
                    r.pending[w] &= !bit;
                }
            }
        }
        self.update_all_cpu_lines();
    }

    /// Assert or deassert a PPI (`16..32`) or SGI (`0..16`) for `cpu`.
    pub fn set_ppi(&self, cpu: usize, intid: u32, level: bool) {
        if intid >= GIC_SPI_BASE {
            return;
        }
        {
            let mut r = self.regs.borrow_mut();
            let Some(rd) = r.redists.get_mut(cpu) else {
                return;
            };
            let bit = 1u32 << intid;
            if level {
                rd.level |= bit;
                rd.pending |= bit;
            } else {
                rd.level &= !bit;
                rd.pending &= !bit;
            }
        }
        self.update_cpu_line(cpu);
    }

    /// Return highest-priority pending enabled interrupt ID for `cpu` without
    /// acknowledging it.
    #[must_use]
    pub fn highest_pending_irq(&self, cpu: usize) -> Option<u32> {
        let dma = self.dma.lock().clone();
        self.regs
            .borrow()
            .highest_pending_for_cpu(cpu, dma.as_deref())
            .map(|(id, _)| id)
    }

    /// CPU interface `ICC_IAR1_EL1` read: acknowledge highest-priority pending
    /// interrupt for `cpu` and mark it active (or clear pending for LPIs).
    pub fn ack_irq(&self, cpu: usize) -> u32 {
        let dma = self.dma.lock().clone();
        let intid = {
            let mut r = self.regs.borrow_mut();
            let Some((id, _)) = r.highest_pending_for_cpu(cpu, dma.as_deref())
            else {
                return GIC_SPURIOUS_INTID;
            };
            if id >= GIC_LPI_BASE {
                // LPIs are edge-triggered and have no Active state.
                r.redists[cpu].lpi_pending.remove(&id);
            } else if id < GIC_SPI_BASE {
                let bit = 1u32 << id;
                let rd = &mut r.redists[cpu];
                rd.active |= bit;
                // SGIs clear pending on acknowledge; level PPIs stay pending
                // only while asserted.
                if id < GIC_PPI_BASE {
                    rd.pending &= !bit;
                }
            } else {
                let w = (id / 32) as usize;
                let bit = 1u32 << (id % 32);
                r.active[w] |= bit;
                let is_edge =
                    ((r.icfgr[(id / 16) as usize] >> ((id % 16) * 2 + 1)) & 1)
                        != 0;
                if is_edge {
                    r.pending[w] &= !bit;
                }
            }
            id
        };
        self.update_cpu_line(cpu);
        intid
    }

    /// CPU interface `ICC_EOIR1_EL1` write: deactivate `intid` on `cpu`.
    pub fn eoi_irq(&self, cpu: usize, intid: u32) {
        if intid >= self.num_irqs {
            return;
        }
        {
            let mut r = self.regs.borrow_mut();
            if intid < GIC_SPI_BASE {
                if let Some(rd) = r.redists.get_mut(cpu) {
                    rd.active &= !(1u32 << intid);
                }
            } else {
                let w = (intid / 32) as usize;
                r.active[w] &= !(1u32 << (intid % 32));
            }
        }
        self.update_cpu_line(cpu);
    }

    /// CPU interface `ICC_SGI1R_EL1` write: deliver software-generated IRQ.
    pub fn send_sgi(&self, source_cpu: usize, sgi1r: u64) {
        let intid = ((sgi1r >> 24) & 0xF) as u32;
        let irm = ((sgi1r >> 40) & 1) != 0;
        let target_list = (sgi1r & 0xFFFF) as u32;
        let bit = 1u32 << intid;
        {
            let mut r = self.regs.borrow_mut();
            for (idx, rd) in r.redists.iter_mut().enumerate() {
                let targeted = if irm {
                    idx != source_cpu
                } else {
                    idx < 16 && (target_list & (1u32 << idx)) != 0
                };
                if targeted {
                    rd.pending |= bit;
                }
            }
        }
        self.update_all_cpu_lines();
    }

    /// Update CPU interface priority mask (`ICC_PMR_EL1`).
    pub fn set_cpu_pmr(&self, cpu: usize, pmr: u8) {
        {
            let mut r = self.regs.borrow_mut();
            if let Some(rd) = r.redists.get_mut(cpu) {
                rd.pmr = pmr;
            }
        }
        self.update_cpu_line(cpu);
    }

    /// Update CPU interface Group 1 enable (`ICC_IGRPEN1_EL1`).
    pub fn set_cpu_igrpen1(&self, cpu: usize, enabled: bool) {
        {
            let mut r = self.regs.borrow_mut();
            if let Some(rd) = r.redists.get_mut(cpu) {
                rd.igrpen1 = enabled;
            }
        }
        self.update_cpu_line(cpu);
    }

    /// Distributor MMIO read.
    pub fn gicd_read(&self, offset: u64, size: u32) -> u64 {
        let r = self.regs.borrow();
        match offset {
            GICD_CTLR => u64::from(r.ctlr),
            GICD_TYPER => {
                let it_lines = (r.num_irqs / 32).saturating_sub(1) & 0x1F;
                let cpu_bits = (self.num_cpus.saturating_sub(1) & 0x7) << 5;
                // Bit 17 = LPIS, bits [23:19] = IDbits=15 (16-bit INTIDs).
                u64::from(
                    it_lines | cpu_bits | GICD_TYPER_LPIS | GICD_TYPER_ID_BITS,
                )
            }
            GICD_IIDR => u64::from(GICV3_IIDR),
            GICD_PIDR2 => u64::from(GICV3_PIDR2),
            o if (GICD_IGROUPR_BASE..GICD_IGROUPR_BASE + 0x80).contains(&o) => {
                let idx = ((o - GICD_IGROUPR_BASE) / 4) as usize;
                u64::from(*r.group.get(idx).unwrap_or(&0))
            }
            o if (GICD_ISENABLER_BASE..GICD_ISENABLER_BASE + 0x80)
                .contains(&o) =>
            {
                let idx = ((o - GICD_ISENABLER_BASE) / 4) as usize;
                u64::from(*r.enabled.get(idx).unwrap_or(&0))
            }
            o if (GICD_ICENABLER_BASE..GICD_ICENABLER_BASE + 0x80)
                .contains(&o) =>
            {
                let idx = ((o - GICD_ICENABLER_BASE) / 4) as usize;
                u64::from(*r.enabled.get(idx).unwrap_or(&0))
            }
            o if (GICD_ISPENDR_BASE..GICD_ISPENDR_BASE + 0x80).contains(&o) => {
                let idx = ((o - GICD_ISPENDR_BASE) / 4) as usize;
                let p = *r.pending.get(idx).unwrap_or(&0);
                let l = *r.level.get(idx).unwrap_or(&0);
                u64::from(p | l)
            }
            o if (GICD_ICPENDR_BASE..GICD_ICPENDR_BASE + 0x80).contains(&o) => {
                let idx = ((o - GICD_ICPENDR_BASE) / 4) as usize;
                let p = *r.pending.get(idx).unwrap_or(&0);
                let l = *r.level.get(idx).unwrap_or(&0);
                u64::from(p | l)
            }
            o if (GICD_ISACTIVER_BASE..GICD_ISACTIVER_BASE + 0x80)
                .contains(&o) =>
            {
                let idx = ((o - GICD_ISACTIVER_BASE) / 4) as usize;
                u64::from(*r.active.get(idx).unwrap_or(&0))
            }
            o if (GICD_ICACTIVER_BASE..GICD_ICACTIVER_BASE + 0x80)
                .contains(&o) =>
            {
                let idx = ((o - GICD_ICACTIVER_BASE) / 4) as usize;
                u64::from(*r.active.get(idx).unwrap_or(&0))
            }
            o if (GICD_IPRIORITYR_BASE..GICD_IPRIORITYR_BASE + 0x400)
                .contains(&o) =>
            {
                let base = (o - GICD_IPRIORITYR_BASE) as usize;
                let mut val = 0u64;
                let n = (size as usize).min(4);
                for i in 0..n {
                    let b = *r.priority.get(base + i).unwrap_or(&0);
                    val |= u64::from(b) << (i * 8);
                }
                val
            }
            o if (GICD_ICFGR_BASE..GICD_ICFGR_BASE + 0x100).contains(&o) => {
                let idx = ((o - GICD_ICFGR_BASE) / 4) as usize;
                u64::from(*r.icfgr.get(idx).unwrap_or(&0))
            }
            o if (GICD_IROUTER_BASE..GICD_IROUTER_BASE + 0x1F00)
                .contains(&o) =>
            {
                let irq = 32 + ((o - GICD_IROUTER_BASE) / 8) as usize;
                let raw = *r.irouter.get(irq).unwrap_or(&0);
                if size == 4 && (o & 4) != 0 {
                    raw >> 32
                } else {
                    raw
                }
            }
            _ => 0,
        }
    }

    /// Distributor MMIO write.
    pub fn gicd_write(&self, offset: u64, value: u64, size: u32) {
        let val32 = value as u32;
        {
            let mut r = self.regs.borrow_mut();
            match offset {
                GICD_CTLR => {
                    r.ctlr = (val32 & 0x37) | GICD_CTLR_ARE_NS;
                }
                o if (GICD_IGROUPR_BASE..GICD_IGROUPR_BASE + 0x80)
                    .contains(&o) =>
                {
                    let idx = ((o - GICD_IGROUPR_BASE) / 4) as usize;
                    if let Some(slot) = r.group.get_mut(idx) {
                        *slot = val32;
                    }
                }
                o if (GICD_ISENABLER_BASE..GICD_ISENABLER_BASE + 0x80)
                    .contains(&o) =>
                {
                    let idx = ((o - GICD_ISENABLER_BASE) / 4) as usize;
                    if let Some(slot) = r.enabled.get_mut(idx) {
                        *slot |= val32;
                    }
                }
                o if (GICD_ICENABLER_BASE..GICD_ICENABLER_BASE + 0x80)
                    .contains(&o) =>
                {
                    let idx = ((o - GICD_ICENABLER_BASE) / 4) as usize;
                    if let Some(slot) = r.enabled.get_mut(idx) {
                        *slot &= !val32;
                    }
                }
                o if (GICD_ISPENDR_BASE..GICD_ISPENDR_BASE + 0x80)
                    .contains(&o) =>
                {
                    let idx = ((o - GICD_ISPENDR_BASE) / 4) as usize;
                    if let Some(slot) = r.pending.get_mut(idx) {
                        *slot |= val32;
                    }
                }
                o if (GICD_ICPENDR_BASE..GICD_ICPENDR_BASE + 0x80)
                    .contains(&o) =>
                {
                    let idx = ((o - GICD_ICPENDR_BASE) / 4) as usize;
                    if let Some(slot) = r.pending.get_mut(idx) {
                        *slot &= !val32;
                    }
                }
                o if (GICD_ISACTIVER_BASE..GICD_ISACTIVER_BASE + 0x80)
                    .contains(&o) =>
                {
                    let idx = ((o - GICD_ISACTIVER_BASE) / 4) as usize;
                    if let Some(slot) = r.active.get_mut(idx) {
                        *slot |= val32;
                    }
                }
                o if (GICD_ICACTIVER_BASE..GICD_ICACTIVER_BASE + 0x80)
                    .contains(&o) =>
                {
                    let idx = ((o - GICD_ICACTIVER_BASE) / 4) as usize;
                    if let Some(slot) = r.active.get_mut(idx) {
                        *slot &= !val32;
                    }
                }
                o if (GICD_IPRIORITYR_BASE..GICD_IPRIORITYR_BASE + 0x400)
                    .contains(&o) =>
                {
                    let base = (o - GICD_IPRIORITYR_BASE) as usize;
                    let n = (size as usize).min(4);
                    for i in 0..n {
                        if let Some(slot) = r.priority.get_mut(base + i) {
                            *slot = ((value >> (i * 8)) & 0xFF) as u8;
                        }
                    }
                }
                o if (GICD_ICFGR_BASE..GICD_ICFGR_BASE + 0x100)
                    .contains(&o) =>
                {
                    let idx = ((o - GICD_ICFGR_BASE) / 4) as usize;
                    if let Some(slot) = r.icfgr.get_mut(idx) {
                        *slot = val32 & 0xAAAA_AAAA;
                    }
                }
                o if (GICD_IROUTER_BASE..GICD_IROUTER_BASE + 0x1F00)
                    .contains(&o) =>
                {
                    let irq = 32 + ((o - GICD_IROUTER_BASE) / 8) as usize;
                    if let Some(slot) = r.irouter.get_mut(irq) {
                        if size == 8 {
                            *slot = value;
                        } else if (o & 4) == 0 {
                            *slot = (*slot & 0xFFFF_FFFF_0000_0000)
                                | u64::from(val32);
                        } else {
                            *slot = (*slot & 0xFFFF_FFFF)
                                | (u64::from(val32) << 32);
                        }
                    }
                }
                _ => {}
            }
        }
        self.update_all_cpu_lines();
    }

    /// Redistributor MMIO read across all per-CPU 128 KiB frames.
    pub fn gicr_read(&self, offset: u64, size: u32) -> u64 {
        let cpu = (offset / GICR_STRIDE) as usize;
        let frame_off = offset % GICR_STRIDE;
        let r = self.regs.borrow();
        let Some(rd) = r.redists.get(cpu) else {
            return 0;
        };
        if frame_off < GICR_SGI_BASE {
            match frame_off {
                GICR_CTLR => u64::from(rd.ctlr),
                GICR_IIDR => u64::from(GICV3_IIDR),
                GICR_TYPER => {
                    let is_last = u64::from(cpu + 1 == r.redists.len()) << 4;
                    let proc_num = (cpu as u64) << 8;
                    let aff = (cpu as u64) << 32;
                    let raw = GICR_TYPER_PLPIS | is_last | proc_num | aff;
                    read_reg64(raw, 0, size)
                }
                o if o == GICR_TYPER + 4 => cpu as u64,
                GICR_WAKER => u64::from(rd.waker),
                GICR_PROPBASER => read_reg64(rd.propbaser, 0, size),
                o if o == GICR_PROPBASER + 4 => read_reg64(rd.propbaser, 4, 4),
                GICR_PENDBASER => read_reg64(rd.pendbaser, 0, size),
                o if o == GICR_PENDBASER + 4 => read_reg64(rd.pendbaser, 4, 4),
                GICR_PIDR2 => u64::from(GICV3_PIDR2),
                _ => 0,
            }
        } else {
            let sgi_off = frame_off - GICR_SGI_BASE;
            match sgi_off {
                GICR_IGROUPR0 => u64::from(rd.group0),
                GICR_ISENABLER0 | GICR_ICENABLER0 => u64::from(rd.enabled),
                GICR_ISPENDR0 | GICR_ICPENDR0 => {
                    u64::from(rd.pending | rd.level)
                }
                GICR_ISACTIVER0 | GICR_ICACTIVER0 => u64::from(rd.active),
                o if (GICR_IPRIORITYR_BASE..GICR_IPRIORITYR_BASE + 0x20)
                    .contains(&o) =>
                {
                    let base = (o - GICR_IPRIORITYR_BASE) as usize;
                    let mut val = 0u64;
                    let n = (size as usize).min(4);
                    for i in 0..n {
                        let b = *rd.priority.get(base + i).unwrap_or(&0);
                        val |= u64::from(b) << (i * 8);
                    }
                    val
                }
                GICR_ICFGR0 => u64::from(rd.icfgr0),
                GICR_ICFGR1 => u64::from(rd.icfgr1),
                _ => 0,
            }
        }
    }

    /// Redistributor MMIO write across all per-CPU 128 KiB frames.
    pub fn gicr_write(&self, offset: u64, value: u64, size: u32) {
        let cpu = (offset / GICR_STRIDE) as usize;
        let frame_off = offset % GICR_STRIDE;
        let val32 = value as u32;
        {
            let mut r = self.regs.borrow_mut();
            let Some(rd) = r.redists.get_mut(cpu) else {
                return;
            };
            if frame_off < GICR_SGI_BASE {
                match frame_off {
                    GICR_CTLR => {
                        rd.ctlr = val32 & GICR_CTLR_ENABLE_LPIS;
                    }
                    GICR_WAKER => {
                        if (val32 & GICR_WAKER_PROCESSOR_SLEEP) != 0 {
                            rd.waker = GICR_WAKER_PROCESSOR_SLEEP
                                | GICR_WAKER_CHILDREN_ASLEEP;
                        } else {
                            rd.waker = 0;
                        }
                    }
                    GICR_PROPBASER => {
                        write_reg64(&mut rd.propbaser, 0, value, size);
                    }
                    o if o == GICR_PROPBASER + 4 => {
                        write_reg64(&mut rd.propbaser, 4, value, 4);
                    }
                    GICR_PENDBASER => {
                        write_reg64(&mut rd.pendbaser, 0, value, size);
                    }
                    o if o == GICR_PENDBASER + 4 => {
                        write_reg64(&mut rd.pendbaser, 4, value, 4);
                    }
                    _ => {}
                }
            } else {
                let sgi_off = frame_off - GICR_SGI_BASE;
                match sgi_off {
                    GICR_IGROUPR0 => rd.group0 = val32,
                    GICR_ISENABLER0 => rd.enabled |= val32,
                    GICR_ICENABLER0 => rd.enabled &= !val32,
                    GICR_ISPENDR0 => rd.pending |= val32,
                    GICR_ICPENDR0 => rd.pending &= !val32,
                    GICR_ISACTIVER0 => rd.active |= val32,
                    GICR_ICACTIVER0 => rd.active &= !val32,
                    o if (GICR_IPRIORITYR_BASE
                        ..GICR_IPRIORITYR_BASE + 0x20)
                        .contains(&o) =>
                    {
                        let base = (o - GICR_IPRIORITYR_BASE) as usize;
                        let n = (size as usize).min(4);
                        for i in 0..n {
                            if let Some(slot) = rd.priority.get_mut(base + i) {
                                *slot = ((value >> (i * 8)) & 0xFF) as u8;
                            }
                        }
                    }
                    GICR_ICFGR1 => rd.icfgr1 = val32 & 0xAAAA_AAAA,
                    _ => {}
                }
            }
        }
        self.update_cpu_line(cpu);
    }
}

/// MMIO adapter for the GICv3 Distributor window.
pub struct GicV3DistMmio(pub Arc<GicV3>);

impl MmioOps for GicV3DistMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.gicd_read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, value: u64) {
        self.0.gicd_write(offset, value, size)
    }
}

/// MMIO adapter for the GICv3 Redistributor window.
pub struct GicV3RedistMmio(pub Arc<GicV3>);

impl MmioOps for GicV3RedistMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.gicr_read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, value: u64) {
        self.0.gicr_write(offset, value, size)
    }
}

/// `IrqSink` forwarding SPI (`irq >= 32`) or CPU-0 PPI (`irq < 32`) lines into
/// [`GicV3`].
pub struct GicV3IrqSink {
    gic: Arc<GicV3>,
}

impl GicV3IrqSink {
    #[must_use]
    pub fn new(gic: Arc<GicV3>) -> Self {
        Self { gic }
    }
}

impl IrqSink for GicV3IrqSink {
    fn set_irq(&self, irq: u32, level: bool) {
        if irq >= GIC_SPI_BASE {
            self.gic.set_spi(irq, level);
        } else {
            // PPI wired via devicetree targets all CPUs (or CPU 0 on UP).
            for cpu in 0..self.gic.num_cpus() as usize {
                self.gic.set_ppi(cpu, irq, level);
            }
        }
    }
}

// GICv3 ITS control frame register offsets.
const GITS_CTLR: u64 = 0x0000;
const GITS_IIDR: u64 = 0x0004;
const GITS_TYPER: u64 = 0x0008;
const GITS_CBASER: u64 = 0x0080;
const GITS_CWRITER: u64 = 0x0088;
const GITS_CREADR: u64 = 0x0090;
const GITS_BASER_BASE: u64 = 0x0100;
const GITS_BASER_END: u64 = 0x0140;
const GITS_PIDR2: u64 = 0xFFE8;

// GITS_CTLR bits.
const GITS_CTLR_ENABLED: u32 = 1 << 0;
const GITS_CTLR_QUIESCENT: u32 = 1 << 31;

// GITS_TYPER: Physical=1, ITT_entry_size=7, ID_bits=15, Devbits=15,
// PTA=0 (target address is redistributor Processor Number), HCC=0.
const GITS_TYPER_VAL: u64 = (1 << 0) | (7 << 4) | (15 << 8) | (15 << 13);

// GITS_CBASER fields.
const GITS_CBASER_VALID: u64 = 1 << 63;
const GITS_CBASER_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const GITS_CQUEUE_OFF_MASK: u64 = 0x000F_FFE0;

// GITS_BASERn fields.
const GITS_BASER_TYPE_SHIFT: u32 = 56;
const GITS_BASER_TYPE_DEVICE: u64 = 1 << GITS_BASER_TYPE_SHIFT;
const GITS_BASER_TYPE_COLLECTION: u64 = 4 << GITS_BASER_TYPE_SHIFT;
const GITS_BASER_ENTRY_SIZE_SHIFT: u32 = 48;
const GITS_BASER_ENTRY_SIZE_8B: u64 = 7 << GITS_BASER_ENTRY_SIZE_SHIFT;
const GITS_BASER_RO_MASK: u64 = (0x7u64 << GITS_BASER_TYPE_SHIFT)
    | (0x1Fu64 << GITS_BASER_ENTRY_SIZE_SHIFT);

// GICv3 ITS command opcodes.
const ITS_CMD_MOVI: u8 = 0x01;
const ITS_CMD_INT: u8 = 0x03;
const ITS_CMD_CLEAR: u8 = 0x04;
const ITS_CMD_SYNC: u8 = 0x05;
const ITS_CMD_MAPD: u8 = 0x08;
const ITS_CMD_MAPC: u8 = 0x09;
const ITS_CMD_MAPTI: u8 = 0x0A;
const ITS_CMD_MAPI: u8 = 0x0B;
const ITS_CMD_INV: u8 = 0x0C;
const ITS_CMD_INVALL: u8 = 0x0D;
const ITS_CMD_MOVALL: u8 = 0x0E;
const ITS_CMD_DISCARD: u8 = 0x0F;

#[derive(Clone, Copy, Debug)]
struct ItsDeviceEntry {
    _itt_addr: u64,
    _size: u8,
}

#[derive(Clone, Copy, Debug)]
struct ItsEventMapping {
    pintid: u32,
    icid: u16,
}

struct GicV3ItsRegs {
    ctlr: u32,
    cbaser: u64,
    cwriter: u64,
    creadr: u64,
    baser: [u64; 8],
    devices: HashMap<u32, ItsDeviceEntry>,
    collections: HashMap<u16, usize>,
    mappings: HashMap<(u32, u32), ItsEventMapping>,
}

#[derive(Default)]
struct ItsCmdEffects {
    injects: Vec<(usize, u32)>,
    clears: Vec<(usize, u32)>,
    refresh_gic: bool,
}

impl GicV3ItsRegs {
    fn new() -> Self {
        let mut baser = [0u64; 8];
        baser[0] = GITS_BASER_TYPE_DEVICE | GITS_BASER_ENTRY_SIZE_8B;
        baser[1] = GITS_BASER_TYPE_COLLECTION | GITS_BASER_ENTRY_SIZE_8B;
        Self {
            ctlr: 0,
            cbaser: 0,
            cwriter: 0,
            creadr: 0,
            baser,
            devices: HashMap::new(),
            collections: HashMap::new(),
            mappings: HashMap::new(),
        }
    }

    fn reset(&mut self) {
        *self = Self::new();
    }

    fn lookup_translation(
        &self,
        device_id: u32,
        event_id: u32,
    ) -> Option<(usize, u32)> {
        let mapping = self.mappings.get(&(device_id, event_id))?;
        let cpu = *self.collections.get(&mapping.icid)?;
        Some((cpu, mapping.pintid))
    }

    fn lookup_unique_event(&self, event_id: u32) -> Option<(usize, u32)> {
        let mut found: Option<(usize, u32)> = None;
        for (&(_, ev), mapping) in &self.mappings {
            if ev == event_id {
                let cpu = *self.collections.get(&mapping.icid)?;
                if found.is_some() {
                    return None;
                }
                found = Some((cpu, mapping.pintid));
            }
        }
        found
    }

    fn execute_command(&mut self, dw: [u64; 4], effects: &mut ItsCmdEffects) {
        let [dw0, dw1, dw2, dw3] = dw;
        let opcode = (dw0 & 0xFF) as u8;
        let device_id = (dw0 >> 32) as u32;
        match opcode {
            ITS_CMD_MAPD => {
                let size = (dw1 & 0x1F) as u8;
                let itt_addr = dw2 & 0x000F_FFFF_FFFF_FF00;
                let valid = (dw2 >> 63) != 0;
                if valid {
                    self.devices.insert(
                        device_id,
                        ItsDeviceEntry {
                            _itt_addr: itt_addr,
                            _size: size,
                        },
                    );
                } else {
                    self.devices.remove(&device_id);
                    self.mappings.retain(|&(dev, _), _| dev != device_id);
                }
            }
            ITS_CMD_MAPC => {
                let icid = (dw2 & 0xFFFF) as u16;
                let rd_base = (dw2 >> 16) & 0xF_FFFF_FFFF;
                let valid = (dw2 >> 63) != 0;
                if valid {
                    self.collections.insert(icid, rd_base as usize);
                } else {
                    self.collections.remove(&icid);
                }
            }
            ITS_CMD_MAPTI => {
                let event_id = dw1 as u32;
                let pintid = (dw1 >> 32) as u32;
                let icid = (dw2 & 0xFFFF) as u16;
                if self.devices.contains_key(&device_id) {
                    self.mappings.insert(
                        (device_id, event_id),
                        ItsEventMapping { pintid, icid },
                    );
                }
            }
            ITS_CMD_MAPI => {
                let event_id = dw1 as u32;
                let icid = (dw2 & 0xFFFF) as u16;
                if self.devices.contains_key(&device_id) {
                    self.mappings.insert(
                        (device_id, event_id),
                        ItsEventMapping {
                            pintid: event_id,
                            icid,
                        },
                    );
                }
            }
            ITS_CMD_MOVI => {
                let event_id = dw1 as u32;
                let icid = (dw2 & 0xFFFF) as u16;
                if let Some(entry) =
                    self.mappings.get_mut(&(device_id, event_id))
                {
                    entry.icid = icid;
                }
            }
            ITS_CMD_DISCARD => {
                let event_id = dw1 as u32;
                self.mappings.remove(&(device_id, event_id));
            }
            ITS_CMD_INT => {
                let event_id = dw1 as u32;
                if let Some(target) =
                    self.lookup_translation(device_id, event_id)
                {
                    effects.injects.push(target);
                }
            }
            ITS_CMD_CLEAR => {
                let event_id = dw1 as u32;
                if let Some(target) =
                    self.lookup_translation(device_id, event_id)
                {
                    effects.clears.push(target);
                }
            }
            ITS_CMD_INV | ITS_CMD_INVALL => {
                effects.refresh_gic = true;
            }
            ITS_CMD_MOVALL => {
                let rd1 = ((dw2 >> 16) & 0xF_FFFF_FFFF) as usize;
                let rd2 = ((dw3 >> 16) & 0xF_FFFF_FFFF) as usize;
                for target_cpu in self.collections.values_mut() {
                    if *target_cpu == rd1 {
                        *target_cpu = rd2;
                    }
                }
            }
            ITS_CMD_SYNC => {}
            _ => {}
        }
    }
}

/// ARM GICv3 Interrupt Translation Service (ITS) device model.
///
/// Translates PCIe MSI/MSI-X writes targeting `GITS_TRANSLATER` (or routed
/// directly via [`GicV3Its::translate_msi`]) into LPI injections on [`GicV3`].
#[derive(machina_hw_core::SysBusDevice)]
#[mom(state = state, lock = "parking_lot", irq = "manual")]
pub struct GicV3Its {
    state: parking_lot::Mutex<SysBusDeviceState>,
    regs: DeviceRegs<GicV3ItsRegs>,
    gic: parking_lot::Mutex<Option<Arc<GicV3>>>,
    dma: parking_lot::Mutex<Option<Arc<AddressSpace>>>,
}

impl GicV3Its {
    /// Create a new GICv3 ITS instance named `"gicv3-its"`.
    #[must_use]
    pub fn new() -> Self {
        Self::new_named("gicv3-its")
    }

    /// Create a named GICv3 ITS instance.
    #[must_use]
    pub fn new_named(name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            state: parking_lot::Mutex::new(SysBusDeviceState::new(&name)),
            regs: DeviceRegs::new(GicV3ItsRegs::new()),
            gic: parking_lot::Mutex::new(None),
            dma: parking_lot::Mutex::new(None),
        }
    }

    /// Attach the downstream [`GicV3`] controller receiving translated LPIs.
    pub fn attach_gic(&self, gic: Arc<GicV3>) {
        *self.gic.lock() = Some(gic);
    }

    /// Attach the guest memory address space used to read ITS command queues.
    pub fn attach_dma_space(&self, space: Arc<AddressSpace>) {
        *self.dma.lock() = Some(space);
    }

    /// Reset all ITS registers and translation tables to power-on state.
    pub fn reset_runtime(&self) {
        self.regs.borrow_mut().reset();
    }

    /// Translate an MSI `(device_id, event_id)` through the ITS tables and
    /// inject the resulting LPI into the target CPU's redistributor.
    pub fn translate_msi(&self, device_id: u32, event_id: u32) {
        let target = {
            let r = self.regs.borrow();
            if (r.ctlr & GITS_CTLR_ENABLED) == 0 {
                return;
            }
            r.lookup_translation(device_id, event_id)
        };
        if let Some((cpu, pintid)) = target {
            if let Some(gic) = self.gic.lock().clone() {
                gic.inject_lpi(cpu, pintid);
            }
        }
    }

    fn process_command_queue(&self) {
        let dma = self.dma.lock().clone();
        let Some(space) = dma else {
            return;
        };
        let mut effects = ItsCmdEffects::default();
        {
            let mut r = self.regs.borrow_mut();
            if (r.ctlr & GITS_CTLR_ENABLED) == 0
                || (r.cbaser & GITS_CBASER_VALID) == 0
            {
                return;
            }
            let cbase = r.cbaser & GITS_CBASER_ADDR_MASK;
            let qsize = ((r.cbaser & 0xFF) + 1) * 4096;
            let max_cmds = (qsize / 32).min(4096);
            let mut steps = 0u64;
            while (r.creadr & GITS_CQUEUE_OFF_MASK)
                != (r.cwriter & GITS_CQUEUE_OFF_MASK)
                && steps < max_cmds
            {
                let off = r.creadr & GITS_CQUEUE_OFF_MASK;
                if off >= qsize {
                    break;
                }
                let mut cmd = [0u8; 32];
                if !space.read_bytes(GPA::new(cbase + off), &mut cmd) {
                    break;
                }
                let dw = [
                    u64::from_le_bytes(cmd[0..8].try_into().unwrap()),
                    u64::from_le_bytes(cmd[8..16].try_into().unwrap()),
                    u64::from_le_bytes(cmd[16..24].try_into().unwrap()),
                    u64::from_le_bytes(cmd[24..32].try_into().unwrap()),
                ];
                r.creadr = (off + 32) % qsize;
                r.execute_command(dw, &mut effects);
                steps += 1;
            }
        }
        if let Some(gic) = self.gic.lock().clone() {
            for (cpu, pintid) in effects.clears {
                gic.clear_lpi(cpu, pintid);
            }
            for (cpu, pintid) in effects.injects {
                gic.inject_lpi(cpu, pintid);
            }
            if effects.refresh_gic {
                gic.refresh_cpu_lines();
            }
        }
    }

    /// ITS MMIO read across the control and translation frames.
    #[must_use]
    pub fn mmio_read(&self, offset: u64, size: u32) -> u64 {
        let r = self.regs.borrow();
        match offset {
            GITS_CTLR => {
                u64::from((r.ctlr & GITS_CTLR_ENABLED) | GITS_CTLR_QUIESCENT)
            }
            GITS_IIDR => u64::from(GICV3_IIDR),
            GITS_TYPER => read_reg64(GITS_TYPER_VAL, 0, size),
            o if o == GITS_TYPER + 4 => read_reg64(GITS_TYPER_VAL, 4, 4),
            GITS_CBASER => read_reg64(r.cbaser, 0, size),
            o if o == GITS_CBASER + 4 => read_reg64(r.cbaser, 4, 4),
            GITS_CWRITER => read_reg64(r.cwriter, 0, size),
            o if o == GITS_CWRITER + 4 => read_reg64(r.cwriter, 4, 4),
            GITS_CREADR => read_reg64(r.creadr, 0, size),
            o if o == GITS_CREADR + 4 => read_reg64(r.creadr, 4, 4),
            o if (GITS_BASER_BASE..GITS_BASER_END).contains(&o) => {
                let idx = ((o - GITS_BASER_BASE) / 8) as usize;
                read_reg64(r.baser[idx], o & 4, size)
            }
            GITS_PIDR2 => u64::from(GICV3_PIDR2),
            _ => 0,
        }
    }

    /// ITS MMIO write across the control and translation frames.
    pub fn mmio_write(&self, offset: u64, value: u64, size: u32) {
        if offset == GITS_TRANSLATER_OFFSET {
            let event_id = value as u32;
            let target = {
                let r = self.regs.borrow();
                if (r.ctlr & GITS_CTLR_ENABLED) == 0 {
                    return;
                }
                r.lookup_translation(0, event_id)
                    .or_else(|| r.lookup_unique_event(event_id))
            };
            if let Some((cpu, pintid)) = target {
                if let Some(gic) = self.gic.lock().clone() {
                    gic.inject_lpi(cpu, pintid);
                }
            }
            return;
        }

        let mut run_queue = false;
        {
            let mut r = self.regs.borrow_mut();
            match offset {
                GITS_CTLR => {
                    r.ctlr = (value as u32) & GITS_CTLR_ENABLED;
                    if (r.ctlr & GITS_CTLR_ENABLED) != 0 {
                        run_queue = true;
                    }
                }
                GITS_CBASER => {
                    write_reg64(&mut r.cbaser, 0, value, size);
                    r.creadr = 0;
                }
                o if o == GITS_CBASER + 4 => {
                    write_reg64(&mut r.cbaser, 4, value, 4);
                    r.creadr = 0;
                }
                GITS_CWRITER => {
                    write_reg64(&mut r.cwriter, 0, value, size);
                    r.cwriter &= GITS_CQUEUE_OFF_MASK;
                    run_queue = true;
                }
                o if o == GITS_CWRITER + 4 => {
                    write_reg64(&mut r.cwriter, 4, value, 4);
                    r.cwriter &= GITS_CQUEUE_OFF_MASK;
                    run_queue = true;
                }
                o if (GITS_BASER_BASE..GITS_BASER_END).contains(&o) => {
                    let idx = ((o - GITS_BASER_BASE) / 8) as usize;
                    if idx < 2 {
                        let ro = r.baser[idx] & GITS_BASER_RO_MASK;
                        write_reg64(&mut r.baser[idx], o & 4, value, size);
                        r.baser[idx] =
                            (r.baser[idx] & !GITS_BASER_RO_MASK) | ro;
                    }
                }
                _ => {}
            }
        }
        if run_queue {
            self.process_command_queue();
        }
    }
}

impl Default for GicV3Its {
    fn default() -> Self {
        Self::new()
    }
}

/// MMIO adapter for the GICv3 ITS control and translation frames.
pub struct GicV3ItsMmio(pub Arc<GicV3Its>);

impl MmioOps for GicV3ItsMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.mmio_read(offset, size)
    }

    fn write(&self, offset: u64, size: u32, value: u64) {
        self.0.mmio_write(offset, value, size);
    }
}
