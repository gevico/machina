//! RISC-V Control and Status Registers (CSRs).
//!
//! Implements the full CSR address space for M/S/U privilege levels,
//! including privilege checks, WARL masking, and S-mode aliasing
//! into M-mode registers (sstatus→mstatus, sip→mip, sie→mie).

use super::cpu_model::RiscvCpuProfile;
use super::vendor;

// ── CSR address constants ───────────────────────────────────────

// Machine-level CSRs
pub const CSR_MSTATUS: u16 = 0x300;
pub const CSR_MISA: u16 = 0x301;
pub const CSR_MEDELEG: u16 = 0x302;
pub const CSR_MIDELEG: u16 = 0x303;
pub const CSR_MIE: u16 = 0x304;
pub const CSR_MTVEC: u16 = 0x305;
pub const CSR_MCOUNTEREN: u16 = 0x306;
pub const CSR_MENVCFG: u16 = 0x30A;
pub const CSR_MSTATEEN0: u16 = 0x30C;
pub const CSR_MSTATEEN1: u16 = 0x30D;
pub const CSR_MSTATEEN2: u16 = 0x30E;
pub const CSR_MSTATEEN3: u16 = 0x30F;
pub const CSR_MCOUNTINHIBIT: u16 = 0x320;
pub const CSR_MHPMEVENT3: u16 = 0x323;
pub const CSR_MHPMEVENT31: u16 = 0x33F;
pub const CSR_MSCRATCH: u16 = 0x340;
pub const CSR_MEPC: u16 = 0x341;
pub const CSR_MCAUSE: u16 = 0x342;
pub const CSR_MTVAL: u16 = 0x343;
pub const CSR_MIP: u16 = 0x344;
pub const CSR_MISELECT: u16 = 0x350;
pub const CSR_MIREG: u16 = 0x351;
pub const CSR_MTOPEI: u16 = 0x35C;
pub const CSR_MSECCFG: u16 = 0x747;
pub const CSR_MTOPI: u16 = 0xFB0;
pub const CSR_MHARTID: u16 = 0xF14;
pub const CSR_MVENDORID: u16 = 0xF11;
pub const CSR_MARCHID: u16 = 0xF12;
pub const CSR_MIMPID: u16 = 0xF13;

// Entropy source CSR (Zkr)
pub const CSR_SEED: u16 = 0x015;

// MENVCFG / SENVCFG bit masks
pub const MENVCFG_FIOM: u64 = 1 << 0;
pub const MENVCFG_CBIE_MASK: u64 = 3 << 4;
pub const MENVCFG_CBIE_SHIFT: u32 = 4;
pub const MENVCFG_CBCFE: u64 = 1 << 6;
pub const MENVCFG_CBZE: u64 = 1 << 7;
pub const MENVCFG_ADUE: u64 = 1 << 61;
pub const MENVCFG_PBMTE: u64 = 1 << 62;
pub const MENVCFG_STCE: u64 = 1 << 63;

// MSECCFG bit masks (Smepmp + Zkr)
pub const MSECCFG_MML: u64 = 1 << 0;
pub const MSECCFG_MMWP: u64 = 1 << 1;
pub const MSECCFG_RLB: u64 = 1 << 2;
pub const MSECCFG_USEED: u64 = 1 << 8;
pub const MSECCFG_SSEED: u64 = 1 << 9;

// MSTATEEN bit 63 (SE0): enables S-mode access to sstateen*
pub const MSTATEEN_SE0: u64 = 1 << 63;
pub const MSTATEEN_ENVCFG: u64 = 1 << 62;
pub const MSTATEEN_CSRIND: u64 = 1 << 60;
pub const MSTATEEN_AIA: u64 = 1 << 59;
pub const MSTATEEN_IMSIC: u64 = 1 << 58;
pub const MSTATEEN_CONTEXT: u64 = 1 << 57;

// PMP CSRs
pub const CSR_PMPCFG0: u16 = 0x3A0;
pub const CSR_PMPCFG2: u16 = 0x3A2;
pub const CSR_PMPADDR0: u16 = 0x3B0;
const PMPCFG_L: u64 = 1 << 7;
const PMPCFG_A_MASK: u64 = 0x3 << 3;
const PMPCFG_A_TOR: u64 = 0x1 << 3;

// Supervisor-level CSRs
pub const CSR_SSTATUS: u16 = 0x100;
pub const CSR_SIE: u16 = 0x104;
pub const CSR_STVEC: u16 = 0x105;
pub const CSR_SCOUNTEREN: u16 = 0x106;
pub const CSR_SENVCFG: u16 = 0x10A;
pub const CSR_SSTATEEN0: u16 = 0x10C;
pub const CSR_SSTATEEN1: u16 = 0x10D;
pub const CSR_SSTATEEN2: u16 = 0x10E;
pub const CSR_SSTATEEN3: u16 = 0x10F;
pub const CSR_SSCRATCH: u16 = 0x140;
pub const CSR_SEPC: u16 = 0x141;
pub const CSR_SCAUSE: u16 = 0x142;
pub const CSR_STVAL: u16 = 0x143;
pub const CSR_SIP: u16 = 0x144;
pub const CSR_STIMECMP: u16 = 0x14D;
pub const CSR_SISELECT: u16 = 0x150;
pub const CSR_SIREG: u16 = 0x151;
pub const CSR_STOPEI: u16 = 0x15C;
pub const CSR_SATP: u16 = 0x180;
pub const CSR_SCOUNTOVF: u16 = 0xDA0;
pub const CSR_STOPI: u16 = 0xDB0;

// Machine counter CSRs (read-write)
pub const CSR_MCYCLE: u16 = 0xB00;
pub const CSR_MINSTRET: u16 = 0xB02;
pub const CSR_MHPMCOUNTER3: u16 = 0xB03;
pub const CSR_MHPMCOUNTER31: u16 = 0xB1F;

// Counter CSRs (read-only)
pub const CSR_CYCLE: u16 = 0xC00;
pub const CSR_TIME: u16 = 0xC01;
pub const CSR_INSTRET: u16 = 0xC02;
pub const CSR_HPMCOUNTER3: u16 = 0xC03;
pub const CSR_HPMCOUNTER31: u16 = 0xC1F;

// Vector CSRs
pub const CSR_VSTART: u16 = 0x008;
pub const CSR_VXSAT: u16 = 0x009;
pub const CSR_VXRM: u16 = 0x00A;
pub const CSR_VCSR: u16 = 0x00F;
pub const CSR_VL: u16 = 0xC20;
pub const CSR_VTYPE: u16 = 0xC21;
pub const CSR_VLENB: u16 = 0xC22;

// Debug/Trace trigger CSRs (stubs)
pub const CSR_TSELECT: u16 = 0x7A0;
pub const CSR_TDATA1: u16 = 0x7A1;
pub const CSR_TDATA2: u16 = 0x7A2;
pub const CSR_TDATA3: u16 = 0x7A3;
pub const CSR_TCONTROL: u16 = 0x7A5;

