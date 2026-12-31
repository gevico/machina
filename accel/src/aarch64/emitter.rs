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

/// Shift type for shifted-register ALU/logical encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ShiftKind {
    Lsl = 0,
    Lsr = 1,
    Asr = 2,
}

/// ADD (shifted register) `rd, rn, rm, <shift> #amount`.
pub fn add_reg_shift(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    kind: ShiftKind,
    amount: u32,
) {
    let word = add_sub_reg_word(sf, false, false, rd, rn, rm)
        | ((kind as u32) << 22)
        | ((amount & 0x3f) << 10);
    buf.emit_u32(word);
}

/// SUB (shifted register) `rd, rn, rm, <shift> #amount`.
pub fn sub_reg_shift(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    kind: ShiftKind,
    amount: u32,
) {
    let word = add_sub_reg_word(sf, true, false, rd, rn, rm)
        | ((kind as u32) << 22)
        | ((amount & 0x3f) << 10);
    buf.emit_u32(word);
}

/// ADD (shifted register) `rd, rn, rm, lsl #shift`.
pub fn add_reg_lsl(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    shift: u32,
) {
    let word =
        add_sub_reg_word(sf, false, false, rd, rn, rm) | ((shift & 0x3f) << 10);
    buf.emit_u32(word);
}

/// SUB (shifted register) `rd, rn, rm`.
pub fn sub_reg(buf: &mut CodeBuffer, sf: bool, rd: u8, rn: u8, rm: u8) {
    let word = add_sub_reg_word(sf, true, false, rd, rn, rm);
    buf.emit_u32(word);
}

