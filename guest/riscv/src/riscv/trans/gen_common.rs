//! Common IR generation utilities shared across extensions.

use super::super::cpu::{
    HELPER_RESULT_OFFSET, MSTATUS_OFFSET, USTATUS_FS_DIRTY, USTATUS_FS_MASK,
};
use super::super::insn_decode::*;
use super::super::RiscvDisasContext;
use crate::DisasJumpType;
use machina_accel::ir::context::Context;
use machina_accel::ir::types::{MemOp, Type};
use machina_accel::ir::TempIdx;

/// Binary IR operation: `fn(ir, ty, dst, lhs, rhs) -> dst`.
pub(super) type BinOp =
    fn(&mut Context, Type, TempIdx, TempIdx, TempIdx) -> TempIdx;

// Memory barrier constants (QEMU TCG_MO_* / TCG_BAR_*).
pub(super) const TCG_MO_LD_LD: u32 = 0x01;
pub(super) const TCG_MO_ST_LD: u32 = 0x02;
pub(super) const TCG_MO_LD_ST: u32 = 0x04;
pub(super) const TCG_MO_ST_ST: u32 = 0x08;
pub(super) const TCG_MO_ALL: u32 = 0x0F;
pub(super) const TCG_BAR_LDAQ: u32 = 0x10;
pub(super) const TCG_BAR_STRL: u32 = 0x20;
pub(super) const TCG_BAR_SC: u32 = 0x30;

impl RiscvDisasContext {
    // -- GPR access ----------------------------------------

    /// Read GPR `idx`; x0 yields a constant zero.
    pub(super) fn gpr_or_zero(&self, ir: &mut Context, idx: i64) -> TempIdx {
        if idx == 0 {
            ir.new_const(Type::I64, 0)
        } else {
            self.gpr[idx as usize]
        }
    }

