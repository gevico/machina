//! AArch64 (A64) instruction decoder and DBT IR translator.
//!
//! Decodes ARMv8-A A64 32-bit instructions directly into Machina DBT IR
//! (`machina_accel::ir::Context`) with `#![forbid(unsafe_code)]`.

pub mod helpers;
pub mod neon;

use machina_accel::ir::tb::{
    EXCP_AARCH64_DONE, EXCP_AARCH64_PSCI, EXCP_AARCH64_WFI, TB_EXIT_IDX0,
};
use machina_accel::ir::{Cond, Context, MemOp, TempIdx, Type};
use machina_accel::jit_helper;
use machina_memory::ram::GuestCodeView;

use super::cpu::{
    vreg_offset, xreg_offset, Aarch64Cpu, NUM_XREGS, PC_OFFSET, PSTATE_OFFSET,
};
use super::exception::{EC_BRK64, EC_HVC64, EC_SMC64, EC_SVC64, EC_UNKNOWN};
use super::sysreg::sysreg_id_from_insn;
use crate::{DisasContextBase, DisasJumpType, TranslatorOps};

pub struct Aarch64DisasContext {
    pub base: DisasContextBase,
    pub env: TempIdx,
    pub xregs: [TempIdx; NUM_XREGS],
    pub pc: TempIdx,
    pub pstate: TempIdx,
    pub code: GuestCodeView,
}

impl Aarch64DisasContext {
    pub const GLOBAL_COUNT: u32 = 1 + NUM_XREGS as u32 + 2;

    #[must_use]
    pub fn new(pc: u64, code: GuestCodeView) -> Self {
        Self {
            base: DisasContextBase {
                pc_first: pc,
                pc_next: pc,
                is_jmp: DisasJumpType::Next,
                num_insns: 0,
                max_insns: 64,
            },
            env: TempIdx(0),
            xregs: [TempIdx(0); NUM_XREGS],
            pc: TempIdx(0),
            pstate: TempIdx(0),
            code,
        }
    }

    pub fn bind_existing_globals(&mut self, ir: &Context) {
        assert_eq!(ir.nb_globals(), Self::GLOBAL_COUNT);
        self.env = TempIdx(0);
        for (i, slot) in self.xregs.iter_mut().enumerate() {
            *slot = TempIdx((1 + i) as u32);
        }
        self.pc = TempIdx(1 + NUM_XREGS as u32);
        self.pstate = TempIdx(2 + NUM_XREGS as u32);
    }
}

pub struct Aarch64Translator;

impl TranslatorOps for Aarch64Translator {
    type DisasContext = Aarch64DisasContext;

    fn init_disas_context(ctx: &mut Aarch64DisasContext, ir: &mut Context) {
        if ir.nb_globals() == Aarch64DisasContext::GLOBAL_COUNT {
            ctx.bind_existing_globals(ir);
            return;
        }
        ctx.env = ir.new_fixed(Type::I64, ir.env_reg(), "env");
        for (i, slot) in ctx.xregs.iter_mut().enumerate() {
            let name = if i == 31 { "sp" } else { XREG_NAMES[i] };
            *slot = ir.new_global(
                Type::I64,
                ctx.env,
                i64::try_from(xreg_offset(i)).unwrap(),
                name,
            );
        }
        ctx.pc = ir.new_global(
            Type::I64,
            ctx.env,
            i64::try_from(PC_OFFSET).unwrap(),
            "pc",
        );
        ctx.pstate = ir.new_global(
            Type::I64,
            ctx.env,
            i64::try_from(PSTATE_OFFSET).unwrap(),
            "pstate",
        );
    }

    fn tb_start(_ctx: &mut Aarch64DisasContext, _ir: &mut Context) {}

    fn insn_start(ctx: &mut Aarch64DisasContext, ir: &mut Context) {
        ir.gen_insn_start(ctx.base.pc_next);
    }

    fn translate_insn(ctx: &mut Aarch64DisasContext, ir: &mut Context) {
        let cur_pc = ctx.base.pc_next;
        let Some(insn) = ctx.code.fetch_u32(cur_pc) else {
            let pc_c = ir.new_const(Type::I64, cur_pc);
            ir.gen_mov(Type::I64, ctx.pc, pc_c);
            ir.gen_exit_tb(EXCP_AARCH64_DONE);
            ctx.base.is_jmp = DisasJumpType::NoReturn;
            return;
        };
        ctx.base.pc_next = cur_pc.wrapping_add(4);
        ctx.base.num_insns += 1;

        if !decode_a64(ctx, ir, insn, cur_pc) {
            // Unrecognized opcode -> deliver EC_UNKNOWN synchronous exception.
            let ec = ir.new_const(Type::I64, u64::from(EC_UNKNOWN));
            let iss = ir.new_const(Type::I64, u64::from(insn));
            let rpc = ir.new_const(Type::I64, cur_pc);
            let dst = ir.new_temp(Type::I64);
            ir.gen_call(
                dst,
                jit_helper!(Aarch64Cpu, helpers::aarch64_helper_exception, 3),
                &[ctx.env, ec, iss, rpc],
            );
            ir.gen_mov(Type::I64, ctx.pc, dst);
            ir.gen_exit_tb(EXCP_AARCH64_DONE);
            ctx.base.is_jmp = DisasJumpType::NoReturn;
        }
    }

    fn tb_stop(ctx: &mut Aarch64DisasContext, ir: &mut Context) {
        if ctx.base.is_jmp != DisasJumpType::NoReturn {
            let next = ir.new_const(Type::I64, ctx.base.pc_next);
            ir.gen_mov(Type::I64, ctx.pc, next);
            ir.gen_goto_tb(0);
            ir.gen_exit_tb(TB_EXIT_IDX0);
        }
    }

    fn base(ctx: &Aarch64DisasContext) -> &DisasContextBase {
        &ctx.base
    }

    fn base_mut(ctx: &mut Aarch64DisasContext) -> &mut DisasContextBase {
        &mut ctx.base
    }
}

const XREG_NAMES: [&str; 31] = [
    "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11",
    "x12", "x13", "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21",
    "x22", "x23", "x24", "x25", "x26", "x27", "x28", "x29", "x30",
];

// ── Register access helpers ─────────────────────────────────────────────

fn read_gpr(
    ctx: &Aarch64DisasContext,
    ir: &mut Context,
    reg: u32,
    use_sp: bool,
    is_64: bool,
) -> TempIdx {
    let reg = (reg & 31) as usize;
    let raw = if reg == 31 && !use_sp {
        ir.new_const(Type::I64, 0)
    } else {
        let t = ir.new_temp(Type::I64);
        ir.gen_mov(Type::I64, t, ctx.xregs[reg]);
        t
    };
    if is_64 {
        raw
    } else {
        let mask = ir.new_const(Type::I64, 0xFFFF_FFFF);
        let out = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, out, raw, mask);
        out
    }
}

fn write_gpr(
    ctx: &Aarch64DisasContext,
    ir: &mut Context,
    reg: u32,
    val: TempIdx,
    use_sp: bool,
    is_64: bool,
) {
    let reg = (reg & 31) as usize;
    if reg == 31 && !use_sp {
        return;
    }
    if is_64 {
        ir.gen_mov(Type::I64, ctx.xregs[reg], val);
    } else {
        let mask = ir.new_const(Type::I64, 0xFFFF_FFFF);
        ir.gen_and(Type::I64, ctx.xregs[reg], val, mask);
    }
}

fn sign_extend(val: u32, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((u64::from(val) << shift) as i64) >> shift
}

/// ARMv8 `DecodeBitMasks(N, imms, immr, immediate)` -> `Option<u64>`.
#[must_use]
pub fn decode_bitmask_imm(
    n: u32,
    imms: u32,
    immr: u32,
    is_64: bool,
) -> Option<u64> {
    let combined = ((n & 1) << 6) | ((!imms) & 0x3F);
    let len = 31u32.checked_sub(combined.leading_zeros())?;
    if len < 1 || (!is_64 && len == 6) {
        return None;
    }
    let levels = (1u32 << len) - 1;
    let s = imms & levels;
    let r = immr & levels;
    if s == levels {
        return None;
    }
    let esize = 1u32 << len;
    let welem: u64 = if s + 1 == 64 {
        u64::MAX
    } else {
        (1u64 << (s + 1)) - 1
    };
    let rotated = if esize == 64 {
        welem.rotate_right(r)
    } else {
        let mask = (1u64 << esize) - 1;
        let low = welem & mask;
        ((low >> r) | (low << (esize - r))) & mask
    };
    let mut pattern = 0u64;
    let total = if is_64 { 64 } else { 32 };
    let mut shift = 0;
    while shift < total {
        pattern |= rotated << shift;
        shift += esize;
    }
    Some(pattern)
}

