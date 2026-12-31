//! RISC-V instruction translation — TCG IR generation.
//!
//! Follows QEMU's gen_xxx helper pattern: repetitive
//! instruction translation logic is factored into
//! gen_arith, gen_arith_imm, gen_shift_imm, gen_shiftw,
//! etc., each parameterised by a `BinOp` function
//! pointer.
//!
//! Gen helpers live in per-extension modules:
//!   gen_common.rs  — GPR/FPR access, FP checks
//!   gen_rvi.rs     — load/store, ALU, branch
//!   gen_rvm.rs     — division / remainder
//!   gen_rva.rs     — atomic (LR/SC/AMO)
//!   gen_priv.rs    — CSR read/write

mod gen_common;
mod gen_priv;
mod gen_rva;
mod gen_rvi;
mod gen_rvm;
mod gen_rvv;
mod gen_xthead;
mod gen_zba;
mod gen_zbb;
mod gen_zbc;
mod gen_zbkb;
mod gen_zbkx;
mod gen_zbs;
mod helpers;

use self::gen_common::{
    TCG_BAR_SC, TCG_MO_ALL, TCG_MO_LD_LD, TCG_MO_LD_ST, TCG_MO_ST_LD,
    TCG_MO_ST_ST,
};

macro_rules! fpu_addr {
    ($fn:ident, $n:tt) => {
        machina_accel::jit_helper!(super::cpu::RiscvCpu, fpu::$fn, $n) as usize
    };
}
use self::gen_rva::{
    AMO_ADD, AMO_AND, AMO_OR, AMO_XOR, CBO_CLEAN, CBO_FLUSH, CBO_INVAL,
    CBO_ZERO,
};
use super::cpu::{
    EXIT_FLAG_PTR_OFFSET, JIT_EXTRA_BYTES_OFFSET, JIT_EXTRA_INSNS_OFFSET,
    JMP_CACHE_MASK, PRIV_LEVEL_OFFSET,
};
use super::crypto;
use super::ext::MisaExt;
use super::fpu;
use super::insn_decode::*;
use super::RiscvDisasContext;
use crate::DisasJumpType;
use machina_accel::ir::context::Context;
use machina_accel::ir::tb::{
    EXCP_RISCV_EBREAK, EXCP_RISCV_ECALL, EXCP_RISCV_FENCE_I, EXCP_RISCV_MRET,
    EXCP_RISCV_SFENCE_VMA, EXCP_RISCV_SRET, EXCP_RISCV_WFI, EXCP_UNDEF,
    TB_EXIT_IDX0, TB_EXIT_NOCHAIN,
};
use machina_accel::ir::types::{Cond, MemOp, Type};

/// Bail out (return false) if the MISA letter-extension
/// is absent.
macro_rules! require_ext {
    ($ctx:expr, $ext:expr) => {
        if !$ctx.cfg.misa.contains($ext) {
            return false;
        }
    };
}

/// Bail out (return false) if a Z-extension bool field
/// is false.
macro_rules! require_cfg {
    ($ctx:expr, $field:ident) => {
        if !$ctx.cfg.$field {
            return false;
        }
    };
}

pub(super) fn decode_rvv(
    ctx: &mut RiscvDisasContext,
    ir: &mut Context,
    insn: u32,
) -> bool {
    gen_rvv::decode_rvv(ctx, ir, insn)
}

pub(super) fn decode_vendor_thead(
    ctx: &mut RiscvDisasContext,
    ir: &mut Context,
    insn: u32,
) -> bool {
    if !crate::riscv::vendor::thead::has_xthead(ctx.cfg) {
        return false;
    }

    if is_xthead_cmo_hint(ctx, insn) {
        return true;
    }
    if is_xthead_sfence_vmas(ctx, insn) {
        let next = ctx.base.pc_next + ctx.cur_insn_len as u64;
        let pc = ir.new_const(Type::I64, next);
        ir.gen_mov(Type::I64, ctx.pc, pc);
        ir.gen_exit_tb(EXCP_RISCV_SFENCE_VMA);
        ctx.base.is_jmp = DisasJumpType::NoReturn;
        return true;
    }
    if is_xthead_sync_hint(ctx, insn) {
        let next = ctx.base.pc_next + ctx.cur_insn_len as u64;
        let pc = ir.new_const(Type::I64, next);
        ir.gen_mov(Type::I64, ctx.pc, pc);
        ir.gen_exit_tb(TB_EXIT_NOCHAIN);
        ctx.base.is_jmp = DisasJumpType::NoReturn;
        return true;
    }

    gen_xthead::decode_xthead(ctx, ir, insn)
}

fn is_xthead_custom0_base(insn: u32) -> bool {
    let opcode = insn & 0x7f;
    let rd = (insn >> 7) & 0x1f;
    let funct3 = (insn >> 12) & 0x7;
    opcode == 0x0b && rd == 0 && funct3 == 0
}

fn is_xthead_cmo_hint(ctx: &RiscvDisasContext, insn: u32) -> bool {
    if !ctx.cfg.ext_xtheadcmo || !is_xthead_custom0_base(insn) {
        return false;
    }

    let rs1 = (insn >> 15) & 0x1f;
    let rs2 = (insn >> 20) & 0x1f;
    let funct7 = (insn >> 25) & 0x7f;
    match funct7 {
        0 => rs1 == 0 && matches!(rs2, 1 | 2 | 3 | 16 | 17 | 21 | 22 | 23),
        1 => {
            matches!(rs2, 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 16 | 24)
        }
        _ => false,
    }
}

fn is_xthead_sfence_vmas(ctx: &RiscvDisasContext, insn: u32) -> bool {
    if !ctx.cfg.ext_xtheadsync || !is_xthead_custom0_base(insn) {
        return false;
    }

    let funct7 = (insn >> 25) & 0x7f;
    funct7 == 2
}

fn is_xthead_sync_hint(ctx: &RiscvDisasContext, insn: u32) -> bool {
    if !ctx.cfg.ext_xtheadsync || !is_xthead_custom0_base(insn) {
        return false;
    }

    let rs1 = (insn >> 15) & 0x1f;
    let rs2 = (insn >> 20) & 0x1f;
    let funct7 = (insn >> 25) & 0x7f;
    match funct7 {
        0 => rs1 == 0 && matches!(rs2, 24..=27),
        _ => false,
    }
}

// ── Decode trait implementation ──────────────────────

impl Decode<Context> for RiscvDisasContext {
    // ============================================================
    // RVI — Base Integer (RV32I + RV64I)
    // ============================================================

    // ── Upper immediate ──────────────────────────────

    fn trans_lui(&mut self, ir: &mut Context, a: &ArgsU) -> bool {
        let c = ir.new_const(Type::I64, a.imm as u64);
        self.gen_set_gpr(ir, a.rd, c);
        true
    }

    fn trans_auipc(&mut self, ir: &mut Context, a: &ArgsU) -> bool {
        let v = (self.base.pc_next as i64 + a.imm) as u64;
        let c = ir.new_const(Type::I64, v);
        self.gen_set_gpr(ir, a.rd, c);
        true
    }

    // ── Jumps ────────────────────────────────────────

    fn trans_jal(&mut self, ir: &mut Context, a: &ArgsJ) -> bool {
        let link = self.base.pc_next + self.cur_insn_len as u64;
        let c = ir.new_const(Type::I64, link);
        self.gen_set_gpr(ir, a.rd, c);
        let target = (self.base.pc_next as i64 + a.imm) as u64;
        let c = ir.new_const(Type::I64, target);
        ir.gen_mov(Type::I64, self.pc, c);
        if (target >> 12) == (self.base.pc_first >> 12) {
            ir.gen_goto_tb(0);
            ir.gen_exit_tb(TB_EXIT_IDX0);
        } else {
            self.gen_const_jmp_cache_exit(ir, target);
        }
        self.base.is_jmp = DisasJumpType::NoReturn;
        true
    }

