pub mod aarch64;
pub mod code_buffer;
pub mod constraint;
pub mod cpu;
pub mod exec;
pub mod helper;
pub mod ir;
pub mod jit;
pub mod liveness;
pub mod optimize;
pub mod plat;
pub mod regalloc;
pub mod softmmu;
pub mod timer;
pub mod translate;
pub mod x86_64;

pub use aarch64::Aarch64CodeGen;
pub use code_buffer::CodeBuffer;
pub use constraint::{ArgConstraint, OpConstraint};
pub use cpu::{ArchExitAction, GuestCpu};
pub use jit::{jit_abi, TbEntryFn};
pub use x86_64::X86_64CodeGen;

/// Host backend type for the current target architecture.
#[cfg(target_arch = "x86_64")]
pub type HostBackend = X86_64CodeGen;

/// Construct the host backend for the current target.
#[cfg(target_arch = "x86_64")]
pub fn new_host_backend() -> HostBackend {
    X86_64CodeGen::new()
}

/// Host backend type for the current target architecture.
#[cfg(target_arch = "aarch64")]
pub type HostBackend = Aarch64CodeGen;

/// Construct the host backend for the current target.
#[cfg(target_arch = "aarch64")]
pub fn new_host_backend() -> HostBackend {
    Aarch64CodeGen::new()
}

/// Trait for host architecture code generators.
///
/// Each target architecture (x86-64, AArch64, RISC-V, etc.)
/// implements this trait to generate host machine code from
/// TCG IR.
///
/// Reference: `~/qemu/tcg/<arch>/tcg-target.c.inc`.
pub trait HostCodeGen {
    /// Emit the prologue: save callee-saved registers, set up
    /// env pointer, allocate stack frame, jump to TB code.
    ///
    /// Opens its own [`CodeBuffer::write_scope`], so callers need
    /// none.
    fn emit_prologue(&mut self, buf: &mut CodeBuffer);

    /// Emit the epilogue: restore callee-saved registers,
    /// deallocate stack frame, return to caller.
    ///
    /// Opens its own [`CodeBuffer::write_scope`], so callers need
    /// none.
    fn emit_epilogue(&mut self, buf: &mut CodeBuffer);

    /// Patch a direct jump at `jump_offset` to point to
    /// `target_offset`. Used for TB chaining.
    ///
    /// Takes `&self` and `&CodeBuffer` so chaining can happen
    /// concurrently from multiple vCPU threads.
    fn patch_jump(
        &self,
        buf: &CodeBuffer,
        jump_offset: usize,
        target_offset: usize,
    );

    /// Largest code buffer, in bytes, this backend can address.
    ///
    /// `ExecEnv` clamps its code buffer to this value.  A backend
    /// whose direct branch has a limited reach (AArch64 `B imm26`
    /// reaches +/-128 MiB) returns that reach here so that any
    /// branch inside the buffer is always encodable.  The default
    /// is no limit.
    fn max_code_buffer_size(&self) -> usize {
        usize::MAX
    }

    /// Return the offset of the TB return path.
    fn epilogue_offset(&self) -> usize;

    /// Initialize a translation context with backend-specific
    /// settings (reserved registers, stack frame layout, etc.).
    fn init_context(&self, ctx: &mut ir::Context);

    /// Return the register constraint for an opcode.
    fn op_constraint(&self, opc: ir::Opcode) -> &'static OpConstraint;

    /// Whether the backend can encode input argument `iarg_idx` of `opc`
    /// directly as an immediate constant without loading it into a register.
    fn can_use_const_arg(
        &self,
        _opc: ir::Opcode,
        _ty: ir::Type,
        _iarg_idx: usize,
        _val: u64,
    ) -> bool {
        false
    }

    /// Whether the backend supports lazy slow-path syncing of dirty globals
    /// for `QemuLd`/`QemuSt` (only emitting stores on the TLB-miss/MMIO path).
    fn supports_lazy_sync(&self) -> bool {
        false
    }

