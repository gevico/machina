//! RVA gen helpers: atomic load-reserved / store-conditional,
//! AMO read-modify-write, swap, min/max.

use super::super::cpu::{
    RiscvCpu, HELPER_RESULT_HI_OFFSET, HELPER_RESULT_OFFSET,
};
use super::super::insn_decode::*;
use super::super::RiscvDisasContext;
use super::gen_common::{TCG_BAR_LDAQ, TCG_BAR_STRL, TCG_MO_ALL};
use super::helpers::{helper_amocas, helper_cbo_zero, helper_sc};
use machina_accel::ir::context::Context;
use machina_accel::ir::types::{Cond, MemOp, Type};

pub(super) const AMO_SWAP: u64 = 0;
pub(super) const AMO_ADD: u64 = 1;
pub(super) const AMO_XOR: u64 = 2;
pub(super) const AMO_AND: u64 = 3;
pub(super) const AMO_OR: u64 = 4;
pub(super) const AMO_MIN: u64 = 5;
pub(super) const AMO_MAX: u64 = 6;
pub(super) const AMO_MINU: u64 = 7;
pub(super) const AMO_MAXU: u64 = 8;

pub const CBO_INVAL: u64 = 0;
pub const CBO_CLEAN: u64 = 1;
pub const CBO_FLUSH: u64 = 2;
pub const CBO_ZERO: u64 = 3;