fn apply_shift(
    ir: &mut Context,
    val: TempIdx,
    shift_type: u32,
    amount: u32,
    is_64: bool,
) -> TempIdx {
    if amount == 0 {
        return val;
    }
    let amt = ir.new_const(Type::I64, u64::from(amount));
    let out = ir.new_temp(Type::I64);
    if is_64 {
        match shift_type & 3 {
            0 => ir.gen_shl(Type::I64, out, val, amt),
            1 => ir.gen_shr(Type::I64, out, val, amt),
            2 => ir.gen_sar(Type::I64, out, val, amt),
            _ => ir.gen_rotr(Type::I64, out, val, amt),
        };
    } else {
        let mask = ir.new_const(Type::I64, 0xFFFF_FFFF);
        let v32 = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, v32, val, mask);
        match shift_type & 3 {
            0 => {
                let tmp = ir.new_temp(Type::I64);
                ir.gen_shl(Type::I64, tmp, v32, amt);
                ir.gen_and(Type::I64, out, tmp, mask);
            }
            1 => {
                ir.gen_shr(Type::I64, out, v32, amt);
            }
            2 => {
                let sext = ir.new_temp(Type::I64);
                ir.gen_sextract(Type::I64, sext, v32, 0, 32);
                let shifted = ir.new_temp(Type::I64);
                ir.gen_sar(Type::I64, shifted, sext, amt);
                ir.gen_and(Type::I64, out, shifted, mask);
            }
            _ => {
                let hi_amt =
                    ir.new_const(Type::I64, u64::from(32 - (amount & 31)));
                let r1 = ir.new_temp(Type::I64);
                let r2 = ir.new_temp(Type::I64);
                let comb = ir.new_temp(Type::I64);
                ir.gen_shr(Type::I64, r1, v32, amt);
                ir.gen_shl(Type::I64, r2, v32, hi_amt);
                ir.gen_or(Type::I64, comb, r1, r2);
                ir.gen_and(Type::I64, out, comb, mask);
            }
        }
    }
    out
}

fn apply_extend(
    ir: &mut Context,
    val: TempIdx,
    option: u32,
    amount: u32,
    is_64: bool,
) -> TempIdx {
    let ext = ir.new_temp(Type::I64);
    match option & 7 {
        0 => ir.gen_extract(Type::I64, ext, val, 0, 8), // UXTB
        1 => ir.gen_extract(Type::I64, ext, val, 0, 16), // UXTH
        2 => ir.gen_extract(Type::I64, ext, val, 0, 32), // UXTW
        3 => ir.gen_mov(Type::I64, ext, val),           // UXTX
        4 => ir.gen_sextract(Type::I64, ext, val, 0, 8), // SXTB
        5 => ir.gen_sextract(Type::I64, ext, val, 0, 16), // SXTH
        6 => ir.gen_sextract(Type::I64, ext, val, 0, 32), // SXTW
        _ => ir.gen_mov(Type::I64, ext, val),           // SXTX
    };
    let shifted = if amount > 0 {
        let s = ir.new_const(Type::I64, u64::from(amount));
        let out = ir.new_temp(Type::I64);
        ir.gen_shl(Type::I64, out, ext, s);
        out
    } else {
        ext
    };
    if is_64 {
        shifted
    } else {
        let mask = ir.new_const(Type::I64, 0xFFFF_FFFF);
        let out = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, out, shifted, mask);
        out
    }
}

// ── Top-level A64 decode dispatch ───────────────────────────────────────

fn decode_a64(
    ctx: &mut Aarch64DisasContext,
    ir: &mut Context,
    insn: u32,
    cur_pc: u64,
) -> bool {
    let op0 = (insn >> 25) & 0xF;
    match op0 {
        0b1000 | 0b1001 => decode_dp_imm(ctx, ir, insn, cur_pc),
        0b1010 | 0b1011 => decode_branch_sys(ctx, ir, insn, cur_pc),
        0b0100 | 0b0110 | 0b1100 | 0b1110 => {
            decode_ld_st(ctx, ir, insn, cur_pc)
        }
        0b0101 | 0b1101 => decode_dp_reg(ctx, ir, insn),
        0b0111 | 0b1111 => decode_fp_simd(ctx, ir, insn),
        _ => false,
    }
}

// ── 1. Data Processing Immediate ────────────────────────────────────────

fn decode_dp_imm(
    ctx: &mut Aarch64DisasContext,
    ir: &mut Context,
    insn: u32,
    cur_pc: u64,
) -> bool {
    let op0 = (insn >> 23) & 0x7;
    let sf = ((insn >> 31) & 1) != 0;
    let rd = insn & 31;
    let rn = (insn >> 5) & 31;

    match op0 {
        // PC-relative addressing: ADR / ADRP.
        0b000 | 0b001 => {
            let immlo = (insn >> 29) & 3;
            let immhi = (insn >> 5) & 0x7FFFF;
            let imm21 = (immhi << 2) | immlo;
            let sext = sign_extend(imm21, 21);
            let target = if sf {
                // ADRP
                (cur_pc & !0xFFF).wrapping_add((sext << 12) as u64)
            } else {
                // ADR
                cur_pc.wrapping_add(sext as u64)
            };
            let c = ir.new_const(Type::I64, target);
            write_gpr(ctx, ir, rd, c, false, true);
            true
        }
        // ADD / ADDS / SUB / SUBS immediate.
        0b010 | 0b011 => {
            let is_sub = ((insn >> 30) & 1) != 0;
            let set_flags = ((insn >> 29) & 1) != 0;
            let sh = (insn >> 22) & 3;
            if sh > 1 {
                return false;
            }
            let imm12 = u64::from((insn >> 10) & 0xFFF) << (sh * 12);
            let lhs = read_gpr(ctx, ir, rn, true, sf);
            let rhs = ir.new_const(Type::I64, imm12);
            if set_flags {
                let mode = ir.new_const(
                    Type::I64,
                    u64::from(sf) | (u64::from(is_sub) << 1),
                );
                let cin = ir.new_const(Type::I64, u64::from(is_sub));
                let res = ir.new_temp(Type::I64);
                ir.gen_call(
                    res,
                    jit_helper!(
                        Aarch64Cpu,
                        helpers::aarch64_helper_flags_addsub,
                        4
                    ),
                    &[ctx.env, lhs, rhs, cin, mode],
                );
                write_gpr(ctx, ir, rd, res, false, sf);
            } else {
                let res = ir.new_temp(Type::I64);
                if is_sub {
                    ir.gen_sub(Type::I64, res, lhs, rhs);
                } else {
                    ir.gen_add(Type::I64, res, lhs, rhs);
                }
                write_gpr(ctx, ir, rd, res, true, sf);
            }
            true
        }
        // Logical immediate: AND / ORR / EOR / ANDS.
        0b100 => {
            let opc = (insn >> 29) & 3;
            let n = (insn >> 22) & 1;
            let immr = (insn >> 16) & 0x3F;
            let imms = (insn >> 10) & 0x3F;
            let Some(imm) = decode_bitmask_imm(n, imms, immr, sf) else {
                return false;
            };
            let lhs = read_gpr(ctx, ir, rn, false, sf);
            let rhs = ir.new_const(Type::I64, imm);
            let res = ir.new_temp(Type::I64);
            match opc {
                0 => {
                    ir.gen_and(Type::I64, res, lhs, rhs);
                    write_gpr(ctx, ir, rd, res, true, sf);
                }
                1 => {
                    ir.gen_or(Type::I64, res, lhs, rhs);
                    write_gpr(ctx, ir, rd, res, true, sf);
                }
                2 => {
                    ir.gen_xor(Type::I64, res, lhs, rhs);
                    write_gpr(ctx, ir, rd, res, true, sf);
                }
                _ => {
                    ir.gen_and(Type::I64, res, lhs, rhs);
                    let sf_c = ir.new_const(Type::I64, u64::from(sf));
                    let out = ir.new_temp(Type::I64);
                    ir.gen_call(
                        out,
                        jit_helper!(
                            Aarch64Cpu,
                            helpers::aarch64_helper_flags_logic,
                            2
                        ),
                        &[ctx.env, res, sf_c],
                    );
                    write_gpr(ctx, ir, rd, out, false, sf);
                }
            }
            true
        }
        // Move wide immediate: MOVN / MOVZ / MOVK.
        0b101 => {
            let opc = (insn >> 29) & 3;
            let hw = (insn >> 21) & 3;
            if !sf && hw >= 2 {
                return false;
            }
            let imm16 = u64::from((insn >> 5) & 0xFFFF);
            let shift = hw * 16;
            match opc {
                0 => {
                    // MOVN
                    let val = !(imm16 << shift);
                    let c = ir.new_const(Type::I64, val);
                    write_gpr(ctx, ir, rd, c, false, sf);
                    true
                }
                2 => {
                    // MOVZ
                    let c = ir.new_const(Type::I64, imm16 << shift);
                    write_gpr(ctx, ir, rd, c, false, sf);
                    true
                }
                3 => {
                    // MOVK
                    let cur = read_gpr(ctx, ir, rd, false, sf);
                    let clear_mask =
                        ir.new_const(Type::I64, !(0xFFFFu64 << shift));
                    let kept = ir.new_temp(Type::I64);
                    ir.gen_and(Type::I64, kept, cur, clear_mask);
                    let ins = ir.new_const(Type::I64, imm16 << shift);
                    let res = ir.new_temp(Type::I64);
                    ir.gen_or(Type::I64, res, kept, ins);
                    write_gpr(ctx, ir, rd, res, false, sf);
                    true
                }
                _ => false,
            }
        }
        // Bitfield: SBFM / BFM / UBFM.
        0b110 => {
            let opc = (insn >> 29) & 3;
            if opc == 3 {
                return false;
            }
            let immr = (insn >> 16) & 0x3F;
            let imms = (insn >> 10) & 0x3F;
            let src = read_gpr(ctx, ir, rn, false, sf);
            let dst = read_gpr(ctx, ir, rd, false, sf);
            let packed = u64::from(opc)
                | (u64::from(sf) << 2)
                | (u64::from(immr) << 8)
                | (u64::from(imms) << 16);
            let pc_arg = ir.new_const(Type::I64, packed);
            let res = ir.new_temp(Type::I64);
            ir.gen_call(
                res,
                jit_helper!(Aarch64Cpu, helpers::aarch64_helper_bfm, 3),
                &[ctx.env, src, dst, pc_arg],
            );
            write_gpr(ctx, ir, rd, res, false, sf);
            true
        }
        // Extract: EXTR.
        0b111 => {
            let rm = (insn >> 16) & 31;
            let imms = (insn >> 10) & 0x3F;
            let n = read_gpr(ctx, ir, rn, false, sf);
            let m = read_gpr(ctx, ir, rm, false, sf);
            let res = if imms == 0 {
                m
            } else if sf {
                let lo_s = ir.new_const(Type::I64, u64::from(imms));
                let hi_s = ir.new_const(Type::I64, u64::from(64 - imms));
                let t1 = ir.new_temp(Type::I64);
                let t2 = ir.new_temp(Type::I64);
                let out = ir.new_temp(Type::I64);
                ir.gen_shr(Type::I64, t1, m, lo_s);
                ir.gen_shl(Type::I64, t2, n, hi_s);
                ir.gen_or(Type::I64, out, t1, t2);
                out
            } else {
                let s = imms & 31;
                let lo_s = ir.new_const(Type::I64, u64::from(s));
                let hi_s = ir.new_const(Type::I64, u64::from(32 - s));
                let t1 = ir.new_temp(Type::I64);
                let t2 = ir.new_temp(Type::I64);
                let out = ir.new_temp(Type::I64);
                ir.gen_shr(Type::I64, t1, m, lo_s);
                ir.gen_shl(Type::I64, t2, n, hi_s);
                ir.gen_or(Type::I64, out, t1, t2);
                out
            };
            write_gpr(ctx, ir, rd, res, false, sf);
            true
        }
        _ => false,
    }
}

