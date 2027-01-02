//! ARMv8-A exception classes (ESR_ELx.EC) and exception vector table offsets.

/// Exception Syndrome Register `EC` field values (ARMv8 ARM D13.2.37).
pub const EC_UNKNOWN: u32 = 0x00;
pub const EC_WFI_WFE: u32 = 0x01;
pub const EC_FP_SIMD_TRAP: u32 = 0x07;
pub const EC_ILLEGAL_EXEC: u32 = 0x0E;
pub const EC_SVC64: u32 = 0x15;
pub const EC_HVC64: u32 = 0x16;
pub const EC_SMC64: u32 = 0x17;
pub const EC_SYSREG_TRAP: u32 = 0x18;
pub const EC_IABT_LOW: u32 = 0x20;
pub const EC_IABT_CUR: u32 = 0x21;
pub const EC_PC_ALIGN: u32 = 0x22;
pub const EC_DABT_LOW: u32 = 0x24;
pub const EC_DABT_CUR: u32 = 0x25;
pub const EC_SP_ALIGN: u32 = 0x26;
pub const EC_BRK64: u32 = 0x3C;

/// Data/Instruction Fault Status Codes (DFSC / IFSC).
pub const FSC_TRANSLATION_L0: u32 = 0x04;
pub const FSC_TRANSLATION_L1: u32 = 0x05;
pub const FSC_TRANSLATION_L2: u32 = 0x06;
pub const FSC_TRANSLATION_L3: u32 = 0x07;
pub const FSC_ACCESS_FLAG_L1: u32 = 0x09;
pub const FSC_ACCESS_FLAG_L2: u32 = 0x0A;
pub const FSC_ACCESS_FLAG_L3: u32 = 0x0B;
pub const FSC_PERMISSION_L1: u32 = 0x0D;
pub const FSC_PERMISSION_L2: u32 = 0x0E;
pub const FSC_PERMISSION_L3: u32 = 0x0F;
pub const FSC_ALIGNMENT: u32 = 0x21;

/// Vector table entry offsets relative to `VBAR_ELx`.
pub const VEC_CUR_SP0_SYNC: u64 = 0x000;
pub const VEC_CUR_SP0_IRQ: u64 = 0x080;
pub const VEC_CUR_SP0_FIQ: u64 = 0x100;
pub const VEC_CUR_SP0_SERROR: u64 = 0x180;

pub const VEC_CUR_SPX_SYNC: u64 = 0x200;
pub const VEC_CUR_SPX_IRQ: u64 = 0x280;
pub const VEC_CUR_SPX_FIQ: u64 = 0x300;
pub const VEC_CUR_SPX_SERROR: u64 = 0x380;

pub const VEC_LOW_A64_SYNC: u64 = 0x400;
pub const VEC_LOW_A64_IRQ: u64 = 0x480;
pub const VEC_LOW_A64_FIQ: u64 = 0x500;
pub const VEC_LOW_A64_SERROR: u64 = 0x580;

/// Build an `ESR_ELx` value from `(ec, il_32bit, iss)`.
#[must_use]
pub const fn make_esr(ec: u32, il_32bit: bool, iss: u32) -> u64 {
    let il = if il_32bit { 1u64 << 25 } else { 0 };
    ((ec as u64 & 0x3F) << 26) | il | (iss as u64 & 0x01FF_FFFF)
}
