//! RVV 1.0, Zvfhmin, and Zvbb TCG IR translation helpers.

use super::super::cpu::{HELPER_RESULT_OFFSET, MSTATUS_OFFSET, VEC_OFFSET};
use super::super::csr::{MSTATUS_VS, MSTATUS_VS_DIRTY};
use super::super::vector::decode::{
    decode_rvv_insn, RvvInsn, VecCfgInsn, VecMemInsn, VecMemMode, VecOpInsn,
    VecOpKind,
};
use super::super::vector::{
    helper_rvv_mem_user, helper_rvv_op, helper_rvv_vsetvl,
};
use super::super::RiscvDisasContext;
use crate::DisasJumpType;
use machina_accel::ir::context::Context;
use machina_accel::ir::opcode::vec128_op;
use machina_accel::ir::tb::{EXCP_UNDEF, TB_EXIT_NOCHAIN};
use machina_accel::ir::types::{Cond, Type};

/// Attempt to decode and translate a 32-bit RVV 1.0 / Zvfhmin / Zvbb
/// instruction. Returns `true` if handled.
pub(super) fn decode_rvv(
    ctx: &mut RiscvDisasContext,
    ir: &mut Context,
    insn: u32,
) -> bool {
    let Some(decoded) = decode_rvv_insn(insn, &ctx.cfg) else {
        return false;
    };
    match decoded {
        RvvInsn::Cfg(cfg_insn) => emit_vsetvl(ctx, ir, insn, cfg_insn),
        RvvInsn::Op(op) => emit_vec_op(ctx, ir, insn, op),
        RvvInsn::Mem(mem) => emit_vec_mem(ctx, ir, insn, mem),
    }
    true
}

fn gen_set_vs_dirty(ctx: &mut RiscvDisasContext, ir: &mut Context) {
    if ctx.tb_vs == Some(3) {
        return;
    }
    let status = ir.new_temp(Type::I64);
    ir.gen_ld(Type::I64, status, ctx.env, MSTATUS_OFFSET);
    let clear = ir.new_const(Type::I64, !MSTATUS_VS);
    let cleared = ir.new_temp(Type::I64);
    ir.gen_and(Type::I64, cleared, status, clear);
    let dirty = ir.new_const(Type::I64, MSTATUS_VS_DIRTY);
    let new_status = ir.new_temp(Type::I64);
    ir.gen_or(Type::I64, new_status, cleared, dirty);
    ir.gen_st(Type::I64, new_status, ctx.env, MSTATUS_OFFSET);
    if ctx.tb_vs.is_some() {
        ctx.tb_vs = Some(3);
    }
}

fn emit_vsetvl(
    ctx: &mut RiscvDisasContext,
    ir: &mut Context,
    insn: u32,
    cfg_insn: VecCfgInsn,
) {
    let cur_pc = ir.new_const(Type::I64, ctx.base.pc_next);
    ir.gen_mov(Type::I64, ctx.pc, cur_pc);

    let (rd, avl_val, vtype_val) = match cfg_insn {
        VecCfgInsn::Vsetvli { rd, rs1, zimm } => (
            rd,
            ctx.gpr_or_zero(ir, rs1 as i64),
            ir.new_const(Type::I64, zimm),
        ),
        VecCfgInsn::Vsetivli { rd, uimm, zimm } => (
            rd,
            ir.new_const(Type::I64, uimm),
            ir.new_const(Type::I64, zimm),
        ),
        VecCfgInsn::Vsetvl { rd, rs1, rs2 } => (
            rd,
            ctx.gpr_or_zero(ir, rs1 as i64),
            ctx.gpr_or_zero(ir, rs2 as i64),
        ),
    };

    let insn_c = ir.new_const(Type::I64, u64::from(insn));
    let status = ir.new_temp(Type::I64);
    ir.gen_call(
        status,
        helper_rvv_vsetvl as *const () as u64,
        &[ctx.env, insn_c, avl_val, vtype_val],
    );
    emit_illegal_check(ir, status);

    let vl = ir.new_temp(Type::I64);
    ir.gen_ld(Type::I64, vl, ctx.env, HELPER_RESULT_OFFSET);
    ctx.gen_set_gpr(ir, rd as i64, vl);

    // End the TB after vsetvl* in full-system mode so the next TB picks up
    // the updated `(vtype, vl)` fast-path flags.
    if ctx.tb_vs.is_some() {
        ctx.tb_rvv_fast_sew = 0;
        let next_pc = ctx.base.pc_next + ctx.cur_insn_len as u64;
        let c = ir.new_const(Type::I64, next_pc);
        ir.gen_mov(Type::I64, ctx.pc, c);
        ir.gen_exit_tb(TB_EXIT_NOCHAIN);
        ctx.base.is_jmp = DisasJumpType::NoReturn;
    }
}

