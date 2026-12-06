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

/// Logical (shifted register) family, shift amount 0.  `base` is
/// the opcode base word of the 32-bit form.
fn logical_reg_word(base: u32, sf: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    let mut word = base;
    if sf {
        word |= 1 << 31;
    }
    word |= u32::from(rm) << 16;
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// AND (shifted register) `rd, rn, rm`.
pub fn and_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = logical_reg_word(0x0a00_0000, sf, rd, rn, rm);
    buf.emit_u32(word);
}

/// ORR (shifted register) `rd, rn, rm`.
pub fn orr_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = logical_reg_word(0x2a00_0000, sf, rd, rn, rm);
    buf.emit_u32(word);
}

/// EOR (shifted register) `rd, rn, rm`.
pub fn eor_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = logical_reg_word(0x4a00_0000, sf, rd, rn, rm);
    buf.emit_u32(word);
}

/// ANDS (shifted register) `rd, rn, rm`.
pub fn ands_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = logical_reg_word(0x6a00_0000, sf, rd, rn, rm);
    buf.emit_u32(word);
}

/// BIC (shifted register) `rd, rn, rm`.
pub fn bic_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = logical_reg_word(0x0a20_0000, sf, rd, rn, rm);
    buf.emit_u32(word);
}

/// ORN (shifted register) `rd, rn, rm`.
pub fn orn_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = logical_reg_word(0x2a20_0000, sf, rd, rn, rm);
    buf.emit_u32(word);
}

/// MVN (shifted register): ORN `rd, XZR, rm`.
pub fn mvn(buf: &mut CodeBuffer, sf: bool, rd: u8, rm: u8) {
    let word = logical_reg_word(0x2a20_0000, sf, rd, 31, rm);
    buf.emit_u32(word);
}

/// True when `v` is a contiguous run of ones, i.e. of the form
/// `((1 << len) - 1) << pos`.
fn is_shifted_mask(v: u64) -> bool {
    if v == 0 {
        return false;
    }
    let pos = v.trailing_zeros();
    let len = (v >> pos).trailing_ones();
    len < 64 && v == ((1u64 << len) - 1) << pos
}

/// Number of consecutive one bits from the most significant bit.
fn leading_ones(v: u64) -> u64 {
    (!v).leading_zeros() as u64
}

/// Encode a logical immediate value as `(N, immr, imms)`.
///
/// Returns `None` when the value has no logical-immediate encoding.
/// `sf` selects the 64-bit (true) or 32-bit (false) form; 32-bit
/// all-zero and all-one values have no encoding.
pub fn encode_logical_imm(value: u64, sf: bool) -> Option<(u32, u32, u32)> {
    // Duplicate a 32-bit value into both halves so the periodicity
    // search below runs unchanged and 32-bit all-zero/all-one values
    // are caught by the zero/`u64::MAX` rejection.
    let mut v = if sf {
        value
    } else {
        let w = value & 0xffff_ffff;
        w | (w << 32)
    };
    if v == 0 || v == u64::MAX {
        return None;
    }
    // Find the smallest power-of-two period of `v`.
    let mut size = 64u64;
    loop {
        let half = size / 2;
        let m = (1u64 << half) - 1;
        if (v & m) != ((v >> half) & m) {
            break;
        }
        size = half;
        if size == 2 {
            break;
        }
    }
    let mask = if size == 64 {
        u64::MAX
    } else {
        (1u64 << size) - 1
    };
    v &= mask;
    let (i, cto) = if is_shifted_mask(v) {
        let i = v.trailing_zeros() as u64;
        (i, (v >> i).trailing_ones() as u64)
    } else {
        // The complement of `v` must be a shifted mask; keep the
        // bits above the period set so leading ones locate it.
        v |= !mask;
        if !is_shifted_mask(!v) {
            return None;
        }
        let clo = leading_ones(v);
        let cto = clo + v.trailing_ones() as u64 - (64 - size);
        (64 - clo, cto)
    };
    let immr = (size - i) & (size - 1);
    let nimms = (!(size - 1)) << 1 | (cto - 1);
    let n = ((nimms >> 6) & 1) ^ 1;
    let imms = nimms & 0x3f;
    if !sf && n == 1 {
        return None;
    }
    Some((n as u32, immr as u32, imms as u32))
}