// Floating-point CSRs
pub const CSR_FFLAGS: u16 = 0x001;
pub const CSR_FRM: u16 = 0x002;
pub const CSR_FCSR: u16 = 0x003;

// ── MSTATUS bit definitions ────────────────────────────────────

const MSTATUS_SIE: u64 = 1 << 1;
const MSTATUS_MIE: u64 = 1 << 3;
const MSTATUS_SPIE: u64 = 1 << 5;
const MSTATUS_MPIE: u64 = 1 << 7;
const MSTATUS_SPP: u64 = 1 << 8;
pub const MSTATUS_VS: u64 = 3 << 9;
pub const MSTATUS_VS_INIT: u64 = 1 << 9;
pub const MSTATUS_VS_DIRTY: u64 = 3 << 9;
const MSTATUS_MPP: u64 = 3 << 11;
pub const MSTATUS_FS: u64 = 3 << 13;
const MSTATUS_XS: u64 = 3 << 15;
const MSTATUS_MPRV: u64 = 1 << 17;
const MSTATUS_SUM: u64 = 1 << 18;
const MSTATUS_MXR: u64 = 1 << 19;
const MSTATUS_TVM: u64 = 1 << 20;
const MSTATUS_TW: u64 = 1 << 21;
const MSTATUS_TSR: u64 = 1 << 22;
const MSTATUS_UXL: u64 = 3 << 32;
const MSTATUS_SD: u64 = 1 << 63;

/// UXL=2 (64-bit) and SXL=2 (64-bit) for RV64.
const MSTATUS_UXL_64: u64 = 2 << 32;
const MSTATUS_SXL_64: u64 = 2 << 34;

/// Writable mask for mstatus (WARL).
const MSTATUS_WRITE_MASK: u64 = MSTATUS_SIE
    | MSTATUS_MIE
    | MSTATUS_SPIE
    | MSTATUS_MPIE
    | MSTATUS_SPP
    | MSTATUS_MPP
    | MSTATUS_FS
    | MSTATUS_MPRV
    | MSTATUS_SUM
    | MSTATUS_MXR
    | MSTATUS_TVM
    | MSTATUS_TW
    | MSTATUS_TSR;

/// S-mode view mask for sstatus (subset of mstatus visible to S).
const SSTATUS_MASK: u64 = MSTATUS_SIE
    | MSTATUS_SPIE
    | MSTATUS_SPP
    | MSTATUS_VS
    | MSTATUS_FS
    | MSTATUS_XS
    | MSTATUS_SUM
    | MSTATUS_MXR
    | MSTATUS_UXL
    | MSTATUS_SD;

/// S-mode writable bits within sstatus.
const SSTATUS_WRITE_MASK: u64 = MSTATUS_SIE
    | MSTATUS_SPIE
    | MSTATUS_SPP
    | MSTATUS_FS
    | MSTATUS_SUM
    | MSTATUS_MXR;

// ── Interrupt delegation masks ──────────────────────────────────

/// S-mode visible interrupt bits (SSIP, STIP, SEIP).
const SIP_MASK: u64 = (1 << 1) | (1 << 5) | (1 << 9);
/// S-mode writable interrupt bits in `sip` (SSIP only; STIP/SEIP are RO).
const SIP_WRITE_MASK: u64 = 1 << 1;
/// Sscofpmf Local Counter Overflow Interrupt bit (LCOFI = bit 13).
pub const MIP_LCOFIP: u64 = 1 << 13;
const MHPMEVENT_OF: u64 = 1 << 63;
const MHPMEVENT_MINH: u64 = 1 << 62;
const MHPMEVENT_SINH: u64 = 1 << 61;
const MHPMEVENT_UINH: u64 = 1 << 60;
const MHPMEVENT_SEL_MASK: u64 = (1u64 << 56) - 1;

// ── FP CSR masks ────────────────────────────────────────────────

const FFLAGS_MASK: u64 = 0x1F;
const FRM_MASK: u64 = 0x07;

// ── MISA value for RV64IMAFDC ───────────────────────────────────

/// MXL = 2 (64-bit) in bits [63:62].
const MXL_64: u64 = 2 << 62;

fn misa_rv64imafdcsu() -> u64 {
    MXL_64
        | (1 << 0)  // A
        | (1 << 2)  // C
        | (1 << 3)  // D
        | (1 << 5)  // F
        | (1 << 8)  // I
        | (1 << 12) // M
        | (1 << 18) // S
        | (1 << 20) // U
}

// ── MEDELEG writable mask ───────────────────────────────────────

/// Delegable synchronous exceptions (all standard ones except
/// those that only occur in M-mode).
const MEDELEG_MASK: u64 = (1 << 0)   // Insn addr misaligned
    | (1 << 1)   // Insn access fault
    | (1 << 2)   // Illegal insn
    | (1 << 3)   // Breakpoint
    | (1 << 4)   // Load addr misaligned
    | (1 << 5)   // Load access fault
    | (1 << 6)   // Store addr misaligned
    | (1 << 7)   // Store access fault
    | (1 << 8)   // Ecall from U
    | (1 << 12)  // Insn page fault
    | (1 << 13)  // Load page fault
    | (1 << 15); // Store page fault

// ── Illegal-instruction cause ───────────────────────────────────

const CAUSE_ILLEGAL_INSN: u64 = 2;

// ── Privilege level ─────────────────────────────────────────────

/// RISC-V privilege level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum PrivLevel {
    User = 0,
    Supervisor = 1,
    Machine = 3,
}

impl PrivLevel {
    /// Minimum privilege required to access a CSR, derived from
    /// bits [9:8] of the CSR address.
    fn required(addr: u16) -> Self {
        match (addr >> 8) & 0x3 {
            0 => PrivLevel::User,
            1 => PrivLevel::Supervisor,
            // 2 is "Hypervisor" — treat as Machine for now
            _ => PrivLevel::Machine,
        }
    }
}

// ── CSR file ────────────────────────────────────────────────────

/// Full RISC-V CSR register file for M/S/U privilege levels.
/// Number of PMP entries supported.
pub const PMP_COUNT: usize = 16;

pub struct CsrFile {
    // Machine-level
    pub mstatus: u64,
    pub misa: u64,
    pub medeleg: u64,
    pub mideleg: u64,
    pub mie: u64,
    pub mtvec: u64,
    pub mcounteren: u64,
    pub mscratch: u64,
    pub mepc: u64,
    pub mcause: u64,
    pub mtval: u64,
    pub mip: u64,
    pub menvcfg: u64,
    pub mcountinhibit: u64,
    pub mseccfg: u64,
    pub mstateen: [u64; 4],
    pub mhpmevent: [u64; 29],
    pub mhpmcounter: [u64; 29],
    /// Bit `i` is set iff `mhpmevent[i]` selects a tracked event (cycles or
    /// instructions). Avoids a 29-entry scan on every TB exit when unused.
    hpm_active_mask: u32,
    pub miselect: u64,
    pub miprio: [u64; 16],