/// NEG (shifted register): SUB `rd, XZR, rm`.
pub fn neg(buf: &mut CodeBuffer, sf: bool, rd: u8, rm: u8) {
    let word = add_sub_reg_word(sf, true, false, rd, 31, rm);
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

/// AND (shifted register) `rd, rn, rm, <shift> #amount`.
pub fn and_reg_shift(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    kind: ShiftKind,
    amount: u32,
) {
    let word = logical_reg_word(0x0a00_0000, sf, rd, rn, rm)
        | ((kind as u32) << 22)
        | ((amount & 0x3f) << 10);
    buf.emit_u32(word);
}

/// ORR (shifted register) `rd, rn, rm, <shift> #amount`.
pub fn orr_reg_shift(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    kind: ShiftKind,
    amount: u32,
) {
    let word = logical_reg_word(0x2a00_0000, sf, rd, rn, rm)
        | ((kind as u32) << 22)
        | ((amount & 0x3f) << 10);
    buf.emit_u32(word);
}

/// EOR (shifted register) `rd, rn, rm, <shift> #amount`.
pub fn eor_reg_shift(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    kind: ShiftKind,
    amount: u32,
) {
    let word = logical_reg_word(0x4a00_0000, sf, rd, rn, rm)
        | ((kind as u32) << 22)
        | ((amount & 0x3f) << 10);
    buf.emit_u32(word);
}

/// EOR (shifted register) `rd, rn, rm, lsr #shift`.
pub fn eor_reg_lsr(
    buf: &mut CodeBuffer,
    sf: bool,
    rd: u8,
    rn: u8,
    rm: u8,
    shift: u32,
) {
    let word = logical_reg_word(0x4a00_0000, sf, rd, rn, rm)
        | (0b01 << 22)
        | ((shift & 0x3f) << 10);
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

/// UXTW `xd, wn`: zero-extend bits [31:0] into a 64-bit `xd`,
/// UBFM alias.
pub fn uxtw(buf: &mut CodeBuffer, rd: u8, rn: u8) {
    ubfm(buf, true, rd, rn, 0, 31);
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
    buf.patch_scope(at, 4, |buf| {
        let old = buf.read_u32(at);
        buf.patch_u32(at, (old & !mask) | field);
    });
}

// -- Loads and stores --
//
// Every `offset_bytes`/`imm_bytes` argument below is a plain byte
// count; the immediate field actually encoded into the
// instruction is scaled by the access width, so callers never do
// that scaling themselves.

/// Access width for the load/store register family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemSize {
    B,
    H,
    W,
    X,
}

impl MemSize {
    /// Access width in bytes.
    pub fn bytes(self) -> u32 {
        1 << self.scale()
    }

    /// log2 of the access width; also the instruction's `size`
    /// field value.
    pub fn scale(self) -> u32 {
        match self {
            MemSize::B => 0,
            MemSize::H => 1,
            MemSize::W => 2,
            MemSize::X => 3,
        }
    }
}

/// Load/store register (unsigned immediate) word, with `imm12`
/// already scaled by the access width.
fn ldst_uimm_word(size: MemSize, opc: u32, rt: u8, rn: u8, imm12: u32) -> u32 {
    let mut word = 0x3900_0000u32;
    word |= size.scale() << 30;
    word |= opc << 22;
    word |= (imm12 & 0xfff) << 10;
    word |= u32::from(rn) << 5;
    word |= u32::from(rt);
    word
}

/// Validate and emit a scaled unsigned 12-bit offset: `false` and
/// nothing emitted when `offset_bytes` is not a multiple of
/// `size`'s width or does not fit the 12-bit scaled field, so the
/// caller can fall back to a computed address.
fn emit_ldst_uimm(
    buf: &mut CodeBuffer,
    size: MemSize,
    opc: u32,
    rt: u8,
    rn: u8,
    offset_bytes: u32,
) -> bool {
    let width = size.bytes();
    if !offset_bytes.is_multiple_of(width) {
        return false;
    }
    let imm12 = offset_bytes / width;
    if imm12 > 0xfff {
        return false;
    }
    buf.emit_u32(ldst_uimm_word(size, opc, rt, rn, imm12));
    true
}

/// LDR `rt, [rn, #offset_bytes]`: unsigned scaled 12-bit offset,
/// zero-extended.  See [`emit_ldst_uimm`] for the `false` case.
pub fn ldr(
    buf: &mut CodeBuffer,
    size: MemSize,
    rt: u8,
    rn: u8,
    offset_bytes: u32,
) -> bool {
    emit_ldst_uimm(buf, size, 1, rt, rn, offset_bytes)
}

/// STR `rt, [rn, #offset_bytes]`: unsigned scaled 12-bit offset.
/// See [`emit_ldst_uimm`] for the `false` case.
pub fn str_(
    buf: &mut CodeBuffer,
    size: MemSize,
    rt: u8,
    rn: u8,
    offset_bytes: u32,
) -> bool {
    emit_ldst_uimm(buf, size, 0, rt, rn, offset_bytes)
}

/// LDRSB/LDRSH/LDRSW `rt, [rn, #offset_bytes]`: unsigned scaled
/// 12-bit offset, sign-extended.  `sf` picks a 32- or 64-bit
/// destination; `size` must be `B`, `H`, or `W`, and `LDRSW` (`W`)
/// only has the 64-bit form, so `sf` must be `true` when `size` is
/// `W`.  See [`emit_ldst_uimm`] for the `false` case.
pub fn ldrs(
    buf: &mut CodeBuffer,
    size: MemSize,
    sf: bool,
    rt: u8,
    rn: u8,
    offset_bytes: u32,
) -> bool {
    debug_assert!(size != MemSize::X);
    debug_assert!(size != MemSize::W || sf);
    let opc = if sf { 2 } else { 3 };
    emit_ldst_uimm(buf, size, opc, rt, rn, offset_bytes)
}

/// Load/store register (unscaled immediate) word.
fn ldst_unscaled_word(
    size: MemSize,
    opc: u32,
    rt: u8,
    rn: u8,
    imm9: i32,
) -> u32 {
    let mut word = 0x3800_0000u32;
    word |= size.scale() << 30;
    word |= opc << 22;
    word |= ((imm9 as u32) & 0x1ff) << 12;
    word |= u32::from(rn) << 5;
    word |= u32::from(rt);
    word
}

/// Validate and emit an unscaled signed 9-bit offset: `false` and
/// nothing emitted when `offset_bytes` is outside `[-256, 255]`.
fn emit_ldst_unscaled(
    buf: &mut CodeBuffer,
    size: MemSize,
    opc: u32,
    rt: u8,
    rn: u8,
    offset_bytes: i32,
) -> bool {
    if !(-256..256).contains(&offset_bytes) {
        return false;
    }
    buf.emit_u32(ldst_unscaled_word(size, opc, rt, rn, offset_bytes));
    true
}

/// LDUR `rt, [rn, #offset_bytes]`: unscaled signed 9-bit offset,
/// zero-extended.  See [`emit_ldst_unscaled`] for the `false` case.
pub fn ldur(
    buf: &mut CodeBuffer,
    size: MemSize,
    rt: u8,
    rn: u8,
    offset_bytes: i32,
) -> bool {
    emit_ldst_unscaled(buf, size, 1, rt, rn, offset_bytes)
}

/// STUR `rt, [rn, #offset_bytes]`: unscaled signed 9-bit offset.
/// See [`emit_ldst_unscaled`] for the `false` case.
pub fn stur(
    buf: &mut CodeBuffer,
    size: MemSize,
    rt: u8,
    rn: u8,
    offset_bytes: i32,
) -> bool {
    emit_ldst_unscaled(buf, size, 0, rt, rn, offset_bytes)
}

/// LDURSB/LDURSH/LDURSW `rt, [rn, #offset_bytes]`: unscaled signed
/// 9-bit offset, sign-extended.  Same `size`/`sf` constraints as
/// [`ldrs`]; see [`emit_ldst_unscaled`] for the `false` case.
pub fn ldurs(
    buf: &mut CodeBuffer,
    size: MemSize,
    sf: bool,
    rt: u8,
    rn: u8,
    offset_bytes: i32,
) -> bool {
    debug_assert!(size != MemSize::X);
    debug_assert!(size != MemSize::W || sf);
    let opc = if sf { 2 } else { 3 };
    emit_ldst_unscaled(buf, size, opc, rt, rn, offset_bytes)
}

/// Load/store register (register offset) word, the LSL/no-extend
/// form (`option = 0b011`) clang emits for a 64-bit index register
/// in `[rn, rm]` and `[rn, rm, lsl #n]`.  `scaled` sets the shift
/// amount to the access size's log2 scale; otherwise the shift is
/// 0.
fn ldst_reg_word(
    size: MemSize,
    opc: u32,
    rt: u8,
    rn: u8,
    rm: u8,
    scaled: bool,
) -> u32 {
    let mut word = 0x3820_0800u32;
    word |= size.scale() << 30;
    word |= opc << 22;
    word |= u32::from(rm) << 16;
    word |= 0b011 << 13;
    if scaled {
        word |= 1 << 12;
    }
    word |= u32::from(rn) << 5;
    word |= u32::from(rt);
    word
}

/// LDR `rt, [rn, rm]`, or `[rn, rm, lsl #n]` when `scaled` (`n` is
/// the access size's log2 scale); zero-extended.
pub fn ldr_reg(
    buf: &mut CodeBuffer,
    size: MemSize,
    rt: u8,
    rn: u8,
    rm: u8,
    scaled: bool,
) {
    buf.emit_u32(ldst_reg_word(size, 1, rt, rn, rm, scaled));
}

/// STR `rt, [rn, rm]`, or `[rn, rm, lsl #n]` when `scaled`.
pub fn str_reg(
    buf: &mut CodeBuffer,
    size: MemSize,
    rt: u8,
    rn: u8,
    rm: u8,
    scaled: bool,
) {
    buf.emit_u32(ldst_reg_word(size, 0, rt, rn, rm, scaled));
}

/// LDRSB/LDRSH/LDRSW `rt, [rn, rm]`, or `[rn, rm, lsl #n]` when
/// `scaled`; sign-extended.  Same `size`/`sf` constraints as
/// [`ldrs`].
pub fn ldrs_reg(
    buf: &mut CodeBuffer,
    size: MemSize,
    sf: bool,
    rt: u8,
    rn: u8,
    rm: u8,
    scaled: bool,
) {
    debug_assert!(size != MemSize::X);
    debug_assert!(size != MemSize::W || sf);
    let opc = if sf { 2 } else { 3 };
    buf.emit_u32(ldst_reg_word(size, opc, rt, rn, rm, scaled));
}

/// Addressing mode for [`stp`]/[`ldp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairKind {
    /// `[rn, #imm]`: base register unchanged.
    SignedOffset,
    /// `[rn, #imm]!`: base register updated before the access.
    PreIndex,
    /// `[rn], #imm`: base register updated after the access.
    PostIndex,
}

