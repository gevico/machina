//! AArch64 host code generator.
//!
//! Provides the register sets, frame and env-register setup,
//! and `HostCodeGen` implementation for AArch64 hosts.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::aarch64::constraints::{
    self, ALLOCATABLE_REGS, CALLER_SAVED, CALL_ARG_REGS_NUM, RESERVED_REGS,
    SCRATCH_REG,
};
use crate::aarch64::emitter::{self, BarrierDomain, BranchKind};
use crate::aarch64::regs;
use crate::code_buffer::CodeBuffer;
use crate::constraint::OpConstraint;
use crate::ir::{
    Cond as IrCond, Context, LabelUse, MemOp, Op, Opcode, RegSet, Type,
};
use crate::softmmu::SoftMmuConfig;
use crate::HostCodeGen;

/// Maximum code buffer size addressable by a single `B imm26`
/// (+/-128 MiB reach).
const MAX_CODE_BUFFER_SIZE: usize = 128 * 1024 * 1024;

/// Pair returned by the 128-bit division helpers.
///
/// Under AAPCS64 and the Apple ARM64 ABI, a 16-byte C struct of
/// two `u64` fields is returned directly in `(X0, X1)`.
#[repr(C)]
struct DivRem {
    q: u64,
    r: u64,
}

/// Unsigned 128-by-64 division helper for `DivU2` (I64) when
/// `hi != 0`.
extern "C" fn helper_divu2_i64(lo: u64, hi: u64, d: u64) -> DivRem {
    let n = (u128::from(hi) << 64) | u128::from(lo);
    let d = u128::from(d);
    DivRem {
        q: (n / d) as u64,
        r: (n % d) as u64,
    }
}

/// Signed 128-by-64 division helper for `DivS2` (I64) when `hi`
/// is not the sign-extension of `lo`.
extern "C" fn helper_divs2_i64(lo: u64, hi: u64, d: u64) -> DivRem {
    let n = ((hi as i64 as i128) << 64) | i128::from(lo);
    let d = d as i64 as i128;
    DivRem {
        q: (n / d) as u64,
        r: (n % d) as u64,
    }
}

/// Number of longs in the CPU temp buffer (for spilling),
/// mirroring the x86-64 backend's `CPU_TEMP_BUF_NLONGS`.
const CPU_TEMP_BUF_NLONGS: usize = 512;

/// Space reserved for outgoing helper-call arguments and the
/// SoftMMU slow-path caller-saved register save area (`X0-X15`),
/// mirroring the x86-64 backend's `STATIC_CALL_ARGS_SIZE`.
const STATIC_CALL_ARGS_SIZE: usize = 128;

const _: () = assert!(
    STATIC_CALL_ARGS_SIZE >= CALLER_SAVED.len() * 8,
    "frame save area must fit all caller-saved GPRs"
);

/// Default byte offset of `guest_base` within the CPU env struct
/// (matches `RiscvCpu` and `X86_64CodeGen::new()`).
pub const DEFAULT_GUEST_BASE_OFFSET: i32 = 520;

/// `LabelUse` kind: a B/BL imm26 field, instruction-offset units
/// relative to the branch's own address.
const LABEL_KIND_IMM26: u8 = 0;
/// `LabelUse` kind: a B.cond/CBZ/CBNZ imm19 field.
const LABEL_KIND_IMM19: u8 = 1;
/// `LabelUse` kind: a TBZ/TBNZ imm14 field.
const LABEL_KIND_IMM14: u8 = 2;

/// Byte-swap flag: input is already zero-extended above the
/// swapped width.
const BSWAP_IZ: u32 = 1;
/// Byte-swap flag: zero-extend the swapped result to op width.
const BSWAP_OZ: u32 = 2;
/// Byte-swap flag: sign-extend the swapped result to op width.
const BSWAP_OS: u32 = 4;

fn cond_from_u32(val: u32) -> IrCond {
    match val {
        0 => IrCond::Never,
        1 => IrCond::Always,
        8 => IrCond::Eq,
        9 => IrCond::Ne,
        10 => IrCond::Lt,
        11 => IrCond::Ge,
        12 => IrCond::Le,
        13 => IrCond::Gt,
        14 => IrCond::Ltu,
        15 => IrCond::Geu,
        16 => IrCond::Leu,
        17 => IrCond::Gtu,
        18 => IrCond::TstEq,
        19 => IrCond::TstNe,
        _ => panic!("invalid Cond value: {val}"),
    }
}

/// Map a runtime IR condition to the AArch64 NZCV condition code.
/// Callers handle `Never` and `Always` before calling this.
fn aarch64_cond(cond: IrCond) -> emitter::Cond {
    match cond {
        IrCond::Eq | IrCond::TstEq => emitter::Cond::Eq,
        IrCond::Ne | IrCond::TstNe => emitter::Cond::Ne,
        IrCond::Lt => emitter::Cond::Lt,
        IrCond::Ge => emitter::Cond::Ge,
        IrCond::Le => emitter::Cond::Le,
        IrCond::Gt => emitter::Cond::Gt,
        IrCond::Ltu => emitter::Cond::Lo,
        IrCond::Geu => emitter::Cond::Hs,
        IrCond::Leu => emitter::Cond::Ls,
        IrCond::Gtu => emitter::Cond::Hi,
        IrCond::Never | IrCond::Always => {
            unreachable!("Never/Always must be handled before aarch64_cond")
        }
    }
}

/// Emit `TST a, b` for `TstEq`/`TstNe`, or `CMP a, b` for all
/// other runtime conditions, and return the AArch64 condition.
fn emit_cmp(
    buf: &mut CodeBuffer,
    sf: bool,
    a: u8,
    b: u8,
    cond: IrCond,
) -> emitter::Cond {
    if cond.is_tst() {
        emitter::tst_reg(buf, sf, a, b);
    } else {
        emitter::cmp_reg(buf, sf, a, b);
    }
    aarch64_cond(cond)
}

/// Encode an AArch64 add/sub immediate (`imm12`, optional `lsl #12`, and
/// whether the negated value is used).
fn encode_add_sub_imm(sf: bool, val: u64) -> Option<(u32, bool, bool)> {
    let v = if sf { val } else { val & 0xffff_ffff };
    if v <= 0xfff {
        return Some((v as u32, false, false));
    }
    if (v & !0xfff_000u64) == 0 {
        return Some(((v >> 12) as u32, true, false));
    }
    let neg = if sf {
        v.wrapping_neg()
    } else {
        (v as u32).wrapping_neg() as u64
    };
    if neg <= 0xfff {
        return Some((neg as u32, false, true));
    }
    if (neg & !0xfff_000u64) == 0 {
        return Some(((neg >> 12) as u32, true, true));
    }
    None
}

fn emit_add_sub_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    is_sub: bool,
    rd: u8,
    rn: u8,
    val: u64,
) {
    let (imm12, lsl12, neg) =
        encode_add_sub_imm(sf, val).expect("immediate already validated");
    if is_sub ^ neg {
        emitter::sub_imm(buf, sf, rd, rn, imm12, lsl12);
    } else {
        emitter::add_imm(buf, sf, rd, rn, imm12, lsl12);
    }
}

fn emit_cmp_imm(
    buf: &mut CodeBuffer,
    sf: bool,
    rn: u8,
    val: u64,
    cond: IrCond,
) -> emitter::Cond {
    let (imm12, lsl12, neg) =
        encode_add_sub_imm(sf, val).expect("immediate already validated");
    if neg {
        emitter::cmn_imm(buf, sf, rn, imm12, lsl12);
    } else {
        emitter::cmp_imm(buf, sf, rn, imm12, lsl12);
    }
    aarch64_cond(cond)
}

fn branch_kind_from_label_kind(kind: u8) -> BranchKind {
    match kind {
        LABEL_KIND_IMM26 => BranchKind::Imm26,
        LABEL_KIND_IMM19 => BranchKind::Imm19,
        LABEL_KIND_IMM14 => BranchKind::Imm14,
        _ => panic!("invalid AArch64 LabelUse kind: {kind}"),
    }
}

/// Callee-saved pairs the prologue pushes after FP/LR and the
/// epilogue pops in reverse: X19 (ENV) through X28 (GUEST_BASE),
/// the full AAPCS64 callee-saved GPR range this backend uses.
const FRAME_SAVE_PAIRS: [(u8, u8); 5] = [
    (regs::ENV, regs::X20),
    (regs::X21, regs::X22),
    (regs::X23, regs::X24),
    (regs::X25, regs::X26),
    (regs::X27, regs::GUEST_BASE),
];

/// Stack bytes reserved below the callee-saved pairs for the
/// outgoing helper-call argument area and the CPU temp buffer,
/// rounded up to 16-byte alignment (mirrors the x86-64 backend's
/// `STACK_ADDEND` derivation).
const STACK_ADDEND: usize = {
    let raw = STATIC_CALL_ARGS_SIZE + CPU_TEMP_BUF_NLONGS * 8;
    (raw + 15) & !15
};

/// Stack slot within the reserved frame top for saving/restoring host `FPCR`
/// across native scalar FP regions (disjoint from `STATIC_CALL_ARGS_SIZE` and
/// the spill area `[frame_start, frame_end)`).
const FPCR_SAVE_OFF: i64 =
    (STATIC_CALL_ARGS_SIZE + (CPU_TEMP_BUF_NLONGS - 2) * 8) as i64;

/// STP `r1, r2, [sp, #-16]!`: push one callee-saved pair.
fn push_pair(buf: &mut CodeBuffer, r1: u8, r2: u8) {
    let fits = emitter::stp(
        buf,
        true,
        r1,
        r2,
        regs::SP,
        -16,
        emitter::PairKind::PreIndex,
    );
    debug_assert!(fits, "pair push offset must fit the imm7 field");
}

/// LDP `r1, r2, [sp], #16`: pop one callee-saved pair.
fn pop_pair(buf: &mut CodeBuffer, r1: u8, r2: u8) {
    let fits = emitter::ldp(
        buf,
        true,
        r1,
        r2,
        regs::SP,
        16,
        emitter::PairKind::PostIndex,
    );
    debug_assert!(fits, "pair pop offset must fit the imm7 field");
}

/// Adjust SP by `amount` bytes: subtract when `sub`, else add.
/// Splits into a high (`lsl #12`) instruction and a low
/// instruction when `amount` exceeds a single imm12 field, per
/// the plan's `sub sp, sp, #STACK_ADDEND` note.
fn emit_sp_adjust(buf: &mut CodeBuffer, sub: bool, amount: usize) {
    debug_assert!(
        amount < (1 << 24),
        "stack adjustment does not fit two imm12 instructions"
    );
    let hi = (amount >> 12) as u32;
    let lo = (amount & 0xfff) as u32;
    if hi != 0 {
        if sub {
            emitter::sub_imm(buf, true, regs::SP, regs::SP, hi, true);
        } else {
            emitter::add_imm(buf, true, regs::SP, regs::SP, hi, true);
        }
    }
    if lo != 0 || hi == 0 {
        if sub {
            emitter::sub_imm(buf, true, regs::SP, regs::SP, lo, false);
        } else {
            emitter::add_imm(buf, true, regs::SP, regs::SP, lo, false);
        }
    }
}

/// Access width for a spill load/store of IR type `ty`: the full
/// register for `I64`, otherwise the 32-bit word (matching the
/// x86-64 backend's `rexw = ty == Type::I64` convention).
fn ld_st_size(ty: Type) -> emitter::MemSize {
    if ty == Type::I64 {
        emitter::MemSize::X
    } else {
        emitter::MemSize::W
    }
}

/// Load `[base, #offset]` into `dst` (unsigned / zero-extended):
/// uses scaled imm12 when aligned and in range, unscaled simm9
/// when in `[-256, 255]`, and otherwise materialises `offset`
/// into `tmp` and falls back to register-offset addressing.
fn emit_load_offset_with_tmp(
    buf: &mut CodeBuffer,
    size: emitter::MemSize,
    dst: u8,
    base: u8,
    offset: i64,
    tmp: u8,
) {
    if let Ok(off) = u32::try_from(offset) {
        if emitter::ldr(buf, size, dst, base, off) {
            return;
        }
    }
    if let Ok(off) = i32::try_from(offset) {
        if emitter::ldur(buf, size, dst, base, off) {
            return;
        }
    }
    emitter::mov_imm(buf, true, tmp, offset as u64);
    emitter::ldr_reg(buf, size, dst, base, tmp, false);
}

/// Load `[base, #offset]` into `dst` (unsigned / zero-extended),
/// using `TMP0` when an out-of-range offset needs materialising.
fn emit_load_offset(
    buf: &mut CodeBuffer,
    size: emitter::MemSize,
    dst: u8,
    base: u8,
    offset: i64,
) {
    emit_load_offset_with_tmp(buf, size, dst, base, offset, regs::TMP0);
}

/// Load `[base, #offset]` into `dst` (sign-extended to 32 or 64
/// bits per `sf`), same addressing fallback as
/// [`emit_load_offset`].
fn emit_load_signed_offset(
    buf: &mut CodeBuffer,
    size: emitter::MemSize,
    sf: bool,
    dst: u8,
    base: u8,
    offset: i64,
) {
    if let Ok(off) = u32::try_from(offset) {
        if emitter::ldrs(buf, size, sf, dst, base, off) {
            return;
        }
    }
    if let Ok(off) = i32::try_from(offset) {
        if emitter::ldurs(buf, size, sf, dst, base, off) {
            return;
        }
    }
    emitter::mov_imm(buf, true, regs::TMP0, offset as u64);
    emitter::ldrs_reg(buf, size, sf, dst, base, regs::TMP0, false);
}

/// Store `src` into `[base, #offset]`, same addressing fallback
/// as [`emit_load_offset`].
fn emit_store_offset(
    buf: &mut CodeBuffer,
    size: emitter::MemSize,
    src: u8,
    base: u8,
    offset: i64,
) {
    if let Ok(off) = u32::try_from(offset) {
        if emitter::str_(buf, size, src, base, off) {
            return;
        }
    }
    if let Ok(off) = i32::try_from(offset) {
        if emitter::stur(buf, size, src, base, off) {
            return;
        }
    }
    emitter::mov_imm(buf, true, regs::TMP0, offset as u64);
    emitter::str_reg(buf, size, src, base, regs::TMP0, false);
}

fn mem_size_from_code(size: u16) -> emitter::MemSize {
    match size {
        0 => emitter::MemSize::B,
        1 => emitter::MemSize::H,
        2 => emitter::MemSize::W,
        3 => emitter::MemSize::X,
        _ => unreachable!("invalid MemOp size: {size}"),
    }
}

/// True when the guest-address temp (`op.args[1]`) has `I32` type.
fn qemu_addr_is_i32(ctx: &Context, op: &Op) -> bool {
    let idx = op.args[1];
    (idx.0 as usize) < (ctx.nb_temps() as usize)
        && ctx.temp(idx).ty == Type::I32
}

/// Byte-swap a 16-, 32-, or 64-bit value from `src` into `dst`.
fn emit_bswap_value(buf: &mut CodeBuffer, dst: u8, src: u8, size: u16) {
    match size {
        1 => emitter::rev16(buf, false, dst, src),
        2 => emitter::rev(buf, false, dst, src),
        3 => emitter::rev(buf, true, dst, src),
        _ => unreachable!("bswap requires size 1..=3, got {size}"),
    }
}

/// Emit a guest load from `[base, idx]` into `dst`, applying
/// `memop`'s width, byte-swap, and signedness.
fn emit_qemu_load_indexed(
    buf: &mut CodeBuffer,
    sf: bool,
    dst: u8,
    base: u8,
    idx: u8,
    memop: MemOp,
) {
    let size = memop.size();
    let sign = memop.is_signed();
    let bswap = memop.is_bswap();
    let msize = mem_size_from_code(size);
    if bswap && size > 0 {
        emitter::ldr_reg(buf, msize, dst, base, idx, false);
        emit_bswap_value(buf, dst, dst, size);
        if sign {
            match size {
                1 => emitter::sxth(buf, sf, dst, dst),
                2 => emitter::sxtw(buf, dst, dst),
                3 => {}
                _ => unreachable!(),
            }
        }
    } else if sign && size < 3 {
        let ext_sf = if size == 2 { true } else { sf };
        emitter::ldrs_reg(buf, msize, ext_sf, dst, base, idx, false);
    } else {
        emitter::ldr_reg(buf, msize, dst, base, idx, false);
    }
}