/// Logical immediate form: sf, opc, N, immr, imms, Rn, Rd.
fn logical_imm_word(
    sf: bool,
    opc: u32,
    rd: u8,
    rn: u8,
    n: u32,
    immr: u32,
    imms: u32,
) -> u32 {
    let mut word = 0x1200_0000u32;
    if sf {
        word |= 1 << 31;
    }
    word |= (opc & 3) << 29;
    word |= (n & 1) << 22;
    word |= (immr & 0x3f) << 16;
    word |= (imms & 0x3f) << 10;
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// Encode and emit the logical-immediate form.  Returns false
/// without emitting anything when the value has no encoding.
fn emit_logical_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    opc: u32,
    rd: u8,
    rn: u8,
    value: u64,
) -> bool {
    match encode_logical_imm(value, sf) {
        Some((n, immr, imms)) => {
            let word = logical_imm_word(sf, opc, rd, rn, n, immr, imms);
            buf.emit_u32(word);
            true
        }
        None => false,
    }
}

/// AND (immediate) `rd, rn, #value`.
pub fn and_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    value: u64,
) -> bool {
    emit_logical_imm(buf, sf, 0, rd, rn, value)
}

/// ORR (immediate) `rd, rn, #value`.
pub fn orr_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    value: u64,
) -> bool {
    emit_logical_imm(buf, sf, 1, rd, rn, value)
}

/// EOR (immediate) `rd, rn, #value`.
pub fn eor_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    value: u64,
) -> bool {
    emit_logical_imm(buf, sf, 2, rd, rn, value)
}

/// ANDS (immediate) `rd, rn, #value`.
pub fn ands_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    value: u64,
) -> bool {
    emit_logical_imm(buf, sf, 3, rd, rn, value)
}

/// TST (immediate): ANDS `XZR, rn, #value`.
pub fn tst_imm(buf: &mut CodeBuffer, sf: bool, rn: u8, value: u64) -> bool {
    emit_logical_imm(buf, sf, 3, 31, rn, value)
}

/// MOVZ/MOVN/MOVK wide-immediate encoding, validated against
/// clang.  `opc` is the 2-bit field at bits [30:29]: MOVN = 0,
/// MOVZ = 2, MOVK = 3.  `shift` is the halfword shift, a multiple
/// of 16 within the width's range; `hw` below is `shift / 16`.
fn wide_imm_word(sf: bool, opc: u32, rd: u8, imm16: u16, shift: u32) -> u32 {
    if sf {
        debug_assert!(matches!(shift, 0 | 16 | 32 | 48));
    } else {
        debug_assert!(matches!(shift, 0 | 16));
    }
    let mut word = 0x25u32 << 23;
    if sf {
        word |= 1 << 31;
    }
    word |= (opc & 3) << 29;
    word |= (shift / 16) << 21;
    word |= u32::from(imm16) << 5;
    word |= u32::from(rd);
    word
}

/// MOVZ (wide immediate) `rd, #imm16, lsl #(shift / 16)`.
pub fn movz(buf: &mut CodeBuffer, sf: bool, rd: u8, imm16: u16, shift: u32) {
    buf.emit_u32(wide_imm_word(sf, 2, rd, imm16, shift));
}

/// MOVN (wide immediate) `rd, #imm16, lsl #(shift / 16)`.
pub fn movn(buf: &mut CodeBuffer, sf: bool, rd: u8, imm16: u16, shift: u32) {
    buf.emit_u32(wide_imm_word(sf, 0, rd, imm16, shift));
}

/// MOVK (wide immediate) `rd, #imm16, lsl #(shift / 16)`.
pub fn movk(buf: &mut CodeBuffer, sf: bool, rd: u8, imm16: u16, shift: u32) {
    buf.emit_u32(wide_imm_word(sf, 3, rd, imm16, shift));
}