impl PairKind {
    fn mode(self) -> u32 {
        match self {
            PairKind::SignedOffset => 0b010,
            PairKind::PreIndex => 0b011,
            PairKind::PostIndex => 0b001,
        }
    }
}

/// Load/store pair of general registers word, with `imm7` already
/// scaled by the access width.
fn ldst_pair_word(
    sf: bool,
    l: bool,
    kind: PairKind,
    (rt1, rt2): (u8, u8),
    rn: u8,
    imm7: u32,
) -> u32 {
    let mut word = 0x2800_0000u32;
    if sf {
        word |= 1 << 31;
    }
    word |= kind.mode() << 23;
    if l {
        word |= 1 << 22;
    }
    word |= (imm7 & 0x7f) << 15;
    word |= u32::from(rt2) << 10;
    word |= u32::from(rn) << 5;
    word |= u32::from(rt1);
    word
}

/// Validate and emit a pair load/store: `false` and nothing
/// emitted when `imm_bytes` is not a multiple of the pair's access
/// width (4 for 32-bit, 8 for 64-bit) or does not fit the signed
/// 7-bit scaled field, so the caller can fall back to a computed
/// address.
fn emit_ldst_pair(
    buf: &mut CodeBuffer,
    sf: bool,
    l: bool,
    kind: PairKind,
    rt: (u8, u8),
    rn: u8,
    imm_bytes: i32,
) -> bool {
    let width = if sf { 8 } else { 4 };
    if imm_bytes % width != 0 {
        return false;
    }
    let scaled = imm_bytes / width;
    if !(-64..64).contains(&scaled) {
        return false;
    }
    let imm7 = (scaled as u32) & 0x7f;
    buf.emit_u32(ldst_pair_word(sf, l, kind, rt, rn, imm7));
    true
}

