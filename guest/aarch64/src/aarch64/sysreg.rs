//! ARMv8-A system register encodings `(op0, op1, crn, crm, op2)`.

/// Pack `(op0, op1, crn, crm, op2)` into the 16-bit A64 MSR/MRS encoding key.
#[must_use]
pub const fn sysreg_id(
    op0: u32,
    op1: u32,
    crn: u32,
    crm: u32,
    op2: u32,
) -> u32 {
    ((op0 & 0x3) << 14)
        | ((op1 & 0x7) << 11)
        | ((crn & 0xF) << 7)
        | ((crm & 0xF) << 3)
        | (op2 & 0x7)
}

/// Extract `(op0, op1, crn, crm, op2)` key directly from an A64 MRS/MSR word.
#[must_use]
pub const fn sysreg_id_from_insn(insn: u32) -> u32 {
    let op0 = 2 | ((insn >> 19) & 1);
    let op1 = (insn >> 16) & 0x7;
    let crn = (insn >> 12) & 0xF;
    let crm = (insn >> 8) & 0xF;
    let op2 = (insn >> 5) & 0x7;
    sysreg_id(op0, op1, crn, crm, op2)
}

// Identification registers.
pub const SYS_MIDR_EL1: u32 = sysreg_id(3, 0, 0, 0, 0);
pub const SYS_MPIDR_EL1: u32 = sysreg_id(3, 0, 0, 0, 5);
pub const SYS_REVIDR_EL1: u32 = sysreg_id(3, 0, 0, 0, 6);
pub const SYS_ID_AA64PFR0_EL1: u32 = sysreg_id(3, 0, 0, 4, 0);
pub const SYS_ID_AA64PFR1_EL1: u32 = sysreg_id(3, 0, 0, 4, 1);
pub const SYS_ID_AA64DFR0_EL1: u32 = sysreg_id(3, 0, 0, 5, 0);
pub const SYS_ID_AA64ISAR0_EL1: u32 = sysreg_id(3, 0, 0, 6, 0);
pub const SYS_ID_AA64ISAR1_EL1: u32 = sysreg_id(3, 0, 0, 6, 1);
pub const SYS_ID_AA64MMFR0_EL1: u32 = sysreg_id(3, 0, 0, 7, 0);
pub const SYS_ID_AA64MMFR1_EL1: u32 = sysreg_id(3, 0, 0, 7, 1);
pub const SYS_ID_AA64MMFR2_EL1: u32 = sysreg_id(3, 0, 0, 7, 2);
pub const SYS_CTR_EL0: u32 = sysreg_id(3, 3, 0, 0, 1);
pub const SYS_DCZID_EL0: u32 = sysreg_id(3, 3, 0, 0, 7);
pub const SYS_CLIDR_EL1: u32 = sysreg_id(3, 1, 0, 0, 1);
pub const SYS_CCSIDR_EL1: u32 = sysreg_id(3, 1, 0, 0, 0);
pub const SYS_CSSELR_EL1: u32 = sysreg_id(3, 2, 0, 0, 0);

// Control, MMU, and Exception registers.
pub const SYS_SCTLR_EL1: u32 = sysreg_id(3, 0, 1, 0, 0);
pub const SYS_ACTLR_EL1: u32 = sysreg_id(3, 0, 1, 0, 1);
pub const SYS_CPACR_EL1: u32 = sysreg_id(3, 0, 1, 0, 2);
pub const SYS_TTBR0_EL1: u32 = sysreg_id(3, 0, 2, 0, 0);
pub const SYS_TTBR1_EL1: u32 = sysreg_id(3, 0, 2, 0, 1);
pub const SYS_TCR_EL1: u32 = sysreg_id(3, 0, 2, 0, 2);
pub const SYS_ESR_EL1: u32 = sysreg_id(3, 0, 5, 2, 0);
pub const SYS_FAR_EL1: u32 = sysreg_id(3, 0, 6, 0, 0);
pub const SYS_PAR_EL1: u32 = sysreg_id(3, 0, 7, 4, 0);
pub const SYS_MAIR_EL1: u32 = sysreg_id(3, 0, 10, 2, 0);
pub const SYS_VBAR_EL1: u32 = sysreg_id(3, 0, 12, 0, 0);
pub const SYS_CONTEXTIDR_EL1: u32 = sysreg_id(3, 0, 13, 0, 1);
pub const SYS_TPIDR_EL0: u32 = sysreg_id(3, 3, 13, 0, 2);
pub const SYS_TPIDRRO_EL0: u32 = sysreg_id(3, 3, 13, 0, 3);
pub const SYS_TPIDR_EL1: u32 = sysreg_id(3, 0, 13, 0, 4);