/// Materialise `value` in `rd` using the fewest instructions and
/// return how many were emitted.  A 32-bit (`!sf`) value is masked
/// to 32 bits and built from two halfwords.
///
/// Tries, in order:
/// a. at most one non-zero halfword -> one MOVZ (value 0 becomes
///    `movz rd, #0`);
/// b. else at most one non-zero halfword of `!value` -> one MOVN;
/// c. else a logical-immediate encoding exists ->
///    `orr rd, xzr, #value`;
/// d. else seed with MOVN when 0xffff halfwords dominate, else
///    MOVZ, then MOVK the remaining halfwords.
pub fn mov_imm(buf: &mut CodeBuffer, sf: bool, rd: u8, value: u64) -> usize {
    let width = if sf { u64::MAX } else { 0xffff_ffff };
    let value = value & width;
    let n_hw = if sf { 4 } else { 2 };
    let hw = [
        value as u16,
        (value >> 16) as u16,
        (value >> 32) as u16,
        (value >> 48) as u16,
    ];

    // (a) At most one non-zero halfword: a single MOVZ.
    let mut nz = 0;
    let mut nz_idx = 0;
    for (i, &h) in hw.iter().enumerate().take(n_hw) {
        if h != 0 {
            nz += 1;
            nz_idx = i;
        }
    }
    if nz <= 1 {
        let imm16 = if nz == 1 { hw[nz_idx] } else { 0 };
        movz(buf, sf, rd, imm16, (nz_idx as u32) * 16);
        return 1;
    }

    // (b) At most one non-zero halfword of !value: a single MOVN.
    let not_value = !value & width;
    let not_hw = [
        not_value as u16,
        (not_value >> 16) as u16,
        (not_value >> 32) as u16,
        (not_value >> 48) as u16,
    ];
    let mut nnz = 0;
    let mut nnz_idx = 0;
    let mut nnz_imm = 0;
    for (i, &h) in not_hw.iter().enumerate().take(n_hw) {
        if h != 0 {
            nnz += 1;
            nnz_idx = i;
            nnz_imm = h;
        }
    }
    if nnz <= 1 {
        movn(buf, sf, rd, nnz_imm, (nnz_idx as u32) * 16);
        return 1;
    }

    // (c) Logical immediate: a single ORR from XZR/WZR.
    if orr_imm(buf, sf, rd, 31, value) {
        return 1;
    }

    // (d) Mixed pattern.  Count 0xffff ("ones") and 0 ("zeros")
    // halfwords to choose the seed instruction.
    let mut ones = 0;
    let mut zeros = 0;
    for &h in hw.iter().take(n_hw) {
        if h == 0xffff {
            ones += 1;
        } else if h == 0 {
            zeros += 1;
        }
    }

    let mut count = 0;
    if ones > zeros {
        // MOVN seed: first halfword that is not 0xffff, inverted.
        let seed = hw
            .iter()
            .take(n_hw)
            .position(|&h| h != 0xffff)
            .expect("a non-0xffff halfword must exist");
        movn(buf, sf, rd, !hw[seed], (seed as u32) * 16);
        count += 1;
        for (i, &h) in hw.iter().enumerate().take(n_hw) {
            if i != seed && h != 0xffff {
                movk(buf, sf, rd, h, (i as u32) * 16);
                count += 1;
            }
        }
    } else {
        // MOVZ seed: first non-zero halfword.
        let seed = hw
            .iter()
            .take(n_hw)
            .position(|&h| h != 0)
            .expect("a non-zero halfword must exist");
        movz(buf, sf, rd, hw[seed], (seed as u32) * 16);
        count += 1;
        for (i, &h) in hw.iter().enumerate().take(n_hw) {
            if i != seed && h != 0 {
                movk(buf, sf, rd, h, (i as u32) * 16);
                count += 1;
            }
        }
    }
    count
}

/// Data-processing (3 source) family: MADD/MSUB and their
/// 64-bit-only relatives SMULH/UMULH/SMULL/UMULL.  `op31` selects
/// the variant and `o0` distinguishes add/sub within a variant.
fn data_proc_3src_word(
    sf: bool,
    op31: u32,
    o0: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    ra: u8,
) -> u32 {
    let mut word = 0x1b00_0000u32;
    if sf {
        word |= 1 << 31;
    }
    word |= (op31 & 7) << 21;
    word |= u32::from(rm) << 16;
    if o0 {
        word |= 1 << 15;
    }
    word |= u32::from(ra) << 10;
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// MADD `rd, rn, rm, ra`: `rd = ra + rn * rm`.
pub fn madd(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8, ra: u8) {
    buf.emit_u32(data_proc_3src_word(sf, 0, false, rd, rn, rm, ra));
}

/// MSUB `rd, rn, rm, ra`: `rd = ra - rn * rm`.
pub fn msub(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8, ra: u8) {
    buf.emit_u32(data_proc_3src_word(sf, 0, true, rd, rn, rm, ra));
}

/// MUL `rd, rn, rm`: MADD with `ra` set to XZR.
pub fn mul(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    madd(buf, sf, rd, rn, rm, 31);
}

/// MNEG `rd, rn, rm`: MSUB with `ra` set to XZR.
pub fn mneg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    msub(buf, sf, rd, rn, rm, 31);
}

/// SMULH `rd, rn, rm` (64-bit only): the high 64 bits of the signed
/// 128-bit product of `rn` and `rm`.
pub fn smulh(buf: &mut CodeBuffer, rd: u8, rn: u8, rm: u8) {
    let word = data_proc_3src_word(true, 2, false, rd, rn, rm, 31);
    buf.emit_u32(word);
}

/// UMULH `rd, rn, rm` (64-bit only): the high 64 bits of the
/// unsigned 128-bit product of `rn` and `rm`.
pub fn umulh(buf: &mut CodeBuffer, rd: u8, rn: u8, rm: u8) {
    let word = data_proc_3src_word(true, 6, false, rd, rn, rm, 31);
    buf.emit_u32(word);
}