    /// Provide the list of currently-dirty `(ty, host_reg, env_offset)`
    /// globals to flush on the slow path of the immediately following
    /// `QemuLd`/`QemuSt`. Returns `true` if handled lazily.
    fn set_lazy_sync_globals(&self, _globals: &[(ir::Type, u8, i64)]) -> bool {
        false
    }

    /// Whether the backend supports pinned in-TB self-loops.
    fn supports_self_loop(&self) -> bool {
        false
    }

    /// Align the code buffer before a hot loop header.
    fn emit_align_loop(&self, _buf: &mut CodeBuffer) {}

    /// Emit the back-edge of a pinned in-TB self-loop: check `neg_align`
    /// (when configured) and branch back to `loop_top` if no exit is
    /// requested, falling through otherwise.
    fn emit_self_loop_back_edge(
        &self,
        _buf: &mut CodeBuffer,
        _loop_top: usize,
    ) -> bool {
        false
    }

    /// Whether the backend tracks retired instructions/cycles for extra
    /// iterations of pinned self-loops.
    fn has_instret_accounting(&self) -> bool {
        false
    }

    /// Register the active pinned self-loop iteration counter register and
    /// per-iteration guest `(icount, bytes)` counts so slow-path fault exits
    /// also flush accumulated iterations.
    fn set_loop_iter_state(&self, _state: Option<(u8, u32, u32)>) {}

    /// Emit a single-instruction increment of `iter_reg` on a taken self-loop
    /// back-edge.
    fn emit_loop_iter_inc(&self, _buf: &mut CodeBuffer, _iter_reg: u8) {}

    /// Flush `iter_reg * (icount, tb_size)` into guest `jit_extra_insns` and
    /// `jit_extra_bytes` when exiting a pinned self-loop.
    fn emit_loop_iter_flush(
        &self,
        _buf: &mut CodeBuffer,
        _iter_reg: u8,
        _icount: u32,
        _tb_size: u32,
    ) {
    }

    /// Clear any deferred out-of-line slow-path jobs before translating a TB.
    fn clear_slow_paths(&self) {}

    /// Emit all deferred out-of-line slow paths (e.g. SoftMMU miss/MMIO
    /// handlers) into the cold tail of the current TB.
    fn emit_slow_paths(
        &self,
        _buf: &mut CodeBuffer,
    ) -> Result<(), code_buffer::BufferFull> {
        Ok(())
    }

    /// Whether the backend supports register-cached SoftMMU TLB pairs inside
    /// pinned self-loops.
    fn supports_loop_tlb_cache(&self) -> bool {
        false
    }

    /// Install dedicated `(vpn_reg, addend_reg)` pairs for reads and/or writes
    /// inside a pinned self-loop.
    fn set_loop_tlb_cache(
        &self,
        _read: Option<(u8, u8)>,
        _write: Option<(u8, u8)>,
    ) {
    }

    /// Clear loop-scoped TLB cache register assignments.
    fn clear_loop_tlb_cache(&self) {}

    /// Notify backend of a basic-block boundary (label, branch, or call) so
    /// intra-BB peephole state (e.g. shift tracking) is reset.
    fn on_bb_boundary(&self) {}

    /// Clear host FP sticky exception flags before executing native FP ops
    /// inside a TB.
    fn emit_fp_begin(&self, _buf: &mut CodeBuffer) {}

    /// Accrue host FP sticky exception flags into guest `fflags` before
    /// exiting a TB or calling a helper.
    fn emit_fp_sync(&self, _buf: &mut CodeBuffer) {}

    // -- Register allocator primitives --

    /// Emit host mov between two registers.
    fn tcg_out_mov(&self, buf: &mut CodeBuffer, ty: ir::Type, dst: u8, src: u8);

    /// Emit host load-immediate into a register.
    fn tcg_out_movi(
        &self,
        buf: &mut CodeBuffer,
        ty: ir::Type,
        dst: u8,
        val: u64,
    );