    fn trans_jalr(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        let link = self.base.pc_next + self.cur_insn_len as u64;
        let src = self.gpr_or_zero(ir, a.rs1);
        let imm = ir.new_const(Type::I64, a.imm as u64);
        let tmp = ir.new_temp(Type::I64);
        ir.gen_add(Type::I64, tmp, src, imm);
        let mask = ir.new_const(Type::I64, !1u64);
        ir.gen_and(Type::I64, tmp, tmp, mask);
        let c = ir.new_const(Type::I64, link);
        self.gen_set_gpr(ir, a.rd, c);
        ir.gen_mov(Type::I64, self.pc, tmp);
        if self.jmp_cache_offset != 0 && !ir.contains_atomic {
            let miss_lbl = ir.new_label();
            let zero = ir.new_const(Type::I64, 0);
            let flag_ptr = ir.new_temp(Type::I64);
            ir.gen_ld(Type::I64, flag_ptr, self.env, EXIT_FLAG_PTR_OFFSET);
            ir.gen_brcond(Type::I64, flag_ptr, zero, Cond::Eq, miss_lbl);
            let na = ir.new_temp(Type::I64);
            ir.gen_ld32s(Type::I64, na, flag_ptr, 0);
            ir.gen_brcond(Type::I64, na, zero, Cond::Lt, miss_lbl);

            let one = ir.new_const(Type::I64, 1);
            let idx = ir.new_temp(Type::I64);
            ir.gen_shr(Type::I64, idx, tmp, one);
            let jmask = ir.new_const(Type::I64, JMP_CACHE_MASK);
            ir.gen_and(Type::I64, idx, idx, jmask);
            let four = ir.new_const(Type::I64, 4);
            ir.gen_shl(Type::I64, idx, idx, four);
            let entry_ptr = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, entry_ptr, self.env, idx);

            let cached_pc = ir.new_temp(Type::I64);
            ir.gen_ld(Type::I64, cached_pc, entry_ptr, self.jmp_cache_offset);
            ir.gen_brcond(Type::I64, cached_pc, tmp, Cond::Ne, miss_lbl);

            let host_ptr = ir.new_temp(Type::I64);
            ir.gen_ld(
                Type::I64,
                host_ptr,
                entry_ptr,
                self.jmp_cache_offset + 8,
            );
            ir.gen_brcond(Type::I64, host_ptr, zero, Cond::Eq, miss_lbl);

            // Account retired instructions/cycles for this TB before jumping
            // directly to the cached host target without returning to the loop.
            let n_insns = ir.new_const(Type::I64, self.base.num_insns as u64);
            let acc_i = ir.new_temp(Type::I64);
            ir.gen_ld(Type::I64, acc_i, self.env, JIT_EXTRA_INSNS_OFFSET);
            ir.gen_add(Type::I64, acc_i, acc_i, n_insns);
            ir.gen_st(Type::I64, acc_i, self.env, JIT_EXTRA_INSNS_OFFSET);

            let n_bytes = (self.base.pc_next + self.cur_insn_len as u64)
                .wrapping_sub(self.base.pc_first)
                .max(1);
            let n_bytes_c = ir.new_const(Type::I64, n_bytes);
            let acc_b = ir.new_temp(Type::I64);
            ir.gen_ld(Type::I64, acc_b, self.env, JIT_EXTRA_BYTES_OFFSET);
            ir.gen_add(Type::I64, acc_b, acc_b, n_bytes_c);
            ir.gen_st(Type::I64, acc_b, self.env, JIT_EXTRA_BYTES_OFFSET);

            ir.gen_goto_ptr(host_ptr);
            ir.gen_set_label(miss_lbl);
        }
        ir.gen_exit_tb(TB_EXIT_NOCHAIN);
        self.base.is_jmp = DisasJumpType::NoReturn;
        true
    }

    // ── Branches ─────────────────────────────────────

    fn trans_beq(&mut self, ir: &mut Context, a: &ArgsB) -> bool {
        self.gen_branch(ir, a, Cond::Eq);
        true
    }
    fn trans_bne(&mut self, ir: &mut Context, a: &ArgsB) -> bool {
        self.gen_branch(ir, a, Cond::Ne);
        true
    }
    fn trans_blt(&mut self, ir: &mut Context, a: &ArgsB) -> bool {
        self.gen_branch(ir, a, Cond::Lt);
        true
    }
    fn trans_bge(&mut self, ir: &mut Context, a: &ArgsB) -> bool {
        self.gen_branch(ir, a, Cond::Ge);
        true
    }
    fn trans_bltu(&mut self, ir: &mut Context, a: &ArgsB) -> bool {
        self.gen_branch(ir, a, Cond::Ltu);
        true
    }
    fn trans_bgeu(&mut self, ir: &mut Context, a: &ArgsB) -> bool {
        self.gen_branch(ir, a, Cond::Geu);
        true
    }

    // ── Loads ────────────────────────────────────────

    fn trans_lb(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_load(ir, a, MemOp::sb())
    }
    fn trans_lh(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_load(ir, a, MemOp::sw())
    }
    fn trans_lw(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_load(ir, a, MemOp::sl())
    }
    fn trans_lbu(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_load(ir, a, MemOp::ub())
    }
    fn trans_lhu(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_load(ir, a, MemOp::uw())
    }

    // ── Stores ───────────────────────────────────────

    fn trans_sb(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        self.gen_store(ir, a, MemOp::ub())
    }
    fn trans_sh(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        self.gen_store(ir, a, MemOp::uw())
    }
    fn trans_sw(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        self.gen_store(ir, a, MemOp::ul())
    }

    // ── ALU immediate ────────────────────────────────

    fn trans_addi(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_arith_imm(ir, a, Context::gen_add)
    }
    fn trans_slti(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_setcond_imm(ir, a, Cond::Lt)
    }
    fn trans_sltiu(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_setcond_imm(ir, a, Cond::Ltu)
    }
    fn trans_xori(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_arith_imm(ir, a, Context::gen_xor)
    }
    fn trans_ori(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_arith_imm(ir, a, Context::gen_or)
    }
    fn trans_andi(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_arith_imm(ir, a, Context::gen_and)
    }

    // ── Shift immediate ──────────────────────────────

    fn trans_slli(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        self.gen_shift_imm(ir, a, Context::gen_shl)
    }
    fn trans_srli(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        self.gen_shift_imm(ir, a, Context::gen_shr)
    }
    fn trans_srai(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        self.gen_shift_imm(ir, a, Context::gen_sar)
    }

    // ── R-type ALU ───────────────────────────────────

    fn trans_add(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith(ir, a, Context::gen_add)
    }
    fn trans_sub(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith(ir, a, Context::gen_sub)
    }
    fn trans_sll(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith(ir, a, Context::gen_shl)
    }
    fn trans_slt(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_setcond_rr(ir, a, Cond::Lt)
    }
    fn trans_sltu(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_setcond_rr(ir, a, Cond::Ltu)
    }
    fn trans_xor(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith(ir, a, Context::gen_xor)
    }
    fn trans_srl(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith(ir, a, Context::gen_shr)
    }
    fn trans_sra(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith(ir, a, Context::gen_sar)
    }
    fn trans_or(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith(ir, a, Context::gen_or)
    }
    fn trans_and(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith(ir, a, Context::gen_and)
    }

    // ── Fence / System ───────────────────────────────

    fn trans_fence(&mut self, ir: &mut Context, a: &ArgsAutoFence) -> bool {
        // RISC-V pred/succ bitmask: bit 3 = I, bit 2 = O,
        // bit 1 = R, bit 0 = W. Map device I/O onto read/write.
        let pred_r = (a.pred & 0xA) != 0;
        let pred_w = (a.pred & 0x5) != 0;
        let succ_r = (a.succ & 0xA) != 0;
        let succ_w = (a.succ & 0x5) != 0;
        let mut mo = 0u32;
        if pred_r && succ_r {
            mo |= TCG_MO_LD_LD;
        }
        if pred_w && succ_r {
            mo |= TCG_MO_ST_LD;
        }
        if pred_r && succ_w {
            mo |= TCG_MO_LD_ST;
        }
        if pred_w && succ_w {
            mo |= TCG_MO_ST_ST;
        }
        if mo != 0 {
            ir.gen_mb(mo | TCG_BAR_SC);
        }
        true
    }

    fn trans_fence_i(&mut self, ir: &mut Context, _a: &ArgsEmpty) -> bool {
        let next = self.base.pc_next + self.cur_insn_len as u64;
        let pc = ir.new_const(Type::I64, next);
        ir.gen_mov(Type::I64, self.pc, pc);
        ir.gen_exit_tb(EXCP_RISCV_FENCE_I);
        self.base.is_jmp = DisasJumpType::NoReturn;
        true
    }

    // ── RV64I: Loads / Stores ────────────────────────

    fn trans_lwu(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_load(ir, a, MemOp::ul())
    }
    fn trans_ld(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_load(ir, a, MemOp::uq())
    }
    fn trans_sd(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        self.gen_store(ir, a, MemOp::uq())
    }

    // ── RV64I: W-suffix ALU ──────────────────────────

    fn trans_addiw(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        self.gen_arith_imm_w(ir, a, Context::gen_add)
    }
    fn trans_slliw(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        self.gen_shift_imm_w(ir, a, Context::gen_shl)
    }
    fn trans_srliw(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        self.gen_shift_imm_w(ir, a, Context::gen_shr)
    }
    fn trans_sraiw(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        self.gen_shift_imm_w(ir, a, Context::gen_sar)
    }
    fn trans_addw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith_w(ir, a, Context::gen_add)
    }
    fn trans_subw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_arith_w(ir, a, Context::gen_sub)
    }
    fn trans_sllw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_shiftw(ir, a, Context::gen_shl)
    }
    fn trans_srlw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_shiftw(ir, a, Context::gen_shr)
    }
    fn trans_sraw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        self.gen_shiftw(ir, a, Context::gen_sar)
    }

    // ============================================================
    // Privileged — ecall, ebreak, trap return, CSR
    // ============================================================

    fn trans_ecall(&mut self, ir: &mut Context, _a: &ArgsEmpty) -> bool {
        let pc = ir.new_const(Type::I64, self.base.pc_next);
        ir.gen_mov(Type::I64, self.pc, pc);
        ir.gen_exit_tb(EXCP_RISCV_ECALL);
        self.base.is_jmp = DisasJumpType::NoReturn;
        true
    }

    fn trans_ebreak(&mut self, ir: &mut Context, _a: &ArgsEmpty) -> bool {
        let pc = ir.new_const(Type::I64, self.base.pc_next);
        ir.gen_mov(Type::I64, self.pc, pc);
        ir.gen_exit_tb(EXCP_RISCV_EBREAK);
        self.base.is_jmp = DisasJumpType::NoReturn;
        true
    }

    fn trans_mret(&mut self, ir: &mut Context, _a: &ArgsEmpty) -> bool {
        let next = self.base.pc_next + self.cur_insn_len as u64;
        let pc = ir.new_const(Type::I64, next);
        ir.gen_mov(Type::I64, self.pc, pc);
        ir.gen_exit_tb(EXCP_RISCV_MRET);
        self.base.is_jmp = DisasJumpType::NoReturn;
        true
    }

    fn trans_sret(&mut self, ir: &mut Context, _a: &ArgsEmpty) -> bool {
        let next = self.base.pc_next + self.cur_insn_len as u64;
        let pc = ir.new_const(Type::I64, next);
        ir.gen_mov(Type::I64, self.pc, pc);
        ir.gen_exit_tb(EXCP_RISCV_SRET);
        self.base.is_jmp = DisasJumpType::NoReturn;
        true
    }

    fn trans_wfi(&mut self, ir: &mut Context, _a: &ArgsEmpty) -> bool {
        let next = self.base.pc_next + self.cur_insn_len as u64;
        let pc = ir.new_const(Type::I64, next);
        ir.gen_mov(Type::I64, self.pc, pc);
        ir.gen_exit_tb(EXCP_RISCV_WFI);
        self.base.is_jmp = DisasJumpType::NoReturn;
        true
    }

    fn trans_sfence_vma(&mut self, ir: &mut Context, _a: &ArgsR) -> bool {
        // PC is set to next-instruction for the normal
        // path. The exec loop subtracts 4 for TVM traps.
        let next = self.base.pc_next + self.cur_insn_len as u64;
        let pc = ir.new_const(Type::I64, next);
        ir.gen_mov(Type::I64, self.pc, pc);
        ir.gen_exit_tb(EXCP_RISCV_SFENCE_VMA);
        self.base.is_jmp = DisasJumpType::NoReturn;
        true
    }

    fn trans_sinval_vma(&mut self, ir: &mut Context, _a: &ArgsR) -> bool {
        require_cfg!(self, ext_svinval);
        self.trans_sfence_vma(ir, _a)
    }

    fn trans_sfence_w_inval(
        &mut self,
        ir: &mut Context,
        _a: &ArgsEmpty,
    ) -> bool {
        require_cfg!(self, ext_svinval);
        // Svinval: illegal in U-mode (priv_level == 0); legal in S/M regardless
        // of mstatus.TVM.
        let priv_val = ir.new_temp(Type::I64);
        ir.gen_ld8u(Type::I64, priv_val, self.env, PRIV_LEVEL_OFFSET);
        let zero = ir.new_const(Type::I64, 0);
        let ok = ir.new_label();
        ir.gen_brcond(Type::I64, priv_val, zero, Cond::Ne, ok);
        let cur_pc = ir.new_const(Type::I64, self.base.pc_next);
        ir.gen_mov(Type::I64, self.pc, cur_pc);
        ir.gen_exit_tb(EXCP_UNDEF);
        ir.gen_set_label(ok);
        ir.gen_mb(TCG_MO_ALL | TCG_BAR_SC);
        true
    }

    fn trans_sfence_inval_ir(
        &mut self,
        ir: &mut Context,
        _a: &ArgsEmpty,
    ) -> bool {
        require_cfg!(self, ext_svinval);
        let priv_val = ir.new_temp(Type::I64);
        ir.gen_ld8u(Type::I64, priv_val, self.env, PRIV_LEVEL_OFFSET);
        let zero = ir.new_const(Type::I64, 0);
        let ok = ir.new_label();
        ir.gen_brcond(Type::I64, priv_val, zero, Cond::Ne, ok);
        let cur_pc = ir.new_const(Type::I64, self.base.pc_next);
        ir.gen_mov(Type::I64, self.pc, cur_pc);
        ir.gen_exit_tb(EXCP_UNDEF);
        ir.gen_set_label(ok);
        ir.gen_mb(TCG_MO_ALL | TCG_BAR_SC);
        true
    }

    fn trans_wrs_nto(&mut self, _ir: &mut Context, _a: &ArgsEmpty) -> bool {
        require_cfg!(self, ext_zawrs);
        true
    }

    fn trans_wrs_sto(&mut self, _ir: &mut Context, _a: &ArgsEmpty) -> bool {
        require_cfg!(self, ext_zawrs);
        true
    }

    fn trans_mop_r(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zimop);
        let zero = ir.new_const(Type::I64, 0);
        self.gen_set_gpr(ir, a.rd, zero);
        true
    }

    fn trans_mop_rr(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zimop);
        let zero = ir.new_const(Type::I64, 0);
        self.gen_set_gpr(ir, a.rd, zero);
        true
    }

    // T-HEAD custom fence/inval cache operations. Treat as NOP
    // since Machina is sequentially consistent and does not model
    // microarchitectural caches.
    fn trans_th_fence_spa(&mut self, _ir: &mut Context, _a: &ArgsR) -> bool {
        true
    }

    fn trans_mfence_spa(&mut self, _ir: &mut Context, _a: &ArgsR) -> bool {
        true
    }

    fn trans_minval_spa(&mut self, _ir: &mut Context, _a: &ArgsR) -> bool {
        true
    }

    // ── Zicsr: CSR access ────────────────────────────

    fn trans_csrrw(&mut self, ir: &mut Context, a: &ArgsCsr) -> bool {
        require_cfg!(self, ext_zicsr);
        let old = match self.gen_csr_read(ir, a.csr) {
            Some(v) => v,
            None => {
                if self.csr_helper != 0 {
                    let rs1 = self.gpr_or_zero(ir, a.rs1);
                    if self.gen_csr_helper(ir, a.csr, rs1, a.rs1, 1, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 1, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        };
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        if !self.gen_csr_write(ir, a.csr, rs1) {
            if self.csr_helper != 0 {
                if self.gen_csr_helper(ir, a.csr, rs1, a.rs1, 1, a.rd) {
                    self.suppress_instret_write_increment(ir, a.csr, 1, a.rs1);
                }
                return true;
            }
            self.gen_priv_csr_exit(ir);
            return true;
        }
        self.suppress_instret_write_increment(ir, a.csr, 1, a.rs1);
        self.gen_set_gpr(ir, a.rd, old);
        if Self::csr_write_ends_tb(a.csr) {
            self.finish_csr_tb_exit(ir);
        }
        true
    }

    fn trans_csrrs(&mut self, ir: &mut Context, a: &ArgsCsr) -> bool {
        require_cfg!(self, ext_zicsr);
        let old = match self.gen_csr_read(ir, a.csr) {
            Some(v) => v,
            None => {
                if self.csr_helper != 0 {
                    let rs1 = self.gpr_or_zero(ir, a.rs1);
                    if self.gen_csr_helper(ir, a.csr, rs1, a.rs1, 2, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 2, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        };
        if a.rs1 != 0 {
            let rs1 = self.gpr_or_zero(ir, a.rs1);
            let new = ir.new_temp(Type::I64);
            ir.gen_or(Type::I64, new, old, rs1);
            if !self.gen_csr_write(ir, a.csr, new) {
                if self.csr_helper != 0 {
                    if self.gen_csr_helper(ir, a.csr, rs1, a.rs1, 2, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 2, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        }
        self.suppress_instret_write_increment(ir, a.csr, 2, a.rs1);
        self.gen_set_gpr(ir, a.rd, old);
        if a.rs1 != 0 && Self::csr_write_ends_tb(a.csr) {
            self.finish_csr_tb_exit(ir);
        }
        true
    }

    fn trans_csrrc(&mut self, ir: &mut Context, a: &ArgsCsr) -> bool {
        require_cfg!(self, ext_zicsr);
        let old = match self.gen_csr_read(ir, a.csr) {
            Some(v) => v,
            None => {
                if self.csr_helper != 0 {
                    let rs1 = self.gpr_or_zero(ir, a.rs1);
                    if self.gen_csr_helper(ir, a.csr, rs1, a.rs1, 3, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 3, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        };
        if a.rs1 != 0 {
            let rs1 = self.gpr_or_zero(ir, a.rs1);
            let inv = ir.new_temp(Type::I64);
            ir.gen_not(Type::I64, inv, rs1);
            let new = ir.new_temp(Type::I64);
            ir.gen_and(Type::I64, new, old, inv);
            if !self.gen_csr_write(ir, a.csr, new) {
                if self.csr_helper != 0 {
                    if self.gen_csr_helper(ir, a.csr, rs1, a.rs1, 3, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 3, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        }
        self.suppress_instret_write_increment(ir, a.csr, 3, a.rs1);
        self.gen_set_gpr(ir, a.rd, old);
        if a.rs1 != 0 && Self::csr_write_ends_tb(a.csr) {
            self.finish_csr_tb_exit(ir);
        }
        true
    }

    fn trans_csrrwi(&mut self, ir: &mut Context, a: &ArgsCsr) -> bool {
        require_cfg!(self, ext_zicsr);
        let old = match self.gen_csr_read(ir, a.csr) {
            Some(v) => v,
            None => {
                if self.csr_helper != 0 {
                    let z = ir.new_const(Type::I64, a.rs1 as u64);
                    if self.gen_csr_helper(ir, a.csr, z, a.rs1, 5, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 5, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        };
        let zimm = ir.new_const(Type::I64, a.rs1 as u64);
        if !self.gen_csr_write(ir, a.csr, zimm) {
            if self.csr_helper != 0 {
                if self.gen_csr_helper(ir, a.csr, zimm, a.rs1, 5, a.rd) {
                    self.suppress_instret_write_increment(ir, a.csr, 5, a.rs1);
                }
                return true;
            }
            self.gen_priv_csr_exit(ir);
            return true;
        }
        self.suppress_instret_write_increment(ir, a.csr, 5, a.rs1);
        self.gen_set_gpr(ir, a.rd, old);
        if Self::csr_write_ends_tb(a.csr) {
            self.finish_csr_tb_exit(ir);
        }
        true
    }

    fn trans_csrrsi(&mut self, ir: &mut Context, a: &ArgsCsr) -> bool {
        require_cfg!(self, ext_zicsr);
        let old = match self.gen_csr_read(ir, a.csr) {
            Some(v) => v,
            None => {
                if self.csr_helper != 0 {
                    let z = ir.new_const(Type::I64, a.rs1 as u64);
                    if self.gen_csr_helper(ir, a.csr, z, a.rs1, 6, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 6, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        };
        if a.rs1 != 0 {
            let zimm = ir.new_const(Type::I64, a.rs1 as u64);
            let new = ir.new_temp(Type::I64);
            ir.gen_or(Type::I64, new, old, zimm);
            if !self.gen_csr_write(ir, a.csr, new) {
                if self.csr_helper != 0 {
                    if self.gen_csr_helper(ir, a.csr, zimm, a.rs1, 6, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 6, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        }
        self.suppress_instret_write_increment(ir, a.csr, 6, a.rs1);
        self.gen_set_gpr(ir, a.rd, old);
        if a.rs1 != 0 && Self::csr_write_ends_tb(a.csr) {
            self.finish_csr_tb_exit(ir);
        }
        true
    }

    fn trans_csrrci(&mut self, ir: &mut Context, a: &ArgsCsr) -> bool {
        require_cfg!(self, ext_zicsr);
        let old = match self.gen_csr_read(ir, a.csr) {
            Some(v) => v,
            None => {
                if self.csr_helper != 0 {
                    let z = ir.new_const(Type::I64, a.rs1 as u64);
                    if self.gen_csr_helper(ir, a.csr, z, a.rs1, 7, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 7, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        };
        if a.rs1 != 0 {
            let zimm = ir.new_const(Type::I64, a.rs1 as u64);
            let inv = ir.new_temp(Type::I64);
            ir.gen_not(Type::I64, inv, zimm);
            let new = ir.new_temp(Type::I64);
            ir.gen_and(Type::I64, new, old, inv);
            if !self.gen_csr_write(ir, a.csr, new) {
                if self.csr_helper != 0 {
                    if self.gen_csr_helper(ir, a.csr, zimm, a.rs1, 7, a.rd) {
                        self.suppress_instret_write_increment(
                            ir, a.csr, 7, a.rs1,
                        );
                    }
                    return true;
                }
                self.gen_priv_csr_exit(ir);
                return true;
            }
        }
        self.suppress_instret_write_increment(ir, a.csr, 7, a.rs1);
        self.gen_set_gpr(ir, a.rd, old);
        if a.rs1 != 0 && Self::csr_write_ends_tb(a.csr) {
            self.finish_csr_tb_exit(ir);
        }
        true
    }

    // ============================================================
    // RVM — Multiply / Divide
    // ============================================================

    fn trans_mul(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_arith(ir, a, Context::gen_mul)
    }

    fn trans_mulh(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let lo = ir.new_temp(Type::I64);
        let hi = ir.new_temp(Type::I64);
        ir.gen_muls2(Type::I64, lo, hi, s1, s2);
        self.gen_set_gpr(ir, a.rd, hi);
        true
    }

    fn trans_mulhsu(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let lo = ir.new_temp(Type::I64);
        let hi = ir.new_temp(Type::I64);
        ir.gen_mulu2(Type::I64, lo, hi, s1, s2);
        let c63 = ir.new_const(Type::I64, 63);
        let sign = ir.new_temp(Type::I64);
        ir.gen_sar(Type::I64, sign, s1, c63);
        let adj = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, adj, sign, s2);
        ir.gen_sub(Type::I64, hi, hi, adj);
        self.gen_set_gpr(ir, a.rd, hi);
        true
    }

    fn trans_mulhu(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let lo = ir.new_temp(Type::I64);
        let hi = ir.new_temp(Type::I64);
        ir.gen_mulu2(Type::I64, lo, hi, s1, s2);
        self.gen_set_gpr(ir, a.rd, hi);
        true
    }

    fn trans_div(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_div_rem(ir, a, false)
    }

    fn trans_divu(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_divu_remu(ir, a, false)
    }

    fn trans_rem(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_div_rem(ir, a, true)
    }

    fn trans_remu(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_divu_remu(ir, a, true)
    }

    fn trans_mulw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_arith_w(ir, a, Context::gen_mul)
    }

    fn trans_divw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_div_rem_w(ir, a, false)
    }

    fn trans_divuw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_divu_remu_w(ir, a, false)
    }

    fn trans_remw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_div_rem_w(ir, a, true)
    }

    fn trans_remuw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::M);
        self.gen_divu_remu_w(ir, a, true)
    }

    // ============================================================
    // RVA — Atomic (LR/SC/AMO)
    // ============================================================

    fn trans_lr_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_lr(ir, a, MemOp::sl())
    }
    fn trans_sc_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_sc(ir, a, MemOp::ul())
    }
    fn trans_amoswap_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_swap(ir, a, MemOp::sl())
    }
    fn trans_amoadd_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo(ir, a, AMO_ADD, MemOp::sl())
    }
    fn trans_amoxor_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo(ir, a, AMO_XOR, MemOp::sl())
    }
    fn trans_amoand_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo(ir, a, AMO_AND, MemOp::sl())
    }
    fn trans_amoor_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo(ir, a, AMO_OR, MemOp::sl())
    }
    fn trans_amomin_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_minmax(ir, a, Cond::Lt, MemOp::sl())
    }
    fn trans_amomax_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_minmax(ir, a, Cond::Gt, MemOp::sl())
    }
    fn trans_amominu_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_minmax(ir, a, Cond::Ltu, MemOp::sl())
    }
    fn trans_amomaxu_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_minmax(ir, a, Cond::Gtu, MemOp::sl())
    }

    fn trans_lr_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_lr(ir, a, MemOp::uq())
    }
    fn trans_sc_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_sc(ir, a, MemOp::uq())
    }
    fn trans_amoswap_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_swap(ir, a, MemOp::uq())
    }
    fn trans_amoadd_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo(ir, a, AMO_ADD, MemOp::uq())
    }
    fn trans_amoxor_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo(ir, a, AMO_XOR, MemOp::uq())
    }
    fn trans_amoand_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo(ir, a, AMO_AND, MemOp::uq())
    }
    fn trans_amoor_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo(ir, a, AMO_OR, MemOp::uq())
    }
    fn trans_amomin_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_minmax(ir, a, Cond::Lt, MemOp::uq())
    }
    fn trans_amomax_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_minmax(ir, a, Cond::Gt, MemOp::uq())
    }
    fn trans_amominu_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_minmax(ir, a, Cond::Ltu, MemOp::uq())
    }
    fn trans_amomaxu_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        self.gen_amo_minmax(ir, a, Cond::Gtu, MemOp::uq())
    }

    // ============================================================
    // Zba — Address Computation
    // ============================================================

    fn trans_sh1add(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zba);
        self.gen_sh1add(ir, a)
    }

    fn trans_sh2add(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zba);
        self.gen_sh2add(ir, a)
    }

    fn trans_sh3add(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zba);
        self.gen_sh3add(ir, a)
    }

    fn trans_sh1add_uw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zba);
        self.gen_sh1add_uw(ir, a)
    }

    fn trans_sh2add_uw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zba);
        self.gen_sh2add_uw(ir, a)
    }

    fn trans_sh3add_uw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zba);
        self.gen_sh3add_uw(ir, a)
    }

    fn trans_add_uw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zba);
        self.gen_add_uw(ir, a)
    }

    fn trans_slli_uw(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        require_cfg!(self, ext_zba);
        self.gen_slli_uw(ir, a)
    }

    // ============================================================
    // Zbb — Basic Bit Manipulation
    // ============================================================

    // -- Logical with NOT ------------------------------------

    fn trans_andn(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_andn(ir, a)
    }

    fn trans_orn(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_orn(ir, a)
    }

    fn trans_xnor(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_xnor(ir, a)
    }

    // -- Min / Max -------------------------------------------

    fn trans_max(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_max(ir, a)
    }

    fn trans_maxu(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_maxu(ir, a)
    }

    fn trans_min(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_min(ir, a)
    }

    fn trans_minu(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_minu(ir, a)
    }

    // -- Rotate ----------------------------------------------

    fn trans_rol(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_rol(ir, a)
    }

    fn trans_ror(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_ror(ir, a)
    }

    fn trans_rolw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_rolw(ir, a)
    }

    fn trans_rorw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_rorw(ir, a)
    }

    fn trans_rori(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_rori(ir, a)
    }

    fn trans_roriw(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_roriw(ir, a)
    }

    // -- Count / sign-extend ---------------------------------

    fn trans_clz(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_clz(ir, a)
    }

    fn trans_ctz(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_ctz(ir, a)
    }

    fn trans_cpop(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_cpop(ir, a)
    }

    fn trans_clzw(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_clzw(ir, a)
    }

    fn trans_ctzw(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_ctzw(ir, a)
    }

    fn trans_cpopw(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_cpopw(ir, a)
    }

    fn trans_sext_b(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_sext_b(ir, a)
    }

    fn trans_sext_h(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_sext_h(ir, a)
    }

    fn trans_zext_h(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_zext_h(ir, a)
    }

    // -- Byte-reverse / OR-combine ---------------------------

    fn trans_rev8(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_rev8(ir, a)
    }

    fn trans_orc_b(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbb);
        self.gen_orc_b(ir, a)
    }

    // ============================================================
    // Zbc — Carry-less Multiplication
    // ============================================================

    fn trans_clmul(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        if !self.cfg.ext_zbc && !self.cfg.ext_zbkc {
            return false;
        }
        self.gen_clmul_op(
            ir,
            a,
            machina_accel::jit_helper!(pure2, helpers::helper_clmul),
        )
    }

    fn trans_clmulh(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        if !self.cfg.ext_zbc && !self.cfg.ext_zbkc {
            return false;
        }
        self.gen_clmul_op(
            ir,
            a,
            machina_accel::jit_helper!(pure2, helpers::helper_clmulh),
        )
    }

    fn trans_clmulr(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbc);
        self.gen_clmul_op(
            ir,
            a,
            machina_accel::jit_helper!(pure2, helpers::helper_clmulr),
        )
    }

    // ============================================================
    // Zbs — Single-Bit Operations
    // ============================================================

    fn trans_bclr(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbs);
        self.gen_bclr(ir, a)
    }

    fn trans_bclri(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        require_cfg!(self, ext_zbs);
        self.gen_bclri(ir, a)
    }

    fn trans_bext(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbs);
        self.gen_bext(ir, a)
    }

    fn trans_bexti(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        require_cfg!(self, ext_zbs);
        self.gen_bexti(ir, a)
    }

    fn trans_binv(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbs);
        self.gen_binv(ir, a)
    }

    fn trans_binvi(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        require_cfg!(self, ext_zbs);
        self.gen_binvi(ir, a)
    }

    fn trans_bset(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbs);
        self.gen_bset(ir, a)
    }

    fn trans_bseti(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        require_cfg!(self, ext_zbs);
        self.gen_bseti(ir, a)
    }

    // ============================================================
    // Zbkb — Crypto Bit Manipulation (RV64)
    // ============================================================

    fn trans_brev8(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zbkb);
        self.gen_brev8(ir, a)
    }
    fn trans_pack(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbkb);
        self.gen_pack(ir, a)
    }
    fn trans_packh(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbkb);
        self.gen_packh(ir, a)
    }
    fn trans_packw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbkb);
        self.gen_packw(ir, a)
    }

    // ============================================================
    // Zbkx — Crypto Crossbar Permutation
    // ============================================================

    fn trans_xperm4(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbkx);
        self.gen_xperm4(ir, a)
    }
    fn trans_xperm8(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zbkx);
        self.gen_xperm8(ir, a)
    }

    // ============================================================
    // Zicbom / Zicboz — Cache Block Operations
    // ============================================================

    fn trans_cbo_inval(&mut self, ir: &mut Context, a: &ArgsR1) -> bool {
        require_cfg!(self, ext_zicbom);
        self.gen_cbo(ir, a, CBO_INVAL)
    }

    fn trans_cbo_clean(&mut self, ir: &mut Context, a: &ArgsR1) -> bool {
        require_cfg!(self, ext_zicbom);
        self.gen_cbo(ir, a, CBO_CLEAN)
    }

    fn trans_cbo_flush(&mut self, ir: &mut Context, a: &ArgsR1) -> bool {
        require_cfg!(self, ext_zicbom);
        self.gen_cbo(ir, a, CBO_FLUSH)
    }

    fn trans_cbo_zero(&mut self, ir: &mut Context, a: &ArgsR1) -> bool {
        require_cfg!(self, ext_zicboz);
        self.gen_cbo(ir, a, CBO_ZERO)
    }

    // ============================================================
    // Zicond — Integer Conditional Operations
    // ============================================================

    fn trans_czero_eqz(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zicond);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let zero = ir.new_const(Type::I64, 0);
        let dst = ir.new_temp(Type::I64);
        ir.gen_movcond(Type::I64, dst, s2, zero, zero, s1, Cond::Eq);
        self.gen_set_gpr(ir, a.rd, dst);
        true
    }

    fn trans_czero_nez(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zicond);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let zero = ir.new_const(Type::I64, 0);
        let dst = ir.new_temp(Type::I64);
        ir.gen_movcond(Type::I64, dst, s2, zero, zero, s1, Cond::Ne);
        self.gen_set_gpr(ir, a.rd, dst);
        true
    }

    // ============================================================
    // Zabha — Byte and Halfword Atomic Memory Operations
    // ============================================================

    fn trans_amoswap_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_swap(ir, a, MemOp::sb())
    }
    fn trans_amoadd_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo(ir, a, AMO_ADD, MemOp::sb())
    }
    fn trans_amoxor_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo(ir, a, AMO_XOR, MemOp::sb())
    }
    fn trans_amoand_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo(ir, a, AMO_AND, MemOp::sb())
    }
    fn trans_amoor_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo(ir, a, AMO_OR, MemOp::sb())
    }
    fn trans_amomin_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_minmax(ir, a, Cond::Lt, MemOp::sb())
    }
    fn trans_amomax_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_minmax(ir, a, Cond::Gt, MemOp::sb())
    }
    fn trans_amominu_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_minmax(ir, a, Cond::Ltu, MemOp::sb())
    }
    fn trans_amomaxu_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_minmax(ir, a, Cond::Gtu, MemOp::sb())
    }

    fn trans_amoswap_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_swap(ir, a, MemOp::sw())
    }
    fn trans_amoadd_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo(ir, a, AMO_ADD, MemOp::sw())
    }
    fn trans_amoxor_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo(ir, a, AMO_XOR, MemOp::sw())
    }
    fn trans_amoand_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo(ir, a, AMO_AND, MemOp::sw())
    }
    fn trans_amoor_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo(ir, a, AMO_OR, MemOp::sw())
    }
    fn trans_amomin_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_minmax(ir, a, Cond::Lt, MemOp::sw())
    }
    fn trans_amomax_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_minmax(ir, a, Cond::Gt, MemOp::sw())
    }
    fn trans_amominu_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_minmax(ir, a, Cond::Ltu, MemOp::sw())
    }
    fn trans_amomaxu_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zabha);
        self.gen_amo_minmax(ir, a, Cond::Gtu, MemOp::sw())
    }

    // ============================================================
    // Zacas — Atomic Compare-and-Swap
    // ============================================================

    fn trans_amocas_b(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zacas);
        require_cfg!(self, ext_zabha);
        self.gen_amocas(ir, a, 1)
    }
    fn trans_amocas_h(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zacas);
        require_cfg!(self, ext_zabha);
        self.gen_amocas(ir, a, 2)
    }
    fn trans_amocas_w(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zacas);
        self.gen_amocas(ir, a, 4)
    }
    fn trans_amocas_d(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zacas);
        self.gen_amocas(ir, a, 8)
    }
    fn trans_amocas_q(&mut self, ir: &mut Context, a: &ArgsAtomic) -> bool {
        require_ext!(self, MisaExt::A);
        require_cfg!(self, ext_zacas);
        self.gen_amocas(ir, a, 16)
    }

    // ============================================================
    // Zfa — Additional Floating-Point Instructions
    // ============================================================

    fn trans_fli_s(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let bits = fpu::FLI_S_TABLE[(a.rs1 & 0x1f) as usize];
        let val =
            ir.new_const(Type::I64, 0xffff_ffff_0000_0000u64 | bits as u64);
        self.fpr_store(ir, a.rd, val);
        true
    }
    fn trans_fli_d(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::D);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let bits = fpu::FLI_D_TABLE[(a.rs1 & 0x1f) as usize];
        let val = ir.new_const(Type::I64, bits);
        self.fpr_store(ir, a.rd, val);
        true
    }
    fn trans_fli_h(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfa);
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let bits = fpu::FLI_H_TABLE[(a.rs1 & 0x1f) as usize];
        let val =
            ir.new_const(Type::I64, 0xffff_ffff_ffff_0000u64 | bits as u64);
        self.fpr_store(ir, a.rd, val);
        true
    }

    fn trans_fminm_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fminm_s, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmaxm_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fmaxm_s, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fminm_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fminm_d, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmaxm_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fmaxm_d, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fminm_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fminm_h, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmaxm_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fmaxm_h, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fround_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fround_s, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_froundnx_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_froundnx_s, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fround_d(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fround_d, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_froundnx_d(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_froundnx_d, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fround_h(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fround_h, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_froundnx_h(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_froundnx_h, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fcvtmod_w_d(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::D);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvtmod_w_d, 1),
            &[self.env, rs1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }

    fn trans_fltq_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fltq_s, 2),
            &[self.env, rs1, rs2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fleq_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fleq_s, 2),
            &[self.env, rs1, rs2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fltq_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fltq_d, 2),
            &[self.env, rs1, rs2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fleq_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fleq_d, 2),
            &[self.env, rs1, rs2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fltq_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fltq_h, 2),
            &[self.env, rs1, rs2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fleq_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        require_cfg!(self, ext_zfa);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fleq_h, 2),
            &[self.env, rs1, rs2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }

    // ============================================================
    // Zfbfmin — Scalar BF16 Conversions
    // ============================================================

    fn trans_fcvt_s_bf16(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfbfmin);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_s_bf16, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_bf16_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        require_cfg!(self, ext_zfbfmin);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_bf16_s, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }

    // ============================================================
    // Scalar Cryptography (Zkne / Zknd / Zknh / Zksed / Zksh)
    // ============================================================

    fn trans_aes64ks1i(&mut self, ir: &mut Context, a: &ArgsR2Imm) -> bool {
        if (!self.cfg.ext_zkne && !self.cfg.ext_zknd) || a.imm > 0xa {
            return false;
        }
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let rnum = ir.new_const(Type::I64, a.imm as u64);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure2, crypto::helper_aes64ks1i)
                as usize,
            &[s1, rnum],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_aes64ks2(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        if !self.cfg.ext_zkne && !self.cfg.ext_zknd {
            return false;
        }
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure2, crypto::helper_aes64ks2) as usize,
            &[s1, s2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_aes64es(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zkne);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure2, crypto::helper_aes64es) as usize,
            &[s1, s2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_aes64esm(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zkne);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure2, crypto::helper_aes64esm) as usize,
            &[s1, s2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_aes64ds(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zknd);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure2, crypto::helper_aes64ds) as usize,
            &[s1, s2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_aes64dsm(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zknd);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure2, crypto::helper_aes64dsm) as usize,
            &[s1, s2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_aes64im(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zknd);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_aes64im) as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }

    fn trans_sha256sum0(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zknh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sha256sum0)
                as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sha256sum1(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zknh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sha256sum1)
                as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sha256sig0(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zknh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sha256sig0)
                as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sha256sig1(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zknh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sha256sig1)
                as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sha512sum0(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zknh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sha512sum0)
                as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sha512sum1(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zknh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sha512sum1)
                as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sha512sig0(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zknh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sha512sig0)
                as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sha512sig1(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zknh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sha512sig1)
                as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }

    fn trans_sm4ed(&mut self, ir: &mut Context, a: &ArgsRBs) -> bool {
        require_cfg!(self, ext_zksed);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let bs = ir.new_const(Type::I64, a.bs as u64);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure3, crypto::helper_sm4ed) as usize,
            &[s1, s2, bs],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sm4ks(&mut self, ir: &mut Context, a: &ArgsRBs) -> bool {
        require_cfg!(self, ext_zksed);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let s2 = self.gpr_or_zero(ir, a.rs2);
        let bs = ir.new_const(Type::I64, a.bs as u64);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure3, crypto::helper_sm4ks) as usize,
            &[s1, s2, bs],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sm3p0(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zksh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sm3p0) as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_sm3p1(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zksh);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            machina_accel::jit_helper!(pure1, crypto::helper_sm3p1) as usize,
            &[s1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }

    // ============================================================
    // RVF — Single-Precision Floating-Point
    // ============================================================

    fn trans_flw(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        require_ext!(self, MisaExt::F);
        self.gen_fp_load(ir, a, MemOp::ul(), true)
    }
    fn trans_fsw(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        require_ext!(self, MisaExt::F);
        self.gen_fp_store(ir, a, MemOp::ul(), true)
    }

    fn trans_fmadd_s(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_fma(
                d,
                rs1,
                rs2,
                rs3,
                machina_accel::ir::opcode::fp_op::MADD_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmadd_s, 4),
                &[self.env, rs1, rs2, rs3, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmsub_s(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_fma(
                d,
                rs1,
                rs2,
                rs3,
                machina_accel::ir::opcode::fp_op::MSUB_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmsub_s, 4),
                &[self.env, rs1, rs2, rs3, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fnmsub_s(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_fma(
                d,
                rs1,
                rs2,
                rs3,
                machina_accel::ir::opcode::fp_op::NMSUB_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fnmsub_s, 4),
                &[self.env, rs1, rs2, rs3, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fnmadd_s(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_fma(
                d,
                rs1,
                rs2,
                rs3,
                machina_accel::ir::opcode::fp_op::NMADD_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fnmadd_s, 4),
                &[self.env, rs1, rs2, rs3, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fadd_s(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::ADD_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fadd_s, 3),
                &[self.env, rs1, rs2, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsub_s(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::SUB_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fsub_s, 3),
                &[self.env, rs1, rs2, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmul_s(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::MUL_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmul_s, 3),
                &[self.env, rs1, rs2, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fdiv_s(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::DIV_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fdiv_s, 3),
                &[self.env, rs1, rs2, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsqrt_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::SQRT_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fsqrt_s, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fsgnj_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_fsgnj_f32(ir, rs1, rs2, 0);
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsgnjn_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_fsgnj_f32(ir, rs1, rs2, 1);
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsgnjx_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_fsgnj_f32(ir, rs1, rs2, 2);
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmin_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::MIN_S,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmin_s, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmax_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::MAX_S,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmax_s, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_feq_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::FEQ_S,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_feq_s, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_flt_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::FLT_S,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_flt_s, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fle_s(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::FLE_S,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fle_s, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fclass_s(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::F);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fclass_s, 1),
            &[self.env, rs1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }

    fn trans_fcvt_w_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if let Some(rtz) = self.native_fp_rm_rne_or_rtz(a.rm) {
            let d = ir.new_temp(Type::I64);
            let op = if rtz {
                machina_accel::ir::opcode::fp_op::CVT_W_S_RTZ
            } else {
                machina_accel::ir::opcode::fp_op::CVT_W_S_RNE
            };
            ir.gen_fp_binop(d, rs1, rs1, op)
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_w_s, 2),
                &[self.env, rs1, rm],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_wu_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if let Some(rtz) = self.native_fp_rm_rne_or_rtz(a.rm) {
            let d = ir.new_temp(Type::I64);
            let op = if rtz {
                machina_accel::ir::opcode::fp_op::CVT_WU_S_RTZ
            } else {
                machina_accel::ir::opcode::fp_op::CVT_WU_S_RNE
            };
            ir.gen_fp_binop(d, rs1, rs1, op)
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_wu_s, 2),
                &[self.env, rs1, rm],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_s_w(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_S_W,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_s_w, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_s_wu(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_S_WU,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_s_wu, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fmv_x_w(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::F);
        self.gen_fp_check(ir);
        let val = self.fpr_load(ir, a.rs1);
        let lo32 = ir.new_temp(Type::I32);
        ir.gen_extrl_i64_i32(lo32, val);
        self.gen_set_gpr_sx32(ir, a.rd, lo32);
        true
    }
    fn trans_fmv_w_x(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::F);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let src = self.gpr_or_zero(ir, a.rs1);
        let lo32 = ir.new_temp(Type::I32);
        ir.gen_extrl_i64_i32(lo32, src);
        let lo64 = ir.new_temp(Type::I64);
        ir.gen_ext_u32_i64(lo64, lo32);
        let mask = ir.new_const(Type::I64, 0xffff_ffff_0000_0000u64);
        let boxed = ir.new_temp(Type::I64);
        ir.gen_or(Type::I64, boxed, lo64, mask);
        self.fpr_store(ir, a.rd, boxed);
        true
    }

    fn trans_fcvt_l_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if let Some(rtz) = self.native_fp_rm_rne_or_rtz(a.rm) {
            let d = ir.new_temp(Type::I64);
            let op = if rtz {
                machina_accel::ir::opcode::fp_op::CVT_L_S_RTZ
            } else {
                machina_accel::ir::opcode::fp_op::CVT_L_S_RNE
            };
            ir.gen_fp_binop(d, rs1, rs1, op)
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_l_s, 2),
                &[self.env, rs1, rm],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_lu_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if let Some(rtz) = self.native_fp_rm_rne_or_rtz(a.rm) {
            let d = ir.new_temp(Type::I64);
            let op = if rtz {
                machina_accel::ir::opcode::fp_op::CVT_LU_S_RTZ
            } else {
                machina_accel::ir::opcode::fp_op::CVT_LU_S_RNE
            };
            ir.gen_fp_binop(d, rs1, rs1, op)
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_lu_s, 2),
                &[self.env, rs1, rm],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_s_l(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_S_L,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_s_l, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_s_lu(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::F);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_S_LU,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_s_lu, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    // ============================================================
    // RVD — Double-Precision Floating-Point
    // ============================================================

    fn trans_fld(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        require_ext!(self, MisaExt::D);
        self.gen_fp_load(ir, a, MemOp::uq(), false)
    }
    fn trans_fsd(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        require_ext!(self, MisaExt::D);
        self.gen_fp_store(ir, a, MemOp::uq(), false)
    }

    fn trans_fmadd_d(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_fma(
                d,
                rs1,
                rs2,
                rs3,
                machina_accel::ir::opcode::fp_op::MADD_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmadd_d, 4),
                &[self.env, rs1, rs2, rs3, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmsub_d(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_fma(
                d,
                rs1,
                rs2,
                rs3,
                machina_accel::ir::opcode::fp_op::MSUB_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmsub_d, 4),
                &[self.env, rs1, rs2, rs3, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fnmsub_d(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_fma(
                d,
                rs1,
                rs2,
                rs3,
                machina_accel::ir::opcode::fp_op::NMSUB_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fnmsub_d, 4),
                &[self.env, rs1, rs2, rs3, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fnmadd_d(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_fma(
                d,
                rs1,
                rs2,
                rs3,
                machina_accel::ir::opcode::fp_op::NMADD_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fnmadd_d, 4),
                &[self.env, rs1, rs2, rs3, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fadd_d(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::ADD_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fadd_d, 3),
                &[self.env, rs1, rs2, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsub_d(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::SUB_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fsub_d, 3),
                &[self.env, rs1, rs2, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmul_d(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::MUL_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmul_d, 3),
                &[self.env, rs1, rs2, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fdiv_d(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::DIV_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fdiv_d, 3),
                &[self.env, rs1, rs2, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsqrt_d(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::SQRT_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fsqrt_d, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fsgnj_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_fsgnj_f64(ir, rs1, rs2, 0);
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsgnjn_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_fsgnj_f64(ir, rs1, rs2, 1);
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsgnjx_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_fsgnj_f64(ir, rs1, rs2, 2);
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmin_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::MIN_D,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmin_d, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmax_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::MAX_D,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fmax_d, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_feq_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::FEQ_D,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_feq_d, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_flt_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::FLT_D,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_flt_d, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fle_d(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = if self.use_native_fp {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs2,
                machina_accel::ir::opcode::fp_op::FLE_D,
            )
        } else {
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fle_d, 2),
                &[self.env, rs1, rs2],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fclass_d(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::D);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fclass_d, 1),
            &[self.env, rs1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }

    fn trans_fcvt_s_d(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_S_D,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_s_d, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_d_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_D_S,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_d_s, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_w_d(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if let Some(rtz) = self.native_fp_rm_rne_or_rtz(a.rm) {
            let d = ir.new_temp(Type::I64);
            let op = if rtz {
                machina_accel::ir::opcode::fp_op::CVT_W_D_RTZ
            } else {
                machina_accel::ir::opcode::fp_op::CVT_W_D_RNE
            };
            ir.gen_fp_binop(d, rs1, rs1, op)
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_w_d, 2),
                &[self.env, rs1, rm],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_wu_d(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if let Some(rtz) = self.native_fp_rm_rne_or_rtz(a.rm) {
            let d = ir.new_temp(Type::I64);
            let op = if rtz {
                machina_accel::ir::opcode::fp_op::CVT_WU_D_RTZ
            } else {
                machina_accel::ir::opcode::fp_op::CVT_WU_D_RNE
            };
            ir.gen_fp_binop(d, rs1, rs1, op)
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_wu_d, 2),
                &[self.env, rs1, rm],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_d_w(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_D_W,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_d_w, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_d_wu(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_D_WU,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_d_wu, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fcvt_l_d(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if let Some(rtz) = self.native_fp_rm_rne_or_rtz(a.rm) {
            let d = ir.new_temp(Type::I64);
            let op = if rtz {
                machina_accel::ir::opcode::fp_op::CVT_L_D_RTZ
            } else {
                machina_accel::ir::opcode::fp_op::CVT_L_D_RNE
            };
            ir.gen_fp_binop(d, rs1, rs1, op)
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_l_d, 2),
                &[self.env, rs1, rm],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_lu_d(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = if let Some(rtz) = self.native_fp_rm_rne_or_rtz(a.rm) {
            let d = ir.new_temp(Type::I64);
            let op = if rtz {
                machina_accel::ir::opcode::fp_op::CVT_LU_D_RTZ
            } else {
                machina_accel::ir::opcode::fp_op::CVT_LU_D_RNE
            };
            ir.gen_fp_binop(d, rs1, rs1, op)
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_lu_d, 2),
                &[self.env, rs1, rm],
            )
        };
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_d_l(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_D_L,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_d_l, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_d_lu(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let res = if self.can_use_native_fp_rm(a.rm) {
            let d = ir.new_temp(Type::I64);
            ir.gen_fp_binop(
                d,
                rs1,
                rs1,
                machina_accel::ir::opcode::fp_op::CVT_D_LU,
            )
        } else {
            let rm = ir.new_const(Type::I64, a.rm as u64);
            self.gen_helper_call(
                ir,
                fpu_addr!(helper_fcvt_d_lu, 2),
                &[self.env, rs1, rm],
            )
        };
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fmv_x_d(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::D);
        self.gen_fp_check(ir);
        let val = self.fpr_load(ir, a.rs1);
        self.gen_set_gpr(ir, a.rd, val);
        true
    }
    fn trans_fmv_d_x(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_ext!(self, MisaExt::D);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let src = self.gpr_or_zero(ir, a.rs1);
        self.fpr_store(ir, a.rd, src);
        true
    }

    // ============================================================
    // Zfh — Half-Precision Floating-Point
    // ============================================================

    fn trans_flh(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        if !self.cfg.ext_zfh && !self.cfg.ext_zfhmin && !self.cfg.ext_zfbfmin {
            return false;
        }
        self.gen_fp_load_h(ir, a)
    }
    fn trans_fsh(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        if !self.cfg.ext_zfh && !self.cfg.ext_zfhmin && !self.cfg.ext_zfbfmin {
            return false;
        }
        self.gen_fp_store_h(ir, a)
    }

    fn trans_fmadd_h(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fmadd_h, 4),
            &[self.env, rs1, rs2, rs3, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmsub_h(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fmsub_h, 4),
            &[self.env, rs1, rs2, rs3, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fnmsub_h(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fnmsub_h, 4),
            &[self.env, rs1, rs2, rs3, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fnmadd_h(&mut self, ir: &mut Context, a: &ArgsR4Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rs3 = self.fpr_load(ir, a.rs3);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fnmadd_h, 4),
            &[self.env, rs1, rs2, rs3, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fadd_h(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fadd_h, 3),
            &[self.env, rs1, rs2, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsub_h(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fsub_h, 3),
            &[self.env, rs1, rs2, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmul_h(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fmul_h, 3),
            &[self.env, rs1, rs2, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fdiv_h(&mut self, ir: &mut Context, a: &ArgsRRm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fdiv_h, 3),
            &[self.env, rs1, rs2, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsqrt_h(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fsqrt_h, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_fsgnj_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fsgnj_h, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsgnjn_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fsgnjn_h, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fsgnjx_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fsgnjx_h, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmin_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fmin_h, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fmax_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fmax_h, 2),
            &[self.env, rs1, rs2],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }

    fn trans_feq_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_feq_h, 2),
            &[self.env, rs1, rs2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_flt_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_flt_h, 2),
            &[self.env, rs1, rs2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fle_h(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rs2 = self.fpr_load(ir, a.rs2);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fle_h, 2),
            &[self.env, rs1, rs2],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fclass_h(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fclass_h, 1),
            &[self.env, rs1],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }

    // -- Float-to-integer conversions (half) ---------

    fn trans_fcvt_w_h(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_w_h, 2),
            &[self.env, rs1, rm],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_wu_h(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_wu_h, 2),
            &[self.env, rs1, rm],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_l_h(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_l_h, 2),
            &[self.env, rs1, rm],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }
    fn trans_fcvt_lu_h(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_lu_h, 2),
            &[self.env, rs1, rm],
        );
        self.gen_set_gpr(ir, a.rd, res);
        true
    }

    // -- Integer-to-float conversions (half) ---------

    fn trans_fcvt_h_w(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_h_w, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_h_wu(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_h_wu, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_h_l(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_h_l, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_h_lu(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_cfg!(self, ext_zfh);
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.gpr_or_zero(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_h_lu, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }

    // -- Cross-format conversions (half) -------------

    fn trans_fcvt_s_h(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        if !self.cfg.ext_zfh && !self.cfg.ext_zfhmin {
            return false;
        }
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_s_h, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_h_s(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        if !self.cfg.ext_zfh && !self.cfg.ext_zfhmin {
            return false;
        }
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_h_s, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_d_h(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.cfg.ext_zfh && !self.cfg.ext_zfhmin {
            return false;
        }
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_d_h, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }
    fn trans_fcvt_h_d(&mut self, ir: &mut Context, a: &ArgsR2Rm) -> bool {
        require_ext!(self, MisaExt::D);
        if !self.cfg.ext_zfh && !self.cfg.ext_zfhmin {
            return false;
        }
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let rs1 = self.fpr_load(ir, a.rs1);
        let rm = ir.new_const(Type::I64, a.rm as u64);
        let res = self.gen_helper_call(
            ir,
            fpu_addr!(helper_fcvt_h_d, 2),
            &[self.env, rs1, rm],
        );
        self.fpr_store(ir, a.rd, res);
        true
    }

    // -- Bitcast moves (half) ------------------------

    fn trans_fmv_x_h(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        if !self.cfg.ext_zfh && !self.cfg.ext_zfhmin && !self.cfg.ext_zfbfmin {
            return false;
        }
        self.gen_fp_check(ir);
        let val = self.fpr_load(ir, a.rs1);
        // Sign-extend low 16 bits to XLEN
        let c48 = ir.new_const(Type::I64, 48);
        let sh = ir.new_temp(Type::I64);
        ir.gen_shl(Type::I64, sh, val, c48);
        let sx = ir.new_temp(Type::I64);
        ir.gen_sar(Type::I64, sx, sh, c48);
        self.gen_set_gpr(ir, a.rd, sx);
        true
    }
    fn trans_fmv_h_x(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        if !self.cfg.ext_zfh && !self.cfg.ext_zfhmin && !self.cfg.ext_zfbfmin {
            return false;
        }
        self.gen_fp_check(ir);
        self.gen_set_fs_dirty(ir);
        let src = self.gpr_or_zero(ir, a.rs1);
        let mask16 = ir.new_const(Type::I64, 0xffff);
        let lo16 = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, lo16, src, mask16);
        let nbox = ir.new_const(Type::I64, 0xffff_ffff_ffff_0000u64);
        let boxed = ir.new_temp(Type::I64);
        ir.gen_or(Type::I64, boxed, lo16, nbox);
        self.fpr_store(ir, a.rd, boxed);
        true
    }
}

// ── Decode16 trait implementation (RVC) ─────────────
//
// Most compressed instructions map directly to their
// 32-bit equivalents, so we delegate to the Decode impl.

impl Decode16<Context> for RiscvDisasContext {
    fn trans_illegal(&mut self, _ir: &mut Context, _a: &ArgsEmpty) -> bool {
        false
    }

    fn trans_c64_illegal(&mut self, _ir: &mut Context, _a: &ArgsEmpty) -> bool {
        false
    }

    fn trans_addi(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        <Self as Decode<Context>>::trans_addi(self, ir, a)
    }

    fn trans_lw(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        <Self as Decode<Context>>::trans_lw(self, ir, a)
    }

    fn trans_ld(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        <Self as Decode<Context>>::trans_ld(self, ir, a)
    }

    fn trans_c_fld(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        <Self as Decode<Context>>::trans_fld(self, ir, a)
    }

    fn trans_c_flw(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        <Self as Decode<Context>>::trans_flw(self, ir, a)
    }

    fn trans_sw(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        <Self as Decode<Context>>::trans_sw(self, ir, a)
    }

    fn trans_sd(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        <Self as Decode<Context>>::trans_sd(self, ir, a)
    }

    fn trans_c_fsd(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        <Self as Decode<Context>>::trans_fsd(self, ir, a)
    }

    fn trans_c_fsw(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        <Self as Decode<Context>>::trans_fsw(self, ir, a)
    }

    fn trans_lui(&mut self, ir: &mut Context, a: &ArgsU) -> bool {
        <Self as Decode<Context>>::trans_lui(self, ir, a)
    }

    fn trans_srli(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        <Self as Decode<Context>>::trans_srli(self, ir, a)
    }

    fn trans_srai(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        <Self as Decode<Context>>::trans_srai(self, ir, a)
    }

    fn trans_andi(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        <Self as Decode<Context>>::trans_andi(self, ir, a)
    }

    fn trans_sub(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        <Self as Decode<Context>>::trans_sub(self, ir, a)
    }

    fn trans_xor(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        <Self as Decode<Context>>::trans_xor(self, ir, a)
    }

    fn trans_or(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        <Self as Decode<Context>>::trans_or(self, ir, a)
    }

    fn trans_and(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        <Self as Decode<Context>>::trans_and(self, ir, a)
    }

    fn trans_jal(&mut self, ir: &mut Context, a: &ArgsJ) -> bool {
        <Self as Decode<Context>>::trans_jal(self, ir, a)
    }

    fn trans_beq(&mut self, ir: &mut Context, a: &ArgsB) -> bool {
        <Self as Decode<Context>>::trans_beq(self, ir, a)
    }

    fn trans_bne(&mut self, ir: &mut Context, a: &ArgsB) -> bool {
        <Self as Decode<Context>>::trans_bne(self, ir, a)
    }

    fn trans_addiw(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        <Self as Decode<Context>>::trans_addiw(self, ir, a)
    }

    fn trans_subw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        <Self as Decode<Context>>::trans_subw(self, ir, a)
    }

    fn trans_addw(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        <Self as Decode<Context>>::trans_addw(self, ir, a)
    }

    fn trans_slli(&mut self, ir: &mut Context, a: &ArgsShift) -> bool {
        <Self as Decode<Context>>::trans_slli(self, ir, a)
    }

    fn trans_jalr(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        <Self as Decode<Context>>::trans_jalr(self, ir, a)
    }

    fn trans_ebreak(&mut self, ir: &mut Context, a: &ArgsEmpty) -> bool {
        <Self as Decode<Context>>::trans_ebreak(self, ir, a)
    }

    fn trans_add(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        <Self as Decode<Context>>::trans_add(self, ir, a)
    }

    // -- Zcmop --

    fn trans_c_mop(&mut self, _ir: &mut Context, _a: &ArgsEmpty) -> bool {
        require_cfg!(self, ext_zcmop);
        true
    }

    // -- Zcb --

    fn trans_c_lbu(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        require_cfg!(self, ext_zcb);
        <Self as Decode<Context>>::trans_lbu(self, ir, a)
    }

    fn trans_c_lhu(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        require_cfg!(self, ext_zcb);
        <Self as Decode<Context>>::trans_lhu(self, ir, a)
    }

    fn trans_c_lh(&mut self, ir: &mut Context, a: &ArgsI) -> bool {
        require_cfg!(self, ext_zcb);
        <Self as Decode<Context>>::trans_lh(self, ir, a)
    }

    fn trans_c_sb(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        require_cfg!(self, ext_zcb);
        <Self as Decode<Context>>::trans_sb(self, ir, a)
    }

    fn trans_c_sh(&mut self, ir: &mut Context, a: &ArgsS) -> bool {
        require_cfg!(self, ext_zcb);
        <Self as Decode<Context>>::trans_sh(self, ir, a)
    }

    fn trans_c_mul(&mut self, ir: &mut Context, a: &ArgsR) -> bool {
        require_cfg!(self, ext_zcb);
        <Self as Decode<Context>>::trans_mul(self, ir, a)
    }

    fn trans_c_zext_b(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zcb);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let mask = ir.new_const(Type::I64, 0xff);
        let dst = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, dst, s1, mask);
        self.gen_set_gpr(ir, a.rd, dst);
        true
    }

    fn trans_c_sext_b(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zcb);
        require_cfg!(self, ext_zbb);
        self.gen_sext_b(ir, a)
    }

    fn trans_c_zext_h(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zcb);
        require_cfg!(self, ext_zbb);
        self.gen_zext_h(ir, a)
    }

    fn trans_c_sext_h(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zcb);
        require_cfg!(self, ext_zbb);
        self.gen_sext_h(ir, a)
    }

    fn trans_c_zext_w(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zcb);
        require_cfg!(self, ext_zba);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let mask = ir.new_const(Type::I64, 0xffff_ffff);
        let dst = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, dst, s1, mask);
        self.gen_set_gpr(ir, a.rd, dst);
        true
    }

    fn trans_c_not(&mut self, ir: &mut Context, a: &ArgsR2) -> bool {
        require_cfg!(self, ext_zcb);
        let s1 = self.gpr_or_zero(ir, a.rs1);
        let dst = ir.new_temp(Type::I64);
        ir.gen_not(Type::I64, dst, s1);
        self.gen_set_gpr(ir, a.rd, dst);
        true
    }
}