/// Save all caller-saved allocatable GPRs `X0-X15` into the
/// frame's `[SP + 0 .. SP + 128)` save area.
fn emit_save_caller_regs(buf: &mut CodeBuffer) {
    for i in 0..8u8 {
        let fits = emitter::stp(
            buf,
            true,
            i * 2,
            i * 2 + 1,
            regs::SP,
            i32::from(i) * 16,
            emitter::PairKind::SignedOffset,
        );
        debug_assert!(fits);
    }
}

/// Restore all caller-saved allocatable GPRs `X0-X15` from the
/// frame's `[SP + 0 .. SP + 128)` save area.
fn emit_restore_caller_regs(buf: &mut CodeBuffer) {
    for i in 0..8u8 {
        let fits = emitter::ldp(
            buf,
            true,
            i * 2,
            i * 2 + 1,
            regs::SP,
            i32::from(i) * 16,
            emitter::PairKind::SignedOffset,
        );
        debug_assert!(fits);
    }
}

/// Streamlined inline SoftMMU TLB lookup using `TMP0` (X16), `TMP1` (X17),
/// and `GUEST_BASE` (X28, unused as guest_base in SoftMMU mode).
///
/// On fall-through (fast path):
/// - `TMP1` holds `entry.addend` (guaranteed non-MMIO).
/// - When `!cfg.fast_tag_mode`, `TMP0` holds the TLB entry pointer.
fn emit_tlb_lookup(
    buf: &mut CodeBuffer,
    cfg: &SoftMmuConfig,
    addr: u8,
    addr_is_32: bool,
    size_bytes: u32,
    tag_off: usize,
) -> Vec<usize> {
    const TMP2: u8 = regs::GUEST_BASE;

    if cfg.fast_tag_mode {
        // Fast-tag mode folds alignment/cross-page, VPN match, MMIO, and
        // code-page not-dirty checks into a single compare and one branch.
        // 1. Folded TLB index: ((vpn ^ (vpn >> 8)) & index_mask).
        emitter::lsr_imm(buf, !addr_is_32, regs::TMP0, addr, 12);
        emitter::eor_reg_lsr(buf, true, regs::TMP0, regs::TMP0, regs::TMP0, 8);
        if !emitter::and_imm(buf, true, regs::TMP0, regs::TMP0, cfg.index_mask)
        {
            emitter::mov_imm(buf, true, regs::TMP1, cfg.index_mask);
            emitter::and_reg(buf, true, regs::TMP0, regs::TMP0, regs::TMP1);
        }

        // 2. entry_ptr = *(ENV + tlb_ptr_offset) + index * entry_size.
        emit_load_offset_with_tmp(
            buf,
            emitter::MemSize::X,
            TMP2,
            regs::ENV,
            cfg.tlb_ptr_offset as i64,
            regs::TMP1,
        );
        if cfg.entry_size.is_power_of_two() {
            let shift = cfg.entry_size.trailing_zeros();
            emitter::add_reg_lsl(
                buf,
                true,
                regs::TMP0,
                TMP2,
                regs::TMP0,
                shift,
            );
        } else {
            emitter::mov_imm(buf, true, regs::TMP1, cfg.entry_size as u64);
            emitter::mul(buf, true, regs::TMP0, regs::TMP0, regs::TMP1);
            emitter::add_reg(buf, true, regs::TMP0, TMP2, regs::TMP0);
        }

        // 3. Load tag and addend in parallel from the same cache line.
        emit_load_offset_with_tmp(
            buf,
            emitter::MemSize::X,
            TMP2,
            regs::TMP0,
            tag_off as i64,
            regs::TMP1,
        );
        emit_load_offset_with_tmp(
            buf,
            emitter::MemSize::X,
            regs::TMP1,
            regs::TMP0,
            cfg.addend_off as i64,
            regs::TMP1,
        );

        // 4. Combined alignment + page + permission + MMIO/not-dirty check:
        //    mask = !0xfff | (size_bytes - 1).
        let tag_mask = !0xfffu64 | u64::from(size_bytes - 1);
        if addr_is_32 {
            emitter::mov_reg(buf, false, regs::TMP0, addr);
            let ok =
                emitter::and_imm(buf, true, regs::TMP0, regs::TMP0, tag_mask);
            debug_assert!(ok);
        } else {
            let ok = emitter::and_imm(buf, true, regs::TMP0, addr, tag_mask);
            debug_assert!(ok);
        }
        emitter::cmp_reg(buf, true, TMP2, regs::TMP0);
        let br = buf.offset();
        emitter::b_cond(buf, emitter::Cond::Ne, 0);
        return vec![br];
    }

    let mut slow_branches = Vec::with_capacity(3);

    // 1. Cross-page check: (addr & 0xfff) > (0x1000 - size_bytes).
    if size_bytes > 1 {
        let ok = emitter::and_imm(buf, true, regs::TMP0, addr, 0xfff);
        debug_assert!(ok);
        emitter::cmp_imm(buf, true, regs::TMP0, 0x1000 - size_bytes, false);
        slow_branches.push(buf.offset());
        emitter::b_cond(buf, emitter::Cond::Hi, 0);
    }

    // 2. TLB index: ((vpn ^ (vpn >> 8)) & index_mask), matching
    // guest/*/mmu.rs.
    emitter::lsr_imm(buf, !addr_is_32, regs::TMP0, addr, 12);
    emitter::eor_reg_lsr(buf, true, regs::TMP0, regs::TMP0, regs::TMP0, 8);
    if !emitter::and_imm(buf, true, regs::TMP0, regs::TMP0, cfg.index_mask) {
        emitter::mov_imm(buf, true, regs::TMP1, cfg.index_mask);
        emitter::and_reg(buf, true, regs::TMP0, regs::TMP0, regs::TMP1);
    }

    // 3. entry_ptr = *(ENV + tlb_ptr_offset) + index * entry_size.
    emit_load_offset_with_tmp(
        buf,
        emitter::MemSize::X,
        TMP2,
        regs::ENV,
        cfg.tlb_ptr_offset as i64,
        regs::TMP1,
    );
    if cfg.entry_size.is_power_of_two() {
        let shift = cfg.entry_size.trailing_zeros();
        emitter::add_reg_lsl(buf, true, regs::TMP0, TMP2, regs::TMP0, shift);
    } else {
        emitter::mov_imm(buf, true, regs::TMP1, cfg.entry_size as u64);
        emitter::mul(buf, true, regs::TMP0, regs::TMP0, regs::TMP1);
        emitter::add_reg(buf, true, regs::TMP0, TMP2, regs::TMP0);
    }

    // 4. Single tag compare: entry.tag == (gva & !0xfff).
    // Rejects TLB_INVALID_TAG (u64::MAX) and VPN mismatch in one branch.
    emit_load_offset_with_tmp(
        buf,
        emitter::MemSize::X,
        regs::TMP1,
        regs::TMP0,
        tag_off as i64,
        regs::TMP1,
    );
    if addr_is_32 {
        emitter::mov_reg(buf, false, TMP2, addr);
        let ok = emitter::and_imm(buf, true, TMP2, TMP2, !0xfffu64);
        debug_assert!(ok);
    } else {
        let ok = emitter::and_imm(buf, true, TMP2, addr, !0xfffu64);
        debug_assert!(ok);
    }
    emitter::cmp_reg(buf, true, regs::TMP1, TMP2);
    slow_branches.push(buf.offset());
    emitter::b_cond(buf, emitter::Cond::Ne, 0);

    // 5. Load entry.addend and check MMIO sentinel (-1).
    emit_load_offset_with_tmp(
        buf,
        emitter::MemSize::X,
        regs::TMP1,
        regs::TMP0,
        cfg.addend_off as i64,
        regs::TMP1,
    );
    emitter::cmn_imm(buf, true, regs::TMP1, 1, false);
    slow_branches.push(buf.offset());
    emitter::b_cond(buf, emitter::Cond::Eq, 0);

    slow_branches
}

/// Mark the TLB entry at `TMP0` dirty (`*(u8*)(TMP0 + dirty_off) = 1`).
/// Clobbers `TMP1` and, for offsets >= 4096, `TMP0`.
fn emit_mark_tlb_dirty(buf: &mut CodeBuffer, cfg: &SoftMmuConfig) {
    if let Ok(off) = u32::try_from(cfg.dirty_offset) {
        if off <= 0xfff {
            emitter::mov_imm(buf, false, regs::TMP1, 1);
            let fits = emitter::str_(
                buf,
                emitter::MemSize::B,
                regs::TMP1,
                regs::TMP0,
                off,
            );
            debug_assert!(fits);
            return;
        }
    }
    emitter::mov_imm(buf, true, regs::TMP1, cfg.dirty_offset as u64);
    emitter::add_reg(buf, true, regs::TMP0, regs::TMP0, regs::TMP1);
    emitter::mov_imm(buf, false, regs::TMP1, 1);
    let fits =
        emitter::str_(buf, emitter::MemSize::B, regs::TMP1, regs::TMP0, 0);
    debug_assert!(fits);
}

/// Emit `MulS2`/`MulU2`: outputs `(dl, dh)`, inputs `(a, b)`.
///
/// Writes to `TMP0` first so an output register that overlaps
/// either input cannot clobber it before both halves are computed.
fn emit_mul2(
    buf: &mut CodeBuffer,
    sf: bool,
    signed: bool,
    dl: u8,
    dh: u8,
    a: u8,
    b: u8,
) {
    if sf {
        emitter::mul(buf, true, regs::TMP0, a, b);
        if signed {
            emitter::smulh(buf, dh, a, b);
        } else {
            emitter::umulh(buf, dh, a, b);
        }
        emitter::mov_reg(buf, true, dl, regs::TMP0);
    } else {
        if signed {
            emitter::smull(buf, regs::TMP0, a, b);
        } else {
            emitter::umull(buf, regs::TMP0, a, b);
        }
        emitter::mov_reg(buf, false, dl, regs::TMP0);
        emitter::lsr_imm(buf, true, dh, regs::TMP0, 32);
    }
}

/// Emit 32-bit `DivS2`/`DivU2`: outputs `(q, r)`, inputs
/// `(lo, hi, d)`.
///
/// Packs `(hi:lo)` into a 64-bit dividend in `TMP0`, extends `d`
/// into `TMP1`, and computes quotient and remainder with 64-bit
/// `SDIV`/`UDIV` + `MSUB`.
fn emit_div2_i32(
    buf: &mut CodeBuffer,
    signed: bool,
    q: u8,
    r: u8,
    lo: u8,
    hi: u8,
    d: u8,
) {
    emitter::mov_reg(buf, false, regs::TMP0, lo);
    emitter::bfi(buf, true, regs::TMP0, hi, 32, 32);
    if signed {
        emitter::sxtw(buf, regs::TMP1, d);
        emitter::sdiv(buf, true, q, regs::TMP0, regs::TMP1);
    } else {
        emitter::mov_reg(buf, false, regs::TMP1, d);
        emitter::udiv(buf, true, q, regs::TMP0, regs::TMP1);
    }
    emitter::msub(buf, true, r, q, regs::TMP1, regs::TMP0);
}

/// Emit 64-bit `DivS2`/`DivU2`: outputs `(q, r)`, inputs
/// `(lo, hi, d)`.
///
/// Fast path: when `hi` equals the sign-extension (signed) or
/// zero-extension (unsigned) of `lo`, runs inline
/// `SDIV`/`UDIV` and `MSUB`.
///
/// Slow path: saves caller-saved GPRs `X0-X15` on the stack,
/// calls the 128-bit Rust division helper, restores `X0-X15`,
/// and moves `(q, r)` into their destination registers.
#[allow(clippy::too_many_arguments)]
fn emit_div2_i64(
    buf: &mut CodeBuffer,
    signed: bool,
    q: u8,
    r: u8,
    lo: u8,
    hi: u8,
    d: u8,
) {
    let to_slow = if signed {
        emitter::asr_imm(buf, true, regs::TMP0, lo, 63);
        emitter::cmp_reg(buf, true, hi, regs::TMP0);
        let at = buf.offset();
        emitter::b_cond(buf, emitter::Cond::Ne, 0);
        at
    } else {
        let at = buf.offset();
        emitter::cbnz(buf, true, hi, 0);
        at
    };

    // Fast path: write quotient into TMP0 first so `q` cannot
    // overwrite `lo` or `d` before `MSUB` reads them.
    if signed {
        emitter::sdiv(buf, true, regs::TMP0, lo, d);
    } else {
        emitter::udiv(buf, true, regs::TMP0, lo, d);
    }
    emitter::msub(buf, true, r, regs::TMP0, d, lo);
    emitter::mov_reg(buf, true, q, regs::TMP0);
    let to_done = buf.offset();
    emitter::b(buf, 0);

    // Slow path: full 128-by-64 division via helper.
    let slow_off = buf.offset();
    emitter::patch_branch(buf, to_slow, BranchKind::Imm19, slow_off);

    emitter::sub_imm(buf, true, regs::SP, regs::SP, 128, false);
    for i in 0..8u8 {
        let fits = emitter::stp(
            buf,
            true,
            i * 2,
            i * 2 + 1,
            regs::SP,
            i32::from(i) * 16,
            emitter::PairKind::SignedOffset,
        );
        debug_assert!(fits);
    }

    // Move (lo, hi, d) into (X0, X1, X2). Registers in X0-X15
    // come from their saved stack slots so earlier moves never
    // clobber a later argument.
    for (arg_idx, src) in [lo, hi, d].into_iter().enumerate() {
        let dst = arg_idx as u8;
        if src <= regs::X15 {
            let fits = emitter::ldr(
                buf,
                emitter::MemSize::X,
                dst,
                regs::SP,
                u32::from(src) * 8,
            );
            debug_assert!(fits);
        } else {
            emitter::mov_reg(buf, true, dst, src);
        }
    }

    let helper: extern "C" fn(u64, u64, u64) -> DivRem = if signed {
        helper_divs2_i64
    } else {
        helper_divu2_i64
    };
    emitter::mov_imm(buf, true, regs::TMP0, helper as usize as u64);
    emitter::blr(buf, regs::TMP0);

    emitter::mov_reg(buf, true, regs::TMP0, regs::X0);
    emitter::mov_reg(buf, true, regs::TMP1, regs::X1);

    for i in 0..8u8 {
        let fits = emitter::ldp(
            buf,
            true,
            i * 2,
            i * 2 + 1,
            regs::SP,
            i32::from(i) * 16,
            emitter::PairKind::SignedOffset,
        );
        debug_assert!(fits);
    }
    emitter::add_imm(buf, true, regs::SP, regs::SP, 128, false);

    emitter::mov_reg(buf, true, q, regs::TMP0);
    emitter::mov_reg(buf, true, r, regs::TMP1);

    let done_off = buf.offset();
    emitter::patch_branch(buf, to_done, BranchKind::Imm26, done_off);
}

/// Deferred out-of-line SoftMMU slow-path job emitted at the cold tail of a TB
/// so the hot fast path stays straight-line with zero `b done` jumps.
struct SoftMmuSlowPath {
    is_store: bool,
    slow_branches: Vec<usize>,
    resume_off: usize,
    cur_pc: u64,
    lazy_sync: Vec<(Type, u8, i64)>,
    sf: bool,
    val_or_dst: u8,
    addr: u8,
    addr_is_32: bool,
    memop: MemOp,
    /// Optional loop-scoped register TLB cache `(vpn_reg, addend_reg)` to
    /// refill on inline TLB hit (or invalidate on helper fallback).
    cache_pair: Option<(u8, u8)>,
    /// Whether this TB uses native FP ops and must sync/reset `FPSR` around
    /// the slow-path helper call.
    sync_fp: bool,
    /// When `Some((vreg_byte_off, insn, helper))`, this is a 128-bit vector
    /// load/store slow path (`QemuLd128` / `QemuSt128`) falling back to
    /// `helper(env, insn)`.
    vec128: Option<(u32, u32, u64)>,
    /// Active self-loop iteration counter `(iter_reg, icount, tb_size)` to
    /// flush on a faulting slow-path exit.
    loop_iter: Option<(u8, u32, u32)>,
}

/// Deferred out-of-line stub for IEEE-754-2008 after-rounding underflow
/// boundary handling (`exp <= 1`) on native AArch64 scalar FP ops.
struct FpUnderflowPath {
    branch_off: usize,
    resume_off: usize,
    dst: u8,
    is_f64: bool,
}

/// Deferred out-of-line stub for `VecFp128` when any lane has
/// `|result| <= min_normal`: fast-stores the NEON vector when `FPSR.UF == 0`
/// (e.g. exact `0.0` lanes), or falls back to `helper(env, insn)` when
/// `FPSR.UF == 1` so IEEE-754-2008 after-rounding underflow is exact.
struct VecFpSlowPath {
    branch_off: usize,
    resume_off: usize,
    vd_off: u32,
    insn: u32,
    helper: u64,
    lazy_sync: Vec<(Type, u8, i64)>,
}