/// SMULL `rd, rn, rm`: `Xd = Wn * Wm` with a signed extension of
/// the 32-bit source registers.
pub fn smull(buf: &mut CodeBuffer, rd: u8, rn: u8, rm: u8) {
    let word = data_proc_3src_word(true, 1, false, rd, rn, rm, 31);
    buf.emit_u32(word);
}

/// UMULL `rd, rn, rm`: `Xd = Wn * Wm` with a zero extension of the
/// 32-bit source registers.
pub fn umull(buf: &mut CodeBuffer, rd: u8, rn: u8, rm: u8) {
    let word = data_proc_3src_word(true, 5, false, rd, rn, rm, 31);
    buf.emit_u32(word);
}

/// Data-processing (2 source) family: SDIV/UDIV and the
/// variable-shift instructions LSLV/LSRV/ASRV/RORV.
fn data_proc_2src_word(sf: bool, opcode: u32, rd: u8, rn: u8, rm: u8) -> u32 {
    let mut word = 0x1ac0_0000u32;
    if sf {
        word |= 1 << 31;
    }
    word |= u32::from(rm) << 16;
    word |= (opcode & 0x3f) << 10;
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// SDIV `rd, rn, rm`: signed division, truncated towards zero.
pub fn sdiv(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(data_proc_2src_word(sf, 3, rd, rn, rm));
}

/// UDIV `rd, rn, rm`: unsigned division, truncated towards zero.
pub fn udiv(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(data_proc_2src_word(sf, 2, rd, rn, rm));
}

/// LSLV `rd, rn, rm`: logical shift left by `rm` mod the register
/// width.
pub fn lslv(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(data_proc_2src_word(sf, 8, rd, rn, rm));
}

/// LSRV `rd, rn, rm`: logical shift right by `rm` mod the register
/// width.
pub fn lsrv(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(data_proc_2src_word(sf, 9, rd, rn, rm));
}

/// ASRV `rd, rn, rm`: arithmetic shift right by `rm` mod the
/// register width.
pub fn asrv(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(data_proc_2src_word(sf, 10, rd, rn, rm));
}

/// RORV `rd, rn, rm`: rotate right by `rm` mod the register width.
pub fn rorv(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(data_proc_2src_word(sf, 11, rd, rn, rm));
}

/// Register width in bits selected by `sf`.
fn reg_bits(sf: bool) -> u32 {
    if sf {
        64
    } else {
        32
    }
}

/// Bitfield family: SBFM/BFM/UBFM, raw `immr`/`imms` form.
fn bitfield_word(
    sf: bool,
    opc: u32,
    rd: u8,
    rn: u8,
    immr: u32,
    imms: u32,
) -> u32 {
    let size = reg_bits(sf);
    debug_assert!(immr < size && imms < size);
    let mut word = 0x1300_0000u32 | (opc << 29);
    if sf {
        word |= (1 << 31) | (1 << 22);
    }
    word |= immr << 16;
    word |= imms << 10;
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// UBFM `rd, rn, #immr, #imms`: raw unsigned bitfield move.
pub fn ubfm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    immr: u32,
    imms: u32,
) {
    buf.emit_u32(bitfield_word(sf, 2, rd, rn, immr, imms));
}

/// SBFM `rd, rn, #immr, #imms`: raw signed bitfield move.
pub fn sbfm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    immr: u32,
    imms: u32,
) {
    buf.emit_u32(bitfield_word(sf, 0, rd, rn, immr, imms));
}

/// BFM `rd, rn, #immr, #imms`: raw bitfield move (no extension).
pub fn bfm(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    immr: u32,
    imms: u32,
) {
    buf.emit_u32(bitfield_word(sf, 1, rd, rn, immr, imms));
}

/// UBFX `rd, rn, #lsb, #width`: extract a bitfield and zero-extend.
pub fn ubfx(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    lsb: u32,
    width: u32,
) {
    let size = reg_bits(sf);
    debug_assert!(width >= 1 && lsb < size && lsb + width <= size);
    ubfm(buf, sf, rd, rn, lsb, lsb + width - 1);
}

/// SBFX `rd, rn, #lsb, #width`: extract a bitfield and sign-extend.
pub fn sbfx(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    lsb: u32,
    width: u32,
) {
    let size = reg_bits(sf);
    debug_assert!(width >= 1 && lsb < size && lsb + width <= size);
    sbfm(buf, sf, rd, rn, lsb, lsb + width - 1);
}