    // PMP
    pub pmpcfg: [u64; 4],
    pub pmpaddr: [u64; PMP_COUNT],

    // Supervisor-level (non-aliased)
    pub satp: u64,
    pub sscratch: u64,
    pub sepc: u64,
    pub scause: u64,
    pub stval: u64,
    pub stvec: u64,
    pub scounteren: u64,
    pub senvcfg: u64,
    pub sstateen: [u64; 4],
    pub stimecmp: u64,
    pub siselect: u64,
    pub siprio: [u64; 16],

    // Counters
    pub cycle: u64,
    pub instret: u64,

    // Floating-point
    pub fflags: u64,
    pub frm: u64,

    // Vector CSRs (RVV 1.0)
    pub vstart: u64,
    pub vxsat: u64,
    pub vxrm: u64,
    pub vl: u64,
    pub vtype: u64,

    // Machine info (read-only)
    pub hart_id: u64,
    pub mvendorid: u64,
    pub marchid: u64,
    pub max_satp_mode: u64,
}

impl CsrFile {
    pub fn new() -> Self {
        // FS = Initial (01) so FP instructions are legal
        // when F/D extensions are present.
        let mstatus_init: u64 = 1 << 13;
        Self {
            mstatus: mstatus_init,
            misa: misa_rv64imafdcsu(),
            medeleg: 0,
            mideleg: 0,
            mie: 0,
            mtvec: 0,
            mcounteren: 0,
            mscratch: 0,
            mepc: 0,
            mcause: 0,
            mtval: 0,
            mip: 0,
            menvcfg: 0,
            mcountinhibit: 0,
            mseccfg: 0,
            mstateen: [0u64; 4],
            mhpmevent: [0u64; 29],
            mhpmcounter: [0u64; 29],
            hpm_active_mask: 0,
            miselect: 0,
            miprio: [0u64; 16],
            pmpcfg: [0u64; 4],
            pmpaddr: [0u64; PMP_COUNT],
            satp: 0,
            sscratch: 0,
            sepc: 0,
            scause: 0,
            stval: 0,
            stvec: 0,
            scounteren: 0,
            senvcfg: 0,
            sstateen: [0u64; 4],
            stimecmp: u64::MAX,
            siselect: 0,
            siprio: [0u64; 16],
            cycle: 0,
            instret: 0,
            fflags: 0,
            frm: 0,
            vstart: 0,
            vxsat: 0,
            vxrm: 0,
            vl: 0,
            vtype: 1u64 << 63,
            hart_id: 0,
            mvendorid: 0,
            marchid: 0,
            max_satp_mode: 8,
        }
    }

    pub fn set_misa_ext(&mut self, misa: super::ext::MisaExt) {
        self.misa = MXL_64 | u64::from(misa.bits());
    }

    pub fn set_machine_ids(&mut self, mvendorid: u64, marchid: u64) {
        self.mvendorid = mvendorid;
        self.marchid = marchid;
    }

    pub fn set_max_satp_mode(&mut self, max_satp_mode: u64) {
        self.max_satp_mode = max_satp_mode;
    }

    /// Return true when Sstc hardware STIP control is active.
    #[inline]
    pub fn sstc_active(&self, profile: &RiscvCpuProfile) -> bool {
        profile.cfg.ext_sstc && (self.menvcfg & MENVCFG_STCE) != 0
    }

    /// Advance Sscofpmf programmable HPM counters (`mhpmcounter3..31`) on
    /// TB execution, honoring `mcountinhibit`, privilege inhibit bits, and
    /// latching overflow (`OF` + `mip.LCOFIP`) on 64-bit wrap-around.
    pub fn advance_hpm_counters(
        &mut self,
        cycles: u64,
        insns: u64,
        priv_level: PrivLevel,
        ext_sscofpmf: bool,
    ) {
        if !ext_sscofpmf || self.hpm_active_mask == 0 {
            return;
        }
        let mut active = self.hpm_active_mask;
        while active != 0 {
            let i = active.trailing_zeros() as usize;
            active &= active - 1;
            let ctr_bit = 1u64 << (i + 3);
            if (self.mcountinhibit & ctr_bit) != 0 {
                continue;
            }
            let ev = self.mhpmevent[i];
            let sel = ev & MHPMEVENT_SEL_MASK;
            let delta = match sel {
                1 => cycles,
                2 => insns,
                _ => continue,
            };
            if delta == 0 {
                continue;
            }
            let inhibited = match priv_level {
                PrivLevel::Machine => (ev & MHPMEVENT_MINH) != 0,
                PrivLevel::Supervisor => (ev & MHPMEVENT_SINH) != 0,
                PrivLevel::User => (ev & MHPMEVENT_UINH) != 0,
            };
            if inhibited {
                continue;
            }
            let (next, overflow) = self.mhpmcounter[i].overflowing_add(delta);
            self.mhpmcounter[i] = next;
            if overflow {
                let was_of = (ev & MHPMEVENT_OF) != 0;
                self.mhpmevent[i] |= MHPMEVENT_OF;
                if !was_of {
                    self.mip |= MIP_LCOFIP;
                }
            }
        }
    }

    /// Select the highest-priority pending interrupt among `pending` for
    /// either M-mode (`supervisor = false`) or S-mode (`supervisor = true`).
    ///
    /// Returns `Some((iid, reported_iprio))` where `reported_iprio` follows
    /// AIA v1.0 (`1..=255`, with default-priority `0` saturating to `255`
    /// for interrupts whose default priority is below external interrupts).
    pub fn select_highest_priority_irq(
        &self,
        pending: u64,
        supervisor: bool,
        use_aia: bool,
    ) -> Option<(u64, u64)> {
        if pending == 0 {
            return None;
        }
        let order: &[u64] = if supervisor {
            &[9, 1, 5, 13]
        } else {
            &[11, 3, 7, 9, 1, 5, 13]
        };
        let mut best: Option<(u64, u64)> = None;
        for &iid in order {
            if (pending & (1u64 << iid)) == 0 {
                continue;
            }
            if !use_aia {
                return Some((iid, 1));
            }
            let raw = self.aia_major_iprio(supervisor, iid as usize);
            let eff = if raw == 0 { 256 } else { raw };
            match best {
                None => best = Some((iid, eff)),
                Some((_, best_eff)) if eff < best_eff => {
                    best = Some((iid, eff));
                }
                _ => {}
            }
        }
        best.map(|(iid, eff)| (iid, eff.min(255)))
    }

