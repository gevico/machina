//! RISC-V CPU state.

use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32};
use std::sync::Arc;

use machina_accel::exec::ExitFlagSlot;
use machina_memory::ram::RamBlock;

use super::cpu_model::{RiscvCpuModel, RiscvCpuProfile};
use super::csr::{CsrFile, PrivLevel};

/// Number of general-purpose registers (x0-x31).
pub const NUM_GPRS: usize = 32;
/// Number of floating-point registers (f0-f31).
pub const NUM_FPRS: usize = 32;
/// Default RISC-V virt/ref ACLINT mtime MMIO address.
pub const DEFAULT_TIME_MMIO_ADDR: u64 = 0x0200_BFF8;

/// Number of entries in the per-vCPU inline JIT indirect/cross-page cache.
pub const JMP_CACHE_SIZE: usize = 256;
/// Index bitmask for the per-vCPU inline JIT indirect-branch cache.
pub const JMP_CACHE_MASK: u64 = (JMP_CACHE_SIZE as u64) - 1;

/// Single entry in the inline JIT indirect-branch cache (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct JmpCacheEntry {
    pub guest_pc: u64,
    pub host_ptr: u64,
}

/// RISC-V CPU architectural state (RV64).
///
/// Layout must be `#[repr(C)]` so that TCG global temps can
/// reference fields at fixed offsets from the env pointer.
/// The hot-path fields (gpr, fpr, pc, etc.) are kept at the
/// top for stable offsets; the CSR file and privilege level
/// live below and are accessed via helper methods.
// COUPLED: scripts/gdb/helper/constants.py, scripts/gdb/helper/runtime.py
#[repr(C)]
pub struct RiscvCpu {
    /// General-purpose registers x0-x31.
    /// x0 is hardwired to zero (enforced by the frontend,
    /// not by this struct).
    pub gpr: [u64; NUM_GPRS],
    /// Floating-point registers f0-f31 (raw bits).
    pub fpr: [u64; NUM_FPRS],
    /// Program counter.
    pub pc: u64,
    /// Guest memory base pointer (host address).
    /// Used by generated code to translate guest addresses.
    pub guest_base: u64,
    /// LR reservation address (-1 = no reservation).
    pub load_res: u64,
    /// LR loaded value (for SC comparison).
    pub load_val: u64,
    /// Floating-point accrued exception flags (fflags).
    pub fflags: u64,
    /// Floating-point rounding mode (frm).
    pub frm: u64,
    /// User status register (ustatus).
    pub ustatus: u64,
    /// User interrupt-enable register (uie).
    pub uie: u64,
    /// User trap vector base address (utvec).
    pub utvec: u64,
    /// User scratch register (uscratch).
    pub uscratch: u64,
    /// User exception program counter (uepc).
    pub uepc: u64,
    /// User exception cause (ucause).
    pub ucause: u64,
    /// User trap value (utval).
    pub utval: u64,
    /// User interrupt pending (uip).
    pub uip: u64,

    /// Pending interrupt request bitmap (full-system).
    pub interrupt_request: AtomicU32,
    /// Whether the CPU is halted (WFI, full-system).
    pub halted: AtomicBool,

    /// Current privilege level.
    pub priv_level: PrivLevel,
    /// Full CSR register file (M/S/U).
    pub csr: CsrFile,
    /// Named CPU profile used for vendor hooks and board-selected ISA state.
    pub profile: RiscvCpuProfile,

    /// Runtime PMP state, synced from CSR on pmpcfg/
    /// pmpaddr writes.
    pub pmp: super::pmp::Pmp,
    /// Runtime MMU state, synced from CSR on satp write.
    pub mmu: super::mmu::Mmu,

    /// Pending memory fault from JIT helper. Non-zero cause
    /// means a fault occurred; the exec loop must call
    /// handle_exception after the current TB completes.
    pub mem_fault_cause: u64,
    pub mem_fault_tval: u64,

