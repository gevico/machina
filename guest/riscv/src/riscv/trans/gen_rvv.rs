//! RVV 1.0, Zvfhmin, and Zvbb TCG IR translation helpers.

use super::super::cpu::HELPER_RESULT_OFFSET;
use super::super::vector::decode::{
    decode_rvv_insn, RvvInsn, VecCfgInsn, VecOpInsn,
};
use super::super::vector::{
    helper_rvv_mem_user, helper_rvv_op, helper_rvv_vsetvl,
};
use super::super::RiscvDisasContext;
use machina_accel::ir::context::Context;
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
        RvvInsn::Mem(_) => emit_vec_mem(ctx, ir, insn),
    }
    true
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
}

fn emit_vec_op(
    ctx: &mut RiscvDisasContext,
    ir: &mut Context,
    insn: u32,
    op: VecOpInsn,
) {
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

fn emit_vec_mem(ctx: &mut RiscvDisasContext, ir: &mut Context, insn: u32) {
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
}

fn emit_illegal_check(ir: &mut Context, status: machina_accel::ir::TempIdx) {
    let ok_lbl = ir.new_label();
    let zero = ir.new_const(Type::I64, 0);
    ir.gen_brcond(Type::I64, status, zero, Cond::Eq, ok_lbl);
    ir.gen_exit_tb(EXCP_UNDEF);
    ir.gen_set_label(ok_lbl);
}
