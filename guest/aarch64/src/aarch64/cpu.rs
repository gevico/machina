//! AArch64 (ARMv8-A) CPU architectural state, system register file, exception
//! delivery, PSCI 0.2 handling, and SoftMMU fast TLB ownership.

use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use machina_accel::exec::consistency::SharedAtomicLock;
use machina_accel::exec::ExitFlagSlot;

use super::exception::{
    make_esr, VEC_CUR_SP0_IRQ, VEC_CUR_SP0_SYNC, VEC_CUR_SPX_IRQ,
    VEC_CUR_SPX_SYNC, VEC_LOW_A64_IRQ, VEC_LOW_A64_SYNC,
};
use super::mmu::{FastTlbEntry, FAST_TLB_INVALID, FAST_TLB_SIZE};
use super::sysreg::*;

pub const NUM_XREGS: usize = 32;
pub const NUM_VREGS: usize = 32;

/// PSTATE bit masks.
pub const PSTATE_N: u64 = 1 << 31;
pub const PSTATE_Z: u64 = 1 << 30;
pub const PSTATE_C: u64 = 1 << 29;
pub const PSTATE_V: u64 = 1 << 28;
pub const PSTATE_NZCV_MASK: u64 = 0xF000_0000;
pub const PSTATE_D: u64 = 1 << 9;
pub const PSTATE_A: u64 = 1 << 8;
pub const PSTATE_I: u64 = 1 << 7;
pub const PSTATE_F: u64 = 1 << 6;
pub const PSTATE_DAIF_MASK: u64 = 0x03C0;
pub const PSTATE_EL_SHIFT: u64 = 2;
pub const PSTATE_EL_MASK: u64 = 0x0C;
pub const PSTATE_SPSEL: u64 = 1 << 0;

/// PSCI 0.2 standard function IDs (SMC32 / SMC64).
pub const PSCI_VERSION: u32 = 0x8400_0000;
pub const PSCI_CPU_OFF: u32 = 0x8400_0002;
pub const PSCI_CPU_ON_64: u32 = 0xC400_0003;
pub const PSCI_SYSTEM_OFF: u32 = 0x8400_0008;
pub const PSCI_SYSTEM_RESET: u32 = 0x8400_0009;
pub const PSCI_FEATURES: u32 = 0x8400_000A;

/// Pending PSCI power request surfaced by `HVC`/`SMC` execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsciAction {
    None,
    SystemOff,
    SystemReset,
    CpuOff,
    CpuOn {
        target_mpidr: u64,
        entry_pc: u64,
        context_id: u64,
    },
}

/// Callback invoked for `CNTP_*` / `CNTV_*` / `CNTVCT_EL0` accesses.
/// `(sysreg_id, write_val_opt) -> read_val`.
pub type SysregDeviceHook = Arc<dyn Fn(u32, Option<u64>) -> u64 + Send + Sync>;

/// Thread safe interrupt state shared between GICv3/Timer and an AArch64 vCPU.
pub struct Aarch64CpuInterruptState {
    /// Bit 0 = IRQ pending, Bit 1 = FIQ pending.
    pending: AtomicU32,
    wfi_lock: Mutex<()>,
    wfi_cv: Condvar,
    wake_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    exit_request: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Default for Aarch64CpuInterruptState {
    fn default() -> Self {
        Self::new()
    }
}

impl Aarch64CpuInterruptState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: AtomicU32::new(0),
            wfi_lock: Mutex::new(()),
            wfi_cv: Condvar::new(),
            wake_hook: Mutex::new(None),
            exit_request: Mutex::new(None),
        }
    }

    pub fn set_irq(&self, level: bool) {
        if level {
            self.pending.fetch_or(1, Ordering::Release);
            self.wake();
        } else {
            self.pending.fetch_and(!1, Ordering::Release);
        }
    }

    pub fn set_fiq(&self, level: bool) {
        if level {
            self.pending.fetch_or(2, Ordering::Release);
            self.wake();
        } else {
            self.pending.fetch_and(!2, Ordering::Release);
        }
    }

    #[must_use]
    pub fn irq_pending(&self) -> bool {
        (self.pending.load(Ordering::Acquire) & 1) != 0
    }

    #[must_use]
    pub fn any_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }

    pub fn set_wake_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.wake_hook.lock().unwrap() = hook;
    }

    pub fn set_exit_request(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.exit_request.lock().unwrap() = hook;
    }

    pub fn wake(&self) {
        let _g = self.wfi_lock.lock().unwrap();
        self.wfi_cv.notify_all();
        if let Some(cb) = self.exit_request.lock().unwrap().clone() {
            cb();
        }
        if let Some(cb) = self.wake_hook.lock().unwrap().clone() {
            cb();
        }
    }

    pub fn wait_wfi_timeout(&self, timeout: std::time::Duration) {
        let g = self.wfi_lock.lock().unwrap();
        if self.pending.load(Ordering::Acquire) == 0 {
            let _ = self.wfi_cv.wait_timeout(g, timeout);
        }
    }
}