    /// Select the highest-priority deliverable interrupt taking privilege
    /// level, delegation (`mideleg`), `mstatus.{MIE,SIE}`, and AIA priorities
    /// into account. Shared by `handle_interrupt` and `pending_interrupt`.
    pub fn select_deliverable_irq(
        &self,
        pending: u64,
        priv_level: PrivLevel,
        ext_smaia: bool,
        ext_ssaia: bool,
    ) -> Option<u64> {
        let m_pending = pending & !self.mideleg;
        let m_can_take = priv_level < PrivLevel::Machine
            || (priv_level == PrivLevel::Machine
                && (self.mstatus & MSTATUS_MIE) != 0);
        if m_can_take {
            if let Some((iid, _)) =
                self.select_highest_priority_irq(m_pending, false, ext_smaia)
            {
                return Some(iid);
            }
        }

        let s_pending = pending & self.mideleg;
        let s_can_take = priv_level < PrivLevel::Supervisor
            || (priv_level == PrivLevel::Supervisor
                && (self.mstatus & MSTATUS_SIE) != 0);
        if s_can_take {
            if let Some((iid, _)) =
                self.select_highest_priority_irq(s_pending, true, ext_ssaia)
            {
                return Some(iid);
            }
        }
        None
    }

    /// Compute highest-priority pending enabled interrupt for MTOPI/STOPI.
    fn compute_topi(&self, supervisor: bool) -> u64 {
        let pending = if supervisor {
            self.mip & self.mie & self.mideleg
        } else {
            self.mip & self.mie & !self.mideleg
        };
        match self.select_highest_priority_irq(pending, supervisor, true) {
            Some((iid, iprio)) => (iid << 16) | (iprio & 0xff),
            None => 0,
        }
    }

    fn aia_major_iprio(&self, supervisor: bool, iid: usize) -> u64 {
        if (!supervisor && iid == 11) || (supervisor && iid == 9) {
            return 0;
        }
        let reg_idx = (iid / 8) * 2;
        let byte_idx = iid % 8;
        let arr = if supervisor {
            &self.siprio
        } else {
            &self.miprio
        };
        (arr.get(reg_idx).copied().unwrap_or(0) >> (byte_idx * 8)) & 0xff
    }

    fn read_aia_ireg(
        &self,
        supervisor: bool,
        iselect: u64,
    ) -> Result<u64, u64> {
        if (0x30..=0x3f).contains(&iselect) {
            if iselect & 1 != 0 {
                return Err(CAUSE_ILLEGAL_INSN);
            }
            let idx = (iselect - 0x30) as usize;
            let arr = if supervisor {
                &self.siprio
            } else {
                &self.miprio
            };
            return Ok(arr[idx]);
        }
        Err(CAUSE_ILLEGAL_INSN)
    }

    fn write_aia_ireg(
        &mut self,
        supervisor: bool,
        iselect: u64,
        val: u64,
    ) -> Result<(), u64> {
        if (0x30..=0x3f).contains(&iselect) {
            if iselect & 1 != 0 {
                return Err(CAUSE_ILLEGAL_INSN);
            }
            let idx = (iselect - 0x30) as usize;
            let mut masked = val;
            if idx == 2 {
                let ro_byte = if supervisor { 1 } else { 3 };
                masked &= !(0xffu64 << (ro_byte * 8));
            }
            let arr = if supervisor {
                &mut self.siprio
            } else {
                &mut self.miprio
            };
            arr[idx] = masked;
            return Ok(());
        }
        Err(CAUSE_ILLEGAL_INSN)
    }

    /// Generate a 16-bit entropy word for Zkr `seed` CSR from the host OS
    /// CSPRNG (`OPST = ES16` on success, `OPST = DEAD` on OS failure).
    pub fn read_seed_entropy() -> u64 {
        let mut buf = [0u8; 2];
        match getrandom::fill(&mut buf) {
            Ok(()) => (0b10u64 << 30) | u64::from(u16::from_le_bytes(buf)),
            Err(_) => 0b11u64 << 30,
        }
    }

    pub fn read_for_profile(
        &self,
        addr: u16,
        priv_level: PrivLevel,
        profile: &RiscvCpuProfile,
    ) -> Result<u64, u64> {
        if let Some(res) = self.read_ext_csr(addr, priv_level, profile) {
            return res;
        }
        match self.read(addr, priv_level) {
            Ok(value) => Ok(value),
            Err(err) => {
                vendor::thead::read(addr, priv_level, profile).map_err(|_| err)
            }
        }
    }

    pub fn write_for_profile(
        &mut self,
        addr: u16,
        val: u64,
        priv_level: PrivLevel,
        profile: &RiscvCpuProfile,
    ) -> Result<(), u64> {
        if let Some(res) = self.write_ext_csr(addr, val, priv_level, profile) {
            return res;
        }
        match self.write(addr, val, priv_level) {
            Ok(()) => Ok(()),
            Err(err) => {
                vendor::thead::write(addr, priv_level, profile).map_err(|_| err)
            }
        }
    }

