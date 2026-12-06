//! `HostCodeGen::max_code_buffer_size` clamps the `ExecEnv` buffer.

use machina_accel::ir;
use machina_accel::{
    new_host_backend, CodeBuffer, HostCodeGen, OpConstraint, X86_64CodeGen,
};

use machina_accel::exec::ExecEnv;

/// Page-aligned limit, small enough to be below every size below.
const LIMIT: usize = 1024 * 1024;

/// The x86-64 backend with a code buffer limit, like the one the
/// AArch64 backend imposes.  Every other method is the real x86-64
/// implementation.
struct LimitedBackend(X86_64CodeGen);

impl HostCodeGen for LimitedBackend {
    fn max_code_buffer_size(&self) -> usize {
        LIMIT
    }
    fn emit_prologue(&mut self, buf: &mut CodeBuffer) {
        self.0.emit_prologue(buf)
    }
    fn emit_epilogue(&mut self, buf: &mut CodeBuffer) {
        self.0.emit_epilogue(buf)
    }
    fn patch_jump(&self, buf: &CodeBuffer, jump: usize, target: usize) {
        self.0.patch_jump(buf, jump, target)
    }
    fn epilogue_offset(&self) -> usize {
        self.0.epilogue_offset()
    }
    fn init_context(&self, ctx: &mut ir::Context) {
        self.0.init_context(ctx)
    }
    fn op_constraint(&self, opc: ir::Opcode) -> &'static OpConstraint {
        self.0.op_constraint(opc)
    }
    fn tcg_out_mov(&self, buf: &mut CodeBuffer, ty: ir::Type, d: u8, s: u8) {
        self.0.tcg_out_mov(buf, ty, d, s)
    }
    fn tcg_out_movi(&self, buf: &mut CodeBuffer, ty: ir::Type, d: u8, v: u64) {
        self.0.tcg_out_movi(buf, ty, d, v)
    }
    fn tcg_out_ld(
        &self,
        buf: &mut CodeBuffer,
        ty: ir::Type,
        dst: u8,
        base: u8,
        offset: i64,
    ) {
        self.0.tcg_out_ld(buf, ty, dst, base, offset)
    }
    fn tcg_out_st(
        &self,
        buf: &mut CodeBuffer,
        ty: ir::Type,
        src: u8,
        base: u8,
        offset: i64,
    ) {
        self.0.tcg_out_st(buf, ty, src, base, offset)
    }
    fn tcg_out_op(
        &self,
        buf: &mut CodeBuffer,
        ctx: &ir::Context,
        op: &ir::Op,
        oregs: &[u8],
        iregs: &[u8],
        cargs: &[u32],
    ) -> Option<ir::LabelUse> {
        self.0.tcg_out_op(buf, ctx, op, oregs, iregs, cargs)
    }
    fn allocatable_regs(&self) -> ir::RegSet {
        self.0.allocatable_regs()
    }
    fn caller_saved_regs(&self) -> &'static [u8] {
        self.0.caller_saved_regs()
    }
    fn call_arg_regs(&self) -> &'static [u8] {
        self.0.call_arg_regs()
    }
    fn scratch_reg(&self) -> u8 {
        self.0.scratch_reg()
    }
    fn emit_br(&self, buf: &mut CodeBuffer, target: usize) {
        self.0.emit_br(buf, target)
    }
    fn emit_br_fwd(&self, buf: &mut CodeBuffer) -> ir::LabelUse {
        self.0.emit_br_fwd(buf)
    }
    fn patch_label_use(
        &self,
        buf: &mut CodeBuffer,
        u: ir::LabelUse,
        target: usize,
    ) {
        self.0.patch_label_use(buf, u, target)
    }
    fn emit_mb(&self, buf: &mut CodeBuffer, bar: u32) {
        self.0.emit_mb(buf, bar)
    }
    fn neg_align_offset(&self) -> i32 {
        self.0.neg_align_offset()
    }
    fn goto_tb_offsets(&self) -> [Option<(usize, usize)>; 2] {
        self.0.goto_tb_offsets()
    }
    fn clear_goto_tb_offsets(&self) {
        self.0.clear_goto_tb_offsets()
    }
}

/// A request above the backend limit gets the limit.
#[test]
fn test_code_buffer_clamped_to_backend_limit() {
    let env = ExecEnv::with_code_buffer_size(
        LimitedBackend(X86_64CodeGen::new()),
        4 * LIMIT,
    );
    assert_eq!(env.shared.code_buf().capacity(), LIMIT);
}

/// A request below the backend limit is honoured.
#[test]
fn test_code_buffer_below_backend_limit_unchanged() {
    let env = ExecEnv::with_code_buffer_size(
        LimitedBackend(X86_64CodeGen::new()),
        LIMIT / 2,
    );
    assert_eq!(env.shared.code_buf().capacity(), LIMIT / 2);
}

/// The x86-64 backend has no limit, so the request is unchanged.
#[test]
fn test_code_buffer_unlimited_on_default_backend() {
    let env = ExecEnv::with_code_buffer_size(new_host_backend(), 4 * LIMIT);
    assert_eq!(env.shared.code_buf().capacity(), 4 * LIMIT);
}