/// Core AArch64 CPU state (`#[repr(C)]` for JIT offset access).
#[repr(C)]
pub struct Aarch64Cpu {
    /// `xregs[0..31]` = X0..X30; `xregs[31]` = active SP (SP_EL0 or SP_ELx).
    pub xregs: [u64; NUM_XREGS],
    pub pc: u64,
    pub guest_base: u64,
    pub pstate: u64,
    pub sp_el: [u64; 4],

    /// 128-bit FP/ASIMD registers stored as `[lo, hi]`.
    pub vregs: [[u64; 2]; NUM_VREGS],
    pub fpcr: u32,
    pub fpsr: u32,

    // Core ARMv8 system registers.
    pub midr_el1: u64,
    pub mpidr_el1: u64,
    pub sctlr_el1: u64,
    pub sctlr_el2: u64,
    pub actlr_el1: u64,
    pub cpacr_el1: u64,
    pub hcr_el2: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
    pub tcr_el1: u64,
    pub mair_el1: u64,
    pub vbar_el1: u64,
    pub vbar_el2: u64,
    pub spsr_el1: u64,
    pub spsr_el2: u64,
    pub elr_el1: u64,
    pub elr_el2: u64,
    pub esr_el1: u64,
    pub esr_el2: u64,
    pub far_el1: u64,
    pub far_el2: u64,
    pub par_el1: u64,
    pub contextidr_el1: u64,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub tpidr_el1: u64,
    pub tpidr_el2: u64,
    pub csselr_el1: u64,

    // Generic Timer local shadow registers (used when no external timer hook).
    pub cntfrq_el0: u64,
    pub cntp_ctl_el0: u64,
    pub cntp_cval_el0: u64,
    pub cntv_ctl_el0: u64,
    pub cntv_cval_el0: u64,

    // GICv3 CPU interface shadow registers.
    pub icc_pmr_el1: u64,
    pub icc_bpr1_el1: u64,
    pub icc_ctlr_el1: u64,
    pub icc_sre_el1: u64,
    pub icc_igrpen1_el1: u64,

    // Exclusive monitor (LDAXR/STLXR).
    pub excl_valid: u64,
    pub excl_addr: u64,
    pub excl_val: u64,

    // SoftMMU & DBT exit plumbing (same layout contract as LoongArchCpu).
    pub fast_tlb_ptr: u64,
    pub mem_fault_cause: u64,
    pub fault_pc: u64,
    pub exit_flag_ptr: u64,
    pub psci_action: PsciAction,
    pub tlb_flush_pending: bool,

    pub interrupt_request: AtomicU32,
    pub halted: AtomicBool,
    pub fast_tlb: Box<[FastTlbEntry; FAST_TLB_SIZE]>,
    pub atomic_lock: Option<SharedAtomicLock>,
    pub timer_hook: Option<SysregDeviceHook>,
    pub gic_hook: Option<SysregDeviceHook>,
    pub exit_slot: ExitFlagSlot,
}

pub const XREGS_OFFSET: usize = offset_of!(Aarch64Cpu, xregs);
pub const PC_OFFSET: usize = offset_of!(Aarch64Cpu, pc);
pub const GUEST_BASE_OFFSET: usize = offset_of!(Aarch64Cpu, guest_base);
pub const PSTATE_OFFSET: usize = offset_of!(Aarch64Cpu, pstate);
pub const VREGS_OFFSET: usize = offset_of!(Aarch64Cpu, vregs);
pub const FAST_TLB_PTR_OFFSET: usize = offset_of!(Aarch64Cpu, fast_tlb_ptr);
pub const MEM_FAULT_CAUSE_OFFSET: usize =
    offset_of!(Aarch64Cpu, mem_fault_cause);