    /// Physical MMIO address backing CSR_TIME/rdtime.
    /// Zero means no machine timer source is configured.
    pub time_mmio_addr: u64,
    /// Start of the RAM window (board-specific, e.g.
    /// 0x8000_0000 for RISC-V virt). Set by the system
    /// layer at CPU creation; JIT helpers use this to
    /// decide RAM vs MMIO.
    pub ram_base: u64,
    /// End of the RAM window (ram_base + ram_size).
    pub ram_end: u64,

    /// Set when a global TB invalidation is pending (e.g. PMP / RAM rebind).
    pub tb_flush_pending: bool,
    /// Set when per-CPU jump caches and dispatch hints must be dropped without
    /// wiping `TbStore` (e.g. `satp` write or remote `sfence.vma`).
    pub jmp_cache_flush_pending: bool,

    /// Physical PC from the last gen_code() translation.
    /// Used by the exec loop to record phys_pc in TB.
    pub last_phys_pc: u64,
    /// Optional second physical page spanned by a cross-page instruction
    /// translated during the last `gen_code()` call.
    pub last_phys_pc2: Option<u64>,

    /// PC of the guest memory instruction currently being
    /// executed by JIT code. Written by the translator
    /// before each qemu_ld/qemu_st so that helper-latched
    /// faults have the correct mepc.
    pub fault_pc: u64,

    /// Result of the last JIT helper that can deliver an
    /// exception (LR/SC, AMO, CSR). Those helpers return a
    /// status (non-zero: exception delivered, leave the TB)
    /// and leave the value for rd here, so the generated code
    /// only reads it after the status check.
    pub helper_result: u64,
    /// Upper 64 bits of a 128-bit helper result (e.g. AMOCAS.Q).
    pub helper_result_hi: u64,

    /// Exit flag for breaking goto_tb chains (used by inline tests).
    pub neg_align: AtomicI32,
    /// Pointer to the heap-pinned cross-thread `ExitFlagSlot` (`*const AtomicI32`).
    /// Private and initialized once from `exit_slot.as_addr()` so safe code
    /// cannot replace it with an arbitrary address.
    exit_flag_ptr: u64,

    /// Physical pages written since last fence.i. Used
    /// for page-granularity TB invalidation.
    pub dirty_pages: Vec<u64>,

    /// RVV 1.0 vector register file (`v0`..`v31`).
    pub vec: super::vector::VectorState,

    /// Per-vCPU direct-mapped inline JIT indirect-branch cache.
    pub jmp_cache: [JmpCacheEntry; JMP_CACHE_SIZE],

    /// Extra guest instructions retired inside pinned self-loops / inline JALR
    /// hops before returning to `cpu_exec_loop`.
    pub jit_extra_insns: u64,
    /// Extra guest byte/cycle count retired inside pinned self-loops / inline
    /// JALR hops before returning to `cpu_exec_loop`.
    pub jit_extra_bytes: u64,
    /// Optional owned guest RAM block `(block, ram_base)` for safe user-mode
    /// atomic/vector/CBO helpers without raw-pointer dereferences.
    pub ram_window: Option<(Arc<RamBlock>, u64)>,
    /// Heap-pinned exit flag backing `exit_flag_ptr`.
    exit_slot: ExitFlagSlot,
}

// Field offsets (bytes) from the start of RiscvCpu.
// Used by `Context::new_global()` to bind IR temps.

/// Byte offset of `gpr[i]`: `i * 8`.
pub const fn gpr_offset(i: usize) -> i64 {
    (i * 8) as i64
}

/// Byte offset of `fpr[i]`: `NUM_GPRS*8 + i*8`.
pub const fn fpr_offset(i: usize) -> i64 {
    ((NUM_GPRS + i) * 8) as i64
}

/// Byte offset of the `pc` field.
pub const PC_OFFSET: i64 = ((NUM_GPRS + NUM_FPRS) * 8) as i64; // 512