/// BFXIL `rd, rn, #lsb, #width`: extract a bitfield into the low
/// bits of `rd`, leaving the remaining bits of `rd` unchanged.
pub fn bfxil(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    lsb: u32,
    width: u32,
) {
    let size = reg_bits(sf);
    debug_assert!(width >= 1 && lsb < size && lsb + width <= size);
    bfm(buf, sf, rd, rn, lsb, lsb + width - 1);
}

/// UBFIZ `rd, rn, #lsb, #width`: zero-extend a field of `rn` and
/// place it at bit `lsb` of `rd`, zeroing the rest of `rd`.
pub fn ubfiz(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    lsb: u32,
    width: u32,
) {
    let size = reg_bits(sf);
    debug_assert!(width >= 1 && lsb < size && lsb + width <= size);
    ubfm(buf, sf, rd, rn, (size - lsb) % size, width - 1);
}

/// SBFIZ `rd, rn, #lsb, #width`: sign-extend a field of `rn` and
/// place it at bit `lsb` of `rd`, zeroing the rest of `rd`.
pub fn sbfiz(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    lsb: u32,
    width: u32,
) {
    let size = reg_bits(sf);
    debug_assert!(width >= 1 && lsb < size && lsb + width <= size);
    sbfm(buf, sf, rd, rn, (size - lsb) % size, width - 1);
}

/// BFI `rd, rn, #lsb, #width`: insert a field of `rn` at bit `lsb`
/// of `rd`, leaving the remaining bits of `rd` unchanged.
pub fn bfi(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    lsb: u32,
    width: u32,
) {
    let size = reg_bits(sf);
    debug_assert!(width >= 1 && lsb < size && lsb + width <= size);
    bfm(buf, sf, rd, rn, (size - lsb) % size, width - 1);
}

/// LSL (immediate) `rd, rn, #shift`: UBFM alias.
pub fn lsl_imm(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, shift: u32) {
    let size = reg_bits(sf);
    debug_assert!(shift < size);
    ubfm(buf, sf, rd, rn, (size - shift) % size, size - 1 - shift);
}

/// LSR (immediate) `rd, rn, #shift`: UBFM alias.
pub fn lsr_imm(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, shift: u32) {
    let size = reg_bits(sf);
    debug_assert!(shift < size);
    ubfm(buf, sf, rd, rn, shift, size - 1);
}

/// ASR (immediate) `rd, rn, #shift`: SBFM alias.
pub fn asr_imm(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, shift: u32) {
    let size = reg_bits(sf);
    debug_assert!(shift < size);
    sbfm(buf, sf, rd, rn, shift, size - 1);
}