// PSTATE / Special registers.
pub const SYS_SPSR_EL1: u32 = sysreg_id(3, 0, 4, 0, 0);
pub const SYS_ELR_EL1: u32 = sysreg_id(3, 0, 4, 0, 1);
pub const SYS_SP_EL0: u32 = sysreg_id(3, 0, 4, 1, 0);
pub const SYS_SPSEL: u32 = sysreg_id(3, 0, 4, 2, 0);
pub const SYS_CURRENT_EL: u32 = sysreg_id(3, 0, 4, 2, 2);
pub const SYS_NZCV: u32 = sysreg_id(3, 3, 4, 2, 0);
pub const SYS_DAIF: u32 = sysreg_id(3, 3, 4, 2, 1);
pub const SYS_FPCR: u32 = sysreg_id(3, 3, 4, 4, 0);
pub const SYS_FPSR: u32 = sysreg_id(3, 3, 4, 4, 1);

// EL2 registers (for UEFI/hypervisor probe compatibility).
pub const SYS_SCTLR_EL2: u32 = sysreg_id(3, 4, 1, 0, 0);
pub const SYS_HCR_EL2: u32 = sysreg_id(3, 4, 1, 1, 0);
pub const SYS_VBAR_EL2: u32 = sysreg_id(3, 4, 12, 0, 0);
pub const SYS_SPSR_EL2: u32 = sysreg_id(3, 4, 4, 0, 0);
pub const SYS_ELR_EL2: u32 = sysreg_id(3, 4, 4, 0, 1);
pub const SYS_ESR_EL2: u32 = sysreg_id(3, 4, 5, 2, 0);
pub const SYS_FAR_EL2: u32 = sysreg_id(3, 4, 6, 0, 0);
pub const SYS_TPIDR_EL2: u32 = sysreg_id(3, 4, 13, 0, 2);

// ARM Architected Generic Timer system registers.
pub const SYS_CNTFRQ_EL0: u32 = sysreg_id(3, 3, 14, 0, 0);
pub const SYS_CNTPCT_EL0: u32 = sysreg_id(3, 3, 14, 0, 1);
pub const SYS_CNTVCT_EL0: u32 = sysreg_id(3, 3, 14, 0, 2);
pub const SYS_CNTP_TVAL_EL0: u32 = sysreg_id(3, 3, 14, 2, 0);
pub const SYS_CNTP_CTL_EL0: u32 = sysreg_id(3, 3, 14, 2, 1);
pub const SYS_CNTP_CVAL_EL0: u32 = sysreg_id(3, 3, 14, 2, 2);
pub const SYS_CNTV_TVAL_EL0: u32 = sysreg_id(3, 3, 14, 3, 0);
pub const SYS_CNTV_CTL_EL0: u32 = sysreg_id(3, 3, 14, 3, 1);
pub const SYS_CNTV_CVAL_EL0: u32 = sysreg_id(3, 3, 14, 3, 2);

// GICv3 CPU interface system registers (`ICC_*_EL1`).
pub const SYS_ICC_PMR_EL1: u32 = sysreg_id(3, 0, 4, 6, 0);
pub const SYS_ICC_IAR1_EL1: u32 = sysreg_id(3, 0, 12, 12, 0);
pub const SYS_ICC_EOIR1_EL1: u32 = sysreg_id(3, 0, 12, 12, 1);
pub const SYS_ICC_SGI1R_EL1: u32 = sysreg_id(3, 0, 12, 11, 5);
pub const SYS_ICC_BPR1_EL1: u32 = sysreg_id(3, 0, 12, 12, 3);
pub const SYS_ICC_CTLR_EL1: u32 = sysreg_id(3, 0, 12, 12, 4);
pub const SYS_ICC_SRE_EL1: u32 = sysreg_id(3, 0, 12, 12, 5);
pub const SYS_ICC_IGRPEN1_EL1: u32 = sysreg_id(3, 0, 12, 12, 7);