/// Tracked constant shift result currently held in a host GPR inside one BB:
/// `(src_reg, sf, shift_kind, amount)`.
type ShiftTrack = Option<(u8, bool, emitter::ShiftKind, u32)>;

/// Loop-scoped SoftMMU register TLB cache `(read_pair, write_pair)`.
type LoopTlbCache = (Option<(u8, u8)>, Option<(u8, u8)>);

/// AArch64 backend code generator.
pub struct Aarch64CodeGen {
    pub prologue_offset: usize,
    pub epilogue_return_zero_offset: usize,
    pub tb_ret_offset: usize,
    pub code_gen_start: usize,
    /// SoftMMU config for full-system mode. When `None`, guest
    /// memory accesses use direct `[X28 + addr]`.
    pub mmio: Option<SoftMmuConfig>,
    /// Byte offset of guest_base from env (X19).
    pub guest_base_offset: i32,
    /// Byte offset of the neg_align exit flag from env (X19).
    /// When non-zero, emit_goto_tb checks `[X19 + neg_align_off]`
    /// before the direct jump.
    pub neg_align_off: i32,
    /// Byte offset of the heap-pinned `*const AtomicI32` exit flag pointer
    /// from env (X19). When non-zero, emit_goto_tb loads `[X19 + off]` and
    /// checks the pointed-to `i32` before the direct jump.
    pub exit_flag_ptr_off: i32,
    /// Byte offset of RISC-V `fflags` from env (X19). Non-zero enables
    /// `FPSR` -> `fflags` accrual for native scalar FP fast-path ops.
    pub fflags_offset: i32,
    /// Byte offset of guest `jit_extra_insns` accumulator from env (X19).
    pub instret_insns_offset: i32,
    /// Byte offset of guest `jit_extra_bytes` accumulator from env (X19).
    pub instret_bytes_offset: i32,
    /// Current guest PC from the latest `Opcode::InsnStart` during
    /// translation, emitted lazily into `fault_pc` on slow paths only.
    cur_insn_pc: AtomicU64,
}

/// Thread-local per-TB codegen scratchpad.
///
/// All `HostCodeGen` emit methods run synchronously on a single thread while
/// translating one TB (serialized by `SharedState::translate_lock` in the
/// engine). Keeping ephemeral scratch state in thread-local storage avoids
/// locking `Mutex`es on every emitted AArch64 instruction while keeping
/// `Aarch64CodeGen: Sync` with zero `unsafe`.
struct Aarch64Scratch {
    goto_tb_info: [Option<(usize, usize)>; 2],
    lazy_sync: Vec<(Type, u8, i64)>,
    slow_paths: Vec<SoftMmuSlowPath>,
    fp_underflow_paths: Vec<FpUnderflowPath>,
    vec_fp_slow_paths: Vec<VecFpSlowPath>,
    loop_tlb_cache: LoopTlbCache,
    loop_iter_state: Option<(u8, u32, u32)>,
    recent_shifts: [ShiftTrack; 32],
    shift_valid_mask: u32,
}

impl Aarch64Scratch {
    const fn new() -> Self {
        Self {
            goto_tb_info: [None, None],
            lazy_sync: Vec::new(),
            slow_paths: Vec::new(),
            fp_underflow_paths: Vec::new(),
            vec_fp_slow_paths: Vec::new(),
            loop_tlb_cache: (None, None),
            loop_iter_state: None,
            recent_shifts: [None; 32],
            shift_valid_mask: 0,
        }
    }
}

thread_local! {
    static AARCH64_SCRATCH: RefCell<Aarch64Scratch> =
        const { RefCell::new(Aarch64Scratch::new()) };
}

impl Aarch64CodeGen {
    pub fn new() -> Self {
        Self {
            prologue_offset: 0,
            epilogue_return_zero_offset: 0,
            tb_ret_offset: 0,
            code_gen_start: 0,
            mmio: None,
            guest_base_offset: DEFAULT_GUEST_BASE_OFFSET,
            neg_align_off: 0,
            exit_flag_ptr_off: 0,
            fflags_offset: 544,
            instret_insns_offset: 0,
            instret_bytes_offset: 0,
            cur_insn_pc: AtomicU64::new(0),
        }
    }

    pub fn set_fflags_offset(&mut self, offset: usize) {
        self.fflags_offset =
            i32::try_from(offset).expect("fflags offset fits in i32");
    }

    pub fn set_instret_offsets(&mut self, insns_off: usize, bytes_off: usize) {
        self.instret_insns_offset =
            i32::try_from(insns_off).expect("instret insns offset fits in i32");
        self.instret_bytes_offset =
            i32::try_from(bytes_off).expect("instret bytes offset fits in i32");
    }

    #[inline]
    fn clear_shift_track(&self) {
        AARCH64_SCRATCH.with(|cell| {
            let mut s = cell.borrow_mut();
            let mut mask = s.shift_valid_mask;
            if mask == 0 {
                return;
            }
            while mask != 0 {
                let idx = mask.trailing_zeros() as usize;
                s.recent_shifts[idx] = None;
                mask &= mask - 1;
            }
            s.shift_valid_mask = 0;
        });
    }

    #[inline]
    fn invalidate_shift_reg(&self, reg: u8) {
        AARCH64_SCRATCH.with(|cell| {
            let mut s = cell.borrow_mut();
            let mut mask = s.shift_valid_mask;
            if mask == 0 {
                return;
            }
            if (reg as usize) < 32 && (mask & (1u32 << reg)) != 0 {
                s.recent_shifts[reg as usize] = None;
                s.shift_valid_mask &= !(1u32 << reg);
                mask = s.shift_valid_mask;
            }
            while mask != 0 {
                let idx = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                if let Some((src, _, _, _)) = s.recent_shifts[idx] {
                    if src == reg {
                        s.recent_shifts[idx] = None;
                        s.shift_valid_mask &= !(1u32 << idx);
                    }
                }
            }
        });
    }

    #[inline]
    fn record_shift(
        &self,
        dst: u8,
        src: u8,
        sf: bool,
        kind: emitter::ShiftKind,
        amount: u32,
    ) {
        self.invalidate_shift_reg(dst);
        if dst != src && (dst as usize) < 32 {
            AARCH64_SCRATCH.with(|cell| {
                let mut s = cell.borrow_mut();
                s.recent_shifts[dst as usize] = Some((src, sf, kind, amount));
                s.shift_valid_mask |= 1u32 << dst;
            });
        }
    }

    #[inline]
    fn lookup_shift(
        &self,
        reg: u8,
        sf: bool,
    ) -> Option<(u8, emitter::ShiftKind, u32)> {
        if (reg as usize) >= 32 {
            return None;
        }
        AARCH64_SCRATCH.with(|cell| {
            let s = cell.borrow();
            if (s.shift_valid_mask & (1u32 << reg)) == 0 {
                return None;
            }
            let entry = s.recent_shifts[reg as usize]?;
            if entry.1 == sf {
                Some((entry.0, entry.2, entry.3))
            } else {
                None
            }
        })
    }