/// EXTR family: `rd = concat(rn, rm)[shift + size - 1 : shift]`.
fn extr_word(sf: bool, rd: u8, rn: u8, rm: u8, shift: u32) -> u32 {
    let size = reg_bits(sf);
    debug_assert!(shift < size);
    let mut word = 0x1380_0000u32;
    if sf {
        word |= (1 << 31) | (1 << 22);
    }
    word |= u32::from(rm) << 16;
    word |= shift << 10;
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// EXTR `rd, rn, rm, #shift`: extract a register pair.
pub fn extr(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    shift: u32,
) {
    buf.emit_u32(extr_word(sf, rd, rn, rm, shift));
}

/// ROR (immediate) `rd, rn, #shift`: EXTR with `rn` repeated as
/// `rm`.
pub fn ror_imm(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, shift: u32) {
    buf.emit_u32(extr_word(sf, rd, rn, rn, shift));
}

/// Data-processing (1 source) family: RBIT/REV16/REV32/REV64/CLZ.
fn data_proc_1src_word(sf: bool, opcode: u32, rd: u8, rn: u8) -> u32 {
    let mut word = 0x5ac0_0000u32 | (opcode << 10);
    if sf {
        word |= 1 << 31;
    }
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// CLZ `rd, rn`: count leading zero bits.
pub fn clz(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8) {
    buf.emit_u32(data_proc_1src_word(sf, 4, rd, rn));
}

/// RBIT `rd, rn`: reverse the bit order of `rn`.
pub fn rbit(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8) {
    buf.emit_u32(data_proc_1src_word(sf, 0, rd, rn));
}

/// REV16 `rd, rn`: reverse the byte order within each halfword.
pub fn rev16(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8) {
    buf.emit_u32(data_proc_1src_word(sf, 1, rd, rn));
}

/// REV32 `rd, rn` (64-bit only): reverse the byte order within
/// each word of a doubleword.
pub fn rev32(buf: &mut CodeBuffer, rd: u8, rn: u8) {
    buf.emit_u32(data_proc_1src_word(true, 2, rd, rn));
}

/// REV `rd, rn`: reverse the byte order of the whole register
/// (REV32 encoding for 32-bit, REV64 encoding for 64-bit).
pub fn rev(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8) {
    let opcode = if sf { 3 } else { 2 };
    buf.emit_u32(data_proc_1src_word(sf, opcode, rd, rn));
}

/// SXTB `rd, rn`: sign-extend bits [7:0], SBFM alias.
pub fn sxtb(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8) {
    sbfm(buf, sf, rd, rn, 0, 7);
}

/// SXTH `rd, rn`: sign-extend bits [15:0], SBFM alias.
pub fn sxth(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8) {
    sbfm(buf, sf, rd, rn, 0, 15);
}

/// SXTW `xd, wn`: sign-extend bits [31:0] into a 64-bit `xd`,
/// SBFM alias.
pub fn sxtw(buf: &mut CodeBuffer, rd: u8, rn: u8) {
    sbfm(buf, true, rd, rn, 0, 31);
}

/// UXTB `wd, wn`: zero-extend bits [7:0], UBFM alias.
pub fn uxtb(buf: &mut CodeBuffer, rd: u8, rn: u8) {
    ubfm(buf, false, rd, rn, 0, 7);
}

/// UXTH `wd, wn`: zero-extend bits [15:0], UBFM alias.
pub fn uxth(buf: &mut CodeBuffer, rd: u8, rn: u8) {
    ubfm(buf, false, rd, rn, 0, 15);
}

/// Conditional-select family, base word for `op2 = 00` (CSEL) at
/// `sf = 0`.  `op` selects CSEL/CSINC (0) vs CSINV/CSNEG (1);
/// `op2` selects the plain (0) vs incremented/negated (1) form.
fn cond_select_word(
    sf: bool,
    op: bool,
    op2: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    cond: Cond,
) -> u32 {
    let mut word = 0x1a80_0000u32;
    if sf {
        word |= 1 << 31;
    }
    if op {
        word |= 1 << 30;
    }
    if op2 {
        word |= 1 << 10;
    }
    word |= u32::from(rm) << 16;
    word |= (cond as u32) << 12;
    word |= u32::from(rn) << 5;
    word |= u32::from(rd);
    word
}

/// CSEL `rd, rn, rm, cond`.
pub fn csel(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    cond: Cond,
) {
    buf.emit_u32(cond_select_word(sf, false, false, rd, rn, rm, cond));
}

/// CSINC `rd, rn, rm, cond`.
pub fn csinc(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    cond: Cond,
) {
    buf.emit_u32(cond_select_word(sf, false, true, rd, rn, rm, cond));
}

/// CSINV `rd, rn, rm, cond`.
pub fn csinv(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    cond: Cond,
) {
    buf.emit_u32(cond_select_word(sf, true, false, rd, rn, rm, cond));
}

/// CSNEG `rd, rn, rm, cond`.
pub fn csneg(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    cond: Cond,
) {
    buf.emit_u32(cond_select_word(sf, true, true, rd, rn, rm, cond));
}

/// CSET `rd, cond`: CSINC `rd, XZR, XZR, invert(cond)`.
pub fn cset(buf: &mut CodeBuffer, sf: bool, rd: u8, cond: Cond) {
    csinc(buf, sf, rd, 31, 31, cond.invert());
}

/// CSETM `rd, cond`: CSINV `rd, XZR, XZR, invert(cond)`.
pub fn csetm(buf: &mut CodeBuffer, sf: bool, rd: u8, cond: Cond) {
    csinv(buf, sf, rd, 31, 31, cond.invert());
}

/// CINC `rd, rn, cond`: CSINC `rd, rn, rn, invert(cond)`.
pub fn cinc(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, cond: Cond) {
    csinc(buf, sf, rd, rn, rn, cond.invert());
}

/// CNEG `rd, rn, cond`: CSNEG `rd, rn, rn, invert(cond)`.
pub fn cneg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, cond: Cond) {
    csneg(buf, sf, rd, rn, rn, cond.invert());
}

/// CMP (shifted register) `rn, rm`: SUBS `XZR, rn, rm`.
pub fn cmp_reg(buf: &mut CodeBuffer, sf: bool, rn: u8, rm: u8) {
    subs_reg(buf, sf, 31, rn, rm);
}

/// CMP (immediate) `rn, #imm12[, lsl #12]`: SUBS `XZR, rn, #imm12`.
pub fn cmp_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rn: u8,
    imm12: u32,
    lsl12: bool,
) {
    subs_imm(buf, sf, 31, rn, imm12, lsl12);
}

/// CMN (shifted register) `rn, rm`: ADDS `XZR, rn, rm`.
pub fn cmn_reg(buf: &mut CodeBuffer, sf: bool, rn: u8, rm: u8) {
    adds_reg(buf, sf, 31, rn, rm);
}