pub const FAULT_PC_OFFSET: usize = offset_of!(Aarch64Cpu, fault_pc);
pub const EXIT_FLAG_PTR_OFFSET: usize = offset_of!(Aarch64Cpu, exit_flag_ptr);

/// Byte offset of `xregs[idx]` inside [`Aarch64Cpu`].
#[must_use]
pub const fn xreg_offset(idx: usize) -> usize {
    XREGS_OFFSET + idx * 8
}

/// Byte offset of `vregs[idx][0]` inside [`Aarch64Cpu`].
#[must_use]
pub const fn vreg_offset(idx: usize) -> usize {
    VREGS_OFFSET + idx * 16
}

impl Default for Aarch64Cpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Aarch64Cpu {
    /// Construct an ARMv8-A Cortex-A72 compatible CPU reset at EL1h with
    /// interrupts masked and FP/SIMD enabled.
    #[must_use]
    pub fn new() -> Self {
        let mut fast_tlb = Box::new([FastTlbEntry::INVALID; FAST_TLB_SIZE]);
        let fast_tlb_ptr = fast_tlb.as_mut_ptr() as usize as u64;
        let exit_slot = ExitFlagSlot::new();
        let exit_flag_ptr = exit_slot.as_addr();
        Self {
            xregs: [0; NUM_XREGS],
            pc: 0,
            guest_base: 0,
            // EL1h, DAIF masked on reset.
            pstate: (1 << PSTATE_EL_SHIFT) | PSTATE_SPSEL | PSTATE_DAIF_MASK,
            sp_el: [0; 4],
            vregs: [[0; 2]; NUM_VREGS],
            fpcr: 0,
            fpsr: 0,
            // Cortex-A72 MIDR_EL1 (`0x410FD083`).
            midr_el1: 0x410F_D083,
            mpidr_el1: 0x8000_0000,
            sctlr_el1: 0x00C5_0838,
            sctlr_el2: 0x30C5_0838,
            actlr_el1: 0,
            cpacr_el1: 0x0030_0000, // FPEN = 0b11 (no FP/SIMD trap)
            hcr_el2: 1 << 31,       // RW = 1 (EL1 is AArch64)
            ttbr0_el1: 0,
            ttbr1_el1: 0,
            tcr_el1: 0,
            mair_el1: 0,
            vbar_el1: 0,
            vbar_el2: 0,
            spsr_el1: 0,
            spsr_el2: 0,
            elr_el1: 0,
            elr_el2: 0,
            esr_el1: 0,
            esr_el2: 0,
            far_el1: 0,
            far_el2: 0,
            par_el1: 0,
            contextidr_el1: 0,
            tpidr_el0: 0,
            tpidrro_el0: 0,
            tpidr_el1: 0,
            tpidr_el2: 0,
            csselr_el1: 0,
            cntfrq_el0: 62_500_000,
            cntp_ctl_el0: 0,
            cntp_cval_el0: 0,
            cntv_ctl_el0: 0,
            cntv_cval_el0: 0,
            icc_pmr_el1: 0xFF,
            icc_bpr1_el1: 0,
            icc_ctlr_el1: 0,
            icc_sre_el1: 0x7,
            icc_igrpen1_el1: 0,
            excl_valid: 0,
            excl_addr: 0,
            excl_val: 0,
            fast_tlb_ptr,
            mem_fault_cause: 0,
            fault_pc: 0,
            exit_flag_ptr,
            psci_action: PsciAction::None,
            tlb_flush_pending: false,
            interrupt_request: AtomicU32::new(0),
            halted: AtomicBool::new(false),
            fast_tlb,
            atomic_lock: None,
            timer_hook: None,
            gic_hook: None,
            exit_slot,
        }
    }

    /// Re-anchor `fast_tlb_ptr` after moving [`Aarch64Cpu`] into its final
    /// heap slot (for example `Box<Aarch64FullSystemCpu>`).
    pub fn refresh_fast_tlb_ptr(&mut self) {
        self.fast_tlb_ptr = self.fast_tlb.as_mut_ptr() as usize as u64;
    }

