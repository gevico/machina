//! AArch64 host code generator.
//!
//! This module currently provides the register sets, the frame
//! and env-register setup, and the `HostCodeGen` trait skeleton.
//! Opcode translation (`tcg_out_op`) and the prologue/epilogue
//! and goto_tb sequences from `.plan/PLAN.md` land in later
//! tasks; the methods they own panic with a clear message so the
//! type still compiles and the pieces delivered here can be
//! tested on their own.

use crate::aarch64::constraints::{
    self, ALLOCATABLE_REGS, CALLER_SAVED, CALL_ARG_REGS_NUM, RESERVED_REGS,
    SCRATCH_REG,
};
use crate::aarch64::emitter::{self, BarrierDomain, BranchKind};
use crate::aarch64::regs;
use crate::code_buffer::CodeBuffer;
use crate::constraint::OpConstraint;
use crate::ir::{Context, LabelUse, Op, Opcode, RegSet, Type};
use crate::HostCodeGen;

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

fn branch_kind_from_label_kind(kind: u8) -> BranchKind {
    match kind {
        LABEL_KIND_IMM26 => BranchKind::Imm26,
        LABEL_KIND_IMM19 => BranchKind::Imm19,
        LABEL_KIND_IMM14 => BranchKind::Imm14,
        _ => panic!("invalid AArch64 LabelUse kind: {kind}"),
    }
}

/// AArch64 backend code generator.
pub struct Aarch64CodeGen {
    pub prologue_offset: usize,
    pub epilogue_return_zero_offset: usize,
    pub tb_ret_offset: usize,
    pub code_gen_start: usize,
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
            guest_base_offset: 0,
            neg_align_off: 0,
        }
    }
}

impl Default for Aarch64CodeGen {
    fn default() -> Self {
        Self::new()
    }
}

impl HostCodeGen for Aarch64CodeGen {
    fn emit_prologue(&mut self, _buf: &mut CodeBuffer) {
        unimplemented!("aarch64 emit_prologue: not implemented yet")
    }

    fn emit_epilogue(&mut self, _buf: &mut CodeBuffer) {
        unimplemented!("aarch64 emit_epilogue: not implemented yet")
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

    fn tcg_out_movi(
        &self,
        _buf: &mut CodeBuffer,
        _ty: Type,
        _dst: u8,
        _val: u64,
    ) {
        unimplemented!("aarch64 tcg_out_movi: not implemented yet")
    }

    fn tcg_out_ld(
        &self,
        _buf: &mut CodeBuffer,
        _ty: Type,
        _dst: u8,
        _base: u8,
        _offset: i64,
    ) {
        unimplemented!("aarch64 tcg_out_ld: not implemented yet")
    }

    fn tcg_out_st(
        &self,
        _buf: &mut CodeBuffer,
        _ty: Type,
        _src: u8,
        _base: u8,
        _offset: i64,
    ) {
        unimplemented!("aarch64 tcg_out_st: not implemented yet")
    }

    fn tcg_out_op(
        &self,
        _buf: &mut CodeBuffer,
        _ctx: &Context,
        op: &Op,
        _oregs: &[u8],
        _iregs: &[u8],
        _cargs: &[u32],
    ) -> Option<LabelUse> {
        unimplemented!("aarch64 tcg_out_op: {:?} not implemented yet", op.opc)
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