/// Byte offset of the `guest_base` field.
pub const GUEST_BASE_OFFSET: i64 = PC_OFFSET + 8; // 520

/// Byte offset of the `load_res` field.
pub const LOAD_RES_OFFSET: i64 = GUEST_BASE_OFFSET + 8; // 528

/// Byte offset of the `load_val` field.
pub const LOAD_VAL_OFFSET: i64 = LOAD_RES_OFFSET + 8; // 536

/// Byte offset of `fflags`.
pub const FFLAGS_OFFSET: i64 = LOAD_VAL_OFFSET + 8; // 544
/// Byte offset of `frm`.
pub const FRM_OFFSET: i64 = FFLAGS_OFFSET + 8; // 552
/// Byte offset of `ustatus`.
pub const USTATUS_OFFSET: i64 = FRM_OFFSET + 8; // 560
/// Byte offset of `uie`.
pub const UIE_OFFSET: i64 = USTATUS_OFFSET + 8; // 568
/// Byte offset of `utvec`.
pub const UTVEC_OFFSET: i64 = UIE_OFFSET + 8; // 576
/// Byte offset of `uscratch`.
pub const USCRATCH_OFFSET: i64 = UTVEC_OFFSET + 8; // 584
/// Byte offset of `uepc`.
pub const UEPC_OFFSET: i64 = USCRATCH_OFFSET + 8; // 592
/// Byte offset of `ucause`.
pub const UCAUSE_OFFSET: i64 = UEPC_OFFSET + 8; // 600
/// Byte offset of `utval`.
pub const UTVAL_OFFSET: i64 = UCAUSE_OFFSET + 8; // 608
/// Byte offset of `uip`.
pub const UIP_OFFSET: i64 = UTVAL_OFFSET + 8; // 616

/// Byte offset of `neg_align` (exit flag for inline tests).
pub const NEG_ALIGN_OFFSET: i64 = offset_of!(RiscvCpu, neg_align) as i64;

/// Byte offset of `exit_flag_ptr` (heap-pinned exit flag pointer).
pub const EXIT_FLAG_PTR_OFFSET: i64 =
    offset_of!(RiscvCpu, exit_flag_ptr) as i64;

/// Byte offset of `helper_result`.
pub const HELPER_RESULT_OFFSET: i64 =
    offset_of!(RiscvCpu, helper_result) as i64;

/// Byte offset of `helper_result_hi`.
pub const HELPER_RESULT_HI_OFFSET: i64 =
    offset_of!(RiscvCpu, helper_result_hi) as i64;

/// Byte offset of `csr.mstatus`.
pub const MSTATUS_OFFSET: i64 =
    (offset_of!(RiscvCpu, csr) + offset_of!(CsrFile, mstatus)) as i64;

/// Byte offset of `priv_level` (`u8`).
pub const PRIV_LEVEL_OFFSET: i64 = offset_of!(RiscvCpu, priv_level) as i64;

/// Byte offset of `jmp_cache` (`[JmpCacheEntry; 64]`).
pub const JMP_CACHE_OFFSET: i64 = offset_of!(RiscvCpu, jmp_cache) as i64;

/// Byte offset of `vec` (`VectorState`, 16-byte aligned).
pub const VEC_OFFSET: i64 = offset_of!(RiscvCpu, vec) as i64;

/// Byte offset of `jit_extra_insns`.
pub const JIT_EXTRA_INSNS_OFFSET: i64 =
    offset_of!(RiscvCpu, jit_extra_insns) as i64;

/// Byte offset of `jit_extra_bytes`.
pub const JIT_EXTRA_BYTES_OFFSET: i64 =
    offset_of!(RiscvCpu, jit_extra_bytes) as i64;

/// USTATUS FS bits mask.
pub const USTATUS_FS_MASK: u64 = 0x0000_6000;
/// USTATUS FS = Dirty.
pub const USTATUS_FS_DIRTY: u64 = 0x0000_6000;