/// STP `rt1, rt2, [rn{, #imm_bytes}]` per `kind`.  `imm_bytes` is
/// in bytes; the encoded field is scaled by the pair's access
/// width (4 or 8 bytes).  See [`emit_ldst_pair`] for the `false`
/// case.
pub fn stp(
    buf: &mut CodeBuffer,
    sf: bool,
    rt1: u8,
    rt2: u8,
    rn: u8,
    imm_bytes: i32,
    kind: PairKind,
) -> bool {
    emit_ldst_pair(buf, sf, false, kind, (rt1, rt2), rn, imm_bytes)
}

/// LDP `rt1, rt2, [rn{, #imm_bytes}]`, same shape as [`stp`].
pub fn ldp(
    buf: &mut CodeBuffer,
    sf: bool,
    rt1: u8,
    rt2: u8,
    rn: u8,
    imm_bytes: i32,
    kind: PairKind,
) -> bool {
    emit_ldst_pair(buf, sf, true, kind, (rt1, rt2), rn, imm_bytes)
}

// The encoders below take an explicit vector-register operand,
// but the backend only ever reserves one: `regs::VTMP0` is the
// scratch vector register for general-to-vector round trips
// (e.g. the FMOV/CNT/ADDV population-count sequence), since
// AArch64 has no general-register popcount instruction.

/// Inner-shareable memory-barrier domain for [`dmb`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarrierDomain {
    /// Full inner-shareable barrier (loads and stores).
    Ish,
    /// Inner-shareable barrier, loads only.
    Ishld,
    /// Inner-shareable barrier, stores only.
    Ishst,
}

impl BarrierDomain {
    /// The `CRm` field value selecting this domain.
    fn crm(self) -> u32 {
        match self {
            BarrierDomain::Ish => 0xb,
            BarrierDomain::Ishld => 0x9,
            BarrierDomain::Ishst => 0xa,
        }
    }
}

/// DMB `domain`: data memory barrier.
pub fn dmb(buf: &mut CodeBuffer, domain: BarrierDomain) {
    buf.emit_u32(0xd503_3000 | (domain.crm() << 8) | 0xbf);
}

/// ISB SY: instruction synchronization barrier.
pub fn isb(buf: &mut CodeBuffer) {
    buf.emit_u32(0xd503_3fdf);
}

/// FMOV `rd, vn` (64-bit): move the low 64 bits of vector
/// register `vn` to general register `rd`.
pub fn fmov_d_to_x(buf: &mut CodeBuffer, rd: u8, vn: u8) {
    buf.emit_u32(0x9e66_0000 | (u32::from(vn) << 5) | u32::from(rd));
}