    /// Flush every entry in the SoftMMU fast TLB.
    pub fn flush_tlb(&mut self) {
        for entry in self.fast_tlb.iter_mut() {
            entry.addr_read = FAST_TLB_INVALID;
            entry.addr_write = FAST_TLB_INVALID;
            entry.addend = 0;
            entry.dirty = 0;
        }
        self.tlb_flush_pending = false;
    }

    /// Flush only TTBR0 (lower half, bit 63 == 0) entries in the SoftMMU fast
    /// TLB so kernel TTBR1 mappings stay hot across ASID/TTBR0 switches.
    pub fn flush_tlb_ttbr0(&mut self) {
        for entry in self.fast_tlb.iter_mut() {
            let is_low_r = entry.addr_read != FAST_TLB_INVALID
                && (entry.addr_read >> 63) == 0;
            let is_low_w = entry.addr_write != FAST_TLB_INVALID
                && (entry.addr_write >> 63) == 0;
            if is_low_r || is_low_w {
                entry.addr_read = FAST_TLB_INVALID;
                entry.addr_write = FAST_TLB_INVALID;
                entry.addend = 0;
                entry.dirty = 0;
            }
        }
    }

    /// Return current exception level (`0..=3`).
    #[must_use]
    pub const fn current_el(&self) -> u8 {
        ((self.pstate & PSTATE_EL_MASK) >> PSTATE_EL_SHIFT) as u8
    }

    /// Return `true` when `PSTATE.SPsel == 1` (using `SP_ELx`).
    #[must_use]
    pub const fn using_spx(&self) -> bool {
        (self.pstate & PSTATE_SPSEL) != 0
    }

    /// Switch active `xregs[31]` when changing EL or SPsel.
    pub fn switch_sp_mode(&mut self, new_el: u8, new_spsel: bool) {
        let old_idx = if self.using_spx() {
            usize::from(self.current_el())
        } else {
            0
        };
        self.sp_el[old_idx] = self.xregs[31];
        self.pstate = (self.pstate & !(PSTATE_EL_MASK | PSTATE_SPSEL))
            | (u64::from(new_el & 3) << PSTATE_EL_SHIFT)
            | u64::from(new_spsel);
        let new_idx = if new_spsel {
            usize::from(new_el & 3)
        } else {
            0
        };
        self.xregs[31] = self.sp_el[new_idx];
    }

    /// Set MPIDR affinity CPU ID (`Aff0`).
    pub fn set_cpu_id(&mut self, cpu_id: u32) {
        self.mpidr_el1 = 0x8000_0000 | u64::from(cpu_id & 0xFF);
    }

    /// Deliver a synchronous or IRQ exception into EL1 and return the vector
    /// entry PC.
    pub fn deliver_exception(
        &mut self,
        ec: u32,
        iss: u32,
        far: Option<u64>,
        is_irq: bool,
        return_pc: u64,
    ) -> u64 {
        let from_el = self.current_el();
        let from_spx = self.using_spx();
        self.spsr_el1 = self.pstate;
        self.elr_el1 = return_pc;
        if !is_irq {
            self.esr_el1 = make_esr(ec, true, iss);
            if let Some(addr) = far {
                self.far_el1 = addr;
            }
        }
        self.switch_sp_mode(1, true);
        if from_el != 1 {
            self.flush_tlb();
        }
        self.pstate |= PSTATE_DAIF_MASK;
        self.excl_valid = 0;

        let offset = if from_el == 0 {
            if is_irq {
                VEC_LOW_A64_IRQ
            } else {
                VEC_LOW_A64_SYNC
            }
        } else if from_spx {
            if is_irq {
                VEC_CUR_SPX_IRQ
            } else {
                VEC_CUR_SPX_SYNC
            }
        } else if is_irq {
            VEC_CUR_SP0_IRQ
        } else {
            VEC_CUR_SP0_SYNC
        };
        let target = self.vbar_el1.wrapping_add(offset);
        self.pc = target;
        target
    }

    /// Execute `ERET` from EL1/EL2, restoring `PC`, `PSTATE`, and banked SP.
    pub fn eret(&mut self) -> u64 {
        let old_el = self.current_el();
        let (target_pc, saved_pstate) = if old_el >= 2 {
            (self.elr_el2, self.spsr_el2)
        } else {
            (self.elr_el1, self.spsr_el1)
        };
        let new_el = ((saved_pstate & PSTATE_EL_MASK) >> PSTATE_EL_SHIFT) as u8;
        let new_spsel = (saved_pstate & PSTATE_SPSEL) != 0;
        self.switch_sp_mode(new_el, new_spsel);
        self.pstate = saved_pstate;
        if old_el != new_el {
            self.flush_tlb();
        }
        self.excl_valid = 0;
        self.pc = target_pc;
        target_pc
    }