    fn read_ext_csr(
        &self,
        addr: u16,
        priv_level: PrivLevel,
        profile: &RiscvCpuProfile,
    ) -> Option<Result<u64, u64>> {
        let cfg = &profile.cfg;
        match addr {
            CSR_SEED => {
                if !cfg.ext_zkr {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let allowed = match priv_level {
                    PrivLevel::Machine => true,
                    PrivLevel::Supervisor => {
                        (self.mseccfg & MSECCFG_SSEED) != 0
                    }
                    PrivLevel::User => (self.mseccfg & MSECCFG_USEED) != 0,
                };
                if !allowed {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(Self::read_seed_entropy()))
            }
            CSR_MSECCFG => {
                if priv_level < PrivLevel::Machine
                    || (!cfg.ext_smepmp && !cfg.ext_zkr)
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(self.mseccfg))
            }
            CSR_SENVCFG => {
                if priv_level < PrivLevel::Supervisor {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if cfg.ext_smstateen
                    && priv_level == PrivLevel::Supervisor
                    && (self.mstateen[0] & MSTATEEN_ENVCFG) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(self.senvcfg))
            }
            CSR_STIMECMP => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_sstc {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if priv_level == PrivLevel::Supervisor
                    && ((self.menvcfg & MENVCFG_STCE) == 0
                        || (self.mcounteren & (1 << 1)) == 0)
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(self.stimecmp))
            }
            CSR_SIE => {
                if priv_level < PrivLevel::Supervisor {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let sip_mask =
                    SIP_MASK | if cfg.ext_sscofpmf { MIP_LCOFIP } else { 0 };
                Some(Ok(self.mie & self.mideleg & sip_mask))
            }
            CSR_SIP => {
                if priv_level < PrivLevel::Supervisor {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let sip_mask =
                    SIP_MASK | if cfg.ext_sscofpmf { MIP_LCOFIP } else { 0 };
                Some(Ok(self.mip & self.mideleg & sip_mask))
            }
            CSR_MSTATEEN0..=CSR_MSTATEEN3 => {
                if priv_level < PrivLevel::Machine || !cfg.ext_smstateen {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let idx = (addr - CSR_MSTATEEN0) as usize;
                Some(Ok(self.mstateen[idx]))
            }
            CSR_SSTATEEN0..=CSR_SSTATEEN3 => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_smstateen {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let idx = (addr - CSR_SSTATEEN0) as usize;
                if priv_level == PrivLevel::Supervisor
                    && (self.mstateen[idx] & MSTATEEN_SE0) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(self.sstateen[idx] & self.mstateen[idx]))
            }
            CSR_SCOUNTOVF => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_sscofpmf {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let mut ovf = 0u64;
                for (i, &ev) in self.mhpmevent.iter().enumerate() {
                    if (ev & (1u64 << 63)) != 0 {
                        ovf |= 1u64 << (i + 3);
                    }
                }
                if priv_level == PrivLevel::Supervisor {
                    ovf &= self.mcounteren;
                }
                Some(Ok(ovf))
            }
            CSR_HPMCOUNTER3..=CSR_HPMCOUNTER31 => {
                let bit = 1u64 << ((addr - CSR_CYCLE) as u32);
                if priv_level == PrivLevel::Supervisor
                    && (self.mcounteren & bit) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if priv_level == PrivLevel::User
                    && ((self.mcounteren & bit) == 0
                        || (self.scounteren & bit) == 0)
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let idx = (addr - CSR_HPMCOUNTER3) as usize;
                Some(Ok(self.mhpmcounter[idx]))
            }
            CSR_MISELECT => {
                if priv_level < PrivLevel::Machine || !cfg.ext_smaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(self.miselect))
            }
            CSR_MIREG => {
                if priv_level < PrivLevel::Machine || !cfg.ext_smaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(self.read_aia_ireg(false, self.miselect))
            }
            CSR_MTOPEI => {
                if priv_level < PrivLevel::Machine || !cfg.ext_smaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(0))
            }
            CSR_MTOPI => {
                if priv_level < PrivLevel::Machine || !cfg.ext_smaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(self.compute_topi(false)))
            }
            CSR_SISELECT => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_ssaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if cfg.ext_smstateen
                    && priv_level == PrivLevel::Supervisor
                    && (self.mstateen[0] & MSTATEEN_CSRIND) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(self.siselect))
            }
            CSR_SIREG => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_ssaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if cfg.ext_smstateen && priv_level == PrivLevel::Supervisor {
                    let is_iprio = (0x30..=0x3f).contains(&self.siselect);
                    let need = MSTATEEN_CSRIND
                        | if is_iprio { MSTATEEN_AIA } else { 0 };
                    if (self.mstateen[0] & need) != need {
                        return Some(Err(CAUSE_ILLEGAL_INSN));
                    }
                }
                Some(self.read_aia_ireg(true, self.siselect))
            }
            CSR_STOPEI => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_ssaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if cfg.ext_smstateen
                    && priv_level == PrivLevel::Supervisor
                    && (self.mstateen[0] & MSTATEEN_IMSIC) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(0))
            }
            CSR_STOPI => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_ssaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if cfg.ext_smstateen
                    && priv_level == PrivLevel::Supervisor
                    && (self.mstateen[0] & MSTATEEN_AIA) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(self.compute_topi(true)))
            }
            CSR_VSTART | CSR_VXSAT | CSR_VXRM | CSR_VCSR | CSR_VL
            | CSR_VTYPE | CSR_VLENB => {
                if !cfg.has_vector() || (self.mstatus & MSTATUS_VS) == 0 {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let val = match addr {
                    CSR_VSTART => self.vstart,
                    CSR_VXSAT => self.vxsat & 1,
                    CSR_VXRM => self.vxrm & 3,
                    CSR_VCSR => ((self.vxrm & 3) << 1) | (self.vxsat & 1),
                    CSR_VL => self.vl,
                    CSR_VTYPE => self.vtype,
                    CSR_VLENB => (cfg.effective_vlen() / 8) as u64,
                    _ => unreachable!(),
                };
                Some(Ok(val))
            }
            _ => None,
        }
    }

    fn write_ext_csr(
        &mut self,
        addr: u16,
        val: u64,
        priv_level: PrivLevel,
        profile: &RiscvCpuProfile,
    ) -> Option<Result<(), u64>> {
        let cfg = &profile.cfg;
        match addr {
            CSR_SEED => {
                // Writing seed is legal (and required by Zkr) when allowed;
                // written bits are ignored.
                if !cfg.ext_zkr {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let allowed = match priv_level {
                    PrivLevel::Machine => true,
                    PrivLevel::Supervisor => {
                        (self.mseccfg & MSECCFG_SSEED) != 0
                    }
                    PrivLevel::User => (self.mseccfg & MSECCFG_USEED) != 0,
                };
                if !allowed {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(()))
            }
            CSR_MENVCFG => {
                if priv_level < PrivLevel::Machine {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let mut mask = MENVCFG_FIOM;
                if cfg.ext_zicbom {
                    mask |= MENVCFG_CBIE_MASK | MENVCFG_CBCFE;
                }
                if cfg.ext_zicboz {
                    mask |= MENVCFG_CBZE;
                }
                if cfg.ext_svadu {
                    mask |= MENVCFG_ADUE;
                }
                if cfg.ext_svpbmt {
                    mask |= MENVCFG_PBMTE;
                }
                if cfg.ext_sstc {
                    mask |= MENVCFG_STCE;
                }
                let mut next = val & mask;
                // CBIE = 0b10 is reserved -> map to 0b00.
                if ((next & MENVCFG_CBIE_MASK) >> MENVCFG_CBIE_SHIFT) == 0b10 {
                    next &= !MENVCFG_CBIE_MASK;
                }
                self.menvcfg = next;
                Some(Ok(()))
            }
            CSR_MSECCFG => {
                if priv_level < PrivLevel::Machine
                    || (!cfg.ext_smepmp && !cfg.ext_zkr)
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let mut next = self.mseccfg;
                if cfg.ext_smepmp {
                    // MML and MMWP are sticky (cannot be cleared once set).
                    next |= val & (MSECCFG_MML | MSECCFG_MMWP);
                    // RLB cannot be set from 0 -> 1 if any PMP entry has L=1.
                    let any_locked = (0..PMP_COUNT)
                        .any(|i| self.pmpcfg_byte(i) & PMPCFG_L != 0);
                    if (val & MSECCFG_RLB) != 0 {
                        if (self.mseccfg & MSECCFG_RLB) != 0 || !any_locked {
                            next |= MSECCFG_RLB;
                        }
                    } else {
                        next &= !MSECCFG_RLB;
                    }
                }
                if cfg.ext_zkr {
                    let seed_mask = MSECCFG_USEED | MSECCFG_SSEED;
                    next = (next & !seed_mask) | (val & seed_mask);
                }
                self.mseccfg = next;
                Some(Ok(()))
            }
            CSR_SENVCFG => {
                if priv_level < PrivLevel::Supervisor {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if cfg.ext_smstateen
                    && priv_level == PrivLevel::Supervisor
                    && (self.mstateen[0] & MSTATEEN_ENVCFG) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let mask = MENVCFG_FIOM
                    | MENVCFG_CBIE_MASK
                    | MENVCFG_CBCFE
                    | MENVCFG_CBZE;
                let mut next = val & mask;
                // CBIE = 0b10 is reserved -> map to 0b00.
                if ((next & MENVCFG_CBIE_MASK) >> MENVCFG_CBIE_SHIFT) == 0b10 {
                    next &= !MENVCFG_CBIE_MASK;
                }
                self.senvcfg = next;
                Some(Ok(()))
            }
            CSR_STIMECMP => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_sstc {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if priv_level == PrivLevel::Supervisor
                    && ((self.menvcfg & MENVCFG_STCE) == 0
                        || (self.mcounteren & (1 << 1)) == 0)
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                self.stimecmp = val;
                Some(Ok(()))
            }
            CSR_MSTATEEN0..=CSR_MSTATEEN3 => {
                if priv_level < PrivLevel::Machine || !cfg.ext_smstateen {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let idx = (addr - CSR_MSTATEEN0) as usize;
                let mask = if idx == 0 {
                    let mut m = MSTATEEN_SE0 | MSTATEEN_ENVCFG;
                    if cfg.ext_ssaia {
                        m |= MSTATEEN_CSRIND | MSTATEEN_AIA | MSTATEEN_IMSIC;
                    }
                    m
                } else {
                    MSTATEEN_SE0
                };
                self.mstateen[idx] = val & mask;
                Some(Ok(()))
            }
            CSR_SSTATEEN0..=CSR_SSTATEEN3 => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_smstateen {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let idx = (addr - CSR_SSTATEEN0) as usize;
                if priv_level == PrivLevel::Supervisor
                    && (self.mstateen[idx] & MSTATEEN_SE0) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                self.sstateen[idx] = 0;
                Some(Ok(()))
            }
            CSR_MIDELEG => {
                if priv_level < PrivLevel::Machine {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let mask =
                    SIP_MASK | if cfg.ext_sscofpmf { MIP_LCOFIP } else { 0 };
                self.mideleg = val & mask;
                Some(Ok(()))
            }
            CSR_SIE => {
                if priv_level < PrivLevel::Supervisor {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let sip_mask =
                    SIP_MASK | if cfg.ext_sscofpmf { MIP_LCOFIP } else { 0 };
                let mask = self.mideleg & sip_mask;
                self.mie = (self.mie & !mask) | (val & mask);
                Some(Ok(()))
            }
            CSR_MIP => {
                if priv_level < PrivLevel::Machine {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                // When Sstc is active (menvcfg.STCE = 1), STIP (bit 5) is RO.
                let mut mask =
                    SIP_MASK | if cfg.ext_sscofpmf { MIP_LCOFIP } else { 0 };
                if self.sstc_active(profile) {
                    mask &= !(1u64 << 5);
                }
                self.mip = (self.mip & !mask) | (val & mask);
                Some(Ok(()))
            }
            CSR_SIP => {
                if priv_level < PrivLevel::Supervisor {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let sip_write = SIP_WRITE_MASK
                    | if cfg.ext_sscofpmf { MIP_LCOFIP } else { 0 };
                let mask = self.mideleg & sip_write;
                self.mip = (self.mip & !mask) | (val & mask);
                Some(Ok(()))
            }
            CSR_MISELECT => {
                if priv_level < PrivLevel::Machine || !cfg.ext_smaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                self.miselect = val;
                Some(Ok(()))
            }
            CSR_MIREG => {
                if priv_level < PrivLevel::Machine || !cfg.ext_smaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(self.write_aia_ireg(false, self.miselect, val))
            }
            CSR_MTOPEI => {
                if priv_level < PrivLevel::Machine || !cfg.ext_smaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(()))
            }
            CSR_SISELECT => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_ssaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if cfg.ext_smstateen
                    && priv_level == PrivLevel::Supervisor
                    && (self.mstateen[0] & MSTATEEN_CSRIND) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                self.siselect = val;
                Some(Ok(()))
            }
            CSR_SIREG => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_ssaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if cfg.ext_smstateen && priv_level == PrivLevel::Supervisor {
                    let is_iprio = (0x30..=0x3f).contains(&self.siselect);
                    let need = MSTATEEN_CSRIND
                        | if is_iprio { MSTATEEN_AIA } else { 0 };
                    if (self.mstateen[0] & need) != need {
                        return Some(Err(CAUSE_ILLEGAL_INSN));
                    }
                }
                Some(self.write_aia_ireg(true, self.siselect, val))
            }
            CSR_STOPEI => {
                if priv_level < PrivLevel::Supervisor || !cfg.ext_ssaia {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                if cfg.ext_smstateen
                    && priv_level == PrivLevel::Supervisor
                    && (self.mstateen[0] & MSTATEEN_IMSIC) == 0
                {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                Some(Ok(()))
            }
            CSR_MSTATUS => {
                if priv_level < PrivLevel::Machine {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let mut mask = MSTATUS_WRITE_MASK;
                if cfg.has_vector() {
                    mask |= MSTATUS_VS;
                }
                self.mstatus = (self.mstatus & !mask) | (val & mask);
                Some(Ok(()))
            }
            CSR_SSTATUS => {
                if priv_level < PrivLevel::Supervisor {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                let mut mask = SSTATUS_WRITE_MASK;
                if cfg.has_vector() {
                    mask |= MSTATUS_VS;
                }
                self.mstatus = (self.mstatus & !mask) | (val & mask);
                Some(Ok(()))
            }
            CSR_VSTART | CSR_VXSAT | CSR_VXRM | CSR_VCSR => {
                if !cfg.has_vector() || (self.mstatus & MSTATUS_VS) == 0 {
                    return Some(Err(CAUSE_ILLEGAL_INSN));
                }
                match addr {
                    CSR_VSTART => {
                        let mask = (cfg.effective_vlen() as u64) - 1;
                        self.vstart = val & mask;
                    }
                    CSR_VXSAT => self.vxsat = val & 1,
                    CSR_VXRM => self.vxrm = val & 3,
                    CSR_VCSR => {
                        self.vxsat = val & 1;
                        self.vxrm = (val >> 1) & 3;
                    }
                    _ => unreachable!(),
                }
                self.mstatus |= MSTATUS_VS_DIRTY;
                Some(Ok(()))
            }
            CSR_VL | CSR_VTYPE | CSR_VLENB => Some(Err(CAUSE_ILLEGAL_INSN)),
            CSR_SCOUNTOVF | CSR_MTOPI | CSR_STOPI => {
                Some(Err(CAUSE_ILLEGAL_INSN))
            }
            _ => None,
        }
    }

    /// Read a CSR with privilege check.
    ///
    /// Returns `Err(CAUSE_ILLEGAL_INSN)` if the current privilege
    /// level is insufficient.
    pub fn read(&self, addr: u16, priv_level: PrivLevel) -> Result<u64, u64> {
        if priv_level < PrivLevel::required(addr) {
            return Err(CAUSE_ILLEGAL_INSN);
        }
        match addr {
            // -- M-level --
            CSR_MSTATUS => Ok(self.mstatus
                | self.sd_bit()
                | MSTATUS_UXL_64
                | MSTATUS_SXL_64),
            CSR_MISA => Ok(self.misa),
            CSR_MEDELEG => Ok(self.medeleg),
            CSR_MIDELEG => Ok(self.mideleg),
            CSR_MIE => Ok(self.mie),
            CSR_MTVEC => Ok(self.mtvec),
            CSR_MCOUNTEREN => Ok(self.mcounteren),
            CSR_MSCRATCH => Ok(self.mscratch),
            CSR_MEPC => Ok(self.mepc),
            CSR_MCAUSE => Ok(self.mcause),
            CSR_MTVAL => Ok(self.mtval),
            CSR_MIP => Ok(self.mip),
            CSR_MENVCFG => Ok(self.menvcfg),
            CSR_MCOUNTINHIBIT => Ok(self.mcountinhibit),

            // PMP config (RV64: pmpcfg0 and pmpcfg2 only)
            addr if addr == CSR_PMPCFG0 || addr == CSR_PMPCFG2 => {
                let idx = ((addr - CSR_PMPCFG0) / 2) as usize;
                Ok(self.pmpcfg[idx])
            }
            // pmpcfg1/pmpcfg3 don't exist in RV64.
            addr if addr == CSR_PMPCFG0 + 1 || addr == CSR_PMPCFG0 + 3 => Ok(0),
            // PMP address registers
            addr if addr >= CSR_PMPADDR0
                && addr < CSR_PMPADDR0 + PMP_COUNT as u16 =>
            {
                let idx = (addr - CSR_PMPADDR0) as usize;
                Ok(self.pmpaddr[idx])
            }

            // -- S-level (aliased) --
            CSR_SSTATUS => {
                Ok((self.mstatus | self.sd_bit() | MSTATUS_UXL_64)
                    & SSTATUS_MASK)
            }
            CSR_SIE => Ok(self.mie & self.mideleg & SIP_MASK),
            CSR_STVEC => Ok(self.stvec),
            CSR_SCOUNTEREN => Ok(self.scounteren),
            CSR_SSCRATCH => Ok(self.sscratch),
            CSR_SEPC => Ok(self.sepc),
            CSR_SCAUSE => Ok(self.scause),
            CSR_STVAL => Ok(self.stval),
            CSR_SIP => Ok(self.mip & self.mideleg & SIP_MASK),
            CSR_SATP => {
                // TVM: trap satp access in S-mode.
                if priv_level == PrivLevel::Supervisor
                    && self.mstatus & MSTATUS_TVM != 0
                {
                    return Err(CAUSE_ILLEGAL_INSN);
                }
                Ok(self.satp)
            }

            // -- Machine info (read-only) --
            CSR_MHARTID => Ok(self.hart_id),
            CSR_MVENDORID => Ok(self.mvendorid),
            CSR_MARCHID => Ok(self.marchid),
            CSR_MIMPID => Ok(0),

            // -- Counters --
            CSR_CYCLE | CSR_TIME => Ok(self.cycle),
            CSR_INSTRET => Ok(self.instret),
            CSR_MCYCLE => Ok(self.cycle),
            CSR_MINSTRET => Ok(self.instret),

            // -- Debug/Trace trigger stubs --
            CSR_TSELECT | CSR_TDATA1 | CSR_TDATA2 | CSR_TDATA3
            | CSR_TCONTROL => Ok(0),

            // -- FP --
            CSR_FFLAGS => Ok(self.fflags & FFLAGS_MASK),
            CSR_FRM => Ok(self.frm & FRM_MASK),
            CSR_FCSR => {
                Ok((self.fflags & FFLAGS_MASK) | ((self.frm & FRM_MASK) << 5))
            }

            // Machine HPM counters (0xB03-0xB1F) and
            // event selectors (0x323-0x33F).
            CSR_MHPMCOUNTER3..=CSR_MHPMCOUNTER31 => {
                Ok(self.mhpmcounter[(addr - CSR_MHPMCOUNTER3) as usize])
            }
            CSR_MHPMEVENT3..=CSR_MHPMEVENT31 => {
                Ok(self.mhpmevent[(addr - CSR_MHPMEVENT3) as usize])
            }

            // Vector CSRs (read-only, return 0 when V is not
            // implemented).
            CSR_VLENB => Ok(0),

            _ => Err(CAUSE_ILLEGAL_INSN),
        }
    }

    /// Write a CSR with privilege check and WARL masking.
    ///
    /// Returns `Err(CAUSE_ILLEGAL_INSN)` if the current privilege
    /// level is insufficient or the CSR is read-only.
    pub fn write(
        &mut self,
        addr: u16,
        val: u64,
        priv_level: PrivLevel,
    ) -> Result<(), u64> {
        if priv_level < PrivLevel::required(addr) {
            return Err(CAUSE_ILLEGAL_INSN);
        }
        // Bits [11:10] == 0b11 means read-only.
        if (addr >> 10) & 0x3 == 0x3 {
            return Err(CAUSE_ILLEGAL_INSN);
        }
        match addr {
            // -- M-level --
            CSR_MSTATUS => {
                self.mstatus = (self.mstatus & !MSTATUS_WRITE_MASK)
                    | (val & MSTATUS_WRITE_MASK);
                Ok(())
            }
            CSR_MISA => Ok(()), // read-only in this impl
            CSR_MEDELEG => {
                self.medeleg = val & MEDELEG_MASK;
                Ok(())
            }
            CSR_MIDELEG => {
                self.mideleg = val & SIP_MASK;
                Ok(())
            }
            CSR_MIE => {
                self.mie = val;
                Ok(())
            }
            CSR_MTVEC => {
                self.mtvec = val;
                Ok(())
            }
            CSR_MCOUNTEREN => {
                self.mcounteren = val & 0xFFFF_FFFF;
                Ok(())
            }
            CSR_MSCRATCH => {
                self.mscratch = val;
                Ok(())
            }
            CSR_MEPC => {
                self.mepc = val & !1u64;
                Ok(())
            }
            CSR_MCAUSE => {
                self.mcause = val;
                Ok(())
            }
            CSR_MTVAL => {
                self.mtval = val;
                Ok(())
            }
            CSR_MIP => {
                self.mip = (self.mip & !SIP_MASK) | (val & SIP_MASK);
                Ok(())
            }
            CSR_MENVCFG => {
                self.menvcfg = val;
                Ok(())
            }
            CSR_MCOUNTINHIBIT => {
                self.mcountinhibit = val & 0xFFFF_FFFD;
                Ok(())
            }
            // PMP config (RV64: pmpcfg0 and pmpcfg2)
            addr if addr == CSR_PMPCFG0 || addr == CSR_PMPCFG2 => {
                let idx = ((addr - CSR_PMPCFG0) / 2) as usize;
                self.write_pmpcfg(idx, val);
                Ok(())
            }
            // pmpcfg1/pmpcfg3: ignored in RV64.
            addr if addr == CSR_PMPCFG0 + 1 || addr == CSR_PMPCFG0 + 3 => {
                Ok(())
            }
            // PMP address registers
            addr if addr >= CSR_PMPADDR0
                && addr < CSR_PMPADDR0 + PMP_COUNT as u16 =>
            {
                let idx = (addr - CSR_PMPADDR0) as usize;
                if !self.pmpaddr_locked(idx) {
                    self.pmpaddr[idx] = val;
                }
                Ok(())
            }

            // -- S-level (aliased) --
            CSR_SSTATUS => {
                self.mstatus = (self.mstatus & !SSTATUS_WRITE_MASK)
                    | (val & SSTATUS_WRITE_MASK);
                Ok(())
            }
            CSR_SIE => {
                let mask = self.mideleg & SIP_MASK;
                self.mie = (self.mie & !mask) | (val & mask);
                Ok(())
            }
            CSR_STVEC => {
                self.stvec = val;
                Ok(())
            }
            CSR_SCOUNTEREN => {
                self.scounteren = val & 0xFFFF_FFFF;
                Ok(())
            }
            CSR_SSCRATCH => {
                self.sscratch = val;
                Ok(())
            }
            CSR_SEPC => {
                self.sepc = val & !1u64;
                Ok(())
            }
            CSR_SCAUSE => {
                self.scause = val;
                Ok(())
            }
            CSR_STVAL => {
                self.stval = val;
                Ok(())
            }
            CSR_SIP => {
                let mask = self.mideleg & SIP_MASK;
                self.mip = (self.mip & !mask) | (val & mask);
                Ok(())
            }
            CSR_SATP => {
                if priv_level == PrivLevel::Supervisor
                    && self.mstatus & MSTATUS_TVM != 0
                {
                    return Err(CAUSE_ILLEGAL_INSN);
                }
                let mode = (val >> 60) & 0xF;
                if mode == 0 || (mode >= 8 && mode <= self.max_satp_mode) {
                    self.satp = val;
                }
                Ok(())
            }

            // -- FP --
            CSR_FFLAGS => {
                self.fflags = val & FFLAGS_MASK;
                Ok(())
            }
            CSR_FRM => {
                self.frm = val & FRM_MASK;
                Ok(())
            }
            CSR_FCSR => {
                self.fflags = val & FFLAGS_MASK;
                self.frm = (val >> 5) & FRM_MASK;
                Ok(())
            }

            // Machine counters (writable)
            CSR_MCYCLE => {
                self.cycle = val;
                Ok(())
            }
            CSR_MINSTRET => {
                self.instret = val;
                Ok(())
            }

            // Debug/Trace trigger stubs (write-ignore)
            CSR_TSELECT | CSR_TDATA1 | CSR_TDATA2 | CSR_TDATA3
            | CSR_TCONTROL => Ok(()),

            // Machine HPM counters and event selectors.
            CSR_MHPMCOUNTER3..=CSR_MHPMCOUNTER31 => {
                self.mhpmcounter[(addr - CSR_MHPMCOUNTER3) as usize] = val;
                Ok(())
            }
            CSR_MHPMEVENT3..=CSR_MHPMEVENT31 => {
                let idx = (addr - CSR_MHPMEVENT3) as usize;
                self.mhpmevent[idx] = val;
                let sel = val & MHPMEVENT_SEL_MASK;
                if matches!(sel, 1 | 2) {
                    self.hpm_active_mask |= 1u32 << idx;
                } else {
                    self.hpm_active_mask &= !(1u32 << idx);
                }
                Ok(())
            }

            _ => Err(CAUSE_ILLEGAL_INSN),
        }
    }

    /// Compute the SD bit from FS/XS dirty state.
    fn sd_bit(&self) -> u64 {
        let fs = self.mstatus & MSTATUS_FS;
        let vs = self.mstatus & MSTATUS_VS;
        let xs = self.mstatus & MSTATUS_XS;
        if fs == MSTATUS_FS || vs == MSTATUS_VS || xs == MSTATUS_XS {
            MSTATUS_SD
        } else {
            0
        }
    }
}

impl CsrFile {
    fn pmpcfg_byte(&self, entry: usize) -> u64 {
        let csr = entry / 8;
        let shift = (entry % 8) * 8;
        (self.pmpcfg[csr] >> shift) & 0xff
    }

    fn write_pmpcfg(&mut self, csr: usize, val: u64) {
        let rlb = (self.mseccfg & MSECCFG_RLB) != 0;
        let mml = (self.mseccfg & MSECCFG_MML) != 0;
        let mut next = self.pmpcfg[csr];
        for byte in 0..8 {
            let entry = csr * 8 + byte;
            let shift = byte * 8;
            let mask = 0xffu64 << shift;
            if !rlb && (self.pmpcfg_byte(entry) & PMPCFG_L != 0) {
                continue;
            }
            let new_byte = (val >> shift) & 0xff;
            // Under Smepmp MML=1 without RLB, adding a new rule that grants
            // M-mode execute permission is ignored:
            //   (L,R,W,X) in {1001, 1010, 1011, 1101}.
            if mml && !rlb && (new_byte & PMPCFG_L) != 0 {
                let rwx = new_byte & 0x7;
                // rwx bit0=R, bit1=W, bit2=X.
                let grants_m_exec = matches!(
                    rwx,
                    0b100 /* R=0,W=0,X=1 */
                        | 0b010 /* R=0,W=1,X=0 */
                        | 0b110 /* R=0,W=1,X=1 */
                        | 0b101 /* R=1,W=0,X=1 */
                );
                if grants_m_exec {
                    continue;
                }
            }
            next = (next & !mask) | (val & mask);
        }
        self.pmpcfg[csr] = next;
    }

    fn pmpaddr_locked(&self, entry: usize) -> bool {
        if (self.mseccfg & MSECCFG_RLB) != 0 {
            return false;
        }
        if self.pmpcfg_byte(entry) & PMPCFG_L != 0 {
            return true;
        }

        if entry + 1 >= PMP_COUNT {
            return false;
        }

        let next_cfg = self.pmpcfg_byte(entry + 1);
        next_cfg & PMPCFG_L != 0 && next_cfg & PMPCFG_A_MASK == PMPCFG_A_TOR
    }
}

impl Default for CsrFile {
    fn default() -> Self {
        Self::new()
    }
}