/// FMOV `vd, rn` (64-bit): move general register `rn` to the
/// low 64 bits of vector register `vd`.
pub fn fmov_x_to_d(buf: &mut CodeBuffer, vd: u8, rn: u8) {
    buf.emit_u32(0x9e67_0000 | (u32::from(rn) << 5) | u32::from(vd));
}

/// CNT `Vd.8B, Vn.8B`: per-byte population count across 8 bytes.
pub fn cnt_8b(buf: &mut CodeBuffer, vd: u8, vn: u8) {
    buf.emit_u32(0x0e20_5800 | (u32::from(vn) << 5) | u32::from(vd));
}

/// ADDV `Bd, Vn.8B`: add the 8 bytes of `vn` into scalar `Bd`.
pub fn addv_b(buf: &mut CodeBuffer, vd: u8, vn: u8) {
    buf.emit_u32(0x0e31_b800 | (u32::from(vn) << 5) | u32::from(vd));
}

/// Load/store register, SIMD&FP 64-bit (D register) unsigned
/// immediate word, with `imm12` already scaled by 8.
fn ldst_uimm_d_word(opc: u32, vt: u8, rn: u8, imm12: u32) -> u32 {
    let mut word = 0xfd00_0000u32;
    word |= opc << 22;
    word |= (imm12 & 0xfff) << 10;
    word |= u32::from(rn) << 5;
    word |= u32::from(vt);
    word
}

/// Validate and emit a scaled unsigned 12-bit offset for the
/// 64-bit D-register load/store forms below: `false` and
/// nothing emitted when `offset_bytes` is not a multiple of 8
/// or does not fit the 12-bit scaled field.
fn emit_ldst_uimm_d(
    buf: &mut CodeBuffer,
    opc: u32,
    vt: u8,
    rn: u8,
    offset_bytes: u32,
) -> bool {
    if !offset_bytes.is_multiple_of(8) {
        return false;
    }
    let imm12 = offset_bytes / 8;
    if imm12 > 0xfff {
        return false;
    }
    buf.emit_u32(ldst_uimm_d_word(opc, vt, rn, imm12));
    true
}

/// LDR `vt, [rn, #offset_bytes]` (64-bit D register): unsigned
/// scaled 12-bit offset.  See [`emit_ldst_uimm_d`] for the
/// `false` case.
pub fn ldr_d(buf: &mut CodeBuffer, vt: u8, rn: u8, offset_bytes: u32) -> bool {
    emit_ldst_uimm_d(buf, 1, vt, rn, offset_bytes)
}

/// STR `vt, [rn, #offset_bytes]` (64-bit D register): unsigned
/// scaled 12-bit offset.  See [`emit_ldst_uimm_d`] for the
/// `false` case.
pub fn str_d(buf: &mut CodeBuffer, vt: u8, rn: u8, offset_bytes: u32) -> bool {
    emit_ldst_uimm_d(buf, 0, vt, rn, offset_bytes)
}

/// Scalar IEEE-754 floating-point instructions (S for `!is_f64`, D for `is_f64`).
fn fp_ftype(is_f64: bool) -> u32 {
    if is_f64 {
        1 << 22
    } else {
        0
    }
}

/// FMOV `sd, wn` (32-bit): move low 32 bits of GPR `rn` into scalar `Sd`.
pub fn fmov_w_to_s(buf: &mut CodeBuffer, vd: u8, rn: u8) {
    buf.emit_u32(0x1e27_0000 | (u32::from(rn) << 5) | u32::from(vd));
}

/// FMOV `wd, sn` (32-bit): move scalar `Sn` into low 32 bits of GPR `rd`.
pub fn fmov_s_to_w(buf: &mut CodeBuffer, rd: u8, vn: u8) {
    buf.emit_u32(0x1e26_0000 | (u32::from(vn) << 5) | u32::from(rd));
}