    fn emit_store_fault_pc_val(
        &self,
        buf: &mut CodeBuffer,
        cfg: &SoftMmuConfig,
        pc: u64,
    ) {
        emitter::mov_imm(buf, true, regs::TMP1, pc);
        emit_store_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP1,
            regs::ENV,
            cfg.fault_pc_offset as i64,
        );
    }

    fn emit_store_cur_fault_pc(
        &self,
        buf: &mut CodeBuffer,
        cfg: &SoftMmuConfig,
    ) {
        let pc = self.cur_insn_pc.load(Ordering::Relaxed);
        self.emit_store_fault_pc_val(buf, cfg, pc);
    }

    pub fn set_guest_base_offset(&mut self, offset: usize) {
        self.guest_base_offset =
            i32::try_from(offset).expect("guest_base offset fits in i32");
    }

    /// Emit `exit_tb(val)`: branch to `epilogue_return_zero_offset`
    /// when `val == 0`, otherwise load `val` into `X0` and branch
    /// to `tb_ret_offset`.
    pub fn emit_exit_tb(&self, buf: &mut CodeBuffer, val: u64) {
        if val == 0 {
            self.emit_br(buf, self.epilogue_return_zero_offset);
        } else {
            emitter::mov_imm(buf, true, regs::X0, val);
            self.emit_br(buf, self.tb_ret_offset);
        }
    }

    /// Emit `goto_tb`: optional `exit_flag_ptr_off` or `neg_align_off`
    /// exit-request check followed by a 4-byte-aligned patchable `B reset`.
    /// Returns `(jmp_offset, reset_offset)`.
    fn emit_goto_tb(&self, buf: &mut CodeBuffer) -> (usize, usize) {
        let tbnz_off = if self.exit_flag_ptr_off != 0 {
            emit_load_offset(
                buf,
                emitter::MemSize::X,
                regs::TMP0,
                regs::ENV,
                i64::from(self.exit_flag_ptr_off),
            );
            emit_load_offset(
                buf,
                emitter::MemSize::W,
                regs::TMP0,
                regs::TMP0,
                0,
            );
            let off = buf.offset();
            emitter::tbnz(buf, regs::TMP0, 31, 0);
            Some(off)
        } else if self.neg_align_off != 0 {
            emit_load_offset(
                buf,
                emitter::MemSize::W,
                regs::TMP0,
                regs::ENV,
                i64::from(self.neg_align_off),
            );
            let off = buf.offset();
            emitter::tbnz(buf, regs::TMP0, 31, 0);
            Some(off)
        } else {
            None
        };
        let jmp_off = buf.offset();
        assert!(jmp_off.is_multiple_of(4), "goto_tb branch not aligned");
        // Initial unlinked state jumps directly to `reset_off` (+4 B).
        emitter::b(buf, 1);
        let reset_off = buf.offset();
        if let Some(off) = tbnz_off {
            emitter::patch_branch(buf, off, BranchKind::Imm14, reset_off);
        }
        (jmp_off, reset_off)
    }

    /// Emit a post-helper fault check: if `mem_fault_cause != 0`,
    /// flush any active loop iteration counter and exit the TB immediately
    /// with `TB_EXIT_NOCHAIN`.
    fn emit_fault_check(
        &self,
        buf: &mut CodeBuffer,
        cfg: &SoftMmuConfig,
        loop_iter: Option<(u8, u32, u32)>,
    ) {
        emit_load_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP0,
            regs::ENV,
            cfg.fault_cause_offset as i64,
        );
        let skip_off = buf.offset();
        emitter::cbz(buf, true, regs::TMP0, 0);
        if let Some((ireg, icount, tb_size)) = loop_iter {
            self.emit_loop_iter_flush(buf, ireg, icount, tb_size);
        }
        self.emit_exit_tb(buf, crate::ir::tb::TB_EXIT_NOCHAIN);
        let after = buf.offset();
        emitter::patch_branch(buf, skip_off, BranchKind::Imm19, after);
    }

    /// Emit `QemuLd` with inline SoftMMU TLB lookup (or 4-instruction
    /// loop-cached TLB probe) and deferred out-of-line slow-path fallback.
    #[allow(clippy::too_many_arguments)]
    fn emit_qemu_ld_mmio(
        &self,
        buf: &mut CodeBuffer,
        cfg: &SoftMmuConfig,
        sf: bool,
        dst: u8,
        addr: u8,
        addr_is_32: bool,
        memop: MemOp,
        sync_fp: bool,
    ) {
        let size_bytes = memop.size_bytes();
        let cache_pair = if cfg.fast_tag_mode {
            AARCH64_SCRATCH.with(|cell| cell.borrow().loop_tlb_cache.0)
        } else {
            None
        };

        let (slow_branches, base_reg) =
            if let Some((vpn_reg, add_reg)) = cache_pair {
                let tag_mask = !0xfffu64 | u64::from(size_bytes - 1);
                if addr_is_32 {
                    emitter::mov_reg(buf, false, regs::TMP0, addr);
                    let ok = emitter::and_imm(
                        buf,
                        true,
                        regs::TMP0,
                        regs::TMP0,
                        tag_mask,
                    );
                    debug_assert!(ok);
                } else {
                    let ok =
                        emitter::and_imm(buf, true, regs::TMP0, addr, tag_mask);
                    debug_assert!(ok);
                }
                emitter::cmp_reg(buf, true, regs::TMP0, vpn_reg);
                let br = buf.offset();
                emitter::b_cond(buf, emitter::Cond::Ne, 0);
                (vec![br], add_reg)
            } else {
                let brs = emit_tlb_lookup(
                    buf,
                    cfg,
                    addr,
                    addr_is_32,
                    size_bytes,
                    cfg.addr_read_off,
                );
                (brs, regs::TMP1)
            };

        // -- Fast path: load from [addend + gva], fall straight through --
        let idx = if addr_is_32 {
            emitter::mov_reg(buf, false, regs::TMP0, addr);
            regs::TMP0
        } else {
            addr
        };
        emit_qemu_load_indexed(buf, sf, dst, base_reg, idx, memop);
        let resume_off = buf.offset();

        let cur_pc = self.cur_insn_pc.load(Ordering::Relaxed);
        AARCH64_SCRATCH.with(|cell| {
            let mut s = cell.borrow_mut();
            let lazy_sync = std::mem::take(&mut s.lazy_sync);
            let loop_iter = s.loop_iter_state;
            s.slow_paths.push(SoftMmuSlowPath {
                is_store: false,
                slow_branches,
                resume_off,
                cur_pc,
                lazy_sync,
                sf,
                val_or_dst: dst,
                addr,
                addr_is_32,
                memop,
                cache_pair,
                sync_fp,
                vec128: None,
                loop_iter,
            });
        });
    }

    /// Emit `QemuSt` with inline SoftMMU TLB lookup (or 4-instruction
    /// loop-cached TLB probe), optional dirty-bit tracking, and deferred
    /// out-of-line slow-path fallback.
    #[allow(clippy::too_many_arguments)]
    fn emit_qemu_st_mmio(
        &self,
        buf: &mut CodeBuffer,
        cfg: &SoftMmuConfig,
        val: u8,
        addr: u8,
        addr_is_32: bool,
        memop: MemOp,
        sync_fp: bool,
    ) {
        let size = memop.size();
        let bswap = memop.is_bswap();
        let size_bytes = memop.size_bytes();
        let cache_pair = if cfg.fast_tag_mode {
            AARCH64_SCRATCH.with(|cell| cell.borrow().loop_tlb_cache.1)
        } else {
            None
        };

        let (slow_branches, base_reg) =
            if let Some((vpn_reg, add_reg)) = cache_pair {
                let tag_mask = !0xfffu64 | u64::from(size_bytes - 1);
                if addr_is_32 {
                    emitter::mov_reg(buf, false, regs::TMP0, addr);
                    let ok = emitter::and_imm(
                        buf,
                        true,
                        regs::TMP0,
                        regs::TMP0,
                        tag_mask,
                    );
                    debug_assert!(ok);
                } else {
                    let ok =
                        emitter::and_imm(buf, true, regs::TMP0, addr, tag_mask);
                    debug_assert!(ok);
                }
                emitter::cmp_reg(buf, true, regs::TMP0, vpn_reg);
                let br = buf.offset();
                emitter::b_cond(buf, emitter::Cond::Ne, 0);
                (vec![br], add_reg)
            } else {
                let brs = emit_tlb_lookup(
                    buf,
                    cfg,
                    addr,
                    addr_is_32,
                    size_bytes,
                    cfg.addr_write_off,
                );
                (brs, regs::TMP1)
            };

        // -- Fast path: store to [addend + gva], fall straight through --
        let msize = mem_size_from_code(size);
        if !addr_is_32 && (!bswap || size == 0) {
            emitter::str_reg(buf, msize, val, base_reg, addr, false);
        } else if cfg.fast_tag_mode {
            if addr_is_32 {
                emitter::mov_reg(buf, false, regs::TMP0, addr);
                emitter::add_reg(buf, true, regs::TMP1, base_reg, regs::TMP0);
            } else {
                emitter::add_reg(buf, true, regs::TMP1, base_reg, addr);
            }
            let src = if bswap && size > 0 {
                emit_bswap_value(buf, regs::TMP0, val, size);
                regs::TMP0
            } else {
                val
            };
            let fits = emitter::str_(buf, msize, src, regs::TMP1, 0);
            debug_assert!(fits);
        } else {
            let fits = emitter::str_(
                buf,
                emitter::MemSize::X,
                regs::TMP0,
                regs::SP,
                0,
            );
            debug_assert!(fits);
            if addr_is_32 {
                emitter::mov_reg(buf, false, regs::TMP0, addr);
                emitter::add_reg(buf, true, regs::TMP1, base_reg, regs::TMP0);
            } else {
                emitter::add_reg(buf, true, regs::TMP1, base_reg, addr);
            }
            let src = if bswap && size > 0 {
                emit_bswap_value(buf, regs::TMP0, val, size);
                regs::TMP0
            } else {
                val
            };
            let fits = emitter::str_(buf, msize, src, regs::TMP1, 0);
            debug_assert!(fits);
            let fits =
                emitter::ldr(buf, emitter::MemSize::X, regs::TMP0, regs::SP, 0);
            debug_assert!(fits);
        }
        if !cfg.fast_tag_mode {
            emit_mark_tlb_dirty(buf, cfg);
        }
        let resume_off = buf.offset();

        let cur_pc = self.cur_insn_pc.load(Ordering::Relaxed);
        AARCH64_SCRATCH.with(|cell| {
            let mut s = cell.borrow_mut();
            let lazy_sync = std::mem::take(&mut s.lazy_sync);
            let loop_iter = s.loop_iter_state;
            s.slow_paths.push(SoftMmuSlowPath {
                is_store: true,
                slow_branches,
                resume_off,
                cur_pc,
                lazy_sync,
                sf: true,
                val_or_dst: val,
                addr,
                addr_is_32,
                memop,
                cache_pair,
                sync_fp,
                vec128: None,
                loop_iter,
            });
        });
    }

    /// Emit a 128-bit unit-stride vector load or store (`QemuLd128` /
    /// `QemuSt128`) using `fast_tag_mode` (and loop-cached TLB pairs when
    /// active) with 16-byte alignment check, falling back out-of-line to
    /// `helper(env, insn)`.
    #[allow(clippy::too_many_arguments)]
    fn emit_qemu_vec128_mmio(
        &self,
        buf: &mut CodeBuffer,
        cfg: &SoftMmuConfig,
        is_store: bool,
        addr: u8,
        vreg_byte_off: u32,
        insn: u32,
        helper: u64,
        sync_fp: bool,
    ) {
        let cache_pair = if cfg.fast_tag_mode {
            AARCH64_SCRATCH.with(|cell| {
                let s = cell.borrow();
                if is_store {
                    s.loop_tlb_cache.1
                } else {
                    s.loop_tlb_cache.0
                }
            })
        } else {
            None
        };
        let tag_off = if is_store {
            cfg.addr_write_off
        } else {
            cfg.addr_read_off
        };

        let (slow_branches, base_reg) = if let Some((vpn_reg, add_reg)) =
            cache_pair
        {
            // Check 16-byte aligned in-page RAM match: mask = !0xfff | 0xf.
            let ok =
                emitter::and_imm(buf, true, regs::TMP0, addr, !0xfffu64 | 0xf);
            debug_assert!(ok);
            emitter::cmp_reg(buf, true, regs::TMP0, vpn_reg);
            let br = buf.offset();
            emitter::b_cond(buf, emitter::Cond::Ne, 0);
            (vec![br], add_reg)
        } else {
            let brs = emit_tlb_lookup(buf, cfg, addr, false, 16, tag_off);
            (brs, regs::TMP1)
        };

        emitter::add_reg(buf, true, regs::TMP0, base_reg, addr);
        if is_store {
            let ok = emitter::ldr_q(buf, regs::VTMP0, regs::ENV, vreg_byte_off);
            debug_assert!(ok);
            let ok = emitter::str_q(buf, regs::VTMP0, regs::TMP0, 0);
            debug_assert!(ok);
        } else {
            let ok = emitter::ldr_q(buf, regs::VTMP0, regs::TMP0, 0);
            debug_assert!(ok);
            let ok = emitter::str_q(buf, regs::VTMP0, regs::ENV, vreg_byte_off);
            debug_assert!(ok);
        }
        let resume_off = buf.offset();

        let cur_pc = self.cur_insn_pc.load(Ordering::Relaxed);
        AARCH64_SCRATCH.with(|cell| {
            let mut s = cell.borrow_mut();
            let lazy_sync = std::mem::take(&mut s.lazy_sync);
            let loop_iter = s.loop_iter_state;
            s.slow_paths.push(SoftMmuSlowPath {
                is_store,
                slow_branches,
                resume_off,
                cur_pc,
                lazy_sync,
                sf: true,
                val_or_dst: 0,
                addr,
                addr_is_32: false,
                memop: MemOp::uq(),
                cache_pair,
                sync_fp,
                vec128: Some((vreg_byte_off, insn, helper)),
                loop_iter,
            });
        });
    }

    fn emit_one_slow_path(
        &self,
        buf: &mut CodeBuffer,
        cfg: &SoftMmuConfig,
        sp: SoftMmuSlowPath,
    ) {
        if let Some((vreg_byte_off, insn, helper)) = sp.vec128 {
            let slow_off = buf.offset();
            for br in sp.slow_branches {
                emitter::patch_branch(buf, br, BranchKind::Imm19, slow_off);
            }
            if let Some((vpn_reg, add_reg)) = sp.cache_pair {
                let tag_off = if sp.is_store {
                    cfg.addr_write_off
                } else {
                    cfg.addr_read_off
                };
                let miss_brs =
                    emit_tlb_lookup(buf, cfg, sp.addr, false, 16, tag_off);
                emitter::mov_reg(buf, true, vpn_reg, regs::GUEST_BASE);
                emitter::mov_reg(buf, true, add_reg, regs::TMP1);
                emitter::add_reg(buf, true, regs::TMP0, add_reg, sp.addr);
                if sp.is_store {
                    let ok = emitter::ldr_q(
                        buf,
                        regs::VTMP0,
                        regs::ENV,
                        vreg_byte_off,
                    );
                    debug_assert!(ok);
                    let ok = emitter::str_q(buf, regs::VTMP0, regs::TMP0, 0);
                    debug_assert!(ok);
                } else {
                    let ok = emitter::ldr_q(buf, regs::VTMP0, regs::TMP0, 0);
                    debug_assert!(ok);
                    let ok = emitter::str_q(
                        buf,
                        regs::VTMP0,
                        regs::ENV,
                        vreg_byte_off,
                    );
                    debug_assert!(ok);
                }
                self.emit_br(buf, sp.resume_off);

                let real_slow = buf.offset();
                for br in miss_brs {
                    emitter::patch_branch(
                        buf,
                        br,
                        BranchKind::Imm19,
                        real_slow,
                    );
                }
            }
            self.emit_store_fault_pc_val(buf, cfg, sp.cur_pc);
            for (ty, reg, off) in sp.lazy_sync {
                self.tcg_out_st(buf, ty, reg, regs::ENV, off);
            }
            if sp.sync_fp {
                self.emit_fp_sync(buf);
            }
            emit_save_caller_regs(buf);
            emitter::mov_reg(buf, true, regs::X0, regs::ENV);
            emitter::mov_imm(buf, true, regs::X1, u64::from(insn));
            emitter::mov_imm(buf, true, regs::TMP0, helper);
            emitter::blr(buf, regs::TMP0);
            emitter::mov_reg(buf, true, regs::TMP0, regs::X0);
            emit_restore_caller_regs(buf);
            if let Some((vpn_reg, _)) = sp.cache_pair {
                emitter::mov_imm(buf, true, vpn_reg, u64::MAX);
            }
            let ok_br = buf.offset();
            emitter::cbz(buf, true, regs::TMP0, 0);
            if let Some((ireg, icount, tb_size)) = sp.loop_iter {
                self.emit_loop_iter_flush(buf, ireg, icount, tb_size);
            }
            emitter::cmp_imm(buf, true, regs::TMP0, 2, false);
            let undef_br = buf.offset();
            emitter::b_cond(buf, emitter::Cond::Eq, 0);
            self.emit_exit_tb(buf, crate::ir::tb::TB_EXIT_NOCHAIN);
            let undef_off = buf.offset();
            emitter::patch_branch(buf, undef_br, BranchKind::Imm19, undef_off);
            self.emit_exit_tb(buf, crate::ir::tb::EXCP_UNDEF);
            let ok_off = buf.offset();
            emitter::patch_branch(buf, ok_br, BranchKind::Imm19, ok_off);
            if sp.sync_fp {
                self.emit_fp_begin(buf);
            }
            self.emit_br(buf, sp.resume_off);
            return;
        }

        let slow_off = buf.offset();
        for br in sp.slow_branches {
            emitter::patch_branch(buf, br, BranchKind::Imm19, slow_off);
        }

        let size = sp.memop.size();
        let sign = sp.memop.is_signed();
        let bswap = sp.memop.is_bswap();
        let size_bytes = sp.memop.size_bytes();

        // Tier-1 refill for loop-cached SoftMMU: check the CPU's 256-entry
        // TLB inline and refresh `(vpn_reg, add_reg)` without calling Rust
        // when crossing into another resident RAM page.
        if let Some((vpn_reg, add_reg)) = sp.cache_pair {
            let tag_off = if sp.is_store {
                cfg.addr_write_off
            } else {
                cfg.addr_read_off
            };
            let miss_brs = emit_tlb_lookup(
                buf,
                cfg,
                sp.addr,
                sp.addr_is_32,
                size_bytes,
                tag_off,
            );
            // TLB hit: TMP2 = validated entry.tag, TMP1 = entry.addend.
            emitter::mov_reg(buf, true, vpn_reg, regs::GUEST_BASE);
            emitter::mov_reg(buf, true, add_reg, regs::TMP1);
            if !sp.is_store {
                let idx = if sp.addr_is_32 {
                    emitter::mov_reg(buf, false, regs::TMP0, sp.addr);
                    regs::TMP0
                } else {
                    sp.addr
                };
                emit_qemu_load_indexed(
                    buf,
                    sp.sf,
                    sp.val_or_dst,
                    add_reg,
                    idx,
                    sp.memop,
                );
            } else {
                let msize = mem_size_from_code(size);
                if !sp.addr_is_32 && (!bswap || size == 0) {
                    emitter::str_reg(
                        buf,
                        msize,
                        sp.val_or_dst,
                        add_reg,
                        sp.addr,
                        false,
                    );
                } else {
                    if sp.addr_is_32 {
                        emitter::mov_reg(buf, false, regs::TMP0, sp.addr);
                        emitter::add_reg(
                            buf,
                            true,
                            regs::TMP1,
                            add_reg,
                            regs::TMP0,
                        );
                    } else {
                        emitter::add_reg(
                            buf,
                            true,
                            regs::TMP1,
                            add_reg,
                            sp.addr,
                        );
                    }
                    let src = if bswap && size > 0 {
                        emit_bswap_value(buf, regs::TMP0, sp.val_or_dst, size);
                        regs::TMP0
                    } else {
                        sp.val_or_dst
                    };
                    let fits = emitter::str_(buf, msize, src, regs::TMP1, 0);
                    debug_assert!(fits);
                }
            }
            self.emit_br(buf, sp.resume_off);

            let real_slow = buf.offset();
            for br in miss_brs {
                emitter::patch_branch(buf, br, BranchKind::Imm19, real_slow);
            }
        }

        self.emit_store_fault_pc_val(buf, cfg, sp.cur_pc);
        for (ty, reg, off) in sp.lazy_sync {
            self.tcg_out_st(buf, ty, reg, regs::ENV, off);
        }
        if sp.sync_fp {
            self.emit_fp_sync(buf);
        }

        if !sp.is_store {
            let dst = sp.val_or_dst;
            emit_save_caller_regs(buf);
            if sp.addr != regs::X1 || sp.addr_is_32 {
                emitter::mov_reg(buf, !sp.addr_is_32, regs::X1, sp.addr);
            }
            emitter::mov_reg(buf, true, regs::X0, regs::ENV);
            emitter::mov_imm(buf, false, regs::X2, u64::from(size_bytes));
            emitter::mov_imm(buf, true, regs::TMP0, cfg.load_helper);
            emitter::blr(buf, regs::TMP0);

            emitter::mov_reg(buf, true, regs::TMP0, regs::X0);
            emit_restore_caller_regs(buf);
            emitter::mov_reg(buf, true, dst, regs::TMP0);

            if bswap && size > 0 {
                emit_bswap_value(buf, dst, dst, size);
            }
            if sign {
                match size {
                    0 => emitter::sxtb(buf, sp.sf, dst, dst),
                    1 => emitter::sxth(buf, sp.sf, dst, dst),
                    2 => emitter::sxtw(buf, dst, dst),
                    3 => {}
                    _ => unreachable!(),
                }
            } else {
                match size {
                    0 => emitter::uxtb(buf, dst, dst),
                    1 => emitter::uxth(buf, dst, dst),
                    2 if !bswap => emitter::mov_reg(buf, false, dst, dst),
                    2 | 3 => {}
                    _ => unreachable!(),
                }
            }

            if let Some((vpn_reg, _)) = sp.cache_pair {
                emitter::mov_imm(buf, true, vpn_reg, u64::MAX);
            }
            self.emit_fault_check(buf, cfg, sp.loop_iter);
            if sp.sync_fp {
                self.emit_fp_begin(buf);
            }
            self.emit_br(buf, sp.resume_off);
        } else {
            let val = sp.val_or_dst;
            emit_save_caller_regs(buf);
            if sp.addr <= regs::X15 {
                let load_sz = if sp.addr_is_32 {
                    emitter::MemSize::W
                } else {
                    emitter::MemSize::X
                };
                let fits = emitter::ldr(
                    buf,
                    load_sz,
                    regs::X1,
                    regs::SP,
                    u32::from(sp.addr) * 8,
                );
                debug_assert!(fits);
            } else {
                emitter::mov_reg(buf, !sp.addr_is_32, regs::X1, sp.addr);
            }
            if val <= regs::X15 {
                let fits = emitter::ldr(
                    buf,
                    emitter::MemSize::X,
                    regs::X2,
                    regs::SP,
                    u32::from(val) * 8,
                );
                debug_assert!(fits);
            } else {
                emitter::mov_reg(buf, true, regs::X2, val);
            }
            if bswap && size > 0 {
                emit_bswap_value(buf, regs::X2, regs::X2, size);
                if size == 1 {
                    emitter::uxth(buf, regs::X2, regs::X2);
                }
            }
            emitter::mov_reg(buf, true, regs::X0, regs::ENV);
            emitter::mov_imm(buf, false, regs::X3, u64::from(size_bytes));
            emitter::mov_imm(buf, true, regs::TMP0, cfg.store_helper);
            emitter::blr(buf, regs::TMP0);

            emit_restore_caller_regs(buf);
            if let Some((vpn_reg, _)) = sp.cache_pair {
                emitter::mov_imm(buf, true, vpn_reg, u64::MAX);
            }
            self.emit_fault_check(buf, cfg, sp.loop_iter);
            if sp.sync_fp {
                self.emit_fp_begin(buf);
            }
            self.emit_br(buf, sp.resume_off);
        }
    }

    /// Unbox an RV64 NaN-boxed f32 in GPR `src` into scalar `Sd` (`vreg`).
    /// If upper 32 bits != `0xffff_ffff`, substitutes canonical f32 NaN.
    fn emit_unbox_f32_to_s(buf: &mut CodeBuffer, vreg: u8, src: u8) {
        emitter::asr_imm(buf, true, regs::TMP0, src, 32);
        emitter::cmn_imm(buf, true, regs::TMP0, 1, false);
        emitter::mov_imm(buf, false, regs::TMP0, 0x7fc0_0000);
        emitter::csel(
            buf,
            false,
            regs::TMP0,
            src,
            regs::TMP0,
            emitter::Cond::Eq,
        );
        emitter::fmov_w_to_s(buf, vreg, regs::TMP0);
    }

    /// Flush `FPSR[4:0]` into guest `fflags` (optionally clearing `UF` bit 3
    /// for IEEE-754-2008 after-rounding underflow boundary correction).
    fn emit_fpsr_flush_to_fflags(&self, buf: &mut CodeBuffer, clear_uf: bool) {
        if self.fflags_offset == 0 {
            return;
        }
        // AArch64 FPSR[4:0] = (NX<<4)|(UF<<3)|(OF<<2)|(DZ<<1)|NV.
        // Masking low 5 bits, RBIT + LSR #27 reverses [4:0] directly into
        // RISC-V fflags bit order (NV<<4)|(DZ<<3)|(OF<<2)|(UF<<1)|NX.
        emitter::mrs_fpsr(buf, regs::TMP0);
        let ok = emitter::and_imm(buf, false, regs::TMP0, regs::TMP0, 0x1f);
        debug_assert!(ok);
        if clear_uf {
            let ok = emitter::and_imm(
                buf,
                false,
                regs::TMP0,
                regs::TMP0,
                u64::from(!8u32),
            );
            debug_assert!(ok);
        }
        emitter::rbit(buf, false, regs::TMP0, regs::TMP0);
        emitter::lsr_imm(buf, false, regs::TMP0, regs::TMP0, 27);
        emit_load_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP1,
            regs::ENV,
            i64::from(self.fflags_offset),
        );
        emitter::orr_reg(buf, true, regs::TMP1, regs::TMP1, regs::TMP0);
        emit_store_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP1,
            regs::ENV,
            i64::from(self.fflags_offset),
        );
    }

    /// Finalize scalar FP result in `vreg`: canonicalize NaN (branchless
    /// `FCMP` + `CSEL VC`), NaN-box f32 outputs into 64-bit GPR `dst`, and
    /// optionally branch to an out-of-line stub when `exp <= 1` so
    /// after-rounding underflow matches RISC-V IEEE-754-2008 exactly.
    fn emit_finalize_fp(
        &self,
        buf: &mut CodeBuffer,
        is_f64: bool,
        dst: u8,
        vreg: u8,
        check_underflow: bool,
    ) {
        emitter::fcmp(buf, is_f64, vreg, vreg);
        if is_f64 {
            emitter::fmov_d_to_x(buf, regs::TMP0, vreg);
            emitter::movz(buf, true, regs::TMP1, 0x7ff8, 48);
            emitter::csel(
                buf,
                true,
                dst,
                regs::TMP0,
                regs::TMP1,
                emitter::Cond::Vc,
            );
        } else {
            emitter::fmov_s_to_w(buf, regs::TMP0, vreg);
            emitter::movz(buf, false, regs::TMP1, 0x7fc0, 16);
            emitter::csel(
                buf,
                false,
                regs::TMP0,
                regs::TMP0,
                regs::TMP1,
                emitter::Cond::Vc,
            );
            let ok = emitter::orr_imm(
                buf,
                true,
                dst,
                regs::TMP0,
                0xffff_ffff_0000_0000,
            );
            debug_assert!(ok);
        }
        if check_underflow && self.fflags_offset != 0 {
            if is_f64 {
                emitter::ubfx(buf, true, regs::TMP0, dst, 52, 11);
            } else {
                emitter::ubfx(buf, false, regs::TMP0, dst, 23, 8);
            }
            emitter::cmp_imm(buf, false, regs::TMP0, 1, false);
            let branch_off = buf.offset();
            emitter::b_cond(buf, emitter::Cond::Ls, 0);
            let resume_off = buf.offset();
            AARCH64_SCRATCH.with(|cell| {
                cell.borrow_mut().fp_underflow_paths.push(FpUnderflowPath {
                    branch_off,
                    resume_off,
                    dst,
                    is_f64,
                });
            });
        }
    }

    fn emit_one_vec_fp_slow_path(
        &self,
        buf: &mut CodeBuffer,
        sp: VecFpSlowPath,
    ) {
        const VRES: u8 = regs::VTMP0; // V31 holds canonicalized result
        let stub_off = buf.offset();
        emitter::patch_branch(buf, sp.branch_off, BranchKind::Imm19, stub_off);

        // Fast sub-case: no underflow occurred (e.g. exact 0.0 lane).
        emitter::mrs_fpsr(buf, regs::TMP0);
        let helper_br = buf.offset();
        emitter::tbnz(buf, regs::TMP0, 3, 0);
        let ok = emitter::str_q(buf, VRES, regs::ENV, sp.vd_off);
        debug_assert!(ok);
        self.emit_br(buf, sp.resume_off);

        // Slow sub-case: UF=1 on a lane with |result| <= min_normal.
        // Flush prior non-UF flags, restore FPCR, and run exact softfloat
        // helper while `[ENV + vd_off]` is still untouched.
        let helper_off = buf.offset();
        emitter::patch_branch(buf, helper_br, BranchKind::Imm14, helper_off);
        self.emit_fpsr_flush_to_fflags(buf, true);
        emit_load_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP0,
            regs::SP,
            FPCR_SAVE_OFF,
        );
        emitter::msr_fpcr(buf, regs::TMP0);
        for (ty, reg, off) in sp.lazy_sync {
            self.tcg_out_st(buf, ty, reg, regs::ENV, off);
        }
        emit_save_caller_regs(buf);
        emitter::mov_reg(buf, true, regs::X0, regs::ENV);
        emitter::mov_imm(buf, true, regs::X1, u64::from(sp.insn));
        emitter::mov_imm(buf, true, regs::TMP0, sp.helper);
        emitter::blr(buf, regs::TMP0);
        emit_restore_caller_regs(buf);
        self.emit_fp_begin(buf);
        self.emit_br(buf, sp.resume_off);
    }

    fn emit_one_fp_underflow_path(
        &self,
        buf: &mut CodeBuffer,
        fp: FpUnderflowPath,
    ) {
        let stub_off = buf.offset();
        emitter::patch_branch(buf, fp.branch_off, BranchKind::Imm19, stub_off);
        // Underflow tininess differs between AArch64 (before rounding) and
        // RISC-V (after rounding) iff |rounded| == min_normal (exp == 1,
        // mantissa == 0). Flushing all exp <= 1 results guarantees any prior
        // op's genuine UF was already committed to guest `fflags` and cleared
        // from FPSR, so clearing FPSR.UF here affects only this op.
        if fp.is_f64 {
            let ok = emitter::and_imm(
                buf,
                true,
                regs::TMP0,
                fp.dst,
                0x7fff_ffff_ffff_ffff,
            );
            debug_assert!(ok);
            emitter::movz(buf, true, regs::TMP1, 0x0010, 48);
            emitter::cmp_reg(buf, true, regs::TMP0, regs::TMP1);
        } else {
            let ok =
                emitter::and_imm(buf, false, regs::TMP0, fp.dst, 0x7fff_ffff);
            debug_assert!(ok);
            emitter::movz(buf, false, regs::TMP1, 0x0080, 16);
            emitter::cmp_reg(buf, false, regs::TMP0, regs::TMP1);
        }
        let flush_all_br = buf.offset();
        emitter::b_cond(buf, emitter::Cond::Ne, 0);
        // |rounded| == min_normal: mask out AArch64 before-rounding UF bit.
        self.emit_fpsr_flush_to_fflags(buf, true);
        emitter::msr_fpsr_xzr(buf);
        self.emit_br(buf, fp.resume_off);

        let flush_all_off = buf.offset();
        emitter::patch_branch(
            buf,
            flush_all_br,
            BranchKind::Imm19,
            flush_all_off,
        );
        self.emit_fpsr_flush_to_fflags(buf, false);
        emitter::msr_fpsr_xzr(buf);
        self.emit_br(buf, fp.resume_off);
    }
}

