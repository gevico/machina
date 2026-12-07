//! AArch64 host code generator.
//!
//! Provides the register sets, frame and env-register setup,
//! and `HostCodeGen` implementation for AArch64 hosts.

use crate::aarch64::constraints::{
    self, ALLOCATABLE_REGS, CALLER_SAVED, CALL_ARG_REGS_NUM, RESERVED_REGS,
    SCRATCH_REG,
};
use crate::aarch64::emitter::{self, BarrierDomain, BranchKind};
use crate::aarch64::regs;
use crate::code_buffer::CodeBuffer;
use crate::constraint::OpConstraint;
use crate::ir::{Cond as IrCond, Context, LabelUse, Op, Opcode, RegSet, Type};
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

/// Space reserved for outgoing helper-call arguments on the
/// stack, mirroring the x86-64 backend's
/// `STATIC_CALL_ARGS_SIZE`.
const STATIC_CALL_ARGS_SIZE: usize = 128;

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

/// Load `[base, #offset]` into `dst`, using the scaled-immediate
/// encoding when it fits and otherwise materialising `offset`
/// into TMP0 and falling back to register-offset addressing.
fn emit_load_offset(
    buf: &mut CodeBuffer,
    size: emitter::MemSize,
    dst: u8,
    base: u8,
    offset: i64,
) {
    if let Ok(off) = u32::try_from(offset) {
        if emitter::ldr(buf, size, dst, base, off) {
            return;
        }
    }
    emitter::mov_imm(buf, true, regs::TMP0, offset as u64);
    emitter::ldr_reg(buf, size, dst, base, regs::TMP0, false);
}

/// Store `src` into `[base, #offset]`, same fallback as
/// [`emit_load_offset`].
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
    emitter::mov_imm(buf, true, regs::TMP0, offset as u64);
    emitter::str_reg(buf, size, src, base, regs::TMP0, false);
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
}

impl Aarch64CodeGen {
    pub fn new() -> Self {
        Self {
            prologue_offset: 0,
            epilogue_return_zero_offset: 0,
            tb_ret_offset: 0,
            code_gen_start: 0,
            mmio: None,
            guest_base_offset: 0,
            neg_align_off: 0,
        }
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
        _buf: &CodeBuffer,
        _jump_offset: usize,
        _target_offset: usize,
    ) {
        unimplemented!("aarch64 patch_jump (goto_tb): not implemented yet")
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
            (CPU_TEMP_BUF_NLONGS * 8) as i64,
        );
    }

    fn op_constraint(&self, opc: Opcode) -> &'static OpConstraint {
        constraints::op_constraint(opc)
    }

    fn tcg_out_mov(&self, buf: &mut CodeBuffer, ty: Type, dst: u8, src: u8) {
        if dst == src {
            return;
        }
        emitter::mov_reg(buf, ty == Type::I64, dst, src);
    }

    fn tcg_out_movi(&self, buf: &mut CodeBuffer, ty: Type, dst: u8, val: u64) {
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
        match op.opc {
            // -- Arithmetic & logical --
            Opcode::Add => {
                emitter::add_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::Sub => {
                emitter::sub_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::Neg => {
                emitter::neg(buf, sf, oregs[0], iregs[0]);
            }
            Opcode::And => {
                emitter::and_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::Or => {
                emitter::orr_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::Xor => {
                emitter::eor_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::AndC => {
                emitter::bic_reg(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::Not => {
                emitter::mvn(buf, sf, oregs[0], iregs[0]);
            }

            // -- Shifts & rotates --
            Opcode::Shl => {
                emitter::lslv(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::Shr => {
                emitter::lsrv(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::Sar => {
                emitter::asrv(buf, sf, oregs[0], iregs[0], iregs[1]);
            }
            Opcode::RotR => {
                emitter::rorv(buf, sf, oregs[0], iregs[0], iregs[1]);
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
                if let Some(ref cfg) = self.mmio {
                    let pc = (u64::from(cargs[1]) << 32) | u64::from(cargs[0]);
                    emitter::mov_imm(buf, true, regs::TMP1, pc);
                    emit_store_offset(
                        buf,
                        emitter::MemSize::X,
                        regs::TMP1,
                        regs::ENV,
                        cfg.fault_pc_offset as i64,
                    );
                }
            }
            Opcode::ExitTb => {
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
                        let cc = emit_cmp(buf, sf, iregs[0], iregs[1], cond);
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

            _ => {
                unimplemented!(
                    "aarch64 tcg_out_op: {:?} not implemented yet",
                    op.opc
                );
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
        let at = buf.offset();
        let disp = target as i64 - at as i64;
        assert!(disp % 4 == 0, "branch target not insn-aligned");
        emitter::b(buf, (disp / 4) as i32);
    }

    fn emit_br_fwd(&self, buf: &mut CodeBuffer) -> LabelUse {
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

    fn neg_align_offset(&self) -> i32 {
        self.neg_align_off
    }

    fn goto_tb_offsets(&self) -> [Option<(usize, usize)>; 2] {
        unimplemented!("aarch64 goto_tb_offsets: not implemented yet")
    }

    fn clear_goto_tb_offsets(&self) {
        unimplemented!("aarch64 clear_goto_tb_offsets: not implemented yet")
    }
}