fn fast_vec128_kind(op: VecOpInsn, sz: u32) -> Option<u32> {
    if op.kind != VecOpKind::Int || !op.vm || op.writes_gpr {
        return None;
    }
    match (op.funct3, op.funct6) {
        (0b000, 0x00) => Some(vec128_op::KIND_ADD),
        (0b000, 0x02) => Some(vec128_op::KIND_SUB),
        (0b000, 0x09) => Some(vec128_op::KIND_AND),
        (0b000, 0x0a) => Some(vec128_op::KIND_OR),
        (0b000, 0x0b) => Some(vec128_op::KIND_XOR),
        (0b010, 0x25) if sz <= 2 => Some(vec128_op::KIND_MUL),
        (0b010, 0x2d) if sz <= 2 => Some(vec128_op::KIND_MACC),
        (0b010, 0x2f) if sz <= 2 => Some(vec128_op::KIND_NMSAC),
        _ => None,
    }
}

fn emit_vec_op(
    ctx: &mut RiscvDisasContext,
    ir: &mut Context,
    insn: u32,
    op: VecOpInsn,
) {
    if ctx.use_native_rvv && ctx.tb_rvv_fast_sew != 0 {
        let sz = u32::from(ctx.tb_rvv_fast_sew - 1);
        if let Some(kind) = fast_vec128_kind(op, sz) {
            gen_set_vs_dirty(ctx, ir);
            ir.gen_vec_alu128(
                vec128_op::encode(kind, sz),
                op.vd as u32,
                op.vs2 as u32,
                op.rs1 as u32,
                VEC_OFFSET as u32,
            );
            return;
        }
    }

    let cur_pc = ir.new_const(Type::I64, ctx.base.pc_next);
    ir.gen_mov(Type::I64, ctx.pc, cur_pc);

    let insn_c = ir.new_const(Type::I64, u64::from(insn));
    let status = ir.new_temp(Type::I64);
    ir.gen_call(
        status,
        helper_rvv_op as *const () as u64,
        &[ctx.env, insn_c],
    );
    emit_illegal_check(ir, status);

    if op.writes_gpr && op.vd != 0 {
        let res = ir.new_temp(Type::I64);
        ir.gen_ld(Type::I64, res, ctx.env, HELPER_RESULT_OFFSET);
        ctx.gen_set_gpr(ir, op.vd as i64, res);
    }
}

fn emit_vec_mem(
    ctx: &mut RiscvDisasContext,
    ir: &mut Context,
    insn: u32,
    mem: VecMemInsn,
) {
    if ctx.use_native_rvv
        && ctx.tb_rvv_fast_sew != 0
        && ctx.vmem_helper != 0
        && mem.mode == VecMemMode::UnitStride
        && mem.vm
        && mem.nf == 1
        && mem.eew_bytes == (1usize << (ctx.tb_rvv_fast_sew - 1))
    {
        if !mem.is_store {
            gen_set_vs_dirty(ctx, ir);
        }
        let addr = ctx.gpr_or_zero(ir, mem.rs1 as i64);
        if mem.is_store {
            ir.gen_qemu_st128(
                addr,
                mem.vd_or_vs3 as u32,
                insn,
                ctx.vmem_helper,
                VEC_OFFSET as u32,
            );
        } else {
            ir.gen_qemu_ld128(
                addr,
                mem.vd_or_vs3 as u32,
                insn,
                ctx.vmem_helper,
                VEC_OFFSET as u32,
            );
        }
        return;
    }

    let cur_pc = ir.new_const(Type::I64, ctx.base.pc_next);
    ir.gen_mov(Type::I64, ctx.pc, cur_pc);
    ctx.sync_pc(ir);

    let insn_c = ir.new_const(Type::I64, u64::from(insn));
    let helper = if ctx.vmem_helper != 0 {
        ctx.vmem_helper
    } else {
        helper_rvv_mem_user as *const () as u64
    };
    let status = ir.new_temp(Type::I64);
    ir.gen_call(status, helper, &[ctx.env, insn_c]);

    let ok_lbl = ir.new_label();
    let illegal_lbl = ir.new_label();
    let zero = ir.new_const(Type::I64, 0);
    let two = ir.new_const(Type::I64, 2);
    ir.gen_brcond(Type::I64, status, zero, Cond::Eq, ok_lbl);
    ir.gen_brcond(Type::I64, status, two, Cond::Eq, illegal_lbl);
    ir.gen_exit_tb(TB_EXIT_NOCHAIN);
    ir.gen_set_label(illegal_lbl);
    ir.gen_exit_tb(EXCP_UNDEF);
    ir.gen_set_label(ok_lbl);
    if mem.mode == VecMemMode::FaultOnlyFirst {
        // Fault-only-first loads can dynamically shorten `vl`, invalidating
        // `tb_rvv_fast_sew` for any following vector instructions.
        ctx.tb_rvv_fast_sew = 0;
        if ctx.vmem_helper != 0 {
            let next_pc = ctx.base.pc_next + ctx.cur_insn_len as u64;
            let c = ir.new_const(Type::I64, next_pc);
            ir.gen_mov(Type::I64, ctx.pc, c);
            ir.gen_exit_tb(TB_EXIT_NOCHAIN);
            ctx.base.is_jmp = DisasJumpType::NoReturn;
        }
    }
}

fn emit_illegal_check(ir: &mut Context, status: machina_accel::ir::TempIdx) {
    let ok_lbl = ir.new_label();
    let zero = ir.new_const(Type::I64, 0);
    ir.gen_brcond(Type::I64, status, zero, Cond::Eq, ok_lbl);
    ir.gen_exit_tb(EXCP_UNDEF);
    ir.gen_set_label(ok_lbl);
}