impl RiscvCpu {
    pub fn new() -> Self {
        Self::new_with_model(RiscvCpuModel::GenericRv64)
    }

    pub fn new_with_model(model: RiscvCpuModel) -> Self {
        let profile = model.profile();
        let mut csr = CsrFile::new();
        csr.set_misa_ext(profile.misa);
        csr.set_machine_ids(profile.mvendorid, profile.marchid);
        csr.set_max_satp_mode(profile.max_satp_mode);
        let hw_ad = profile.cfg.ext_svadu && !profile.cfg.ext_svade;
        if hw_ad {
            csr.menvcfg |= super::csr::MENVCFG_ADUE;
        }
        if profile.cfg.has_vector() {
            csr.mstatus |= super::csr::MSTATUS_VS_INIT;
        }
        let exit_slot = ExitFlagSlot::new();
        let exit_flag_ptr = exit_slot.as_addr();
        Self {
            gpr: [0u64; NUM_GPRS],
            fpr: [0u64; NUM_FPRS],
            pc: 0,
            guest_base: 0,
            load_res: u64::MAX,
            load_val: 0,
            fflags: 0,
            frm: 0,
            ustatus: USTATUS_FS_DIRTY,
            uie: 0,
            utvec: 0,
            uscratch: 0,
            uepc: 0,
            ucause: 0,
            utval: 0,
            uip: 0,
            interrupt_request: AtomicU32::new(0),
            halted: AtomicBool::new(false),
            priv_level: PrivLevel::Machine,
            csr,
            profile,
            pmp: super::pmp::Pmp::new(),
            mmu: {
                let mut mmu = super::mmu::Mmu::new();
                mmu.configure_profile(
                    profile.max_satp_mode,
                    profile.cfg.ext_svpbmt,
                    profile.cfg.ext_ssvnapot,
                    profile.cfg.ext_xtheadmaee,
                );
                mmu.set_hw_ad_update(hw_ad);
                mmu
            },
            mem_fault_cause: 0,
            mem_fault_tval: 0,
            time_mmio_addr: DEFAULT_TIME_MMIO_ADDR,
            ram_base: 0,
            ram_end: 0,
            tb_flush_pending: false,
            jmp_cache_flush_pending: false,
            last_phys_pc: 0,
            last_phys_pc2: None,
            fault_pc: 0,
            helper_result: 0,
            helper_result_hi: 0,
            neg_align: AtomicI32::new(0),
            exit_flag_ptr,
            dirty_pages: Vec::new(),
            vec: super::vector::VectorState::new(),
            jmp_cache: [JmpCacheEntry {
                guest_pc: u64::MAX,
                host_ptr: 0,
            }; JMP_CACHE_SIZE],
            jit_extra_insns: 0,
            jit_extra_bytes: 0,
            ram_window: None,
            exit_slot,
        }
    }

    /// Return the heap-pinned exit-flag slot backing `exit_flag_ptr`.
    #[must_use]
    pub fn exit_slot(&self) -> &ExitFlagSlot {
        &self.exit_slot
    }

    /// Clear the inline indirect-branch jump cache and request exec-loop
    /// jump-cache / dispatch-hint invalidation.
    pub fn invalidate_jmp_cache(&mut self) {
        for entry in &mut self.jmp_cache {
            entry.guest_pc = u64::MAX;
            entry.host_ptr = 0;
        }
        self.jmp_cache_flush_pending = true;
    }

    /// Attach a safe backing [`RamBlock`] mapped at `[base, base + block.size())`
    /// and synchronize `guest_base`, `ram_base`, and `ram_end`.
    pub fn set_ram(&mut self, block: Arc<RamBlock>, base: u64) {
        let rebinding = self.ram_window.is_some();
        if rebinding {
            // Bump the target block's version so re-attaching a block edited
            // offline cannot match pre-detach cached TBs on any engine.
            block.bump_version();
            self.tb_flush_pending = true;
        }
        let size = block.size();
        self.guest_base = block.host_addr().wrapping_sub(base as usize) as u64;
        self.ram_base = base;
        self.ram_end = base.saturating_add(size);
        self.ram_window = Some((block, base));
        // Flush cached TLB addends and reservations pointing at any prior RAM.
        self.mmu.flush();
        self.load_res = u64::MAX;
    }

