//! AArch64 instruction emitter primitives.
//!
//! Encodings are validated against clang-generated words;
//! see the tests in `tests/src/backend/aarch64.rs`.

use crate::code_buffer::CodeBuffer;

/// Condition codes (bits [31:30..] `nzcv` encodings).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Cond {
    Eq = 0,
    Ne,
    Hs,
    Lo,
    Mi,
    Pl,
    Vs,
    Vc,
    Hi,
    Ls,
    Ge,
    Lt,
    Gt,
    Le,
    Al,
}

impl Cond {
    /// Invert the condition by flipping bit 0.  `Al` stays
    /// `Al` since its inversion is undefined.
    pub fn invert(self) -> Cond {
        match self {
            Cond::Eq => Cond::Ne,
            Cond::Ne => Cond::Eq,
            Cond::Hs => Cond::Lo,
            Cond::Lo => Cond::Hs,
            Cond::Mi => Cond::Pl,
            Cond::Pl => Cond::Mi,
            Cond::Vs => Cond::Vc,
            Cond::Vc => Cond::Vs,
            Cond::Hi => Cond::Ls,
            Cond::Ls => Cond::Hi,
            Cond::Ge => Cond::Lt,
            Cond::Lt => Cond::Ge,
            Cond::Gt => Cond::Le,
            Cond::Le => Cond::Gt,
            Cond::Al => Cond::Al,
        }
    }
}

/// ADD/SUB family, shifted-register form with shift 0.
fn add_sub_reg_word(
    sf: bool,
    sub: bool,
    setflags: bool,
    rd: u8,
    rn: u8,
    rm: u8,
) -> u32 {
    let mut word = 0x0b00_0000u32;
    if sf {
        word |= 1 << 31;
    }
    if sub {
        word |= 1 << 30;
    }
    if setflags {
        word |= 1 << 29;
    }
    word |= u32::from(rm) << 16;
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// ADD/SUB family, immediate form.
fn add_sub_imm_word(
    sf: bool,
    sub: bool,
    setflags: bool,
    rd: u8,
    rn: u8,
    imm12: u32,
    lsl12: bool,
) -> u32 {
    debug_assert!(imm12 < 4096);
    let mut word = 0x1100_0000u32;
    if sf {
        word |= 1 << 31;
    }
    if sub {
        word |= 1 << 30;
    }
    if setflags {
        word |= 1 << 29;
    }
    if lsl12 {
        word |= 1 << 22;
    }
    word |= (imm12 & 0xfff) << 10;
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// ADD (shifted register) `rd, rn, rm`.
pub fn add_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = add_sub_reg_word(sf, false, false, rd, rn, rm);
    buf.emit_u32(word);
}

/// SUB (shifted register) `rd, rn, rm`.
pub fn sub_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = add_sub_reg_word(sf, true, false, rd, rn, rm);
    buf.emit_u32(word);
}

/// ADDS (shifted register) `rd, rn, rm`.
pub fn adds_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = add_sub_reg_word(sf, false, true, rd, rn, rm);
    buf.emit_u32(word);
}

/// SUBS (shifted register) `rd, rn, rm`.
pub fn subs_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = add_sub_reg_word(sf, true, true, rd, rn, rm);
    buf.emit_u32(word);
}

/// ADD (immediate) `rd, rn, #imm12[, lsl #12]`.
pub fn add_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    imm12: u32,
    lsl12: bool,
) {
    let word = add_sub_imm_word(sf, false, false, rd, rn, imm12, lsl12);
    buf.emit_u32(word);
}

/// SUB (immediate) `rd, rn, #imm12[, lsl #12]`.
pub fn sub_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    imm12: u32,
    lsl12: bool,
) {
    let word = add_sub_imm_word(sf, true, false, rd, rn, imm12, lsl12);
    buf.emit_u32(word);
}

/// ADDS (immediate) `rd, rn, #imm12[, lsl #12]`.
pub fn adds_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    imm12: u32,
    lsl12: bool,
) {
    let word = add_sub_imm_word(sf, false, true, rd, rn, imm12, lsl12);
    buf.emit_u32(word);
}

/// SUBS (immediate) `rd, rn, #imm12[, lsl #12]`.
pub fn subs_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    imm12: u32,
    lsl12: bool,
) {
    let word = add_sub_imm_word(sf, true, true, rd, rn, imm12, lsl12);
    buf.emit_u32(word);
}

/// MOV (register): ORR `rd, XZR, rm`.
pub fn mov_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rm: u8) {
    let mut word = 0x2a00_0000u32;
    if sf {
        word |= 1 << 31;
    }
    word |= u32::from(rm) << 16;
    word |= 31 << 5;
    word |= u32::from(rd);
    buf.emit_u32(word);
}

/// MOV to a stack-pointer destination: ADD (64-bit)
/// `rd, rn, #0` with `rd` encoded as SP.
pub fn mov_sp(buf: &mut CodeBuffer, rd: u8, rn: u8) {
    let word = add_sub_imm_word(true, false, false, rd, rn, 0, false);
    buf.emit_u32(word);
}