/// FADD `vd, vn, vm` (scalar f32/f64).
pub fn fadd(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x1e20_2800
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FSUB `vd, vn, vm` (scalar f32/f64).
pub fn fsub(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x1e20_3800
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FMUL `vd, vn, vm` (scalar f32/f64).
pub fn fmul(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x1e20_0800
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FDIV `vd, vn, vm` (scalar f32/f64).
pub fn fdiv(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x1e20_1800
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FSQRT `vd, vn` (scalar f32/f64).
pub fn fsqrt(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8) {
    buf.emit_u32(
        0x1e21_c000 | fp_ftype(is_f64) | (u32::from(vn) << 5) | u32::from(vd),
    );
}

/// FNEG `vd, vn` (scalar f32/f64, bitwise sign flip, never raises exceptions).
pub fn fneg(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8) {
    buf.emit_u32(
        0x1e21_4000 | fp_ftype(is_f64) | (u32::from(vn) << 5) | u32::from(vd),
    );
}

/// FMADD `vd, vn, vm, va`: `va + (vn * vm)` (scalar f32/f64).
pub fn fmadd(
    buf: &mut CodeBuffer,
    is_f64: bool,
    vd: u8,
    vn: u8,
    vm: u8,
    va: u8,
) {
    buf.emit_u32(
        0x1f00_0000
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(va) << 10)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FMSUB `vd, vn, vm, va`: `va - (vn * vm)` (scalar f32/f64).
pub fn fmsub(
    buf: &mut CodeBuffer,
    is_f64: bool,
    vd: u8,
    vn: u8,
    vm: u8,
    va: u8,
) {
    buf.emit_u32(
        0x1f00_8000
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(va) << 10)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FCMP `vn, vm` (scalar f32/f64, quiet compare; sets NZCV, V=1 iff NaN).
pub fn fcmp(buf: &mut CodeBuffer, is_f64: bool, vn: u8, vm: u8) {
    buf.emit_u32(
        0x1e20_2000
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5),
    );
}

/// MRS `rd, FPCR`: read floating-point control register.
pub fn mrs_fpcr(buf: &mut CodeBuffer, rd: u8) {
    buf.emit_u32(0xd53b_4400 | u32::from(rd));
}

/// MSR `FPCR, rt`: write floating-point control register.
pub fn msr_fpcr(buf: &mut CodeBuffer, rt: u8) {
    buf.emit_u32(0xd51b_4400 | u32::from(rt));
}

/// MSR `FPCR, XZR`: set RN rounding, FZ=0, DN=0, and untrapped exceptions.
pub fn msr_fpcr_xzr(buf: &mut CodeBuffer) {
    buf.emit_u32(0xd51b_441f);
}

/// MRS `rd, FPSR`: read floating-point status register.
pub fn mrs_fpsr(buf: &mut CodeBuffer, rd: u8) {
    buf.emit_u32(0xd53b_4420 | u32::from(rd));
}

/// MSR `FPSR, XZR`: clear sticky floating-point exception flags.
pub fn msr_fpsr_xzr(buf: &mut CodeBuffer) {
    buf.emit_u32(0xd51b_443f);
}

/// LDR `Qt, [rn, #offset_bytes]` (128-bit Q register, 16-byte aligned).
pub fn ldr_q(buf: &mut CodeBuffer, vt: u8, rn: u8, offset_bytes: u32) -> bool {
    if !offset_bytes.is_multiple_of(16) {
        return false;
    }
    let imm12 = offset_bytes / 16;
    if imm12 > 0xfff {
        return false;
    }
    buf.emit_u32(
        0x3dc0_0000 | (imm12 << 10) | (u32::from(rn) << 5) | u32::from(vt),
    );
    true
}

/// STR `Qt, [rn, #offset_bytes]` (128-bit Q register, 16-byte aligned).
pub fn str_q(buf: &mut CodeBuffer, vt: u8, rn: u8, offset_bytes: u32) -> bool {
    if !offset_bytes.is_multiple_of(16) {
        return false;
    }
    let imm12 = offset_bytes / 16;
    if imm12 > 0xfff {
        return false;
    }
    buf.emit_u32(
        0x3d80_0000 | (imm12 << 10) | (u32::from(rn) << 5) | u32::from(vt),
    );
    true
}

/// ADD `Vd.<T>, Vn.<T>, Vm.<T>` (128-bit, `size`: 0=16B, 1=8H, 2=4S, 3=2D).
pub fn add_v128(buf: &mut CodeBuffer, size: u32, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x4e20_8400
            | ((size & 3) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// SUB `Vd.<T>, Vn.<T>, Vm.<T>` (128-bit, `size`: 0=16B, 1=8H, 2=4S, 3=2D).
pub fn sub_v128(buf: &mut CodeBuffer, size: u32, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x6e20_8400
            | ((size & 3) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// MUL `Vd.<T>, Vn.<T>, Vm.<T>` (128-bit, `size`: 0=16B, 1=8H, 2=4S).
pub fn mul_v128(buf: &mut CodeBuffer, size: u32, vd: u8, vn: u8, vm: u8) {
    debug_assert!(size <= 2);
    buf.emit_u32(
        0x4e20_9c00
            | ((size & 3) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// MLA `Vd.<T>, Vn.<T>, Vm.<T>`: `Vd += Vn * Vm` (128-bit, `size`: 0..=2).
pub fn mla_v128(buf: &mut CodeBuffer, size: u32, vd: u8, vn: u8, vm: u8) {
    debug_assert!(size <= 2);
    buf.emit_u32(
        0x4e20_9400
            | ((size & 3) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// MLS `Vd.<T>, Vn.<T>, Vm.<T>`: `Vd -= Vn * Vm` (128-bit, `size`: 0..=2).
pub fn mls_v128(buf: &mut CodeBuffer, size: u32, vd: u8, vn: u8, vm: u8) {
    debug_assert!(size <= 2);
    buf.emit_u32(
        0x6e20_9400
            | ((size & 3) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// AND `Vd.16B, Vn.16B, Vm.16B`.
pub fn and_v128(buf: &mut CodeBuffer, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x4e20_1c00
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// ORR `Vd.16B, Vn.16B, Vm.16B`.
pub fn orr_v128(buf: &mut CodeBuffer, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x4ea0_1c00
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// EOR `Vd.16B, Vn.16B, Vm.16B`.
pub fn eor_v128(buf: &mut CodeBuffer, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x6e20_1c00
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// MOV `Vd.16B, Vn.16B` (encoded as `ORR Vd.16B, Vn.16B, Vn.16B`).
pub fn mov_v128(buf: &mut CodeBuffer, vd: u8, vn: u8) {
    orr_v128(buf, vd, vn, vn);
}

/// FMINNM scalar: `minNum(vn, vm)` (`is_f64`: `D` vs `S`).
pub fn fminnm(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x1e20_7800
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FMAXNM scalar: `maxNum(vn, vm)` (`is_f64`: `D` vs `S`).
pub fn fmaxnm(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x1e20_6800
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FCMPE scalar: signaling compare `vn` vs `vm` (raises NV on any NaN).
pub fn fcmpe(buf: &mut CodeBuffer, is_f64: bool, vn: u8, vm: u8) {
    buf.emit_u32(
        0x1e20_2010
            | fp_ftype(is_f64)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5),
    );
}

/// FCVT `Dd, Sn`: convert f32 to f64.
pub fn fcvt_d_s(buf: &mut CodeBuffer, vd: u8, vn: u8) {
    buf.emit_u32(0x1e22_c000 | (u32::from(vn) << 5) | u32::from(vd));
}

/// FCVT `Sd, Dn`: convert f64 to f32.
pub fn fcvt_s_d(buf: &mut CodeBuffer, vd: u8, vn: u8) {
    buf.emit_u32(0x1e62_4000 | (u32::from(vn) << 5) | u32::from(vd));
}

/// SCVTF scalar: convert signed GPR (`sf`: X vs W) to FP (`is_f64`: D vs S).
pub fn scvtf(buf: &mut CodeBuffer, sf: bool, is_f64: bool, vd: u8, rn: u8) {
    buf.emit_u32(
        0x1e22_0000
            | (u32::from(sf) << 31)
            | fp_ftype(is_f64)
            | (u32::from(rn) << 5)
            | u32::from(vd),
    );
}

/// UCVTF scalar: convert unsigned GPR (`sf`: X vs W) to FP (`is_f64`: D vs S).
pub fn ucvtf(buf: &mut CodeBuffer, sf: bool, is_f64: bool, vd: u8, rn: u8) {
    buf.emit_u32(
        0x1e23_0000
            | (u32::from(sf) << 31)
            | fp_ftype(is_f64)
            | (u32::from(rn) << 5)
            | u32::from(vd),
    );
}

/// FCVTNS / FCVTNU / FCVTZS / FCVTZU scalar float-to-integer conversion.
pub fn fcvt_to_int(
    buf: &mut CodeBuffer,
    sf: bool,
    is_f64: bool,
    unsigned: bool,
    rtz: bool,
    rd: u8,
    vn: u8,
) {
    let base = match (rtz, unsigned) {
        (false, false) => 0x1e20_0000u32, // FCVTNS
        (false, true) => 0x1e21_0000u32,  // FCVTNU
        (true, false) => 0x1e38_0000u32,  // FCVTZS
        (true, true) => 0x1e39_0000u32,   // FCVTZU
    };
    buf.emit_u32(
        base | (u32::from(sf) << 31)
            | fp_ftype(is_f64)
            | (u32::from(vn) << 5)
            | u32::from(rd),
    );
}

/// FADD `Vd.{4S,2D}, Vn, Vm`.
pub fn fadd_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x4e20_d400
            | (u32::from(is_f64) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FSUB `Vd.{4S,2D}, Vn, Vm`.
pub fn fsub_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x4ea0_d400
            | (u32::from(is_f64) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FMUL `Vd.{4S,2D}, Vn, Vm`.
pub fn fmul_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x6e20_dc00
            | (u32::from(is_f64) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FDIV `Vd.{4S,2D}, Vn, Vm`.
pub fn fdiv_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x6e20_fc00
            | (u32::from(is_f64) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FSQRT `Vd.{4S,2D}, Vn`.
pub fn fsqrt_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8) {
    buf.emit_u32(
        0x6ea1_f800
            | (u32::from(is_f64) << 22)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FMLA `Vd.{4S,2D}, Vn, Vm`: `Vd += Vn * Vm`.
pub fn fmla_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x4e20_cc00
            | (u32::from(is_f64) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FMLS `Vd.{4S,2D}, Vn, Vm`: `Vd -= Vn * Vm`.
pub fn fmls_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x4ea0_cc00
            | (u32::from(is_f64) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FNEG `Vd.{4S,2D}, Vn`.
pub fn fneg_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8) {
    buf.emit_u32(
        0x6ea0_f800
            | (u32::from(is_f64) << 22)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FABS `Vd.{4S,2D}, Vn`.
pub fn fabs_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8) {
    buf.emit_u32(
        0x4ea0_f800
            | (u32::from(is_f64) << 22)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// FCMEQ `Vd.{4S,2D}, Vn, Vm`.
pub fn fcmeq_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x4e20_e400
            | (u32::from(is_f64) << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// CMHS `Vd.{4S,2D}, Vn, Vm`: unsigned `Vn >= Vm`.
pub fn cmhs_v128(buf: &mut CodeBuffer, is_f64: bool, vd: u8, vn: u8, vm: u8) {
    let sz = if is_f64 { 3u32 } else { 2u32 };
    buf.emit_u32(
        0x6e20_3c00
            | (sz << 22)
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// BSL `Vd.16B, Vn.16B, Vm.16B`: bitwise select `(Vn & Vd) | (Vm & !Vd)`.
pub fn bsl_v128(buf: &mut CodeBuffer, vd: u8, vn: u8, vm: u8) {
    buf.emit_u32(
        0x6e60_1c00
            | (u32::from(vm) << 16)
            | (u32::from(vn) << 5)
            | u32::from(vd),
    );
}

/// DUP `Vd.{4S,2D}, rn`: broadcast W/X register to all lanes.
pub fn dup_v128_gpr(buf: &mut CodeBuffer, is_f64: bool, vd: u8, rn: u8) {
    let imm5 = if is_f64 { 0x08u32 } else { 0x04u32 };
    buf.emit_u32(
        0x4e00_0c00 | (imm5 << 16) | (u32::from(rn) << 5) | u32::from(vd),
    );
}

/// UMAXV `Sd, Vn.4S`: horizontal unsigned max across four 32-bit lanes.
pub fn umaxv_4s(buf: &mut CodeBuffer, vd: u8, vn: u8) {
    buf.emit_u32(0x6eb0_a800 | (u32::from(vn) << 5) | u32::from(vd));
}

/// ADDP `Dd, Vn.2D`: pairwise add of two 64-bit lanes into scalar `Dd`.
pub fn addp_2d(buf: &mut CodeBuffer, vd: u8, vn: u8) {
    buf.emit_u32(0x5ef1_b800 | (u32::from(vn) << 5) | u32::from(vd));
}