    /// Compute `base + imm`, eliding the add when imm == 0.
    pub(super) fn addr_with_imm(
        &self,
        ir: &mut Context,
        base: TempIdx,
        imm: i64,
    ) -> TempIdx {
        if imm != 0 {
            let c = ir.new_const(Type::I64, imm as u64);
            let t = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, t, base, c)
        } else {
            base
        }
    }

    /// Write `val` into GPR `rd`; writes to x0 discarded.
    pub(super) fn gen_set_gpr(&self, ir: &mut Context, rd: i64, val: TempIdx) {
        if rd != 0 {
            ir.gen_mov(Type::I64, self.gpr[rd as usize], val);
        }
    }

    /// Sign-extend low 32 bits into a 64-bit GPR.
    pub(super) fn gen_set_gpr_sx32(
        &self,
        ir: &mut Context,
        rd: i64,
        val: TempIdx,
    ) {
        if rd != 0 {
            ir.gen_ext_i32_i64(self.gpr[rd as usize], val);
        }
    }

    // -- FPR access ----------------------------------------

    pub(super) fn fpr_load(&self, _ir: &mut Context, idx: i64) -> TempIdx {
        self.fpr[idx as usize]
    }

    pub(super) fn fpr_store(&self, ir: &mut Context, idx: i64, val: TempIdx) {
        ir.gen_mov(Type::I64, self.fpr[idx as usize], val);
    }

    /// True if this instruction uses RNE rounding (`rm == 0` or dynamic
    /// `rm == 7` with known `tb_frm == Some(0)`) and the backend enables
    /// native IEEE-754 scalar FP lowering.
    pub(super) fn can_use_native_fp_rm(&self, rm: i64) -> bool {
        if !self.use_native_fp {
            return false;
        }
        rm == 0 || (rm == 7 && self.tb_frm == Some(0))
    }

    /// Return `Some(is_rtz)` when `rm` resolves statically to RNE (`false`)
    /// or RTZ (`true`) and native scalar FP lowering is enabled.
    pub(super) fn native_fp_rm_rne_or_rtz(&self, rm: i64) -> Option<bool> {
        if !self.use_native_fp {
            return None;
        }
        let eff = if rm == 7 { i64::from(self.tb_frm?) } else { rm };
        match eff {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    /// Pure-IR IEEE-754 sign-injection for f64 (`mode`: 0=j, 1=jn, 2=jx).
    pub(super) fn gen_fsgnj_f64(
        &self,
        ir: &mut Context,
        rs1: TempIdx,
        rs2: TempIdx,
        mode: u8,
    ) -> TempIdx {
        let sign_bit = ir.new_const(Type::I64, 1u64 << 63);
        let mag_mask = ir.new_const(Type::I64, !(1u64 << 63));
        let dst = ir.new_temp(Type::I64);
        match mode {
            0 => {
                let mag = ir.new_temp(Type::I64);
                let sgn = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, mag, rs1, mag_mask);
                ir.gen_and(Type::I64, sgn, rs2, sign_bit);
                ir.gen_or(Type::I64, dst, mag, sgn);
            }
            1 => {
                let mag = ir.new_temp(Type::I64);
                let sgn = ir.new_temp(Type::I64);
                let inv = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, mag, rs1, mag_mask);
                ir.gen_xor(Type::I64, inv, rs2, sign_bit);
                ir.gen_and(Type::I64, sgn, inv, sign_bit);
                ir.gen_or(Type::I64, dst, mag, sgn);
            }
            _ => {
                let sgn = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, sgn, rs2, sign_bit);
                ir.gen_xor(Type::I64, dst, rs1, sgn);
            }
        }
        dst
    }

    /// Pure-IR IEEE-754 sign-injection for NaN-boxed f32 (`mode`: 0=j, 1=jn, 2=jx).
    pub(super) fn gen_fsgnj_f32(
        &self,
        ir: &mut Context,
        rs1: TempIdx,
        rs2: TempIdx,
        mode: u8,
    ) -> TempIdx {
        let unbox = |ir: &mut Context, v: TempIdx| -> TempIdx {
            let hi = ir.new_temp(Type::I64);
            let s32 = ir.new_const(Type::I64, 32);
            ir.gen_shr(Type::I64, hi, v, s32);
            let all_ones = ir.new_const(Type::I64, 0xffff_ffff);
            let qnan = ir.new_const(Type::I64, 0x7fc0_0000);
            let out = ir.new_temp(Type::I64);
            ir.gen_movcond(
                Type::I64,
                out,
                hi,
                all_ones,
                v,
                qnan,
                machina_accel::ir::Cond::Eq,
            );
            out
        };
        let a = unbox(ir, rs1);
        let b = unbox(ir, rs2);
        let sign_bit = ir.new_const(Type::I64, 1u64 << 31);
        let mag_mask = ir.new_const(Type::I64, 0x7fff_ffffu64);
        let box_mask = ir.new_const(Type::I64, 0xffff_ffff_0000_0000u64);
        let raw = ir.new_temp(Type::I64);
        match mode {
            0 => {
                let mag = ir.new_temp(Type::I64);
                let sgn = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, mag, a, mag_mask);
                ir.gen_and(Type::I64, sgn, b, sign_bit);
                ir.gen_or(Type::I64, raw, mag, sgn);
            }
            1 => {
                let mag = ir.new_temp(Type::I64);
                let inv = ir.new_temp(Type::I64);
                let sgn = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, mag, a, mag_mask);
                ir.gen_xor(Type::I64, inv, b, sign_bit);
                ir.gen_and(Type::I64, sgn, inv, sign_bit);
                ir.gen_or(Type::I64, raw, mag, sgn);
            }
            _ => {
                let sgn = ir.new_temp(Type::I64);
                let lo_mask = ir.new_const(Type::I64, 0xffff_ffffu64);
                let lo = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, lo, a, lo_mask);
                ir.gen_and(Type::I64, sgn, b, sign_bit);
                ir.gen_xor(Type::I64, raw, lo, sgn);
            }
        }
        let dst = ir.new_temp(Type::I64);
        ir.gen_or(Type::I64, dst, raw, box_mask);
        dst
    }

    // -- FP state helpers -----------------------------------

    pub(super) fn gen_fp_check(&mut self, ir: &mut Context) -> bool {
        if let Some(fs) = self.tb_fs {
            if fs == 0 {
                let pc = ir.new_const(Type::I64, self.base.pc_next);
                ir.gen_mov(Type::I64, self.pc, pc);
                ir.gen_exit_tb(machina_accel::ir::tb::EXCP_UNDEF);
                self.base.is_jmp = DisasJumpType::NoReturn;
                return false;
            }
            return true;
        }
        let status = ir.new_temp(Type::I64);
        ir.gen_ld(Type::I64, status, self.env, MSTATUS_OFFSET);
        let mask = ir.new_const(Type::I64, USTATUS_FS_MASK);
        let fs = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, fs, status, mask);
        let zero = ir.new_const(Type::I64, 0);
        let ok = ir.new_label();
        ir.gen_brcond(
            Type::I64,
            fs,
            zero,
            machina_accel::ir::types::Cond::Ne,
            ok,
        );
        let pc = ir.new_const(Type::I64, self.base.pc_next);
        ir.gen_mov(Type::I64, self.pc, pc);
        ir.gen_exit_tb(machina_accel::ir::tb::EXCP_UNDEF);
        ir.gen_set_label(ok);
        true
    }

    pub(super) fn gen_set_fs_dirty(&mut self, ir: &mut Context) {
        if self.tb_fs == Some(3) {
            return;
        }
        let status = ir.new_temp(Type::I64);
        ir.gen_ld(Type::I64, status, self.env, MSTATUS_OFFSET);
        let clear = ir.new_const(Type::I64, !USTATUS_FS_MASK);
        let cleared = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, cleared, status, clear);
        let dirty = ir.new_const(Type::I64, USTATUS_FS_DIRTY);
        let new_status = ir.new_temp(Type::I64);
        ir.gen_or(Type::I64, new_status, cleared, dirty);
        ir.gen_st(Type::I64, new_status, self.env, MSTATUS_OFFSET);
        if self.tb_fs.is_some() {
            self.tb_fs = Some(3);
        }
    }

    pub(super) fn gen_helper_call(
        &self,
        ir: &mut Context,
        helper: usize,
        args: &[TempIdx],
    ) -> TempIdx {
        let dst = ir.new_temp(Type::I64);
        ir.gen_call(dst, helper as u64, args);
        dst
    }

    /// Call a helper that returns a status and leaves its value
    /// in `helper_result`. A non-zero status means the helper
    /// already delivered an exception and redirected the guest
    /// PC, so the TB exits and the exec loop looks the next TB
    /// up. Otherwise the value is loaded into the returned temp.
    /// The value goes through memory because temps do not live
    /// across the branch.
    pub(super) fn gen_helper_call_checked(
        &self,
        ir: &mut Context,
        helper: u64,
        args: &[TempIdx],
    ) -> TempIdx {
        let status = ir.new_temp(Type::I64);
        ir.gen_call(status, helper, args);
        let zero = ir.new_const(Type::I64, 0);
        let ok = ir.new_label();
        ir.gen_brcond(
            Type::I64,
            status,
            zero,
            machina_accel::ir::types::Cond::Eq,
            ok,
        );
        ir.gen_exit_tb(machina_accel::ir::tb::TB_EXIT_NOCHAIN);
        ir.gen_set_label(ok);
        let val = ir.new_temp(Type::I64);
        ir.gen_ld(Type::I64, val, self.env, HELPER_RESULT_OFFSET);
        val
    }

    /// Write the current instruction's PC to the env
    /// `pc` global so that a helper-triggered fault
    /// has the correct mepc/sepc.
    pub(super) fn sync_pc(&self, _ir: &mut Context) {}

    pub(super) fn gen_fp_load(
        &mut self,
        ir: &mut Context,
        a: &ArgsI,
        memop: MemOp,
        is_single: bool,
    ) -> bool {
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let base = self.gpr_or_zero(ir, a.rs1);
        let addr = self.addr_with_imm(ir, base, a.imm);
        self.sync_pc(ir);
        let val = ir.new_temp(Type::I64);
        ir.gen_qemu_ld(Type::I64, val, addr, memop.bits() as u32);
        if is_single {
            let mask = ir.new_const(Type::I64, 0xffff_ffff_0000_0000u64);
            let boxed = ir.new_temp(Type::I64);
            ir.gen_or(Type::I64, boxed, val, mask);
            self.fpr_store(ir, a.rd, boxed);
        } else {
            self.fpr_store(ir, a.rd, val);
        }
        true
    }

    /// Half-precision FP load with f16 NaN boxing.
    pub(super) fn gen_fp_load_h(
        &mut self,
        ir: &mut Context,
        a: &ArgsI,
    ) -> bool {
        if !self.gen_fp_check(ir) {
            return true;
        }
        self.gen_set_fs_dirty(ir);
        let base = self.gpr_or_zero(ir, a.rs1);
        let addr = if a.imm != 0 {
            let imm = ir.new_const(Type::I64, a.imm as u64);
            let t = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, t, base, imm)
        } else {
            base
        };
        self.sync_pc(ir);
        let val = ir.new_temp(Type::I64);
        ir.gen_qemu_ld(Type::I64, val, addr, MemOp::uw().bits() as u32);
        // NaN box: bits[63:16] = all 1s
        let mask = ir.new_const(Type::I64, 0xffff_ffff_ffff_0000u64);
        let boxed = ir.new_temp(Type::I64);
        ir.gen_or(Type::I64, boxed, val, mask);
        self.fpr_store(ir, a.rd, boxed);
        true
    }

    /// Half-precision FP store (low 16 bits of FPR).
    pub(super) fn gen_fp_store_h(
        &mut self,
        ir: &mut Context,
        a: &ArgsS,
    ) -> bool {
        if !self.gen_fp_check(ir) {
            return true;
        }
        let base = self.gpr_or_zero(ir, a.rs1);
        let addr = if a.imm != 0 {
            let imm = ir.new_const(Type::I64, a.imm as u64);
            let t = ir.new_temp(Type::I64);
            ir.gen_add(Type::I64, t, base, imm)
        } else {
            base
        };
        let val = self.fpr_load(ir, a.rs2);
        let mask = ir.new_const(Type::I64, 0xffff);
        let lo16 = ir.new_temp(Type::I64);
        ir.gen_and(Type::I64, lo16, val, mask);
        self.sync_pc(ir);
        ir.gen_qemu_st(Type::I64, lo16, addr, MemOp::uw().bits() as u32);
        true
    }

    pub(super) fn gen_fp_store(
        &mut self,
        ir: &mut Context,
        a: &ArgsS,
        memop: MemOp,
        is_single: bool,
    ) -> bool {
        if !self.gen_fp_check(ir) {
            return true;
        }
        let base = self.gpr_or_zero(ir, a.rs1);
        let addr = self.addr_with_imm(ir, base, a.imm);
        let val = self.fpr_load(ir, a.rs2);
        let store_val = if is_single {
            let lo32 = ir.new_temp(Type::I32);
            ir.gen_extrl_i64_i32(lo32, val);
            let lo64 = ir.new_temp(Type::I64);
            ir.gen_ext_i32_i64(lo64, lo32);
            lo64
        } else {
            val
        };
        self.sync_pc(ir);
        ir.gen_qemu_st(Type::I64, store_val, addr, memop.bits() as u32);
        true
    }
}