/// CMN (immediate) `rn, #imm12[, lsl #12]`: ADDS `XZR, rn, #imm12`.
pub fn cmn_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rn: u8,
    imm12: u32,
    lsl12: bool,
) {
    adds_imm(buf, sf, 31, rn, imm12, lsl12);
}

/// TST (shifted register) `rn, rm`: ANDS `XZR, rn, rm`.
pub fn tst_reg(buf: &mut CodeBuffer, sf: bool, rn: u8, rm: u8) {
    ands_reg(buf, sf, 31, rn, rm);
}

/// Add/subtract-with-carry family.  Same operand layout as
/// `add_sub_reg_word`, but with no shift-amount field.
fn adc_sbc_word(
    sf: bool,
    sub: bool,
    setflags: bool,
    rd: u8,
    rn: u8,
    rm: u8,
) -> u32 {
    let mut word = 0x1a00_0000u32;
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

/// ADC `rd, rn, rm`: add with carry-in, flags unchanged.
pub fn adc(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(adc_sbc_word(sf, false, false, rd, rn, rm));
}

/// ADCS `rd, rn, rm`: add with carry-in, flags set from the result.
pub fn adcs(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(adc_sbc_word(sf, false, true, rd, rn, rm));
}

/// SBC `rd, rn, rm`: subtract with borrow-in, flags unchanged.
pub fn sbc(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(adc_sbc_word(sf, true, false, rd, rn, rm));
}

/// SBCS `rd, rn, rm`: subtract with borrow-in, flags set from the
/// result.
pub fn sbcs(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    buf.emit_u32(adc_sbc_word(sf, true, true, rd, rn, rm));
}

/// Set up C = 1 for a following carry-chain ADC: `cmp xzr, xzr`.
/// The next `adc`/`adcs` then behaves like a plain add.
pub fn set_carry(buf: &mut CodeBuffer) {
    cmp_reg(buf, true, 31, 31);
}

/// Set up C = 0 for a following borrow-chain SBC: `cmn xzr, xzr`.
/// The next `sbc`/`sbcs` then behaves like a plain subtract.
pub fn clear_carry(buf: &mut CodeBuffer) {
    cmn_reg(buf, true, 31, 31);
}

// -- Branches --
//
// Every `rel_insns` argument below counts *instructions* (4-byte
// units) from the branch to its target, matching the field layout
// of the immediate it is encoded into.  `patch_branch`, used for
// forward references, instead takes raw *byte* offsets into the
// `CodeBuffer`, matching `CodeBuffer::offset`/`patch_u32`.

/// B/BL (imm26) `base | (rel_insns & 0x03ff_ffff)`.
fn b_bl_word(base: u32, rel_insns: i32) -> u32 {
    debug_assert!((-(1 << 25)..1 << 25).contains(&rel_insns));
    base | (rel_insns as u32 & 0x03ff_ffff)
}

/// B `.+ rel_insns * 4`.
pub fn b(buf: &mut CodeBuffer, rel_insns: i32) {
    buf.emit_u32(b_bl_word(0x1400_0000, rel_insns));
}

/// BL `.+ rel_insns * 4`.
pub fn bl(buf: &mut CodeBuffer, rel_insns: i32) {
    buf.emit_u32(b_bl_word(0x9400_0000, rel_insns));
}

/// B.cond `.+ rel_insns * 4`.
pub fn b_cond(buf: &mut CodeBuffer, cond: Cond, rel_insns: i32) {
    debug_assert!((-(1 << 18)..1 << 18).contains(&rel_insns));
    let mut word = 0x5400_0000u32;
    word |= (rel_insns as u32 & 0x0007_ffff) << 5;
    word |= u32::from(cond as u8);
    buf.emit_u32(word);
}

/// CBZ/CBNZ (imm19) shared encoding.  `op` selects CBNZ (bit 24).
fn cbz_cbnz_word(sf: bool, op: bool, rt: u8, rel_insns: i32) -> u32 {
    debug_assert!((-(1 << 18)..1 << 18).contains(&rel_insns));
    let mut word = 0x3400_0000u32;
    if sf {
        word |= 1 << 31;
    }
    if op {
        word |= 1 << 24;
    }
    word |= (rel_insns as u32 & 0x0007_ffff) << 5;
    word |= u32::from(rt);
    word
}

/// CBZ `rt, .+ rel_insns * 4`.
pub fn cbz(buf: &mut CodeBuffer, sf: bool, rt: u8, rel_insns: i32) {
    buf.emit_u32(cbz_cbnz_word(sf, false, rt, rel_insns));
}

/// CBNZ `rt, .+ rel_insns * 4`.
pub fn cbnz(buf: &mut CodeBuffer, sf: bool, rt: u8, rel_insns: i32) {
    buf.emit_u32(cbz_cbnz_word(sf, true, rt, rel_insns));
}

/// TBZ/TBNZ (imm14) shared encoding.  `op` selects TBNZ (bit 24);
/// the bit number is split into `b5` (bit 31) and `b40` ([23:19]).
fn tbz_tbnz_word(op: bool, rt: u8, bit: u32, rel_insns: i32) -> u32 {
    debug_assert!(bit < 64);
    debug_assert!((-(1 << 13)..1 << 13).contains(&rel_insns));
    let mut word = 0x3600_0000u32;
    if bit & 0x20 != 0 {
        word |= 1 << 31;
    }
    if op {
        word |= 1 << 24;
    }
    word |= (bit & 0x1f) << 19;
    word |= (rel_insns as u32 & 0x0000_3fff) << 5;
    word |= u32::from(rt);
    word
}

/// TBZ `rt, #bit, .+ rel_insns * 4`.
pub fn tbz(buf: &mut CodeBuffer, rt: u8, bit: u32, rel_insns: i32) {
    buf.emit_u32(tbz_tbnz_word(false, rt, bit, rel_insns));
}

/// TBNZ `rt, #bit, .+ rel_insns * 4`.
pub fn tbnz(buf: &mut CodeBuffer, rt: u8, bit: u32, rel_insns: i32) {
    buf.emit_u32(tbz_tbnz_word(true, rt, bit, rel_insns));
}

/// Unconditional branch (register) family: BR/BLR/RET share this
/// layout, differing only in the `opc` field.
fn branch_reg_word(opc: u32, rn: u8) -> u32 {
    0xd600_0000 | (opc << 21) | (0x1f << 16) | (u32::from(rn) << 5)
}

/// BR `rn`.
pub fn br(buf: &mut CodeBuffer, rn: u8) {
    buf.emit_u32(branch_reg_word(0, rn));
}

/// BLR `rn`.
pub fn blr(buf: &mut CodeBuffer, rn: u8) {
    buf.emit_u32(branch_reg_word(1, rn));
}

/// RET `rn`.
pub fn ret(buf: &mut CodeBuffer, rn: u8) {
    buf.emit_u32(branch_reg_word(2, rn));
}

/// RET with the implicit X30 (LR) operand.
pub fn ret_lr(buf: &mut CodeBuffer) {
    ret(buf, 30);
}

/// NOP.
pub fn nop(buf: &mut CodeBuffer) {
    buf.emit_u32(0xd503_201f);
}

/// Which immediate field a forward-referenced branch uses, for
/// `patch_branch` and `branch_range`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchKind {
    /// B/BL: bits [25:0], instruction-offset units.
    Imm26,
    /// B.cond/CBZ/CBNZ: bits [23:5], instruction-offset units.
    Imm19,
    /// TBZ/TBNZ: bits [18:5], instruction-offset units.
    Imm14,
}