// ── 2. Branches, Exception Generation, and System Instructions ──────────

fn emit_branch_exit(
    ctx: &mut Aarch64DisasContext,
    ir: &mut Context,
    target: u64,
    slot: u32,
) {
    let t = ir.new_const(Type::I64, target);
    ir.gen_mov(Type::I64, ctx.pc, t);
    ir.gen_goto_tb(slot);
    ir.gen_exit_tb(u64::from(slot));
}

fn decode_branch_sys(
    ctx: &mut Aarch64DisasContext,
    ir: &mut Context,
    insn: u32,
    cur_pc: u64,
) -> bool {
    let op0 = (insn >> 29) & 7;
    let op1 = (insn >> 22) & 0xF;

    // Unconditional branch immediate: B / BL.
    if (op0 == 0b000 || op0 == 0b100) && ((insn >> 26) & 0x1F) == 0b00101 {
        let is_bl = op0 == 0b100;
        let off = sign_extend(insn & 0x03FF_FFFF, 26) << 2;
        let target = cur_pc.wrapping_add(off as u64);
        if is_bl {
            let lr = ir.new_const(Type::I64, cur_pc.wrapping_add(4));
            write_gpr(ctx, ir, 30, lr, false, true);
        }
        emit_branch_exit(ctx, ir, target, 0);
        ctx.base.is_jmp = DisasJumpType::NoReturn;
        return true;
    }

    // Compare & branch immediate: CBZ / CBNZ.
    if (insn & 0x7E00_0000) == 0x3400_0000 {
        let sf = ((insn >> 31) & 1) != 0;
        let is_nz = ((insn >> 24) & 1) != 0;
        let rt = insn & 31;
        let off = sign_extend((insn >> 5) & 0x7FFFF, 19) << 2;
        let target = cur_pc.wrapping_add(off as u64);
        let val = read_gpr(ctx, ir, rt, false, sf);
        let zero = ir.new_const(Type::I64, 0);
        let lbl_taken = ir.new_label();
        let cond = if is_nz { Cond::Ne } else { Cond::Eq };
        ir.gen_brcond(Type::I64, val, zero, cond, lbl_taken);
        emit_branch_exit(ctx, ir, cur_pc.wrapping_add(4), 0);
        ir.gen_set_label(lbl_taken);
        emit_branch_exit(ctx, ir, target, 1);
        ctx.base.is_jmp = DisasJumpType::NoReturn;
        return true;
    }

    // Test bit & branch: TBZ / TBNZ.
    if (insn & 0x7E00_0000) == 0x3600_0000 {
        let b5 = (insn >> 31) & 1;
        let b40 = (insn >> 19) & 0x1F;
        let bit_pos = (b5 << 5) | b40;
        let is_nz = ((insn >> 24) & 1) != 0;
        let rt = insn & 31;
        let off = sign_extend((insn >> 5) & 0x3FFF, 14) << 2;
        let target = cur_pc.wrapping_add(off as u64);
        let val = read_gpr(ctx, ir, rt, false, true);
        let mask = ir.new_const(Type::I64, 1u64 << bit_pos);
        let masked = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, masked, val, mask);
        let zero = ir.new_const(Type::I64, 0);
        let lbl_taken = ir.new_label();
        let cond = if is_nz { Cond::Ne } else { Cond::Eq };
        ir.gen_brcond(Type::I64, masked, zero, cond, lbl_taken);
        emit_branch_exit(ctx, ir, cur_pc.wrapping_add(4), 0);
        ir.gen_set_label(lbl_taken);
        emit_branch_exit(ctx, ir, target, 1);
        ctx.base.is_jmp = DisasJumpType::NoReturn;
        return true;
    }

    // Conditional branch immediate: B.cond.
    if (insn & 0xFF00_0010) == 0x5400_0000 {
        let cond = insn & 0xF;
        let off = sign_extend((insn >> 5) & 0x7FFFF, 19) << 2;
        let target = cur_pc.wrapping_add(off as u64);
        let cc = ir.new_const(Type::I64, u64::from(cond));
        let taken = ir.new_temp(Type::I64);
        ir.gen_call(
            taken,
            jit_helper!(Aarch64Cpu, helpers::aarch64_helper_eval_cond, 1),
            &[ctx.env, cc],
        );
        let zero = ir.new_const(Type::I64, 0);
        let lbl_taken = ir.new_label();
        ir.gen_brcond(Type::I64, taken, zero, Cond::Ne, lbl_taken);
        emit_branch_exit(ctx, ir, cur_pc.wrapping_add(4), 0);
        ir.gen_set_label(lbl_taken);
        emit_branch_exit(ctx, ir, target, 1);
        ctx.base.is_jmp = DisasJumpType::NoReturn;
        return true;
    }

    // Unconditional branch register: BR / BLR / RET / ERET.
    if (insn & 0xFE00_0000) == 0xD600_0000 {
        let opc = (insn >> 21) & 0xF;
        let rn = (insn >> 5) & 31;
        match opc {
            0b0000..=0b0010 => {
                // BR / BLR / RET
                let target = read_gpr(ctx, ir, rn, false, true);
                if opc == 0b0001 {
                    let lr = ir.new_const(Type::I64, cur_pc.wrapping_add(4));
                    write_gpr(ctx, ir, 30, lr, false, true);
                }
                ir.gen_mov(Type::I64, ctx.pc, target);
                ir.gen_exit_tb(EXCP_AARCH64_DONE);
                ctx.base.is_jmp = DisasJumpType::NoReturn;
                return true;
            }
            0b0100 => {
                // ERET
                let dst = ir.new_temp(Type::I64);
                ir.gen_call(
                    dst,
                    jit_helper!(Aarch64Cpu, helpers::aarch64_helper_eret, 0),
                    &[ctx.env],
                );
                ir.gen_mov(Type::I64, ctx.pc, dst);
                ir.gen_exit_tb(EXCP_AARCH64_DONE);
                ctx.base.is_jmp = DisasJumpType::NoReturn;
                return true;
            }
            _ => return false,
        }
    }

    // Exception generation: SVC / HVC / SMC / BRK.
    if (insn & 0xFF00_0000) == 0xD400_0000 {
        let opc = (insn >> 21) & 7;
        let ll = insn & 3;
        let imm16 = (insn >> 5) & 0xFFFF;
        match (opc, ll) {
            (0, 1) => {
                // SVC
                let ec = ir.new_const(Type::I64, u64::from(EC_SVC64));
                let iss = ir.new_const(Type::I64, u64::from(imm16));
                let rpc = ir.new_const(Type::I64, cur_pc.wrapping_add(4));
                let dst = ir.new_temp(Type::I64);
                ir.gen_call(
                    dst,
                    jit_helper!(
                        Aarch64Cpu,
                        helpers::aarch64_helper_exception,
                        3
                    ),
                    &[ctx.env, ec, iss, rpc],
                );
                ir.gen_mov(Type::I64, ctx.pc, dst);
                ir.gen_exit_tb(EXCP_AARCH64_DONE);
                ctx.base.is_jmp = DisasJumpType::NoReturn;
                return true;
            }
            (0, 2) | (0, 3) => {
                // HVC / SMC -> try PSCI 0.2 conduit first.
                let ec_val = if ll == 2 { EC_HVC64 } else { EC_SMC64 };
                let ec = ir.new_const(Type::I64, u64::from(ec_val));
                let iss = ir.new_const(Type::I64, u64::from(imm16));
                let npc = ir.new_const(Type::I64, cur_pc.wrapping_add(4));
                let handled = ir.new_temp(Type::I64);
                ir.gen_call(
                    handled,
                    jit_helper!(Aarch64Cpu, helpers::aarch64_helper_psci, 3),
                    &[ctx.env, ec, iss, npc],
                );
                ir.gen_exit_tb(EXCP_AARCH64_PSCI);
                ctx.base.is_jmp = DisasJumpType::NoReturn;
                return true;
            }
            (1, 0) => {
                // BRK
                let ec = ir.new_const(Type::I64, u64::from(EC_BRK64));
                let iss = ir.new_const(Type::I64, u64::from(imm16));
                let rpc = ir.new_const(Type::I64, cur_pc);
                let dst = ir.new_temp(Type::I64);
                ir.gen_call(
                    dst,
                    jit_helper!(
                        Aarch64Cpu,
                        helpers::aarch64_helper_exception,
                        3
                    ),
                    &[ctx.env, ec, iss, rpc],
                );
                ir.gen_mov(Type::I64, ctx.pc, dst);
                ir.gen_exit_tb(EXCP_AARCH64_DONE);
                ctx.base.is_jmp = DisasJumpType::NoReturn;
                return true;
            }
            _ => return false,
        }
    }

    // System instructions (`0xD500_0000`).
    if (insn & 0xFFC0_0000) == 0xD500_0000 {
        let _ = op1;
        // Hints (NOP / YIELD / WFE / WFI / SEV / SEVL).
        if (insn & 0xFFFF_F01F) == 0xD503_201F {
            let hint = (insn >> 5) & 0x7F;
            if hint == 3 || hint == 2 {
                // WFI (3) / WFE (2)
                let npc = ir.new_const(Type::I64, cur_pc.wrapping_add(4));
                ir.gen_mov(Type::I64, ctx.pc, npc);
                ir.gen_exit_tb(EXCP_AARCH64_WFI);
                ctx.base.is_jmp = DisasJumpType::NoReturn;
            }
            return true;
        }
        // Barriers: CLREX / DSB / DMB / ISB.
        if (insn & 0xFFFF_F01F) == 0xD503_301F
            || (insn & 0xFFFF_F09F) == 0xD503_309F
            || (insn & 0xFFFF_F0DF) == 0xD503_30DF
        {
            ir.gen_mb(0);
            return true;
        }
        // MSR (immediate) PSTATE: SPSel, DAIFSet, DAIFClr.
        if (insn & 0xFFF8_F01F) == 0xD500_401F {
            let p_op1 = (insn >> 16) & 7;
            let crm = (insn >> 8) & 0xF;
            let p_op2 = (insn >> 5) & 7;
            let packed =
                ir.new_const(Type::I64, u64::from((p_op1 << 3) | p_op2));
            let crm_c = ir.new_const(Type::I64, u64::from(crm));
            let dummy = ir.new_temp(Type::I64);
            ir.gen_call(
                dummy,
                jit_helper!(Aarch64Cpu, helpers::aarch64_helper_msr_imm, 2),
                &[ctx.env, packed, crm_c],
            );
            return true;
        }
        // SYS (TLBI / IC / DC maintenance, including DC ZVA).
        if (insn & 0xFFF8_0000) == 0xD508_0000 {
            let op1 = (insn >> 16) & 7;
            let crn = (insn >> 12) & 0xF;
            let crm = (insn >> 8) & 0xF;
            let op2 = (insn >> 5) & 7;
            if op1 == 3 && crn == 7 && crm == 4 && op2 == 1 {
                // DC ZVA Xt: zero 64-byte aligned block (DCZID_EL0 == 4).
                let rt = insn & 31;
                let raw = read_gpr(ctx, ir, rt, false, true);
                let align_mask = ir.new_const(Type::I64, !63u64);
                let base = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, base, raw, align_mask);
                let zero = ir.new_const(Type::I64, 0);
                for i in 0..8u64 {
                    let off = ir.new_const(Type::I64, i * 8);
                    let addr = ir.new_temp(Type::I64);
                    ir.gen_add(Type::I64, addr, base, off);
                    ir.gen_qemu_st(
                        Type::I64,
                        zero,
                        addr,
                        u32::from(MemOp::uq().bits()),
                    );
                }
                return true;
            }
            if crn == 8 {
                let dummy = ir.new_temp(Type::I64);
                ir.gen_call(
                    dummy,
                    jit_helper!(Aarch64Cpu, helpers::aarch64_helper_tlbi, 0),
                    &[ctx.env],
                );
                let npc = ir.new_const(Type::I64, cur_pc.wrapping_add(4));
                ir.gen_mov(Type::I64, ctx.pc, npc);
                ir.gen_exit_tb(EXCP_AARCH64_DONE);
                ctx.base.is_jmp = DisasJumpType::NoReturn;
            }
            return true;
        }
        // MRS / MSR (register).
        let is_mrs = ((insn >> 21) & 1) != 0;
        let rt = insn & 31;
        let id = sysreg_id_from_insn(insn);
        let id_c = ir.new_const(Type::I64, u64::from(id));
        if is_mrs {
            let dst = ir.new_temp(Type::I64);
            ir.gen_call(
                dst,
                jit_helper!(Aarch64Cpu, helpers::aarch64_helper_mrs, 1),
                &[ctx.env, id_c],
            );
            write_gpr(ctx, ir, rt, dst, false, true);
        } else {
            let val = read_gpr(ctx, ir, rt, false, true);
            let dummy = ir.new_temp(Type::I64);
            ir.gen_call(
                dummy,
                jit_helper!(Aarch64Cpu, helpers::aarch64_helper_msr, 2),
                &[ctx.env, id_c, val],
            );
        }
        return true;
    }

    false
}