    /// Handle ARM SMCCC 1.1 and PSCI 1.0 calls in `xregs[0..4]`.
    pub fn handle_psci_call(&mut self) -> bool {
        let fid = self.xregs[0] as u32;
        match fid {
            // SMCCC_VERSION -> v1.1 (0x0001_0001)
            0x8000_0000 => {
                self.xregs[0] = 0x0001_0001;
                true
            }
            // SMCCC_ARCH_FEATURES
            0x8000_0001 => {
                let query = self.xregs[1] as u32;
                self.xregs[0] = if query == 0x8000_0000 {
                    0
                } else {
                    (-1i64) as u64
                };
                true
            }
            PSCI_VERSION => {
                // PSCI v1.0 (`major=1, minor=0`).
                self.xregs[0] = 0x0001_0000;
                true
            }
            PSCI_FEATURES => {
                let query = self.xregs[1] as u32;
                self.xregs[0] = match query {
                    0x8000_0000 | PSCI_VERSION | PSCI_CPU_OFF
                    | PSCI_CPU_ON_64 | PSCI_SYSTEM_OFF | PSCI_SYSTEM_RESET
                    | PSCI_FEATURES => 0,
                    _ => (-1i64) as u64,
                };
                true
            }
            PSCI_CPU_OFF => {
                self.psci_action = PsciAction::CpuOff;
                self.xregs[0] = 0;
                true
            }
            PSCI_CPU_ON_64 => {
                self.psci_action = PsciAction::CpuOn {
                    target_mpidr: self.xregs[1],
                    entry_pc: self.xregs[2],
                    context_id: self.xregs[3],
                };
                true
            }
            PSCI_SYSTEM_OFF => {
                self.psci_action = PsciAction::SystemOff;
                self.xregs[0] = 0;
                true
            }
            PSCI_SYSTEM_RESET => {
                self.psci_action = PsciAction::SystemReset;
                self.xregs[0] = 0;
                true
            }
            _ => {
                // Unimplemented SMCCC/PSCI call -> SMCCC_NOT_SUPPORTED (-1).
                self.xregs[0] = (-1i64) as u64;
                true
            }
        }
    }