/// Inclusive byte-displacement bounds a branch of `kind` can reach.
pub fn branch_range(kind: BranchKind) -> (i64, i64) {
    match kind {
        BranchKind::Imm26 => (-(1i64 << 27), (1i64 << 27) - 4),
        BranchKind::Imm19 => (-(1i64 << 20), (1i64 << 20) - 4),
        BranchKind::Imm14 => (-(1i64 << 15), (1i64 << 15) - 4),
    }
}

/// Patch the offset field of the branch already emitted at byte
/// offset `at` so that its target becomes byte offset `target`.
/// Only the immediate field named by `kind` changes; the opcode,
/// register and condition bits stay as originally emitted.  Used by
/// the register allocator to resolve a label use recorded before
/// the label was bound.
pub fn patch_branch(
    buf: &CodeBuffer,
    at: usize,
    kind: BranchKind,
    target: usize,
) {
    let disp = target as i64 - at as i64;
    debug_assert!(disp % 4 == 0, "branch target not insn-aligned");
    let (lo, hi) = branch_range(kind);
    debug_assert!((lo..=hi).contains(&disp), "branch target out of range");
    let rel_insns = (disp / 4) as u32;
    let (mask, field) = match kind {
        BranchKind::Imm26 => (0x03ff_ffffu32, rel_insns & 0x03ff_ffff),
        BranchKind::Imm19 => (0x00ff_ffe0u32, (rel_insns & 0x0007_ffff) << 5),
        BranchKind::Imm14 => (0x0007_ffe0u32, (rel_insns & 0x0000_3fff) << 5),
    };
    let old = buf.read_u32(at);
    buf.patch_u32(at, (old & !mask) | field);
}