// ── 3. Loads & Stores ───────────────────────────────────────────────────

fn memop_for(size: u32, signed: bool) -> MemOp {
    match (size, signed) {
        (0, false) => MemOp::ub(),
        (0, true) => MemOp::sb(),
        (1, false) => MemOp::uw(),
        (1, true) => MemOp::sw(),
        (2, false) => MemOp::ul(),
        (2, true) => MemOp::sl(),
        _ => MemOp::uq(),
    }
}

fn decode_ld_st(
    ctx: &mut Aarch64DisasContext,
    ir: &mut Context,
    insn: u32,
    cur_pc: u64,
) -> bool {
    let op0 = (insn >> 28) & 0xF;
    let op1 = (insn >> 26) & 1;
    let op2 = (insn >> 23) & 3;

    // Load register (literal): LDR Wt/Xt/St/Dt/Qt, LDRSW Xt, PRFM.
    if (insn & 0x3B00_0000) == 0x1800_0000 {
        let opc = (insn >> 30) & 3;
        let is_fp = ((insn >> 26) & 1) != 0;
        let rt = insn & 31;
        let off = sign_extend((insn >> 5) & 0x7FFFF, 19) << 2;
        let addr_val = cur_pc.wrapping_add(off as u64);
        let addr = ir.new_const(Type::I64, addr_val);
        if is_fp {
            let voff = vreg_offset(rt as usize) as i64;
            let zero = ir.new_const(Type::I64, 0);
            match opc {
                0 => {
                    let v = ir.new_temp(Type::I64);
                    ir.gen_qemu_ld(
                        Type::I64,
                        v,
                        addr,
                        u32::from(MemOp::ul().bits()),
                    );
                    ir.gen_st(Type::I64, v, ctx.env, voff);
                    ir.gen_st(Type::I64, zero, ctx.env, voff + 8);
                }
                1 => {
                    let v = ir.new_temp(Type::I64);
                    ir.gen_qemu_ld(
                        Type::I64,
                        v,
                        addr,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_st(Type::I64, v, ctx.env, voff);
                    ir.gen_st(Type::I64, zero, ctx.env, voff + 8);
                }
                2 => {
                    let lo = ir.new_temp(Type::I64);
                    let hi = ir.new_temp(Type::I64);
                    let addr_hi =
                        ir.new_const(Type::I64, addr_val.wrapping_add(8));
                    ir.gen_qemu_ld(
                        Type::I64,
                        lo,
                        addr,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_qemu_ld(
                        Type::I64,
                        hi,
                        addr_hi,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_st(Type::I64, lo, ctx.env, voff);
                    ir.gen_st(Type::I64, hi, ctx.env, voff + 8);
                }
                _ => return false,
            }
            return true;
        }
        if opc == 3 {
            return true; // PRFM literal
        }
        let (mop, is_64) = match opc {
            0 => (MemOp::ul(), false),
            1 => (MemOp::uq(), true),
            _ => (MemOp::sl(), true),
        };
        let val = ir.new_temp(Type::I64);
        ir.gen_qemu_ld(Type::I64, val, addr, u32::from(mop.bits()));
        write_gpr(ctx, ir, rt, val, false, is_64);
        return true;
    }

    // Load/Store Pair (GPR and FP/SIMD S/D/Q): LDP / STP / LDPSW / LDNP / STNP.
    if (op0 & 0b0011) == 0b0010 {
        let opc = (insn >> 30) & 3;
        let is_load = ((insn >> 22) & 1) != 0;
        let imm7 = sign_extend((insn >> 15) & 0x7F, 7);
        let rt2 = (insn >> 10) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        if op1 == 1 {
            let scale = match opc {
                0 => 4i64,
                1 => 8i64,
                2 => 16i64,
                _ => return false,
            };
            let byte_off = (imm7 * scale) as u64;
            let base = read_gpr(ctx, ir, rn, true, true);
            let off_c = ir.new_const(Type::I64, byte_off);
            let addr1 = ir.new_temp(Type::I64);
            match op2 {
                0b01 => {
                    ir.gen_mov(Type::I64, addr1, base);
                }
                0b00 | 0b10 | 0b11 => {
                    ir.gen_add(Type::I64, addr1, base, off_c);
                }
                _ => return false,
            }
            let step = ir.new_const(Type::I64, scale as u64);
            let addr2 = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, addr2, addr1, step);
            let voff1 = vreg_offset(rt as usize) as i64;
            let voff2 = vreg_offset(rt2 as usize) as i64;
            let zero = ir.new_const(Type::I64, 0);
            if is_load {
                if opc == 2 {
                    let c8 = ir.new_const(Type::I64, 8);
                    let a1h = ir.new_temp(Type::I64);
                    let a2h = ir.new_temp(Type::I64);
                    ir.gen_add(Type::I64, a1h, addr1, c8);
                    ir.gen_add(Type::I64, a2h, addr2, c8);
                    let lo1 = ir.new_temp(Type::I64);
                    let hi1 = ir.new_temp(Type::I64);
                    let lo2 = ir.new_temp(Type::I64);
                    let hi2 = ir.new_temp(Type::I64);
                    ir.gen_qemu_ld(
                        Type::I64,
                        lo1,
                        addr1,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_qemu_ld(
                        Type::I64,
                        hi1,
                        a1h,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_qemu_ld(
                        Type::I64,
                        lo2,
                        addr2,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_qemu_ld(
                        Type::I64,
                        hi2,
                        a2h,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_st(Type::I64, lo1, ctx.env, voff1);
                    ir.gen_st(Type::I64, hi1, ctx.env, voff1 + 8);
                    ir.gen_st(Type::I64, lo2, ctx.env, voff2);
                    ir.gen_st(Type::I64, hi2, ctx.env, voff2 + 8);
                } else {
                    let mop = if opc == 0 { MemOp::ul() } else { MemOp::uq() };
                    let v1 = ir.new_temp(Type::I64);
                    let v2 = ir.new_temp(Type::I64);
                    ir.gen_qemu_ld(Type::I64, v1, addr1, u32::from(mop.bits()));
                    ir.gen_qemu_ld(Type::I64, v2, addr2, u32::from(mop.bits()));
                    ir.gen_st(Type::I64, v1, ctx.env, voff1);
                    ir.gen_st(Type::I64, zero, ctx.env, voff1 + 8);
                    ir.gen_st(Type::I64, v2, ctx.env, voff2);
                    ir.gen_st(Type::I64, zero, ctx.env, voff2 + 8);
                }
            } else if opc == 2 {
                let c8 = ir.new_const(Type::I64, 8);
                let a1h = ir.new_temp(Type::I64);
                let a2h = ir.new_temp(Type::I64);
                ir.gen_add(Type::I64, a1h, addr1, c8);
                ir.gen_add(Type::I64, a2h, addr2, c8);
                let lo1 = ir.new_temp(Type::I64);
                let hi1 = ir.new_temp(Type::I64);
                let lo2 = ir.new_temp(Type::I64);
                let hi2 = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, lo1, ctx.env, voff1);
                ir.gen_ld(Type::I64, hi1, ctx.env, voff1 + 8);
                ir.gen_ld(Type::I64, lo2, ctx.env, voff2);
                ir.gen_ld(Type::I64, hi2, ctx.env, voff2 + 8);
                ir.gen_qemu_st(
                    Type::I64,
                    lo1,
                    addr1,
                    u32::from(MemOp::uq().bits()),
                );
                ir.gen_qemu_st(
                    Type::I64,
                    hi1,
                    a1h,
                    u32::from(MemOp::uq().bits()),
                );
                ir.gen_qemu_st(
                    Type::I64,
                    lo2,
                    addr2,
                    u32::from(MemOp::uq().bits()),
                );
                ir.gen_qemu_st(
                    Type::I64,
                    hi2,
                    a2h,
                    u32::from(MemOp::uq().bits()),
                );
            } else {
                let mop = if opc == 0 { MemOp::ul() } else { MemOp::uq() };
                let v1 = ir.new_temp(Type::I64);
                let v2 = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v1, ctx.env, voff1);
                ir.gen_ld(Type::I64, v2, ctx.env, voff2);
                ir.gen_qemu_st(Type::I64, v1, addr1, u32::from(mop.bits()));
                ir.gen_qemu_st(Type::I64, v2, addr2, u32::from(mop.bits()));
            }
            if op2 == 0b01 || op2 == 0b11 {
                let wb = ir.new_temp(Type::I64);
                ir.gen_add(Type::I64, wb, base, off_c);
                write_gpr(ctx, ir, rn, wb, true, true);
            }
            return true;
        }
        let (scale, mop, is_64) = match opc {
            0 => (4i64, MemOp::ul(), false),
            1 => (4i64, MemOp::sl(), true),
            2 => (8i64, MemOp::uq(), true),
            _ => return false,
        };
        let byte_off = (imm7 * scale) as u64;
        let base = read_gpr(ctx, ir, rn, true, true);
        let off_c = ir.new_const(Type::I64, byte_off);
        let addr1 = ir.new_temp(Type::I64);
        match op2 {
            // Post-index: access at base, then base += off.
            0b01 => {
                ir.gen_mov(Type::I64, addr1, base);
            }
            // Signed offset / Pre-index / Non-temporal: access at base + off.
            0b00 | 0b10 | 0b11 => {
                ir.gen_add(Type::I64, addr1, base, off_c);
            }
            _ => return false,
        }
        let step = ir.new_const(Type::I64, scale as u64);
        let addr2 = ir.new_temp(Type::I64);
        ir.gen_add(Type::I64, addr2, addr1, step);

        if is_load {
            let v1 = ir.new_temp(Type::I64);
            let v2 = ir.new_temp(Type::I64);
            ir.gen_qemu_ld(Type::I64, v1, addr1, u32::from(mop.bits()));
            ir.gen_qemu_ld(Type::I64, v2, addr2, u32::from(mop.bits()));
            if op2 == 0b01 || op2 == 0b11 {
                let wb = ir.new_temp(Type::I64);
                ir.gen_add(Type::I64, wb, base, off_c);
                write_gpr(ctx, ir, rn, wb, true, true);
            }
            write_gpr(ctx, ir, rt, v1, false, is_64);
            write_gpr(ctx, ir, rt2, v2, false, is_64);
        } else {
            let v1 = read_gpr(ctx, ir, rt, false, is_64);
            let v2 = read_gpr(ctx, ir, rt2, false, is_64);
            ir.gen_qemu_st(Type::I64, v1, addr1, u32::from(mop.bits()));
            ir.gen_qemu_st(Type::I64, v2, addr2, u32::from(mop.bits()));
            if op2 == 0b01 || op2 == 0b11 {
                let wb = ir.new_temp(Type::I64);
                ir.gen_add(Type::I64, wb, base, off_c);
                write_gpr(ctx, ir, rn, wb, true, true);
            }
        }
        return true;
    }

    // ARMv8.1 LSE Atomic Memory Ops: LDADD/LDCLR/LDEOR/LDSET/SMAX/SMIN/UMAX/UMIN/SWP.
    if (insn & 0x3B20_0C00) == 0x3820_0000 {
        let size = (insn >> 30) & 3;
        let rs = (insn >> 16) & 31;
        let o3 = (insn >> 15) & 1;
        let opc = (insn >> 12) & 7;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        let is_swp = o3 == 1 && opc == 0;
        if o3 == 1 && opc != 0 {
            return false;
        }
        let mop = memop_for(size, false);
        let addr = read_gpr(ctx, ir, rn, true, true);
        let operand = read_gpr(ctx, ir, rs, false, size == 3);
        let old = ir.new_temp(Type::I64);
        ir.gen_mb(0);
        ir.gen_qemu_ld(Type::I64, old, addr, u32::from(mop.bits()));
        let packed =
            u64::from(size) | (u64::from(opc) << 2) | (u64::from(is_swp) << 5);
        let pk = ir.new_const(Type::I64, packed);
        let new_val = ir.new_temp(Type::I64);
        ir.gen_call(
            new_val,
            jit_helper!(Aarch64Cpu, neon::aarch64_helper_lse_op, 3),
            &[ctx.env, old, operand, pk],
        );
        ir.gen_qemu_st(Type::I64, new_val, addr, u32::from(mop.bits()));
        ir.gen_mb(0);
        write_gpr(ctx, ir, rt, old, false, size == 3);
        return true;
    }

    // ARMv8.1 LSE Compare-and-Swap Pair: CASP / CASPA / CASPL / CASPAL.
    if (insn & 0xBFA0_7C00) == 0x0820_7C00 {
        let is_64 = ((insn >> 30) & 1) != 0;
        let rs = (insn >> 16) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        if (rs & 1) != 0 || (rt & 1) != 0 {
            return false;
        }
        let mop = if is_64 { MemOp::uq() } else { MemOp::ul() };
        let step = ir.new_const(Type::I64, if is_64 { 8 } else { 4 });
        let addr0 = read_gpr(ctx, ir, rn, true, true);
        let addr1 = ir.new_temp(Type::I64);
        ir.gen_add(Type::I64, addr1, addr0, step);

        let exp0 = read_gpr(ctx, ir, rs, false, is_64);
        let exp1 = read_gpr(ctx, ir, rs + 1, false, is_64);
        let new0 = read_gpr(ctx, ir, rt, false, is_64);
        let new1 = read_gpr(ctx, ir, rt + 1, false, is_64);

        let old0 = ir.new_temp(Type::I64);
        let old1 = ir.new_temp(Type::I64);
        ir.gen_mb(0);
        ir.gen_qemu_ld(Type::I64, old0, addr0, u32::from(mop.bits()));
        ir.gen_qemu_ld(Type::I64, old1, addr1, u32::from(mop.bits()));

        let diff0 = ir.new_temp(Type::I64);
        let diff1 = ir.new_temp(Type::I64);
        let diff_all = ir.new_temp(Type::I64);
        ir.gen_xor(Type::I64, diff0, old0, exp0);
        ir.gen_xor(Type::I64, diff1, old1, exp1);
        ir.gen_or(Type::I64, diff_all, diff0, diff1);

        let zero = ir.new_const(Type::I64, 0);
        let store0 = ir.new_temp(Type::I64);
        let store1 = ir.new_temp(Type::I64);
        ir.gen_movcond(Type::I64, store0, diff_all, zero, new0, old0, Cond::Eq);
        ir.gen_movcond(Type::I64, store1, diff_all, zero, new1, old1, Cond::Eq);
        ir.gen_qemu_st(Type::I64, store0, addr0, u32::from(mop.bits()));
        ir.gen_qemu_st(Type::I64, store1, addr1, u32::from(mop.bits()));
        ir.gen_mb(0);
        write_gpr(ctx, ir, rs, old0, false, is_64);
        write_gpr(ctx, ir, rs + 1, old1, false, is_64);
        return true;
    }

    // ARMv8.1 LSE Compare-and-Swap: CAS / CASA / CASL / CASAL.
    if (insn & 0x3FA0_7C00) == 0x08A0_7C00 {
        let size = (insn >> 30) & 3;
        let rs = (insn >> 16) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        let mop = memop_for(size, false);
        let addr = read_gpr(ctx, ir, rn, true, true);
        let exp_raw = read_gpr(ctx, ir, rs, false, size == 3);
        let new_v = read_gpr(ctx, ir, rt, false, size == 3);
        let bits = 8u32 << size;
        let expected = if bits == 64 {
            exp_raw
        } else {
            let m = ir.new_const(Type::I64, (1u64 << bits) - 1);
            let t = ir.new_temp(Type::I64);
            ir.gen_and(Type::I64, t, exp_raw, m);
            t
        };
        let old = ir.new_temp(Type::I64);
        ir.gen_mb(0);
        ir.gen_qemu_ld(Type::I64, old, addr, u32::from(mop.bits()));
        let store_v = ir.new_temp(Type::I64);
        ir.gen_movcond(Type::I64, store_v, old, expected, new_v, old, Cond::Eq);
        ir.gen_qemu_st(Type::I64, store_v, addr, u32::from(mop.bits()));
        ir.gen_mb(0);
        write_gpr(ctx, ir, rs, old, false, size == 3);
        return true;
    }

    // Load/Store Register (GPR and FP/SIMD B/H/S/D/Q).
    if (op0 & 0b0011) == 0b0011 {
        let size = (insn >> 30) & 3;
        let opc = (insn >> 22) & 3;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;

        let is_fp = op1 == 1;
        let is_q = is_fp && size == 0 && (opc & 2) != 0;
        let scale_shift = if is_q { 4 } else { size };

        // PRFM prefetch: architectural no-op.
        if !is_fp && size == 3 && opc == 2 {
            return true;
        }
        let (is_load, signed, is_64) = if is_fp {
            ((opc & 1) != 0, false, true)
        } else {
            match opc {
                0 => (false, false, size == 3),
                1 => (true, false, size == 3),
                2 => (true, true, true),
                _ => (true, true, false),
            }
        };
        let mop = if is_q {
            MemOp::uq()
        } else {
            memop_for(size, signed)
        };
        let base = read_gpr(ctx, ir, rn, true, true);

        let (addr, wb_addr) = if ((insn >> 24) & 1) != 0 {
            // Unsigned scaled immediate offset.
            let imm12 = u64::from((insn >> 10) & 0xFFF) << scale_shift;
            let off_c = ir.new_const(Type::I64, imm12);
            let a = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, a, base, off_c);
            (a, None)
        } else if ((insn >> 21) & 1) != 0 && ((insn >> 10) & 3) == 2 {
            // Register offset: LDR/STR Rt, [Rn, Rm{, extend {amount}}].
            let rm = (insn >> 16) & 31;
            let option = (insn >> 13) & 7;
            let s_bit = (insn >> 12) & 1;
            let shift = if s_bit != 0 { scale_shift } else { 0 };
            let rm_val = read_gpr(ctx, ir, rm, false, true);
            let idx = apply_extend(ir, rm_val, option, shift, true);
            let a = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, a, base, idx);
            (a, None)
        } else {
            // Unscaled (00), unprivileged LDTR/STTR (10, GPR only),
            // post-index (01), pre-index (11).
            let mode = (insn >> 10) & 3;
            let simm9 = sign_extend((insn >> 12) & 0x1FF, 9) as u64;
            let off_c = ir.new_const(Type::I64, simm9);
            match mode {
                0b00 => {
                    let a = ir.new_temp(Type::I64);
                    ir.gen_add(Type::I64, a, base, off_c);
                    (a, None)
                }
                0b10 if !is_fp => {
                    let a = ir.new_temp(Type::I64);
                    ir.gen_add(Type::I64, a, base, off_c);
                    (a, None)
                }
                0b01 => {
                    let wb = ir.new_temp(Type::I64);
                    ir.gen_add(Type::I64, wb, base, off_c);
                    (base, Some(wb))
                }
                0b11 => {
                    let a = ir.new_temp(Type::I64);
                    ir.gen_add(Type::I64, a, base, off_c);
                    (a, Some(a))
                }
                _ => return false,
            }
        };

        if is_fp {
            let voff = vreg_offset(rt as usize) as i64;
            let zero = ir.new_const(Type::I64, 0);
            if is_load {
                if is_q {
                    let c8 = ir.new_const(Type::I64, 8);
                    let addr_hi = ir.new_temp(Type::I64);
                    ir.gen_add(Type::I64, addr_hi, addr, c8);
                    let lo = ir.new_temp(Type::I64);
                    let hi = ir.new_temp(Type::I64);
                    ir.gen_qemu_ld(
                        Type::I64,
                        lo,
                        addr,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_qemu_ld(
                        Type::I64,
                        hi,
                        addr_hi,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_st(Type::I64, lo, ctx.env, voff);
                    ir.gen_st(Type::I64, hi, ctx.env, voff + 8);
                } else {
                    let v = ir.new_temp(Type::I64);
                    ir.gen_qemu_ld(Type::I64, v, addr, u32::from(mop.bits()));
                    ir.gen_st(Type::I64, v, ctx.env, voff);
                    ir.gen_st(Type::I64, zero, ctx.env, voff + 8);
                }
            } else if is_q {
                let c8 = ir.new_const(Type::I64, 8);
                let addr_hi = ir.new_temp(Type::I64);
                ir.gen_add(Type::I64, addr_hi, addr, c8);
                let lo = ir.new_temp(Type::I64);
                let hi = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, lo, ctx.env, voff);
                ir.gen_ld(Type::I64, hi, ctx.env, voff + 8);
                ir.gen_qemu_st(
                    Type::I64,
                    lo,
                    addr,
                    u32::from(MemOp::uq().bits()),
                );
                ir.gen_qemu_st(
                    Type::I64,
                    hi,
                    addr_hi,
                    u32::from(MemOp::uq().bits()),
                );
            } else {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, ctx.env, voff);
                ir.gen_qemu_st(Type::I64, v, addr, u32::from(mop.bits()));
            }
            if let Some(wb) = wb_addr {
                write_gpr(ctx, ir, rn, wb, true, true);
            }
            return true;
        }

        if is_load {
            let v = ir.new_temp(Type::I64);
            ir.gen_qemu_ld(Type::I64, v, addr, u32::from(mop.bits()));
            if let Some(wb) = wb_addr {
                write_gpr(ctx, ir, rn, wb, true, true);
            }
            write_gpr(ctx, ir, rt, v, false, is_64);
        } else {
            let v = read_gpr(ctx, ir, rt, false, is_64);
            ir.gen_qemu_st(Type::I64, v, addr, u32::from(mop.bits()));
            if let Some(wb) = wb_addr {
                write_gpr(ctx, ir, rn, wb, true, true);
            }
        }
        return true;
    }

    // ASIMD LD1/ST1 multiple structures (1..4 regs, with optional post-index).
    if (insn & 0xBF9F_0000) == 0x0C00_0000
        || (insn & 0xBF80_0000) == 0x0C80_0000
    {
        let q = ((insn >> 30) & 1) != 0;
        let is_load = ((insn >> 22) & 1) != 0;
        let is_post = ((insn >> 23) & 1) != 0;
        let opcode = (insn >> 12) & 0xF;
        let nregs: u32 = match opcode {
            0x7 => 1,
            0xA => 2,
            0x6 => 3,
            0x2 => 4,
            _ => 0,
        };
        if nregs > 0 {
            let rn = (insn >> 5) & 31;
            let rt = insn & 31;
            let base = read_gpr(ctx, ir, rn, true, true);
            let stride = if q { 16u64 } else { 8u64 };
            let zero = ir.new_const(Type::I64, 0);
            for r in 0..nregs {
                let reg_idx = ((rt + r) & 31) as usize;
                let voff = vreg_offset(reg_idx) as i64;
                let off_lo = ir.new_const(Type::I64, u64::from(r) * stride);
                let a_lo = ir.new_temp(Type::I64);
                ir.gen_add(Type::I64, a_lo, base, off_lo);
                if is_load {
                    let lo = ir.new_temp(Type::I64);
                    ir.gen_qemu_ld(
                        Type::I64,
                        lo,
                        a_lo,
                        u32::from(MemOp::uq().bits()),
                    );
                    ir.gen_st(Type::I64, lo, ctx.env, voff);
                    if q {
                        let off_hi =
                            ir.new_const(Type::I64, u64::from(r) * stride + 8);
                        let a_hi = ir.new_temp(Type::I64);
                        ir.gen_add(Type::I64, a_hi, base, off_hi);
                        let hi = ir.new_temp(Type::I64);
                        ir.gen_qemu_ld(
                            Type::I64,
                            hi,
                            a_hi,
                            u32::from(MemOp::uq().bits()),
                        );
                        ir.gen_st(Type::I64, hi, ctx.env, voff + 8);
                    } else {
                        ir.gen_st(Type::I64, zero, ctx.env, voff + 8);
                    }
                } else {
                    let lo = ir.new_temp(Type::I64);
                    ir.gen_ld(Type::I64, lo, ctx.env, voff);
                    ir.gen_qemu_st(
                        Type::I64,
                        lo,
                        a_lo,
                        u32::from(MemOp::uq().bits()),
                    );
                    if q {
                        let off_hi =
                            ir.new_const(Type::I64, u64::from(r) * stride + 8);
                        let a_hi = ir.new_temp(Type::I64);
                        ir.gen_add(Type::I64, a_hi, base, off_hi);
                        let hi = ir.new_temp(Type::I64);
                        ir.gen_ld(Type::I64, hi, ctx.env, voff + 8);
                        ir.gen_qemu_st(
                            Type::I64,
                            hi,
                            a_hi,
                            u32::from(MemOp::uq().bits()),
                        );
                    }
                }
            }
            if is_post {
                let rm = (insn >> 16) & 31;
                let inc = if rm == 31 {
                    ir.new_const(Type::I64, u64::from(nregs) * stride)
                } else {
                    read_gpr(ctx, ir, rm, false, true)
                };
                let wb = ir.new_temp(Type::I64);
                ir.gen_add(Type::I64, wb, base, inc);
                write_gpr(ctx, ir, rn, wb, true, true);
            }
            return true;
        }
    }

    // Load-Acquire / Store-Release / Exclusive (LDAR, STLR, LDAXR, STLXR, LDAXP, STLXP).
    if (insn & 0x3F00_0000) == 0x0800_0000 {
        let size = (insn >> 30) & 3;
        let o2 = (insn >> 23) & 1;
        let l_bit = (insn >> 22) & 1;
        let o1 = (insn >> 21) & 1;
        let rs = (insn >> 16) & 31;
        let rt2 = (insn >> 10) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        let addr = read_gpr(ctx, ir, rn, true, true);
        if o1 != 0 {
            if size < 2 {
                return false;
            }
            let is_64 = size == 3;
            let mop = if is_64 { MemOp::uq() } else { MemOp::ul() };
            let step = ir.new_const(Type::I64, if is_64 { 8 } else { 4 });
            let addr2 = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, addr2, addr, step);
            if l_bit != 0 {
                let v1 = ir.new_temp(Type::I64);
                let v2 = ir.new_temp(Type::I64);
                ir.gen_qemu_ld(Type::I64, v1, addr, u32::from(mop.bits()));
                ir.gen_qemu_ld(Type::I64, v2, addr2, u32::from(mop.bits()));
                write_gpr(ctx, ir, rt, v1, false, is_64);
                write_gpr(ctx, ir, rt2, v2, false, is_64);
            } else {
                let v1 = read_gpr(ctx, ir, rt, false, is_64);
                let v2 = read_gpr(ctx, ir, rt2, false, is_64);
                ir.gen_qemu_st(Type::I64, v1, addr, u32::from(mop.bits()));
                ir.gen_qemu_st(Type::I64, v2, addr2, u32::from(mop.bits()));
                let ok = ir.new_const(Type::I64, 0);
                write_gpr(ctx, ir, rs, ok, false, false);
            }
            return true;
        }
        let mop = memop_for(size, false);
        if l_bit != 0 {
            let v = ir.new_temp(Type::I64);
            ir.gen_qemu_ld(Type::I64, v, addr, u32::from(mop.bits()));
            write_gpr(ctx, ir, rt, v, false, size == 3);
        } else {
            let v = read_gpr(ctx, ir, rt, false, size == 3);
            ir.gen_qemu_st(Type::I64, v, addr, u32::from(mop.bits()));
            if o2 == 0 {
                let ok = ir.new_const(Type::I64, 0);
                write_gpr(ctx, ir, rs, ok, false, false);
            }
        }
        return true;
    }

    false
}

// ── 4. Data Processing Register ─────────────────────────────────────────

fn decode_dp_reg(
    ctx: &mut Aarch64DisasContext,
    ir: &mut Context,
    insn: u32,
) -> bool {
    let sf = ((insn >> 31) & 1) != 0;
    let rd = insn & 31;
    let rn = (insn >> 5) & 31;
    let rm = (insn >> 16) & 31;

    // Logical shifted register: AND / BIC / ORR / ORN / EOR / EON / ANDS / BICS.
    if (insn & 0x1F00_0000) == 0x0A00_0000 {
        let opc = (insn >> 29) & 3;
        let shift = (insn >> 22) & 3;
        let invert = ((insn >> 21) & 1) != 0;
        let imm6 = (insn >> 10) & 0x3F;
        if !sf && imm6 >= 32 {
            return false;
        }
        let lhs = read_gpr(ctx, ir, rn, false, sf);
        let rm_v = read_gpr(ctx, ir, rm, false, sf);
        let rhs_raw = apply_shift(ir, rm_v, shift, imm6, sf);
        let rhs = if invert {
            let inv = ir.new_temp(Type::I64);
            ir.gen_not(Type::I64, inv, rhs_raw);
            if sf {
                inv
            } else {
                let m = ir.new_const(Type::I64, 0xFFFF_FFFF);
                let masked = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, masked, inv, m);
                masked
            }
        } else {
            rhs_raw
        };
        let res = ir.new_temp(Type::I64);
        match opc {
            0 => {
                ir.gen_and(Type::I64, res, lhs, rhs);
                write_gpr(ctx, ir, rd, res, false, sf);
            }
            1 => {
                ir.gen_or(Type::I64, res, lhs, rhs);
                write_gpr(ctx, ir, rd, res, false, sf);
            }
            2 => {
                ir.gen_xor(Type::I64, res, lhs, rhs);
                write_gpr(ctx, ir, rd, res, false, sf);
            }
            _ => {
                ir.gen_and(Type::I64, res, lhs, rhs);
                let sf_c = ir.new_const(Type::I64, u64::from(sf));
                let out = ir.new_temp(Type::I64);
                ir.gen_call(
                    out,
                    jit_helper!(
                        Aarch64Cpu,
                        helpers::aarch64_helper_flags_logic,
                        2
                    ),
                    &[ctx.env, res, sf_c],
                );
                write_gpr(ctx, ir, rd, out, false, sf);
            }
        }
        return true;
    }

    // Add/Sub shifted register & extended register.
    if (insn & 0x1F00_0000) == 0x0B00_0000 {
        let is_sub = ((insn >> 30) & 1) != 0;
        let set_flags = ((insn >> 29) & 1) != 0;
        let is_ext = ((insn >> 21) & 1) != 0;
        let lhs = read_gpr(ctx, ir, rn, is_ext, sf);
        let rm_v = read_gpr(ctx, ir, rm, false, sf || is_ext);
        let rhs = if is_ext {
            let option = (insn >> 13) & 7;
            let imm3 = (insn >> 10) & 7;
            apply_extend(ir, rm_v, option, imm3, sf)
        } else {
            let shift = (insn >> 22) & 3;
            let imm6 = (insn >> 10) & 0x3F;
            apply_shift(ir, rm_v, shift, imm6, sf)
        };
        if set_flags {
            let mode = ir
                .new_const(Type::I64, u64::from(sf) | (u64::from(is_sub) << 1));
            let cin = ir.new_const(Type::I64, u64::from(is_sub));
            let res = ir.new_temp(Type::I64);
            ir.gen_call(
                res,
                jit_helper!(
                    Aarch64Cpu,
                    helpers::aarch64_helper_flags_addsub,
                    4
                ),
                &[ctx.env, lhs, rhs, cin, mode],
            );
            write_gpr(ctx, ir, rd, res, false, sf);
        } else {
            let res = ir.new_temp(Type::I64);
            if is_sub {
                ir.gen_sub(Type::I64, res, lhs, rhs);
            } else {
                ir.gen_add(Type::I64, res, lhs, rhs);
            }
            write_gpr(ctx, ir, rd, res, is_ext, sf);
        }
        return true;
    }

    // Add/Sub with carry: ADC / ADCS / SBC / SBCS.
    if (insn & 0x1FE0_FC00) == 0x1A00_0000 {
        let is_sub = ((insn >> 30) & 1) != 0;
        let set_flags = ((insn >> 29) & 1) != 0;
        let lhs = read_gpr(ctx, ir, rn, false, sf);
        let rhs = read_gpr(ctx, ir, rm, false, sf);
        let shift29 = ir.new_const(Type::I64, 29);
        let one = ir.new_const(Type::I64, 1);
        let ps = ir.new_temp(Type::I64);
        ir.gen_shr(Type::I64, ps, ctx.pstate, shift29);
        let carry = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, carry, ps, one);
        if set_flags {
            let mode = ir
                .new_const(Type::I64, u64::from(sf) | (u64::from(is_sub) << 1));
            let res = ir.new_temp(Type::I64);
            ir.gen_call(
                res,
                jit_helper!(
                    Aarch64Cpu,
                    helpers::aarch64_helper_flags_addsub,
                    4
                ),
                &[ctx.env, lhs, rhs, carry, mode],
            );
            write_gpr(ctx, ir, rd, res, false, sf);
        } else {
            let op2 = if is_sub {
                let n = ir.new_temp(Type::I64);
                ir.gen_not(Type::I64, n, rhs);
                n
            } else {
                rhs
            };
            let t = ir.new_temp(Type::I64);
            let res = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, t, lhs, op2);
            ir.gen_add(Type::I64, res, t, carry);
            write_gpr(ctx, ir, rd, res, false, sf);
        }
        return true;
    }

    // Conditional compare: CCMN / CCMP (reg and imm).
    if (insn & 0x1FE0_0410) == 0x1A40_0000 {
        let is_sub = ((insn >> 30) & 1) != 0;
        let is_imm = ((insn >> 11) & 1) != 0;
        let cond = (insn >> 12) & 0xF;
        let nzcv = insn & 0xF;
        let lhs = read_gpr(ctx, ir, rn, false, sf);
        let rhs = if is_imm {
            ir.new_const(Type::I64, u64::from(rm))
        } else {
            read_gpr(ctx, ir, rm, false, sf)
        };
        let packed = u64::from(cond)
            | (u64::from(nzcv) << 4)
            | (u64::from(sf) << 8)
            | (u64::from(is_sub) << 9);
        let pk = ir.new_const(Type::I64, packed);
        let dummy = ir.new_temp(Type::I64);
        ir.gen_call(
            dummy,
            jit_helper!(Aarch64Cpu, helpers::aarch64_helper_ccmp, 3),
            &[ctx.env, lhs, rhs, pk],
        );
        return true;
    }

    // Conditional select: CSEL / CSINC / CSINV / CSNEG.
    if (insn & 0x1FE0_0800) == 0x1A80_0000 {
        let inv_op = ((insn >> 30) & 1) != 0;
        let inc_op = ((insn >> 10) & 1) != 0;
        let cond = (insn >> 12) & 0xF;
        let a = read_gpr(ctx, ir, rn, false, sf);
        let b_raw = read_gpr(ctx, ir, rm, false, sf);
        let b_inv = if inv_op {
            let t = ir.new_temp(Type::I64);
            ir.gen_not(Type::I64, t, b_raw);
            t
        } else {
            b_raw
        };
        let b_final = if inc_op {
            let one = ir.new_const(Type::I64, 1);
            let t = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, t, b_inv, one);
            t
        } else {
            b_inv
        };
        let cc = ir.new_const(Type::I64, u64::from(cond));
        let pred = ir.new_temp(Type::I64);
        ir.gen_call(
            pred,
            jit_helper!(Aarch64Cpu, helpers::aarch64_helper_eval_cond, 1),
            &[ctx.env, cc],
        );
        let zero = ir.new_const(Type::I64, 0);
        let res = ir.new_temp(Type::I64);
        ir.gen_movcond(Type::I64, res, pred, zero, a, b_final, Cond::Ne);
        write_gpr(ctx, ir, rd, res, false, sf);
        return true;
    }

    // Data processing 1-source: RBIT, REV16, REV32, REV, CLZ, CLS.
    if (insn & 0x5FE0_0000) == 0x5AC0_0000 {
        let op = (insn >> 10) & 0x3F;
        let src = read_gpr(ctx, ir, rn, false, sf);
        let pk = ir.new_const(Type::I64, u64::from(op) | (u64::from(sf) << 6));
        let res = ir.new_temp(Type::I64);
        ir.gen_call(
            res,
            jit_helper!(Aarch64Cpu, helpers::aarch64_helper_data1, 2),
            &[ctx.env, src, pk],
        );
        write_gpr(ctx, ir, rd, res, false, sf);
        return true;
    }

    // Data processing 2-source: UDIV / SDIV / LSLV / LSRV / ASRV / RORV.
    if (insn & 0x5FE0_0000) == 0x1AC0_0000 {
        let op = (insn >> 10) & 0x3F;
        let lhs = read_gpr(ctx, ir, rn, false, sf);
        let rhs = read_gpr(ctx, ir, rm, false, sf);
        let res = ir.new_temp(Type::I64);
        match op {
            0b000010 | 0b000011 => {
                // UDIV (2) / SDIV (3): ARMv8 defines div by 0 -> 0 and
                // signed INT_MIN / -1 -> INT_MIN.
                let mode = ir.new_const(
                    Type::I64,
                    u64::from(sf) | (u64::from(op == 3) << 1),
                );
                ir.gen_call(
                    res,
                    jit_helper!(Aarch64Cpu, helpers::aarch64_helper_div, 3),
                    &[ctx.env, lhs, rhs, mode],
                );
                write_gpr(ctx, ir, rd, res, false, sf);
                return true;
            }
            0b001000..=0b001011 => {
                // LSLV (8), LSRV (9), ASRV (10), RORV (11).
                let smask = ir.new_const(Type::I64, if sf { 63 } else { 31 });
                let amt = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, amt, rhs, smask);
                match op {
                    8 => {
                        ir.gen_shl(Type::I64, res, lhs, amt);
                    }
                    9 => {
                        ir.gen_shr(Type::I64, res, lhs, amt);
                    }
                    10 => {
                        if sf {
                            ir.gen_sar(Type::I64, res, lhs, amt);
                        } else {
                            let sext = ir.new_temp(Type::I64);
                            ir.gen_sextract(Type::I64, sext, lhs, 0, 32);
                            ir.gen_sar(Type::I64, res, sext, amt);
                        }
                    }
                    _ => {
                        if sf {
                            ir.gen_rotr(Type::I64, res, lhs, amt);
                        } else {
                            let c32 = ir.new_const(Type::I64, 32);
                            let inv_amt = ir.new_temp(Type::I64);
                            ir.gen_sub(Type::I64, inv_amt, c32, amt);
                            let inv_m = ir.new_temp(Type::I64);
                            ir.gen_and(Type::I64, inv_m, inv_amt, smask);
                            let r1 = ir.new_temp(Type::I64);
                            let r2 = ir.new_temp(Type::I64);
                            ir.gen_shr(Type::I64, r1, lhs, amt);
                            ir.gen_shl(Type::I64, r2, lhs, inv_m);
                            ir.gen_or(Type::I64, res, r1, r2);
                        }
                    }
                }
                write_gpr(ctx, ir, rd, res, false, sf);
                return true;
            }
            0b010000..=0b010111 => {
                // CRC32B/H/W/X (0x10..=0x13) and CRC32CB/H/W/X (0x14..=0x17).
                let sz = op & 3;
                if (sz == 3) != sf {
                    return false;
                }
                let is_c = (op >> 2) & 1;
                let acc = read_gpr(ctx, ir, rn, false, false);
                let data = read_gpr(ctx, ir, rm, false, sf);
                let pk = ir.new_const(
                    Type::I64,
                    u64::from(sz) | (u64::from(is_c) << 2),
                );
                ir.gen_call(
                    res,
                    jit_helper!(Aarch64Cpu, helpers::aarch64_helper_crc32, 3),
                    &[ctx.env, acc, data, pk],
                );
                write_gpr(ctx, ir, rd, res, false, false);
                return true;
            }
            _ => return false,
        }
    }

    // Data processing 3-source: MADD / MSUB / SMADDL / UMADDL / SMULH / UMULH.
    if (insn & 0x1F00_0000) == 0x1B00_0000 {
        let op31 = (insn >> 21) & 7;
        let o0 = (insn >> 15) & 1;
        let ra = (insn >> 10) & 31;
        let a = read_gpr(ctx, ir, ra, false, sf);
        let n = read_gpr(ctx, ir, rn, false, sf);
        let m = read_gpr(ctx, ir, rm, false, sf);
        let res = ir.new_temp(Type::I64);
        match (op31, o0) {
            (0, 0) => {
                // MADD
                let prod = ir.new_temp(Type::I64);
                ir.gen_mul(Type::I64, prod, n, m);
                ir.gen_add(Type::I64, res, a, prod);
            }
            (0, 1) => {
                // MSUB
                let prod = ir.new_temp(Type::I64);
                ir.gen_mul(Type::I64, prod, n, m);
                ir.gen_sub(Type::I64, res, a, prod);
            }
            (1, 0) | (1, 1) if sf => {
                // SMADDL / SMSUBL
                let sn = ir.new_temp(Type::I64);
                let sm = ir.new_temp(Type::I64);
                ir.gen_sextract(Type::I64, sn, n, 0, 32);
                ir.gen_sextract(Type::I64, sm, m, 0, 32);
                let prod = ir.new_temp(Type::I64);
                ir.gen_mul(Type::I64, prod, sn, sm);
                if o0 == 0 {
                    ir.gen_add(Type::I64, res, a, prod);
                } else {
                    ir.gen_sub(Type::I64, res, a, prod);
                }
            }
            (5, 0) | (5, 1) if sf => {
                // UMADDL / UMSUBL
                let un = ir.new_temp(Type::I64);
                let um = ir.new_temp(Type::I64);
                ir.gen_extract(Type::I64, un, n, 0, 32);
                ir.gen_extract(Type::I64, um, m, 0, 32);
                let prod = ir.new_temp(Type::I64);
                ir.gen_mul(Type::I64, prod, un, um);
                if o0 == 0 {
                    ir.gen_add(Type::I64, res, a, prod);
                } else {
                    ir.gen_sub(Type::I64, res, a, prod);
                }
            }
            (2, 0) if sf => {
                let lo = ir.new_temp(Type::I64);
                ir.gen_muls2(Type::I64, lo, res, n, m);
            }
            (6, 0) if sf => {
                let lo = ir.new_temp(Type::I64);
                ir.gen_mulu2(Type::I64, lo, res, n, m);
            }
            _ => return false,
        }
        write_gpr(ctx, ir, rd, res, false, sf);
        return true;
    }

    false
}

// ── 5. Scalar Floating-Point and 128-bit Advanced SIMD (NEON) ───────────

fn decode_fp_simd(
    ctx: &mut Aarch64DisasContext,
    ir: &mut Context,
    insn: u32,
) -> bool {
    if !neon::is_supported_fp_simd(insn) {
        return false;
    }
    let insn_c = ir.new_const(Type::I64, u64::from(insn));
    let ok = ir.new_temp(Type::I64);
    ir.gen_call(
        ok,
        jit_helper!(Aarch64Cpu, neon::aarch64_helper_simd_insn, 1),
        &[ctx.env, insn_c],
    );
    true
}