    /// Read an ARMv8 system register by `(op0, op1, crn, crm, op2)` key.
    #[must_use]
    pub fn read_sysreg(&self, id: u32) -> u64 {
        match id {
            SYS_MIDR_EL1 => self.midr_el1,
            SYS_MPIDR_EL1 => self.mpidr_el1,
            SYS_REVIDR_EL1 => 0,
            // EL0-EL2 AArch64 + FP + ASIMD + GICv3 sysregs.
            SYS_ID_AA64PFR0_EL1 => 0x0100_0000_0000_0111,
            SYS_ID_AA64PFR1_EL1 | SYS_ID_AA64DFR0_EL1 => 0,
            // LSE atomics + CRC32 advertised in ID_AA64ISAR0_EL1.
            SYS_ID_AA64ISAR0_EL1 => 0x0000_0000_0021_0000,
            SYS_ID_AA64ISAR1_EL1 => 0,
            // 48-bit PA, 4K/16K/64K granules supported.
            SYS_ID_AA64MMFR0_EL1 => 0x0000_0000_0000_0005,
            SYS_ID_AA64MMFR1_EL1 | SYS_ID_AA64MMFR2_EL1 => 0,
            SYS_CTR_EL0 => 0x8444_C004,
            SYS_DCZID_EL0 => 0x04, // 64-byte DC ZVA block
            SYS_CLIDR_EL1 => 0x0A20_0023,
            SYS_CCSIDR_EL1 => 0x701F_E01A,
            SYS_CSSELR_EL1 => self.csselr_el1,
            SYS_SCTLR_EL1 => self.sctlr_el1,
            SYS_SCTLR_EL2 => self.sctlr_el2,
            SYS_ACTLR_EL1 => self.actlr_el1,
            SYS_CPACR_EL1 => self.cpacr_el1,
            SYS_HCR_EL2 => self.hcr_el2,
            SYS_TTBR0_EL1 => self.ttbr0_el1,
            SYS_TTBR1_EL1 => self.ttbr1_el1,
            SYS_TCR_EL1 => self.tcr_el1,
            SYS_MAIR_EL1 => self.mair_el1,
            SYS_VBAR_EL1 => self.vbar_el1,
            SYS_VBAR_EL2 => self.vbar_el2,
            SYS_SPSR_EL1 => self.spsr_el1,
            SYS_SPSR_EL2 => self.spsr_el2,
            SYS_ELR_EL1 => self.elr_el1,
            SYS_ELR_EL2 => self.elr_el2,
            SYS_ESR_EL1 => self.esr_el1,
            SYS_ESR_EL2 => self.esr_el2,
            SYS_FAR_EL1 => self.far_el1,
            SYS_FAR_EL2 => self.far_el2,
            SYS_PAR_EL1 => self.par_el1,
            SYS_CONTEXTIDR_EL1 => self.contextidr_el1,
            SYS_TPIDR_EL0 => self.tpidr_el0,
            SYS_TPIDRRO_EL0 => self.tpidrro_el0,
            SYS_TPIDR_EL1 => self.tpidr_el1,
            SYS_TPIDR_EL2 => self.tpidr_el2,
            SYS_SP_EL0 => {
                if !self.using_spx() {
                    self.xregs[31]
                } else {
                    self.sp_el[0]
                }
            }
            SYS_SPSEL => u64::from(self.using_spx()),
            SYS_CURRENT_EL => u64::from(self.current_el()) << 2,
            SYS_NZCV => self.pstate & PSTATE_NZCV_MASK,
            SYS_DAIF => self.pstate & PSTATE_DAIF_MASK,
            SYS_FPCR => u64::from(self.fpcr),
            SYS_FPSR => u64::from(self.fpsr),
            SYS_CNTFRQ_EL0 => self.cntfrq_el0,
            SYS_CNTPCT_EL0 | SYS_CNTVCT_EL0 | SYS_CNTP_TVAL_EL0
            | SYS_CNTP_CTL_EL0 | SYS_CNTP_CVAL_EL0 | SYS_CNTV_TVAL_EL0
            | SYS_CNTV_CTL_EL0 | SYS_CNTV_CVAL_EL0 => {
                if let Some(ref hook) = self.timer_hook {
                    hook(id, None)
                } else {
                    match id {
                        SYS_CNTP_CTL_EL0 => self.cntp_ctl_el0,
                        SYS_CNTP_CVAL_EL0 => self.cntp_cval_el0,
                        SYS_CNTV_CTL_EL0 => self.cntv_ctl_el0,
                        SYS_CNTV_CVAL_EL0 => self.cntv_cval_el0,
                        _ => 0,
                    }
                }
            }
            SYS_ICC_IAR1_EL1 => {
                if let Some(ref hook) = self.gic_hook {
                    hook(id, None)
                } else {
                    1023
                }
            }
            SYS_ICC_PMR_EL1 => self.icc_pmr_el1,
            SYS_ICC_BPR1_EL1 => self.icc_bpr1_el1,
            SYS_ICC_CTLR_EL1 => self.icc_ctlr_el1,
            SYS_ICC_SRE_EL1 => self.icc_sre_el1 | 1,
            SYS_ICC_IGRPEN1_EL1 => self.icc_igrpen1_el1,
            _ => 0,
        }
    }