impl RiscvDisasContext {
    /// LR: load-reserved.
    pub(super) fn gen_lr(
        &self,
        ir: &mut Context,
        a: &ArgsAtomic,
        memop: MemOp,
    ) -> bool {
        ir.contains_atomic = true;
        let addr = self.gpr_or_zero(ir, a.rs1);
        if a.rl != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_STRL);
        }
        let val = if self.lr_helper != 0 {
            let pc = ir.new_const(Type::I64, self.base.pc_next);
            ir.gen_mov(Type::I64, self.pc, pc);
            let size = ir.new_const(Type::I64, memop.size_bytes() as u64);
            self.gen_helper_call_checked(
                ir,
                self.lr_helper,
                &[self.env, addr, size],
            )
        } else {
            let val = ir.new_temp(Type::I64);
            self.sync_pc(ir);
            ir.gen_qemu_ld(Type::I64, val, addr, memop.bits() as u32);
            ir.gen_mov(Type::I64, self.load_res, addr);
            ir.gen_mov(Type::I64, self.load_val, val);
            val
        };
        if a.aq != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_LDAQ);
        }
        self.gen_set_gpr(ir, a.rd, val);
        true
    }

    /// SC: store-conditional via helper.
    ///
    /// Uses a helper function to atomically check
    /// reservation and conditionally store. Returns
    /// 0 on success, 1 on failure.
    pub(super) fn gen_sc(
        &self,
        ir: &mut Context,
        a: &ArgsAtomic,
        memop: MemOp,
    ) -> bool {
        ir.contains_atomic = true;
        if a.rl != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_STRL);
        }
        let addr = self.gpr_or_zero(ir, a.rs1);
        let src2 = self.gpr_or_zero(ir, a.rs2);
        let pc = ir.new_const(Type::I64, self.base.pc_next);
        ir.gen_mov(Type::I64, self.pc, pc);
        let is_word = ir.new_const(Type::I64, memop.size_bytes() as u64);
        let args = [self.env, addr, src2, is_word];
        let r = if self.sc_helper != 0 {
            self.gen_helper_call_checked(ir, self.sc_helper, &args)
        } else {
            let r = ir.new_temp(Type::I64);
            ir.gen_call(
                r,
                machina_accel::jit_helper!(RiscvCpu, helper_sc, 3),
                &args,
            );
            r
        };
        if a.aq != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_LDAQ);
        }
        self.gen_set_gpr(ir, a.rd, r);
        true
    }

    /// AMO: atomic read-modify-write
    /// (single-thread: ld+op+st).
    pub(super) fn gen_amo(
        &self,
        ir: &mut Context,
        a: &ArgsAtomic,
        op: u64,
        memop: MemOp,
    ) -> bool {
        ir.contains_atomic = true;
        let addr = self.gpr_or_zero(ir, a.rs1);
        if a.rl != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_STRL);
        }
        if self.amo_helper != 0 {
            self.gen_amo_helper(ir, a, addr, op, memop);
            return true;
        }
        self.sync_pc(ir);
        let old = ir.new_temp(Type::I64);
        ir.gen_qemu_ld(Type::I64, old, addr, memop.bits() as u32);
        let src2 = self.gpr_or_zero(ir, a.rs2);
        let new = ir.new_temp(Type::I64);
        match op {
            AMO_ADD => ir.gen_add(Type::I64, new, old, src2),
            AMO_XOR => ir.gen_xor(Type::I64, new, old, src2),
            AMO_AND => ir.gen_and(Type::I64, new, old, src2),
            AMO_OR => ir.gen_or(Type::I64, new, old, src2),
            _ => unreachable!("unsupported AMO op"),
        };
        ir.gen_qemu_st(Type::I64, new, addr, memop.bits() as u32);
        if a.aq != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_LDAQ);
        }
        self.gen_set_gpr(ir, a.rd, old);
        true
    }

    /// AMO swap: store rs2, return old value.
    pub(super) fn gen_amo_swap(
        &self,
        ir: &mut Context,
        a: &ArgsAtomic,
        memop: MemOp,
    ) -> bool {
        ir.contains_atomic = true;
        let addr = self.gpr_or_zero(ir, a.rs1);
        if a.rl != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_STRL);
        }
        if self.amo_helper != 0 {
            self.gen_amo_helper(ir, a, addr, AMO_SWAP, memop);
            return true;
        }
        self.sync_pc(ir);
        let old = ir.new_temp(Type::I64);
        ir.gen_qemu_ld(Type::I64, old, addr, memop.bits() as u32);
        let src2 = self.gpr_or_zero(ir, a.rs2);
        ir.gen_qemu_st(Type::I64, src2, addr, memop.bits() as u32);
        if a.aq != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_LDAQ);
        }
        self.gen_set_gpr(ir, a.rd, old);
        true
    }

    /// AMO min/max: conditional select via movcond.
    pub(super) fn gen_amo_minmax(
        &self,
        ir: &mut Context,
        a: &ArgsAtomic,
        cond: Cond,
        memop: MemOp,
    ) -> bool {
        ir.contains_atomic = true;
        let addr = self.gpr_or_zero(ir, a.rs1);
        if a.rl != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_STRL);
        }
        if self.amo_helper != 0 {
            let op = match cond {
                Cond::Lt => AMO_MIN,
                Cond::Gt => AMO_MAX,
                Cond::Ltu => AMO_MINU,
                Cond::Gtu => AMO_MAXU,
                _ => unreachable!("unsupported AMO min/max condition"),
            };
            self.gen_amo_helper(ir, a, addr, op, memop);
            return true;
        }
        self.sync_pc(ir);
        let old = ir.new_temp(Type::I64);
        ir.gen_qemu_ld(Type::I64, old, addr, memop.bits() as u32);
        let src2 = self.gpr_or_zero(ir, a.rs2);

        // For sub-64-bit AMOs, narrow and sign/zero-extend
        // operands to match the width of the comparison.
        let size = memop.size_bytes();
        let is_signed = cond == Cond::Lt || cond == Cond::Gt;
        let norm_val =
            |ir: &mut Context, v: machina_accel::ir::TempIdx| match size {
                1 => {
                    let t = ir.new_temp(Type::I64);
                    if is_signed {
                        let c56 = ir.new_const(Type::I64, 56);
                        let sh = ir.new_temp(Type::I64);
                        ir.gen_shl(Type::I64, sh, v, c56);
                        ir.gen_sar(Type::I64, t, sh, c56);
                    } else {
                        let m = ir.new_const(Type::I64, 0xff);
                        ir.gen_and(Type::I64, t, v, m);
                    }
                    t
                }
                2 => {
                    let t = ir.new_temp(Type::I64);
                    if is_signed {
                        let c48 = ir.new_const(Type::I64, 48);
                        let sh = ir.new_temp(Type::I64);
                        ir.gen_shl(Type::I64, sh, v, c48);
                        ir.gen_sar(Type::I64, t, sh, c48);
                    } else {
                        let m = ir.new_const(Type::I64, 0xffff);
                        ir.gen_and(Type::I64, t, v, m);
                    }
                    t
                }
                4 => {
                    let t = ir.new_temp(Type::I64);
                    let t32 = ir.new_temp(Type::I32);
                    ir.gen_extrl_i64_i32(t32, v);
                    if is_signed {
                        ir.gen_ext_i32_i64(t, t32);
                    } else {
                        ir.gen_ext_u32_i64(t, t32);
                    }
                    t
                }
                _ => v,
            };

        let cmp_src2 = norm_val(ir, src2);
        let cmp_old = if size < 8 && !is_signed {
            norm_val(ir, old)
        } else {
            old
        };

        let new = ir.new_temp(Type::I64);
        ir.gen_movcond(Type::I64, new, cmp_old, cmp_src2, old, src2, cond);
        ir.gen_qemu_st(Type::I64, new, addr, memop.bits() as u32);
        if a.aq != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_LDAQ);
        }
        self.gen_set_gpr(ir, a.rd, old);
        true
    }

    /// Zacas: atomic compare-and-swap (b/h/w/d/q).
    pub(super) fn gen_amocas(
        &self,
        ir: &mut Context,
        a: &ArgsAtomic,
        size: u64,
    ) -> bool {
        // RV64 AMOCAS.Q requires even rd and even rs2.
        if size == 16 && ((a.rd & 1) != 0 || (a.rs2 & 1) != 0) {
            return false;
        }
        ir.contains_atomic = true;
        if a.rl != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_STRL);
        }
        let addr = self.gpr_or_zero(ir, a.rs1);
        let pc = ir.new_const(Type::I64, self.base.pc_next);
        ir.gen_mov(Type::I64, self.pc, pc);
        let rd_arg = ir.new_const(Type::I64, a.rd as u64);
        let rs2_arg = ir.new_const(Type::I64, a.rs2 as u64);
        let size_arg = ir.new_const(Type::I64, size);
        let args = [self.env, addr, rd_arg, rs2_arg, size_arg];

        let target_helper = if self.amocas_helper != 0 {
            self.amocas_helper
        } else {
            machina_accel::jit_helper!(RiscvCpu, helper_amocas, 4)
        };
        let status = ir.new_temp(Type::I64);
        ir.gen_call(status, target_helper, &args);
        let zero = ir.new_const(Type::I64, 0);
        let ok = ir.new_label();
        ir.gen_brcond(Type::I64, status, zero, Cond::Eq, ok);
        ir.gen_exit_tb(machina_accel::ir::tb::TB_EXIT_NOCHAIN);
        ir.gen_set_label(ok);

        if a.aq != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_LDAQ);
        }

        if a.rd != 0 {
            let lo = ir.new_temp(Type::I64);
            ir.gen_ld(Type::I64, lo, self.env, HELPER_RESULT_OFFSET);
            self.gen_set_gpr(ir, a.rd, lo);
            if size == 16 {
                let hi = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, hi, self.env, HELPER_RESULT_HI_OFFSET);
                self.gen_set_gpr(ir, a.rd + 1, hi);
            }
        }
        true
    }

    /// Zicbom / Zicboz cache-block operation.
    pub(super) fn gen_cbo(
        &self,
        ir: &mut Context,
        a: &ArgsR1,
        kind: u64,
    ) -> bool {
        let addr = self.gpr_or_zero(ir, a.rs1);
        if self.cbo_helper != 0 {
            let pc = ir.new_const(Type::I64, self.base.pc_next);
            ir.gen_mov(Type::I64, self.pc, pc);
            let kind_arg = ir.new_const(Type::I64, kind);
            let _ = self.gen_helper_call_checked(
                ir,
                self.cbo_helper,
                &[self.env, addr, kind_arg],
            );
        } else if kind == CBO_ZERO {
            let pc = ir.new_const(Type::I64, self.base.pc_next);
            ir.gen_mov(Type::I64, self.pc, pc);
            let status = ir.new_temp(Type::I64);
            ir.gen_call(
                status,
                machina_accel::jit_helper!(RiscvCpu, helper_cbo_zero, 1),
                &[self.env, addr],
            );
            let zero = ir.new_const(Type::I64, 0);
            let ok = ir.new_label();
            ir.gen_brcond(Type::I64, status, zero, Cond::Eq, ok);
            ir.gen_exit_tb(machina_accel::ir::tb::TB_EXIT_NOCHAIN);
            ir.gen_set_label(ok);
        }
        true
    }

    fn gen_amo_helper(
        &self,
        ir: &mut Context,
        a: &ArgsAtomic,
        addr: machina_accel::ir::TempIdx,
        op: u64,
        memop: MemOp,
    ) {
        let pc = ir.new_const(Type::I64, self.base.pc_next);
        ir.gen_mov(Type::I64, self.pc, pc);
        let src2 = self.gpr_or_zero(ir, a.rs2);
        let size = ir.new_const(Type::I64, memop.size_bytes() as u64);
        let op = ir.new_const(Type::I64, op);
        let old = self.gen_helper_call_checked(
            ir,
            self.amo_helper,
            &[self.env, addr, src2, size, op],
        );
        if a.aq != 0 {
            ir.gen_mb(TCG_MO_ALL | TCG_BAR_LDAQ);
        }
        self.gen_set_gpr(ir, a.rd, old);
    }
}