impl Default for Aarch64CodeGen {
    fn default() -> Self {
        Self::new()
    }
}

impl HostCodeGen for Aarch64CodeGen {
    fn emit_prologue(&mut self, buf: &mut CodeBuffer) {
        buf.write_scope(|buf| {
            self.prologue_offset = buf.offset();
            push_pair(buf, regs::FP, regs::LR);
            for &(r1, r2) in &FRAME_SAVE_PAIRS {
                push_pair(buf, r1, r2);
            }
            emit_sp_adjust(buf, true, STACK_ADDEND);
            // TB entry: X0 is env, X1 is the TB code pointer to
            // jump to once the frame and ENV/GUEST_BASE are set.
            emitter::mov_reg(buf, true, regs::ENV, regs::X0);
            emit_load_offset(
                buf,
                emitter::MemSize::X,
                regs::GUEST_BASE,
                regs::ENV,
                i64::from(self.guest_base_offset),
            );
            emitter::br(buf, regs::X1);
            self.code_gen_start = buf.offset();
        });
    }

    fn emit_epilogue(&mut self, buf: &mut CodeBuffer) {
        buf.write_scope(|buf| {
            self.epilogue_return_zero_offset = buf.offset();
            emitter::mov_imm(buf, true, regs::X0, 0);
            self.tb_ret_offset = buf.offset();
            emit_sp_adjust(buf, false, STACK_ADDEND);
            for &(r1, r2) in FRAME_SAVE_PAIRS.iter().rev() {
                pop_pair(buf, r1, r2);
            }
            pop_pair(buf, regs::FP, regs::LR);
            emitter::ret_lr(buf);
        });
    }

    fn max_code_buffer_size(&self) -> usize {
        MAX_CODE_BUFFER_SIZE
    }

    fn patch_jump(
        &self,
        buf: &CodeBuffer,
        jump_offset: usize,
        target_offset: usize,
    ) {
        let disp = target_offset as i64 - jump_offset as i64;
        assert!(disp % 4 == 0, "goto_tb target not 4-byte aligned");
        let imm26 = disp / 4;
        assert!(
            (-(1i64 << 25)..(1i64 << 25)).contains(&imm26),
            "goto_tb displacement {disp} out of B imm26 range"
        );
        let word = 0x1400_0000u32 | ((imm26 as u32) & 0x03ff_ffff);
        buf.patch_scope(jump_offset, 4, |buf| {
            buf.patch_u32(jump_offset, word);
        });
    }

    fn epilogue_offset(&self) -> usize {
        self.tb_ret_offset
    }

    fn init_context(&self, ctx: &mut Context) {
        ctx.reserved_regs = RESERVED_REGS;
        ctx.set_env_reg(regs::ENV);
        ctx.set_frame(
            regs::SP,
            STATIC_CALL_ARGS_SIZE as i64,
            ((CPU_TEMP_BUF_NLONGS - 2) * 8) as i64,
        );
    }