    /// Write an ARMv8 system register by `(op0, op1, crn, crm, op2)` key.
    pub fn write_sysreg(&mut self, id: u32, val: u64) {
        match id {
            SYS_CSSELR_EL1 => self.csselr_el1 = val & 0xF,
            SYS_SCTLR_EL1 => {
                if (self.sctlr_el1 ^ val) & 1 != 0 {
                    self.flush_tlb();
                }
                self.sctlr_el1 = val;
            }
            SYS_SCTLR_EL2 => self.sctlr_el2 = val,
            SYS_ACTLR_EL1 => self.actlr_el1 = val,
            SYS_CPACR_EL1 => self.cpacr_el1 = val,
            SYS_HCR_EL2 => self.hcr_el2 = val,
            SYS_TTBR0_EL1 => {
                if self.ttbr0_el1 != val {
                    self.ttbr0_el1 = val;
                    self.flush_tlb_ttbr0();
                }
            }
            SYS_TTBR1_EL1 => {
                if self.ttbr1_el1 != val {
                    self.ttbr1_el1 = val;
                    self.flush_tlb();
                }
            }
            SYS_TCR_EL1 => {
                if self.tcr_el1 != val {
                    self.tcr_el1 = val;
                    self.flush_tlb();
                }
            }
            SYS_MAIR_EL1 => self.mair_el1 = val,
            SYS_VBAR_EL1 => self.vbar_el1 = val,
            SYS_VBAR_EL2 => self.vbar_el2 = val,
            SYS_SPSR_EL1 => self.spsr_el1 = val,
            SYS_SPSR_EL2 => self.spsr_el2 = val,
            SYS_ELR_EL1 => self.elr_el1 = val,
            SYS_ELR_EL2 => self.elr_el2 = val,
            SYS_ESR_EL1 => self.esr_el1 = val,
            SYS_ESR_EL2 => self.esr_el2 = val,
            SYS_FAR_EL1 => self.far_el1 = val,
            SYS_FAR_EL2 => self.far_el2 = val,
            SYS_PAR_EL1 => self.par_el1 = val,
            SYS_CONTEXTIDR_EL1 => self.contextidr_el1 = val,
            SYS_TPIDR_EL0 => self.tpidr_el0 = val,
            SYS_TPIDRRO_EL0 => self.tpidrro_el0 = val,
            SYS_TPIDR_EL1 => self.tpidr_el1 = val,
            SYS_TPIDR_EL2 => self.tpidr_el2 = val,
            SYS_SP_EL0 => {
                self.sp_el[0] = val;
                if !self.using_spx() {
                    self.xregs[31] = val;
                }
            }
            SYS_SPSEL => {
                let el = self.current_el();
                self.switch_sp_mode(el, (val & 1) != 0);
            }
            SYS_NZCV => {
                self.pstate = (self.pstate & !PSTATE_NZCV_MASK)
                    | (val & PSTATE_NZCV_MASK);
            }
            SYS_DAIF => {
                self.pstate = (self.pstate & !PSTATE_DAIF_MASK)
                    | (val & PSTATE_DAIF_MASK);
            }
            SYS_FPCR => self.fpcr = val as u32,
            SYS_FPSR => self.fpsr = val as u32,
            SYS_CNTFRQ_EL0 => self.cntfrq_el0 = val,
            SYS_CNTP_TVAL_EL0 | SYS_CNTP_CTL_EL0 | SYS_CNTP_CVAL_EL0
            | SYS_CNTV_TVAL_EL0 | SYS_CNTV_CTL_EL0 | SYS_CNTV_CVAL_EL0 => {
                if let Some(ref hook) = self.timer_hook {
                    let _ = hook(id, Some(val));
                } else {
                    match id {
                        SYS_CNTP_CTL_EL0 => self.cntp_ctl_el0 = val,
                        SYS_CNTP_CVAL_EL0 => self.cntp_cval_el0 = val,
                        SYS_CNTV_CTL_EL0 => self.cntv_ctl_el0 = val,
                        SYS_CNTV_CVAL_EL0 => self.cntv_cval_el0 = val,
                        _ => {}
                    }
                }
            }
            SYS_ICC_PMR_EL1 | SYS_ICC_EOIR1_EL1 | SYS_ICC_SGI1R_EL1
            | SYS_ICC_BPR1_EL1 | SYS_ICC_CTLR_EL1 | SYS_ICC_SRE_EL1
            | SYS_ICC_IGRPEN1_EL1 => {
                match id {
                    SYS_ICC_PMR_EL1 => self.icc_pmr_el1 = val & 0xFF,
                    SYS_ICC_BPR1_EL1 => self.icc_bpr1_el1 = val & 0x7,
                    SYS_ICC_CTLR_EL1 => self.icc_ctlr_el1 = val,
                    SYS_ICC_SRE_EL1 => self.icc_sre_el1 = val | 1,
                    SYS_ICC_IGRPEN1_EL1 => {
                        self.icc_igrpen1_el1 = val & 1;
                    }
                    _ => {}
                }
                if let Some(ref hook) = self.gic_hook {
                    let _ = hook(id, Some(val));
                }
            }
            _ => {}
        }
    }
}