    pub fn profile(&self) -> &RiscvCpuProfile {
        &self.profile
    }

    /// Re-sync runtime MMU/PMP knobs from CSRs (called after menvcfg/mseccfg
    /// writes).
    pub fn sync_csr_runtime(&mut self) {
        let cfg = self.profile.cfg;
        let hw_ad = if cfg.ext_svade {
            cfg.ext_svadu && (self.csr.menvcfg & super::csr::MENVCFG_ADUE) != 0
        } else {
            cfg.ext_svadu
        };
        self.mmu.set_hw_ad_update(hw_ad);
        self.pmp.set_mseccfg(self.csr.mseccfg);
    }

    /// Set the current privilege level.
    pub fn set_priv(&mut self, p: PrivLevel) {
        self.priv_level = p;
    }

    /// Read a CSR, using the current privilege level.
    /// Panics on illegal access.
    pub fn csr_read(&self, addr: u16) -> u64 {
        self.csr
            .read_for_profile(addr, self.priv_level, self.profile())
            .expect("illegal CSR read")
    }

    /// Write a CSR, using the current privilege level.
    /// Panics on illegal access.
    pub fn csr_write(&mut self, addr: u16, val: u64) {
        self.try_csr_write(addr, val).expect("illegal CSR write");
    }

    /// Try to read a CSR with privilege check.
    pub fn try_csr_read(&self, addr: u16) -> Result<u64, u64> {
        self.csr
            .read_for_profile(addr, self.priv_level, self.profile())
    }

    /// Try to write a CSR with privilege check and synchronize dependent
    /// runtime MMU/PMP state.
    pub fn try_csr_write(&mut self, addr: u16, val: u64) -> Result<(), u64> {
        use super::csr::{
            CSR_FCSR, CSR_FFLAGS, CSR_FRM, CSR_MENVCFG, CSR_MSECCFG,
            CSR_MSTATUS, CSR_PMPADDR0, CSR_PMPCFG0, CSR_SATP, CSR_SSTATUS,
            PMP_COUNT,
        };
        let profile = self.profile;
        self.csr
            .write_for_profile(addr, val, self.priv_level, &profile)?;
        match addr {
            CSR_FFLAGS => self.fflags = self.csr.fflags,
            CSR_FRM => self.frm = self.csr.frm,
            CSR_FCSR => {
                self.fflags = self.csr.fflags;
                self.frm = self.csr.frm;
            }
            _ => {}
        }
        let is_pmp = (CSR_PMPCFG0..=CSR_PMPCFG0 + 3).contains(&addr)
            || (CSR_PMPADDR0..CSR_PMPADDR0 + PMP_COUNT as u16).contains(&addr);
        if is_pmp {
            self.pmp.sync_from_csr(&self.csr.pmpcfg, &self.csr.pmpaddr);
            self.mmu.flush();
            self.tb_flush_pending = true;
        }
        if matches!(addr, CSR_MENVCFG | CSR_MSECCFG) {
            self.sync_csr_runtime();
            self.mmu.flush();
            if addr == CSR_MSECCFG {
                self.tb_flush_pending = true;
            }
        }
        if addr == CSR_SATP {
            self.mmu.set_satp(self.csr.satp);
            self.mmu.flush();
        } else if matches!(addr, CSR_MSTATUS | CSR_SSTATUS) {
            self.mmu.flush();
        }
        Ok(())
    }
}

impl Default for RiscvCpu {
    fn default() -> Self {
        Self::new()
    }
}