    /// Emit host load from memory [base + offset] into
    /// register.
    fn tcg_out_ld(
        &self,
        buf: &mut CodeBuffer,
        ty: ir::Type,
        dst: u8,
        base: u8,
        offset: i64,
    );

    /// Emit host store from register to memory
    /// [base + offset].
    fn tcg_out_st(
        &self,
        buf: &mut CodeBuffer,
        ty: ir::Type,
        src: u8,
        base: u8,
        offset: i64,
    );

    /// Emit host code for a single IR op. Called by the
    /// register allocator after inputs are loaded and outputs
    /// allocated. `oregs`/`iregs` are allocated host register
    /// numbers. `cargs` are raw constant values from the op's
    /// carg slots.
    ///
    /// Returns `Some` when the emitted code contains a branch
    /// to an unresolved label; the caller registers the returned
    /// [`LabelUse`](ir::LabelUse) with that label so the backend
    /// can patch it when the label is placed.
    fn tcg_out_op(
        &self,
        buf: &mut CodeBuffer,
        ctx: &ir::Context,
        op: &ir::Op,
        oregs: &[u8],
        iregs: &[u8],
        cargs: &[u32],
    ) -> Option<ir::LabelUse>;

    /// Set of host registers available for register allocation.
    fn allocatable_regs(&self) -> ir::RegSet;

    /// Caller-saved host registers, clobbered by any call made
    /// from generated code. Raw register numbers.
    fn caller_saved_regs(&self) -> &'static [u8];

    /// Host registers used to pass helper-call arguments, in
    /// order. Raw register numbers.
    fn call_arg_regs(&self) -> &'static [u8];

    /// Scratch register for breaking register-move cycles when
    /// shuffling `regalloc_call` arguments.
    fn scratch_reg(&self) -> u8;

    /// Emit a direct branch to `target`.
    fn emit_br(&self, buf: &mut CodeBuffer, target: usize);

    /// Emit a direct branch whose target is not known yet.
    /// Returns the [`LabelUse`](ir::LabelUse) describing the
    /// branch's immediate field for later patching.
    fn emit_br_fwd(&self, buf: &mut CodeBuffer) -> ir::LabelUse;

    /// Patch a branch returned by [`emit_br_fwd`](Self::emit_br_fwd)
    /// (or by [`tcg_out_op`](Self::tcg_out_op)) to jump to
    /// `target`.
    fn patch_label_use(
        &self,
        buf: &mut CodeBuffer,
        u: ir::LabelUse,
        target: usize,
    );

    /// Emit a memory barrier of type `bar` (see QEMU's
    /// `TCG_BAR_*` values).
    fn emit_mb(&self, buf: &mut CodeBuffer, bar: u32);

    /// Byte offset of the guest RAM base (`guest_base`) field within the CPU
    /// struct. Both host backends load 8 bytes at `[env + guest_base_offset]`
    /// in the prologue.
    fn guest_base_offset(&self) -> i32 {
        0
    }

    /// Byte offset of the inline exit-request flag (neg_align)
    /// within the CPU struct, or 0 if not configured.
    fn neg_align_offset(&self) -> i32;

    /// Byte offset of the heap-pinned exit-flag pointer (`*const AtomicI32`)
    /// within the CPU struct, or 0 if not configured.
    fn exit_flag_ptr_offset(&self) -> i32 {
        0
    }

    /// Optional SoftMMU configuration attached to this backend.
    fn soft_mmu_config(&self) -> Option<&softmmu::SoftMmuConfig> {
        None
    }

    /// Return goto_tb (jmp_offset, reset_offset) pairs
    /// recorded by explicit TB slot during the last codegen pass.
    fn goto_tb_offsets(&self) -> [Option<(usize, usize)>; 2];

    /// Clear recorded goto_tb offsets before a new codegen
    /// pass.
    fn clear_goto_tb_offsets(&self);
}
