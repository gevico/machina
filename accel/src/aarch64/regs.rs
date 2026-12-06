//! AArch64 general-purpose register numbers and emitter roles.

pub const X0: u8 = 0;
pub const X1: u8 = 1;
pub const X2: u8 = 2;
pub const X3: u8 = 3;
pub const X4: u8 = 4;
pub const X5: u8 = 5;
pub const X6: u8 = 6;
pub const X7: u8 = 7;
pub const X8: u8 = 8;
pub const X9: u8 = 9;
pub const X10: u8 = 10;
pub const X11: u8 = 11;
pub const X12: u8 = 12;
pub const X13: u8 = 13;
pub const X14: u8 = 14;
pub const X15: u8 = 15;
pub const X16: u8 = 16;
pub const X17: u8 = 17;
pub const X18: u8 = 18;
pub const X19: u8 = 19;
pub const X20: u8 = 20;
pub const X21: u8 = 21;
pub const X22: u8 = 22;
pub const X23: u8 = 23;
pub const X24: u8 = 24;
pub const X25: u8 = 25;
pub const X26: u8 = 26;
pub const X27: u8 = 27;
pub const X28: u8 = 28;
pub const X29: u8 = 29;
pub const X30: u8 = 30;

/// Stack pointer encoding (shares slot 31 with XZR).
pub const SP: u8 = 31;
/// Zero register encoding.
pub const XZR: u8 = 31;

/// Role: pointer to the per-vCPU env struct.
pub const ENV: u8 = X19;
/// Role: guest base address register.
pub const GUEST_BASE: u8 = X28;
/// Role: first scratch register.
pub const TMP0: u8 = X16;
/// Role: second scratch register.
pub const TMP1: u8 = X17;
/// Role: frame pointer.
pub const FP: u8 = X29;
/// Role: link register.
pub const LR: u8 = X30;
/// Role: scratch vector register for general-to-vector round
/// trips, e.g. the FMOV/CNT/ADDV population-count sequence.
/// V0 is reserved for floating-point arguments and return
/// values in the AArch64 procedure call standard, so the
/// scratch role uses V31 instead, which carries no such role.
pub const VTMP0: u8 = 31;