    fn op_constraint(&self, opc: Opcode) -> &'static OpConstraint {
        constraints::op_constraint(opc)
    }

    fn can_use_const_arg(
        &self,
        opc: Opcode,
        ty: Type,
        iarg_idx: usize,
        val: u64,
    ) -> bool {
        if iarg_idx != 1 {
            return false;
        }
        let sf = ty == Type::I64;
        match opc {
            Opcode::Add | Opcode::Sub => encode_add_sub_imm(sf, val).is_some(),
            Opcode::And | Opcode::Or | Opcode::Xor => {
                emitter::encode_logical_imm(val, sf).is_some()
            }
            Opcode::Shl | Opcode::Shr | Opcode::Sar | Opcode::RotR => true,
            Opcode::BrCond => encode_add_sub_imm(sf, val).is_some(),
            _ => false,
        }
    }

    fn supports_lazy_sync(&self) -> bool {
        self.mmio.is_some()
    }

    fn set_lazy_sync_globals(&self, globals: &[(Type, u8, i64)]) -> bool {
        if self.mmio.is_none() {
            return false;
        }
        AARCH64_SCRATCH.with(|cell| {
            let mut s = cell.borrow_mut();
            s.lazy_sync.clear();
            s.lazy_sync.extend_from_slice(globals);
        });
        true
    }

    fn supports_self_loop(&self) -> bool {
        true
    }

    fn emit_align_loop(&self, buf: &mut CodeBuffer) {
        self.clear_shift_track();
        while !buf.offset().is_multiple_of(16) {
            emitter::nop(buf);
        }
    }

    fn emit_self_loop_back_edge(
        &self,
        buf: &mut CodeBuffer,
        loop_top: usize,
    ) -> bool {
        self.clear_shift_track();
        let iter_reg = AARCH64_SCRATCH
            .with(|cell| cell.borrow().loop_iter_state.map(|(r, _, _)| r));
        let has_exit_check =
            self.exit_flag_ptr_off != 0 || self.neg_align_off != 0;
        if has_exit_check {
            if self.exit_flag_ptr_off != 0 {
                emit_load_offset(
                    buf,
                    emitter::MemSize::X,
                    regs::TMP0,
                    regs::ENV,
                    i64::from(self.exit_flag_ptr_off),
                );
                emit_load_offset(
                    buf,
                    emitter::MemSize::W,
                    regs::TMP0,
                    regs::TMP0,
                    0,
                );
            } else {
                emit_load_offset(
                    buf,
                    emitter::MemSize::W,
                    regs::TMP0,
                    regs::ENV,
                    i64::from(self.neg_align_off),
                );
            }
            if let Some(ireg) = iter_reg {
                let exit_br = buf.offset();
                emitter::tbnz(buf, regs::TMP0, 31, 0);
                self.emit_loop_iter_inc(buf, ireg);
                self.emit_br(buf, loop_top);
                let after = buf.offset();
                emitter::patch_branch(buf, exit_br, BranchKind::Imm14, after);
            } else {
                let cur = buf.offset();
                let rel = (loop_top as i64 - cur as i64) / 4;
                if (-8192..8192).contains(&rel) {
                    emitter::tbz(buf, regs::TMP0, 31, rel as i32);
                } else {
                    emitter::tbnz(buf, regs::TMP0, 31, 2);
                    self.emit_br(buf, loop_top);
                }
            }
        } else {
            if let Some(ireg) = iter_reg {
                self.emit_loop_iter_inc(buf, ireg);
            }
            self.emit_br(buf, loop_top);
        }
        true
    }

    fn has_instret_accounting(&self) -> bool {
        self.instret_insns_offset != 0 && self.instret_bytes_offset != 0
    }

    fn set_loop_iter_state(&self, state: Option<(u8, u32, u32)>) {
        AARCH64_SCRATCH.with(|cell| {
            cell.borrow_mut().loop_iter_state = state;
        });
    }

    fn emit_loop_iter_inc(&self, buf: &mut CodeBuffer, iter_reg: u8) {
        emitter::add_imm(buf, true, iter_reg, iter_reg, 1, false);
    }

    fn emit_loop_iter_flush(
        &self,
        buf: &mut CodeBuffer,
        iter_reg: u8,
        icount: u32,
        tb_size: u32,
    ) {
        if !self.has_instret_accounting() {
            return;
        }
        let skip_br = buf.offset();
        emitter::cbz(buf, true, iter_reg, 0);

        emitter::mov_imm(buf, true, regs::TMP0, u64::from(icount));
        emitter::mul(buf, true, regs::TMP0, iter_reg, regs::TMP0);
        emit_load_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP1,
            regs::ENV,
            i64::from(self.instret_insns_offset),
        );
        emitter::add_reg(buf, true, regs::TMP1, regs::TMP1, regs::TMP0);
        emit_store_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP1,
            regs::ENV,
            i64::from(self.instret_insns_offset),
        );

        emitter::mov_imm(buf, true, regs::TMP0, u64::from(tb_size.max(1)));
        emitter::mul(buf, true, regs::TMP0, iter_reg, regs::TMP0);
        emit_load_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP1,
            regs::ENV,
            i64::from(self.instret_bytes_offset),
        );
        emitter::add_reg(buf, true, regs::TMP1, regs::TMP1, regs::TMP0);
        emit_store_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP1,
            regs::ENV,
            i64::from(self.instret_bytes_offset),
        );

        let after = buf.offset();
        emitter::patch_branch(buf, skip_br, BranchKind::Imm19, after);
    }

    fn clear_slow_paths(&self) {
        AARCH64_SCRATCH.with(|cell| {
            let mut s = cell.borrow_mut();
            s.goto_tb_info = [None, None];
            s.slow_paths.clear();
            s.fp_underflow_paths.clear();
            s.vec_fp_slow_paths.clear();
            s.lazy_sync.clear();
            s.loop_tlb_cache = (None, None);
            s.loop_iter_state = None;
        });
        self.clear_shift_track();
    }

    fn supports_loop_tlb_cache(&self) -> bool {
        self.mmio.as_ref().is_some_and(|c| c.fast_tag_mode)
    }

    fn set_loop_tlb_cache(
        &self,
        read: Option<(u8, u8)>,
        write: Option<(u8, u8)>,
    ) {
        AARCH64_SCRATCH.with(|cell| {
            cell.borrow_mut().loop_tlb_cache = (read, write);
        });
    }

    fn clear_loop_tlb_cache(&self) {
        AARCH64_SCRATCH.with(|cell| {
            cell.borrow_mut().loop_tlb_cache = (None, None);
        });
    }

    fn on_bb_boundary(&self) {
        self.clear_shift_track();
    }

    fn emit_fp_begin(&self, buf: &mut CodeBuffer) {
        emitter::mrs_fpcr(buf, regs::TMP0);
        emit_store_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP0,
            regs::SP,
            FPCR_SAVE_OFF,
        );
        emitter::msr_fpcr_xzr(buf);
        if self.fflags_offset != 0 {
            emitter::msr_fpsr_xzr(buf);
        }
    }

    fn emit_fp_sync(&self, buf: &mut CodeBuffer) {
        self.emit_fpsr_flush_to_fflags(buf, false);
        emit_load_offset(
            buf,
            emitter::MemSize::X,
            regs::TMP0,
            regs::SP,
            FPCR_SAVE_OFF,
        );
        emitter::msr_fpcr(buf, regs::TMP0);
    }

    fn emit_slow_paths(
        &self,
        buf: &mut CodeBuffer,
    ) -> Result<(), crate::code_buffer::BufferFull> {
        let (fp_jobs, vfp_jobs, jobs) = AARCH64_SCRATCH.with(|cell| {
            let mut s = cell.borrow_mut();
            (
                std::mem::take(&mut s.fp_underflow_paths),
                std::mem::take(&mut s.vec_fp_slow_paths),
                std::mem::take(&mut s.slow_paths),
            )
        });
        for fp in fp_jobs {
            buf.check_highwater()?;
            self.emit_one_fp_underflow_path(buf, fp);
        }
        for sp in vfp_jobs {
            buf.check_highwater()?;
            self.emit_one_vec_fp_slow_path(buf, sp);
        }
        if jobs.is_empty() {
            return Ok(());
        }
        let Some(ref cfg) = self.mmio else {
            return Ok(());
        };
        for sp in jobs {
            buf.check_highwater()?;
            self.emit_one_slow_path(buf, cfg, sp);
        }
        Ok(())
    }

    fn tcg_out_mov(&self, buf: &mut CodeBuffer, ty: Type, dst: u8, src: u8) {
        if dst == src {
            return;
        }
        self.invalidate_shift_reg(dst);
        emitter::mov_reg(buf, ty == Type::I64, dst, src);
    }

    fn tcg_out_movi(&self, buf: &mut CodeBuffer, ty: Type, dst: u8, val: u64) {
        self.invalidate_shift_reg(dst);
        emitter::mov_imm(buf, ty == Type::I64, dst, val);
    }

    fn tcg_out_ld(
        &self,
        buf: &mut CodeBuffer,
        ty: Type,
        dst: u8,
        base: u8,
        offset: i64,
    ) {
        self.invalidate_shift_reg(dst);
        let size = ld_st_size(ty);
        emit_load_offset(buf, size, dst, base, offset);
    }

    fn tcg_out_st(
        &self,
        buf: &mut CodeBuffer,
        ty: Type,
        src: u8,
        base: u8,
        offset: i64,
    ) {
        let size = ld_st_size(ty);
        emit_store_offset(buf, size, src, base, offset);
    }

    fn tcg_out_op(
        &self,
        buf: &mut CodeBuffer,
        ctx: &Context,
        op: &Op,
        oregs: &[u8],
        iregs: &[u8],
        cargs: &[u32],
    ) -> Option<LabelUse> {
        let sf = op.op_type == Type::I64;
        let const_iarg = |idx: usize| -> Option<u64> {
            if iregs[idx] == u8::MAX {
                let nb_oargs = op.opc.def().nb_oargs as usize;
                Some(ctx.temp(op.args[nb_oargs + idx]).val)
            } else {
                None
            }
        };
        match op.opc {
            // -- Arithmetic & logical --
            Opcode::Add => {
                if let Some(val) = const_iarg(1) {
                    emit_add_sub_imm(buf, sf, false, oregs[0], iregs[0], val);
                } else if let Some((src, kind, sh)) =
                    self.lookup_shift(iregs[1], sf)
                {
                    emitter::add_reg_shift(
                        buf, sf, oregs[0], iregs[0], src, kind, sh,
                    );
                } else if let Some((src, kind, sh)) =
                    self.lookup_shift(iregs[0], sf)
                {
                    emitter::add_reg_shift(
                        buf, sf, oregs[0], iregs[1], src, kind, sh,
                    );
                } else {
                    emitter::add_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
                }
                self.invalidate_shift_reg(oregs[0]);
            }
            Opcode::Sub => {
                if let Some(val) = const_iarg(1) {
                    emit_add_sub_imm(buf, sf, true, oregs[0], iregs[0], val);
                } else if let Some((src, kind, sh)) =
                    self.lookup_shift(iregs[1], sf)
                {
                    emitter::sub_reg_shift(
                        buf, sf, oregs[0], iregs[0], src, kind, sh,
                    );
                } else {
                    emitter::sub_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
                }
                self.invalidate_shift_reg(oregs[0]);
            }
            Opcode::Neg => {
                emitter::neg(buf, sf, oregs[0], iregs[0]);
                self.invalidate_shift_reg(oregs[0]);
            }
            Opcode::And => {
                if let Some(val) = const_iarg(1) {
                    let ok = emitter::and_imm(buf, sf, oregs[0], iregs[0], val);
                    debug_assert!(ok);
                } else if let Some((src, kind, sh)) =
                    self.lookup_shift(iregs[1], sf)
                {
                    emitter::and_reg_shift(
                        buf, sf, oregs[0], iregs[0], src, kind, sh,
                    );
                } else if let Some((src, kind, sh)) =
                    self.lookup_shift(iregs[0], sf)
                {
                    emitter::and_reg_shift(
                        buf, sf, oregs[0], iregs[1], src, kind, sh,
                    );
                } else {
                    emitter::and_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
                }
                self.invalidate_shift_reg(oregs[0]);
            }
            Opcode::Or => {
                if let Some(val) = const_iarg(1) {
                    let ok = emitter::orr_imm(buf, sf, oregs[0], iregs[0], val);
                    debug_assert!(ok);
                } else if let Some((src, kind, sh)) =
                    self.lookup_shift(iregs[1], sf)
                {
                    emitter::orr_reg_shift(
                        buf, sf, oregs[0], iregs[0], src, kind, sh,
                    );
                } else if let Some((src, kind, sh)) =
                    self.lookup_shift(iregs[0], sf)
                {
                    emitter::orr_reg_shift(
                        buf, sf, oregs[0], iregs[1], src, kind, sh,
                    );
                } else {
                    emitter::orr_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
                }
                self.invalidate_shift_reg(oregs[0]);
            }
            Opcode::Xor => {
                if let Some(val) = const_iarg(1) {
                    let ok = emitter::eor_imm(buf, sf, oregs[0], iregs[0], val);
                    debug_assert!(ok);
                } else if let Some((src, kind, sh)) =
                    self.lookup_shift(iregs[1], sf)
                {
                    emitter::eor_reg_shift(
                        buf, sf, oregs[0], iregs[0], src, kind, sh,
                    );
                } else if let Some((src, kind, sh)) =
                    self.lookup_shift(iregs[0], sf)
                {
                    emitter::eor_reg_shift(
                        buf, sf, oregs[0], iregs[1], src, kind, sh,
                    );
                } else {
                    emitter::eor_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
                }
                self.invalidate_shift_reg(oregs[0]);
            }
            Opcode::AndC => {
                emitter::bic_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
                self.invalidate_shift_reg(oregs[0]);
            }
            Opcode::Not => {
                emitter::mvn(buf, sf, oregs[0], iregs[0]);
                self.invalidate_shift_reg(oregs[0]);
            }

            // -- Shifts & rotates --
            Opcode::Shl => {
                if let Some(val) = const_iarg(1) {
                    let sh = (val as u32) & if sf { 63 } else { 31 };
                    emitter::lsl_imm(buf, sf, oregs[0], iregs[0], sh);
                    self.record_shift(
                        oregs[0],
                        iregs[0],
                        sf,
                        emitter::ShiftKind::Lsl,
                        sh,
                    );
                } else {
                    emitter::lslv(buf, sf, oregs[0], iregs[0], iregs[1]);
                    self.invalidate_shift_reg(oregs[0]);
                }
            }
            Opcode::Shr => {
                if let Some(val) = const_iarg(1) {
                    let sh = (val as u32) & if sf { 63 } else { 31 };
                    emitter::lsr_imm(buf, sf, oregs[0], iregs[0], sh);
                    self.record_shift(
                        oregs[0],
                        iregs[0],
                        sf,
                        emitter::ShiftKind::Lsr,
                        sh,
                    );
                } else {
                    emitter::lsrv(buf, sf, oregs[0], iregs[0], iregs[1]);
                    self.invalidate_shift_reg(oregs[0]);
                }
            }
            Opcode::Sar => {
                if let Some(val) = const_iarg(1) {
                    let sh = (val as u32) & if sf { 63 } else { 31 };
                    emitter::asr_imm(buf, sf, oregs[0], iregs[0], sh);
                    self.record_shift(
                        oregs[0],
                        iregs[0],
                        sf,
                        emitter::ShiftKind::Asr,
                        sh,
                    );
                } else {
                    emitter::asrv(buf, sf, oregs[0], iregs[0], iregs[1]);
                    self.invalidate_shift_reg(oregs[0]);
                }
            }
            Opcode::RotR => {
                if let Some(val) = const_iarg(1) {
                    let sh = (val as u32) & if sf { 63 } else { 31 };
                    emitter::ror_imm(buf, sf, oregs[0], iregs[0], sh);
                } else {
                    emitter::rorv(buf, sf, oregs[0], iregs[0], iregs[1]);
                }
            }
            Opcode::RotL => {
                emitter::neg(buf, sf, regs::TMP0, iregs[1]);
                emitter::rorv(buf, sf, oregs[0], iregs[0], regs::TMP0);
            }

            // -- Width conversions --
            Opcode::ExtI32I64 => {
                emitter::sxtw(buf, oregs[0], iregs[0]);
            }
            Opcode::ExtUI32I64 | Opcode::ExtrlI64I32 => {
                // Always emit the 32-bit MOV so the high 32 bits
                // are zeroed even when `oregs[0] == iregs[0]`.
                emitter::mov_reg(buf, false, oregs[0], iregs[0]);
            }
            Opcode::ExtrhI64I32 => {
                emitter::lsr_imm(buf, true, oregs[0], iregs[0], 32);
            }

            // -- Multiply --
            Opcode::Mul => {
                emitter::mul(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::MulS2 => {
                emit_mul2(
                    buf, sf, true, oregs[0], oregs[1], iregs[0], iregs[1],
                );
            }
            Opcode::MulU2 => {
                emit_mul2(
                    buf, sf, false, oregs[0], oregs[1], iregs[0], iregs[1],
                );
            }

            // -- Divide --
            Opcode::DivS2 => {
                if sf {
                    emit_div2_i64(
                        buf, true, oregs[0], oregs[1], iregs[0], iregs[1],
                        iregs[2],
                    );
                } else {
                    emit_div2_i32(
                        buf, true, oregs[0], oregs[1], iregs[0], iregs[1],
                        iregs[2],
                    );
                }
            }
            Opcode::DivU2 => {
                if sf {
                    emit_div2_i64(
                        buf, false, oregs[0], oregs[1], iregs[0], iregs[1],
                        iregs[2],
                    );
                } else {
                    emit_div2_i32(
                        buf, false, oregs[0], oregs[1], iregs[0], iregs[1],
                        iregs[2],
                    );
                }
            }

            // -- Block boundary / exit --
            Opcode::InsnStart => {
                let pc = (u64::from(cargs[1]) << 32) | u64::from(cargs[0]);
                self.cur_insn_pc.store(pc, Ordering::Relaxed);
            }
            Opcode::ExitTb => {
                self.clear_shift_track();
                let val = u64::from(cargs[0]);
                let encoded = crate::ir::tb::encode_tb_exit(ctx.tb_idx, val);
                self.emit_exit_tb(buf, encoded);
            }

            // -- Comparisons & conditional ops --
            Opcode::SetCond => {
                let cond = cond_from_u32(cargs[0]);
                match cond {
                    IrCond::Never => {
                        emitter::mov_imm(buf, sf, oregs[0], 0);
                    }
                    IrCond::Always => {
                        emitter::mov_imm(buf, sf, oregs[0], 1);
                    }
                    _ => {
                        let cc = emit_cmp(buf, sf, iregs[0], iregs[1], cond);
                        emitter::cset(buf, sf, oregs[0], cc);
                    }
                }
            }
            Opcode::NegSetCond => {
                let cond = cond_from_u32(cargs[0]);
                match cond {
                    IrCond::Never => {
                        emitter::mov_imm(buf, sf, oregs[0], 0);
                    }
                    IrCond::Always => {
                        emitter::mov_imm(buf, sf, oregs[0], u64::MAX);
                    }
                    _ => {
                        let cc = emit_cmp(buf, sf, iregs[0], iregs[1], cond);
                        emitter::csetm(buf, sf, oregs[0], cc);
                    }
                }
            }
            Opcode::MovCond => {
                let cond = cond_from_u32(cargs[0]);
                match cond {
                    IrCond::Never => {
                        self.tcg_out_mov(buf, op.op_type, oregs[0], iregs[3]);
                    }
                    IrCond::Always => {
                        self.tcg_out_mov(buf, op.op_type, oregs[0], iregs[2]);
                    }
                    _ => {
                        let cc = emit_cmp(buf, sf, iregs[0], iregs[1], cond);
                        emitter::csel(
                            buf, sf, oregs[0], iregs[2], iregs[3], cc,
                        );
                    }
                }
            }
            Opcode::BrCond => {
                self.clear_shift_track();
                let cond = cond_from_u32(cargs[0]);
                let label_id = cargs[1];
                match cond {
                    IrCond::Never => {}
                    IrCond::Always => {
                        let label = ctx.label(label_id);
                        if label.has_value {
                            self.emit_br(buf, label.value);
                        } else {
                            return Some(self.emit_br_fwd(buf));
                        }
                    }
                    _ => {
                        if let Some(val) = const_iarg(1) {
                            let label = ctx.label(label_id);
                            // Single CBZ/CBNZ when comparing against zero.
                            let val_masked =
                                if sf { val } else { val & 0xffff_ffff };
                            if val_masked == 0
                                && matches!(cond, IrCond::Eq | IrCond::Ne)
                            {
                                let is_nz = cond == IrCond::Ne;
                                if label.has_value {
                                    let at = buf.offset();
                                    let disp = label.value as i64 - at as i64;
                                    assert!(
                                        disp % 4 == 0,
                                        "branch target not insn-aligned"
                                    );
                                    if is_nz {
                                        emitter::cbnz(
                                            buf,
                                            sf,
                                            iregs[0],
                                            (disp / 4) as i32,
                                        );
                                    } else {
                                        emitter::cbz(
                                            buf,
                                            sf,
                                            iregs[0],
                                            (disp / 4) as i32,
                                        );
                                    }
                                    return None;
                                } else {
                                    let offset = buf.offset();
                                    if is_nz {
                                        emitter::cbnz(buf, sf, iregs[0], 0);
                                    } else {
                                        emitter::cbz(buf, sf, iregs[0], 0);
                                    }
                                    return Some(LabelUse {
                                        offset,
                                        kind: LABEL_KIND_IMM19,
                                    });
                                }
                            }
                            let cc = if matches!(
                                cond,
                                IrCond::TstEq | IrCond::TstNe
                            ) {
                                emitter::mov_imm(buf, sf, regs::TMP0, val);
                                emit_cmp(buf, sf, iregs[0], regs::TMP0, cond)
                            } else {
                                emit_cmp_imm(buf, sf, iregs[0], val, cond)
                            };
                            if label.has_value {
                                let at = buf.offset();
                                let disp = label.value as i64 - at as i64;
                                assert!(
                                    disp % 4 == 0,
                                    "branch target not insn-aligned"
                                );
                                emitter::b_cond(buf, cc, (disp / 4) as i32);
                            } else {
                                let offset = buf.offset();
                                emitter::b_cond(buf, cc, 0);
                                return Some(LabelUse {
                                    offset,
                                    kind: LABEL_KIND_IMM19,
                                });
                            }
                        } else {
                            let cc =
                                emit_cmp(buf, sf, iregs[0], iregs[1], cond);
                            let label = ctx.label(label_id);
                            if label.has_value {
                                let at = buf.offset();
                                let disp = label.value as i64 - at as i64;
                                assert!(
                                    disp % 4 == 0,
                                    "branch target not insn-aligned"
                                );
                                emitter::b_cond(buf, cc, (disp / 4) as i32);
                            } else {
                                let offset = buf.offset();
                                emitter::b_cond(buf, cc, 0);
                                return Some(LabelUse {
                                    offset,
                                    kind: LABEL_KIND_IMM19,
                                });
                            }
                        }
                    }
                }
            }

            // -- Carry & borrow chains --
            Opcode::AddCO => {
                emitter::adds_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::AddCI => {
                emitter::adc(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::AddCIO => {
                emitter::adcs(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::AddC1O => {
                emitter::set_carry(buf);
                emitter::adcs(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::SubBO => {
                emitter::subs_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::SubBI => {
                emitter::sbc(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::SubBIO => {
                emitter::sbcs(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::SubB1O => {
                // On AArch64, C=0 encodes a borrow-in of 1 for SBC/SBCS.
                emitter::clear_carry(buf);
                emitter::sbcs(buf, sf, oregs[0], iregs[0], iregs[1]);
            }

            // -- Bit counting --
            Opcode::Clz => {
                let (dst, src, fallback) = (oregs[0], iregs[0], iregs[1]);
                emitter::clz(buf, sf, regs::TMP0, src);
                emitter::cmp_imm(buf, sf, src, 0, false);
                emitter::csel(
                    buf,
                    sf,
                    dst,
                    fallback,
                    regs::TMP0,
                    emitter::Cond::Eq,
                );
            }
            Opcode::Ctz => {
                let (dst, src, fallback) = (oregs[0], iregs[0], iregs[1]);
                emitter::rbit(buf, sf, regs::TMP0, src);
                emitter::clz(buf, sf, regs::TMP0, regs::TMP0);
                emitter::cmp_imm(buf, sf, src, 0, false);
                emitter::csel(
                    buf,
                    sf,
                    dst,
                    fallback,
                    regs::TMP0,
                    emitter::Cond::Eq,
                );
            }
            Opcode::CtPop => {
                let (dst, src) = (oregs[0], iregs[0]);
                let x_src = if sf {
                    src
                } else {
                    // Zero-extend I32 so the upper 4 bytes are zero
                    // before CNT/ADDV sum all 8 bytes.
                    emitter::mov_reg(buf, false, regs::TMP0, src);
                    regs::TMP0
                };
                emitter::fmov_x_to_d(buf, regs::VTMP0, x_src);
                emitter::cnt_8b(buf, regs::VTMP0, regs::VTMP0);
                emitter::addv_b(buf, regs::VTMP0, regs::VTMP0);
                emitter::fmov_d_to_x(buf, dst, regs::VTMP0);
            }

            // -- Byte swap --
            Opcode::Bswap16 => {
                let (dst, src) = (oregs[0], iregs[0]);
                let flags = cargs[0];
                emitter::rev16(buf, false, dst, src);
                if flags & BSWAP_OS != 0 {
                    emitter::sxth(buf, sf, dst, dst);
                } else if flags & BSWAP_OZ != 0 && flags & BSWAP_IZ == 0 {
                    emitter::uxth(buf, dst, dst);
                }
            }
            Opcode::Bswap32 => {
                let (dst, src) = (oregs[0], iregs[0]);
                let flags = cargs[0];
                // 32-bit REV reverses the low 32 bits and zeroes
                // [63:32], satisfying BSWAP_OZ for both I32 and I64.
                emitter::rev(buf, false, dst, src);
                if sf && flags & BSWAP_OS != 0 {
                    emitter::sxtw(buf, dst, dst);
                }
            }
            Opcode::Bswap64 => {
                emitter::rev(buf, true, oregs[0], iregs[0]);
            }

            // -- Bitfield ops --
            Opcode::Extract => {
                emitter::ubfx(buf, sf, oregs[0], iregs[0], cargs[0], cargs[1]);
            }
            Opcode::SExtract => {
                emitter::sbfx(buf, sf, oregs[0], iregs[0], cargs[0], cargs[1]);
            }
            Opcode::Deposit => {
                let (dst, base, val) = (oregs[0], iregs[0], iregs[1]);
                let (ofs, len) = (cargs[0], cargs[1]);
                if dst == base {
                    emitter::bfi(buf, sf, dst, val, ofs, len);
                } else if dst == val {
                    emitter::mov_reg(buf, sf, regs::TMP0, base);
                    emitter::bfi(buf, sf, regs::TMP0, val, ofs, len);
                    emitter::mov_reg(buf, sf, dst, regs::TMP0);
                } else {
                    emitter::mov_reg(buf, sf, dst, base);
                    emitter::bfi(buf, sf, dst, val, ofs, len);
                }
            }
            Opcode::Extract2 => {
                // IR order is (lo, hi); AArch64 EXTR takes (hi, lo).
                emitter::extr(buf, sf, oregs[0], iregs[1], iregs[0], cargs[0]);
            }

            // -- Host memory loads & stores --
            Opcode::Ld => {
                let offset = i64::from(cargs[0] as i32);
                emit_load_offset(
                    buf,
                    ld_st_size(op.op_type),
                    oregs[0],
                    iregs[0],
                    offset,
                );
            }
            Opcode::Ld8U => {
                let offset = i64::from(cargs[0] as i32);
                emit_load_offset(
                    buf,
                    emitter::MemSize::B,
                    oregs[0],
                    iregs[0],
                    offset,
                );
            }
            Opcode::Ld8S => {
                let offset = i64::from(cargs[0] as i32);
                emit_load_signed_offset(
                    buf,
                    emitter::MemSize::B,
                    sf,
                    oregs[0],
                    iregs[0],
                    offset,
                );
            }
            Opcode::Ld16U => {
                let offset = i64::from(cargs[0] as i32);
                emit_load_offset(
                    buf,
                    emitter::MemSize::H,
                    oregs[0],
                    iregs[0],
                    offset,
                );
            }
            Opcode::Ld16S => {
                let offset = i64::from(cargs[0] as i32);
                emit_load_signed_offset(
                    buf,
                    emitter::MemSize::H,
                    sf,
                    oregs[0],
                    iregs[0],
                    offset,
                );
            }
            Opcode::Ld32U => {
                let offset = i64::from(cargs[0] as i32);
                emit_load_offset(
                    buf,
                    emitter::MemSize::W,
                    oregs[0],
                    iregs[0],
                    offset,
                );
            }
            Opcode::Ld32S => {
                let offset = i64::from(cargs[0] as i32);
                emit_load_signed_offset(
                    buf,
                    emitter::MemSize::W,
                    true,
                    oregs[0],
                    iregs[0],
                    offset,
                );
            }
            Opcode::St => {
                let offset = i64::from(cargs[0] as i32);
                emit_store_offset(
                    buf,
                    ld_st_size(op.op_type),
                    iregs[0],
                    iregs[1],
                    offset,
                );
            }
            Opcode::St8 => {
                let offset = i64::from(cargs[0] as i32);
                emit_store_offset(
                    buf,
                    emitter::MemSize::B,
                    iregs[0],
                    iregs[1],
                    offset,
                );
            }
            Opcode::St16 => {
                let offset = i64::from(cargs[0] as i32);
                emit_store_offset(
                    buf,
                    emitter::MemSize::H,
                    iregs[0],
                    iregs[1],
                    offset,
                );
            }
            Opcode::St32 => {
                let offset = i64::from(cargs[0] as i32);
                emit_store_offset(
                    buf,
                    emitter::MemSize::W,
                    iregs[0],
                    iregs[1],
                    offset,
                );
            }

            // -- Guest memory loads & stores --
            Opcode::QemuLd => {
                let dst = oregs[0];
                let addr = iregs[0];
                let memop = MemOp::new(cargs[0] as u16);
                let addr_is_32 = qemu_addr_is_i32(ctx, op);
                if let Some(ref cfg) = self.mmio {
                    self.emit_qemu_ld_mmio(
                        buf,
                        cfg,
                        sf,
                        dst,
                        addr,
                        addr_is_32,
                        memop,
                        ctx.uses_native_fp,
                    );
                } else {
                    let idx = if addr_is_32 {
                        emitter::mov_reg(buf, false, regs::TMP0, addr);
                        regs::TMP0
                    } else {
                        addr
                    };
                    emit_qemu_load_indexed(
                        buf,
                        sf,
                        dst,
                        regs::GUEST_BASE,
                        idx,
                        memop,
                    );
                }
            }
            Opcode::QemuSt => {
                let val = iregs[0];
                let addr = iregs[1];
                let memop = MemOp::new(cargs[0] as u16);
                let addr_is_32 = qemu_addr_is_i32(ctx, op);
                if let Some(ref cfg) = self.mmio {
                    self.emit_qemu_st_mmio(
                        buf,
                        cfg,
                        val,
                        addr,
                        addr_is_32,
                        memop,
                        ctx.uses_native_fp,
                    );
                } else {
                    let size = memop.size();
                    let msize = mem_size_from_code(size);
                    let idx = if addr_is_32 {
                        emitter::mov_reg(buf, false, regs::TMP0, addr);
                        regs::TMP0
                    } else {
                        addr
                    };
                    let src = if memop.is_bswap() && size > 0 {
                        emit_bswap_value(buf, regs::TMP1, val, size);
                        regs::TMP1
                    } else {
                        val
                    };
                    emitter::str_reg(
                        buf,
                        msize,
                        src,
                        regs::GUEST_BASE,
                        idx,
                        false,
                    );
                }
            }

            Opcode::FpBinOp => {
                use crate::ir::opcode::fp_op;
                const V0: u8 = regs::VTMP0; // V31
                const V1: u8 = 30;
                let subop = cargs[0];
                match subop {
                    fp_op::ADD_D..=fp_op::SQRT_S => {
                        let is_f64 = subop <= fp_op::SQRT_D;
                        let is_sqrt =
                            matches!(subop, fp_op::SQRT_D | fp_op::SQRT_S);
                        if is_f64 {
                            emitter::fmov_x_to_d(buf, V0, iregs[0]);
                            if !is_sqrt {
                                emitter::fmov_x_to_d(buf, V1, iregs[1]);
                            }
                        } else {
                            Self::emit_unbox_f32_to_s(buf, V0, iregs[0]);
                            if !is_sqrt {
                                Self::emit_unbox_f32_to_s(buf, V1, iregs[1]);
                            }
                        }
                        match subop {
                            fp_op::ADD_D | fp_op::ADD_S => {
                                emitter::fadd(buf, is_f64, V0, V0, V1);
                            }
                            fp_op::SUB_D | fp_op::SUB_S => {
                                emitter::fsub(buf, is_f64, V0, V0, V1);
                            }
                            fp_op::MUL_D | fp_op::MUL_S => {
                                emitter::fmul(buf, is_f64, V0, V0, V1);
                            }
                            fp_op::DIV_D | fp_op::DIV_S => {
                                emitter::fdiv(buf, is_f64, V0, V0, V1);
                            }
                            fp_op::SQRT_D | fp_op::SQRT_S => {
                                emitter::fsqrt(buf, is_f64, V0, V0);
                            }
                            _ => unreachable!(),
                        }
                        self.emit_finalize_fp(buf, is_f64, oregs[0], V0, true);
                    }
                    fp_op::MIN_D..=fp_op::MAX_S => {
                        const V2: u8 = 29;
                        let is_f64 =
                            matches!(subop, fp_op::MIN_D | fp_op::MAX_D);
                        let is_min =
                            matches!(subop, fp_op::MIN_D | fp_op::MIN_S);
                        if is_f64 {
                            emitter::fmov_x_to_d(buf, V0, iregs[0]);
                            emitter::fmov_x_to_d(buf, V1, iregs[1]);
                        } else {
                            Self::emit_unbox_f32_to_s(buf, V0, iregs[0]);
                            Self::emit_unbox_f32_to_s(buf, V1, iregs[1]);
                        }
                        if is_min {
                            emitter::fminnm(buf, is_f64, V2, V0, V1);
                        } else {
                            emitter::fmaxnm(buf, is_f64, V2, V0, V1);
                        }
                        // ARMv8 FMINNM/FMAXNM returns qNaN on (num, sNaN),
                        // whereas RISC-V minNum/maxNum returns `num` + NV.
                        emitter::fcmp(buf, is_f64, V2, V2);
                        let done_br = buf.offset();
                        emitter::b_cond(buf, emitter::Cond::Vc, 0);
                        emitter::fcmp(buf, is_f64, V0, V0);
                        emitter::b_cond(buf, emitter::Cond::Vs, 2);
                        emitter::mov_v128(buf, V2, V0);
                        emitter::fcmp(buf, is_f64, V1, V1);
                        emitter::b_cond(buf, emitter::Cond::Vs, 2);
                        emitter::mov_v128(buf, V2, V1);
                        let done_off = buf.offset();
                        emitter::patch_branch(
                            buf,
                            done_br,
                            BranchKind::Imm19,
                            done_off,
                        );
                        self.emit_finalize_fp(buf, is_f64, oregs[0], V2, false);
                    }
                    fp_op::FEQ_D..=fp_op::FLE_S => {
                        let is_f64 = subop <= fp_op::FLE_D;
                        if is_f64 {
                            emitter::fmov_x_to_d(buf, V0, iregs[0]);
                            emitter::fmov_x_to_d(buf, V1, iregs[1]);
                        } else {
                            Self::emit_unbox_f32_to_s(buf, V0, iregs[0]);
                            Self::emit_unbox_f32_to_s(buf, V1, iregs[1]);
                        }
                        let cond = match subop {
                            fp_op::FEQ_D | fp_op::FEQ_S => {
                                emitter::fcmp(buf, is_f64, V0, V1);
                                emitter::Cond::Eq
                            }
                            fp_op::FLT_D | fp_op::FLT_S => {
                                emitter::fcmpe(buf, is_f64, V0, V1);
                                emitter::Cond::Mi
                            }
                            fp_op::FLE_D | fp_op::FLE_S => {
                                emitter::fcmpe(buf, is_f64, V0, V1);
                                emitter::Cond::Ls
                            }
                            _ => unreachable!(),
                        };
                        emitter::cset(buf, true, oregs[0], cond);
                    }
                    fp_op::CVT_D_S => {
                        Self::emit_unbox_f32_to_s(buf, V0, iregs[0]);
                        emitter::fcvt_d_s(buf, V0, V0);
                        self.emit_finalize_fp(buf, true, oregs[0], V0, false);
                    }
                    fp_op::CVT_S_D => {
                        emitter::fmov_x_to_d(buf, V0, iregs[0]);
                        emitter::fcvt_s_d(buf, V0, V0);
                        self.emit_finalize_fp(buf, false, oregs[0], V0, true);
                    }
                    fp_op::CVT_D_W..=fp_op::CVT_S_LU => {
                        let is_f64 = subop <= fp_op::CVT_D_LU;
                        let is_i64 = matches!(
                            subop,
                            fp_op::CVT_D_L
                                | fp_op::CVT_D_LU
                                | fp_op::CVT_S_L
                                | fp_op::CVT_S_LU
                        );
                        let is_signed = matches!(
                            subop,
                            fp_op::CVT_D_W
                                | fp_op::CVT_D_L
                                | fp_op::CVT_S_W
                                | fp_op::CVT_S_L
                        );
                        if is_signed {
                            emitter::scvtf(buf, is_i64, is_f64, V0, iregs[0]);
                        } else {
                            emitter::ucvtf(buf, is_i64, is_f64, V0, iregs[0]);
                        }
                        self.emit_finalize_fp(buf, is_f64, oregs[0], V0, false);
                    }
                    fp_op::CVT_W_D_RNE..=fp_op::CVT_LU_S_RTZ => {
                        let is_f64 = subop <= fp_op::CVT_LU_D_RTZ;
                        let base = if is_f64 {
                            subop - fp_op::CVT_W_D_RNE
                        } else {
                            subop - fp_op::CVT_W_S_RNE
                        };
                        let is_rtz = base >= 4;
                        let kind = base & 3; // 0=W, 1=WU, 2=L, 3=LU
                        let is_i64 = kind >= 2;
                        let is_signed = (kind & 1) == 0;
                        if is_f64 {
                            emitter::fmov_x_to_d(buf, V0, iregs[0]);
                        } else {
                            Self::emit_unbox_f32_to_s(buf, V0, iregs[0]);
                        }
                        // ARMv8 FCVT{N,Z}{S,U} yields 0 on NaN, whereas RISC-V
                        // returns the maximum representable integer.
                        emitter::fcmp(buf, is_f64, V0, V0);
                        emitter::fcvt_to_int(
                            buf,
                            is_i64,
                            is_f64,
                            !is_signed,
                            is_rtz,
                            regs::TMP0,
                            V0,
                        );
                        let nan_val = match kind {
                            0 => i32::MAX as u64,
                            1 => u32::MAX as u64,
                            2 => i64::MAX as u64,
                            _ => u64::MAX,
                        };
                        emitter::mov_imm(buf, is_i64, regs::TMP1, nan_val);
                        emitter::csel(
                            buf,
                            is_i64,
                            oregs[0],
                            regs::TMP0,
                            regs::TMP1,
                            emitter::Cond::Vc,
                        );
                        if !is_i64 {
                            emitter::sxtw(buf, oregs[0], oregs[0]);
                        }
                    }
                    _ => unreachable!("unknown FpBinOp subop {subop}"),
                }
            }
            Opcode::FpFma => {
                use crate::ir::opcode::fp_op;
                const V0: u8 = regs::VTMP0; // V31
                const V1: u8 = 30;
                const V2: u8 = 29;
                let subop = cargs[0];
                let is_f64 = subop <= fp_op::NMADD_D;
                if is_f64 {
                    emitter::fmov_x_to_d(buf, V0, iregs[0]);
                    emitter::fmov_x_to_d(buf, V1, iregs[1]);
                    emitter::fmov_x_to_d(buf, V2, iregs[2]);
                } else {
                    Self::emit_unbox_f32_to_s(buf, V0, iregs[0]);
                    Self::emit_unbox_f32_to_s(buf, V1, iregs[1]);
                    Self::emit_unbox_f32_to_s(buf, V2, iregs[2]);
                }
                match subop {
                    // +(a * b) + c
                    fp_op::MADD_D | fp_op::MADD_S => {
                        emitter::fmadd(buf, is_f64, V0, V0, V1, V2);
                    }
                    // +(a * b) - c = +(a * b) + (-c)
                    fp_op::MSUB_D | fp_op::MSUB_S => {
                        emitter::fneg(buf, is_f64, V2, V2);
                        emitter::fmadd(buf, is_f64, V0, V0, V1, V2);
                    }
                    // -(a * b) + c
                    fp_op::NMSUB_D | fp_op::NMSUB_S => {
                        emitter::fmsub(buf, is_f64, V0, V0, V1, V2);
                    }
                    // -(a * b) - c = -(a * b) + (-c)
                    fp_op::NMADD_D | fp_op::NMADD_S => {
                        emitter::fneg(buf, is_f64, V2, V2);
                        emitter::fmsub(buf, is_f64, V0, V0, V1, V2);
                    }
                    _ => unreachable!("unknown FpFma subop {subop}"),
                }
                self.emit_finalize_fp(buf, is_f64, oregs[0], V0, true);
            }
            Opcode::FpSync => {
                if ctx.uses_native_fp {
                    self.emit_fp_sync(buf);
                    self.emit_fp_begin(buf);
                }
            }
            Opcode::VecAlu128 => {
                use crate::ir::opcode::vec128_op;
                const V0: u8 = regs::VTMP0; // V31
                const V1: u8 = 30;
                const V2: u8 = 29;
                let subop = cargs[0];
                let kind = vec128_op::kind(subop);
                let sz = vec128_op::size_code(subop);
                let vbase = cargs[4];
                let vd_off = vbase + cargs[1] * 32;
                let vs2_off = vbase + cargs[2] * 32;
                let vs1_off = vbase + cargs[3] * 32;
                let ok1 = emitter::ldr_q(buf, V0, regs::ENV, vs2_off);
                let ok2 = emitter::ldr_q(buf, V1, regs::ENV, vs1_off);
                debug_assert!(ok1 && ok2);
                match kind {
                    vec128_op::KIND_ADD => {
                        emitter::add_v128(buf, sz, V0, V0, V1);
                        let ok = emitter::str_q(buf, V0, regs::ENV, vd_off);
                        debug_assert!(ok);
                    }
                    vec128_op::KIND_SUB => {
                        emitter::sub_v128(buf, sz, V0, V0, V1);
                        let ok = emitter::str_q(buf, V0, regs::ENV, vd_off);
                        debug_assert!(ok);
                    }
                    vec128_op::KIND_MUL => {
                        emitter::mul_v128(buf, sz, V0, V0, V1);
                        let ok = emitter::str_q(buf, V0, regs::ENV, vd_off);
                        debug_assert!(ok);
                    }
                    vec128_op::KIND_MACC => {
                        let ok = emitter::ldr_q(buf, V2, regs::ENV, vd_off);
                        debug_assert!(ok);
                        emitter::mla_v128(buf, sz, V2, V0, V1);
                        let ok = emitter::str_q(buf, V2, regs::ENV, vd_off);
                        debug_assert!(ok);
                    }
                    vec128_op::KIND_NMSAC => {
                        let ok = emitter::ldr_q(buf, V2, regs::ENV, vd_off);
                        debug_assert!(ok);
                        emitter::mls_v128(buf, sz, V2, V0, V1);
                        let ok = emitter::str_q(buf, V2, regs::ENV, vd_off);
                        debug_assert!(ok);
                    }
                    vec128_op::KIND_AND => {
                        emitter::and_v128(buf, V0, V0, V1);
                        let ok = emitter::str_q(buf, V0, regs::ENV, vd_off);
                        debug_assert!(ok);
                    }
                    vec128_op::KIND_OR => {
                        emitter::orr_v128(buf, V0, V0, V1);
                        let ok = emitter::str_q(buf, V0, regs::ENV, vd_off);
                        debug_assert!(ok);
                    }
                    vec128_op::KIND_XOR => {
                        emitter::eor_v128(buf, V0, V0, V1);
                        let ok = emitter::str_q(buf, V0, regs::ENV, vd_off);
                        debug_assert!(ok);
                    }
                    _ => unreachable!("unknown VecAlu128 kind {kind}"),
                }
            }
            Opcode::VecFp128 => {
                use crate::ir::opcode::vec_fp128_op;
                const VRES: u8 = regs::VTMP0; // V31: final canonicalized result
                const V1: u8 = 30; // vs1
                const V2: u8 = 29; // vs2
                const VD: u8 = 28; // vd input (for FMA)
                const VCONST: u8 = 27; // canonical NaN / min_normal scratch

                let subop = cargs[0];
                let kind = vec_fp128_op::kind(subop);
                let is_f64 = vec_fp128_op::is_f64(subop);
                let packed = cargs[1];
                let vd = packed & 0x1f;
                let vs2 = (packed >> 8) & 0x1f;
                let vs1 = (packed >> 16) & 0x1f;
                let vbase = cargs[2];
                let vd_off = vbase + vd * 32;
                let vs2_off = vbase + vs2 * 32;
                let vs1_off = vbase + vs1 * 32;
                let insn = cargs[3];
                let helper = u64::from(cargs[4]) | (u64::from(cargs[5]) << 32);

                let ok = emitter::ldr_q(buf, V2, regs::ENV, vs2_off);
                debug_assert!(ok);
                if kind != vec_fp128_op::KIND_FSQRT {
                    let ok = emitter::ldr_q(buf, V1, regs::ENV, vs1_off);
                    debug_assert!(ok);
                }
                if kind >= vec_fp128_op::KIND_FMACC {
                    let ok = emitter::ldr_q(buf, VD, regs::ENV, vd_off);
                    debug_assert!(ok);
                }

                match kind {
                    vec_fp128_op::KIND_FADD => {
                        emitter::fadd_v128(buf, is_f64, VCONST, V2, V1);
                    }
                    vec_fp128_op::KIND_FSUB => {
                        emitter::fsub_v128(buf, is_f64, VCONST, V2, V1);
                    }
                    vec_fp128_op::KIND_FMUL => {
                        emitter::fmul_v128(buf, is_f64, VCONST, V2, V1);
                    }
                    vec_fp128_op::KIND_FDIV => {
                        emitter::fdiv_v128(buf, is_f64, VCONST, V2, V1);
                    }
                    vec_fp128_op::KIND_FSQRT => {
                        emitter::fsqrt_v128(buf, is_f64, VCONST, V2);
                    }
                    vec_fp128_op::KIND_FMACC => {
                        emitter::mov_v128(buf, VCONST, VD);
                        emitter::fmla_v128(buf, is_f64, VCONST, V1, V2);
                    }
                    vec_fp128_op::KIND_FNMACC => {
                        emitter::fneg_v128(buf, is_f64, VCONST, VD);
                        emitter::fmls_v128(buf, is_f64, VCONST, V1, V2);
                    }
                    vec_fp128_op::KIND_FMSAC => {
                        emitter::fneg_v128(buf, is_f64, VCONST, VD);
                        emitter::fmla_v128(buf, is_f64, VCONST, V1, V2);
                    }
                    vec_fp128_op::KIND_FNMSAC => {
                        emitter::mov_v128(buf, VCONST, VD);
                        emitter::fmls_v128(buf, is_f64, VCONST, V1, V2);
                    }
                    vec_fp128_op::KIND_FMADD => {
                        emitter::mov_v128(buf, VCONST, V2);
                        emitter::fmla_v128(buf, is_f64, VCONST, V1, VD);
                    }
                    vec_fp128_op::KIND_FNMADD => {
                        emitter::fneg_v128(buf, is_f64, VCONST, V2);
                        emitter::fmls_v128(buf, is_f64, VCONST, V1, VD);
                    }
                    vec_fp128_op::KIND_FMSUB => {
                        emitter::fneg_v128(buf, is_f64, VCONST, V2);
                        emitter::fmla_v128(buf, is_f64, VCONST, V1, VD);
                    }
                    vec_fp128_op::KIND_FNMSUB => {
                        emitter::mov_v128(buf, VCONST, V2);
                        emitter::fmls_v128(buf, is_f64, VCONST, V1, VD);
                    }
                    _ => unreachable!("unknown VecFp128 kind {kind}"),
                }

                // Canonicalize NaN lanes: VRES = (VCONST == VCONST) ? VCONST : qNaN.
                emitter::fcmeq_v128(buf, is_f64, VRES, VCONST, VCONST);
                if is_f64 {
                    emitter::movz(buf, true, regs::TMP0, 0x7ff8, 48);
                } else {
                    emitter::movz(buf, false, regs::TMP0, 0x7fc0, 16);
                }
                emitter::dup_v128_gpr(buf, is_f64, V1, regs::TMP0);
                emitter::bsl_v128(buf, VRES, VCONST, V1);

                if self.fflags_offset != 0 {
                    // Intercept any lane with |lane| <= min_normal before
                    // overwriting `[ENV + vd_off]`.
                    emitter::fabs_v128(buf, is_f64, V1, VRES);
                    if is_f64 {
                        emitter::movz(buf, true, regs::TMP0, 0x0010, 48);
                    } else {
                        emitter::movz(buf, false, regs::TMP0, 0x0080, 16);
                    }
                    emitter::dup_v128_gpr(buf, is_f64, V2, regs::TMP0);
                    emitter::cmhs_v128(buf, is_f64, V1, V2, V1);
                    if is_f64 {
                        emitter::addp_2d(buf, V1, V1);
                        emitter::fmov_d_to_x(buf, regs::TMP0, V1);
                    } else {
                        emitter::umaxv_4s(buf, V1, V1);
                        emitter::fmov_s_to_w(buf, regs::TMP0, V1);
                    }
                    let branch_off = buf.offset();
                    emitter::cbnz(buf, is_f64, regs::TMP0, 0);
                    let ok = emitter::str_q(buf, VRES, regs::ENV, vd_off);
                    debug_assert!(ok);
                    let resume_off = buf.offset();
                    AARCH64_SCRATCH.with(|cell| {
                        let mut s = cell.borrow_mut();
                        let lazy_sync = std::mem::take(&mut s.lazy_sync);
                        s.vec_fp_slow_paths.push(VecFpSlowPath {
                            branch_off,
                            resume_off,
                            vd_off,
                            insn,
                            helper,
                            lazy_sync,
                        });
                    });
                } else {
                    let ok = emitter::str_q(buf, VRES, regs::ENV, vd_off);
                    debug_assert!(ok);
                }
            }
            Opcode::QemuLd128 | Opcode::QemuSt128 => {
                let is_store = op.opc == Opcode::QemuSt128;
                let addr = iregs[0];
                let vreg_byte_off = cargs[4] + cargs[0] * 32;
                let insn = cargs[1];
                let helper = (u64::from(cargs[3]) << 32) | u64::from(cargs[2]);
                let cfg = self
                    .mmio
                    .as_ref()
                    .expect("QemuLd128/St128 requires SoftMmuConfig");
                self.emit_qemu_vec128_mmio(
                    buf,
                    cfg,
                    is_store,
                    addr,
                    vreg_byte_off,
                    insn,
                    helper,
                    ctx.uses_native_fp,
                );
            }

            Opcode::GotoTb => {
                self.clear_shift_track();
                let slot = usize::try_from(cargs[0])
                    .expect("goto_tb slot must fit usize");
                assert!(slot < 2, "goto_tb slot {slot} out of range");
                let (jmp, reset) = self.emit_goto_tb(buf);
                AARCH64_SCRATCH.with(|cell| {
                    let mut s = cell.borrow_mut();
                    assert!(
                        s.goto_tb_info[slot].is_none(),
                        "duplicate goto_tb slot {slot}"
                    );
                    s.goto_tb_info[slot] = Some((jmp, reset));
                });
            }
            Opcode::GotoPtr => {
                self.clear_shift_track();
                emitter::br(buf, iregs[0]);
            }
            Opcode::Call => {
                self.clear_shift_track();
                if let Some(ref cfg) = self.mmio {
                    self.emit_store_cur_fault_pc(buf, cfg);
                }
                let func = (cargs[1] as u64) << 32 | (cargs[0] as u64);
                emitter::mov_imm(buf, true, regs::TMP0, func);
                emitter::blr(buf, regs::TMP0);
            }

            _ => {
                unimplemented!(
                    "aarch64 tcg_out_op: {:?} not implemented yet",
                    op.opc
                );
            }
        }
        if matches!(
            op.opc,
            Opcode::BrCond
                | Opcode::ExitTb
                | Opcode::GotoTb
                | Opcode::GotoPtr
                | Opcode::Call
        ) {
            self.clear_shift_track();
        } else if !matches!(op.opc, Opcode::Shl | Opcode::Shr | Opcode::Sar)
            || const_iarg(1).is_none()
        {
            for &r in oregs {
                self.invalidate_shift_reg(r);
            }
        }
        None
    }

    fn allocatable_regs(&self) -> RegSet {
        ALLOCATABLE_REGS
    }

    fn caller_saved_regs(&self) -> &'static [u8] {
        CALLER_SAVED
    }

    fn call_arg_regs(&self) -> &'static [u8] {
        CALL_ARG_REGS_NUM
    }

    fn scratch_reg(&self) -> u8 {
        SCRATCH_REG
    }

    fn emit_br(&self, buf: &mut CodeBuffer, target: usize) {
        self.clear_shift_track();
        let at = buf.offset();
        let disp = target as i64 - at as i64;
        assert!(disp % 4 == 0, "branch target not insn-aligned");
        emitter::b(buf, (disp / 4) as i32);
    }

    fn emit_br_fwd(&self, buf: &mut CodeBuffer) -> LabelUse {
        self.clear_shift_track();
        let offset = buf.offset();
        // Placeholder; patched by `patch_label_use` once the
        // branch target is known.
        emitter::b(buf, 0);
        LabelUse {
            offset,
            kind: LABEL_KIND_IMM26,
        }
    }

    fn patch_label_use(
        &self,
        buf: &mut CodeBuffer,
        u: LabelUse,
        target: usize,
    ) {
        let kind = branch_kind_from_label_kind(u.kind);
        emitter::patch_branch(buf, u.offset, kind, target);
    }

    fn emit_mb(&self, buf: &mut CodeBuffer, bar: u32) {
        // TCG_MO_* ordering bits and their AArch64 mapping,
        // matching QEMU's tcg/aarch64/tcg-target.c.inc
        // tcg_out_mb(): LD_LD=0x01, ST_LD=0x02, LD_ST=0x04,
        // ST_ST=0x08. A request within {LD_LD, LD_ST} maps to a
        // load-only barrier, exactly {ST_ST} to a store-only
        // barrier, and anything else (including any ST_LD bit)
        // needs the full barrier.
        const LD_LD: u32 = 0x01;
        const LD_ST: u32 = 0x04;
        const ST_ST: u32 = 0x08;
        const ALL: u32 = 0x0f;
        let mo = bar & ALL;
        let domain = if mo == ST_ST {
            BarrierDomain::Ishst
        } else if mo != 0 && (mo & !(LD_LD | LD_ST)) == 0 {
            BarrierDomain::Ishld
        } else {
            BarrierDomain::Ish
        };
        emitter::dmb(buf, domain);
    }

    fn guest_base_offset(&self) -> i32 {
        self.guest_base_offset
    }

    fn neg_align_offset(&self) -> i32 {
        self.neg_align_off
    }

    fn exit_flag_ptr_offset(&self) -> i32 {
        self.exit_flag_ptr_off
    }

    fn soft_mmu_config(&self) -> Option<&SoftMmuConfig> {
        self.mmio.as_ref()
    }

    fn goto_tb_offsets(&self) -> [Option<(usize, usize)>; 2] {
        AARCH64_SCRATCH.with(|cell| cell.borrow().goto_tb_info)
    }

    fn clear_goto_tb_offsets(&self) {
        AARCH64_SCRATCH.with(|cell| {
            cell.borrow_mut().goto_tb_info = [None, None];
        });
    }
}
