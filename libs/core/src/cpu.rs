//! Architecture-agnostic guest CPU trait.
//!
//! Every guest architecture (RISC-V, ARM, x86, ...) implements
//! this trait to expose its CPU state to the execution engine.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchExitAction {
    Continue,
    Halted,
    Ecall { priv_level: u8 },
    Exit(usize),
    FlushAllTb,
    FlushJumpCache,
    FlushDirtyTbPages(Vec<u64>),
    FlushPendingTb,
    FlushPendingTbInstretDiscarded,
    FlushPendingTbNonRetired(u16),
}

/// Trait for guest CPU state used by the execution loop.
pub trait GuestCpu {
    /// IR translation context type provided by the backend.
    type IrContext;
    /// Concrete CPU state struct accessed by JIT-generated code.
    type Env: 'static;
    /// `#[repr(C)]` prefix state at offset 0 of `Self::Env` (for example
    /// `RiscvCpu` inside `FullSystemCpu`), or `Self::Env` when unwrapped.
    type BaseEnv: 'static;

    // -- Basic methods (required) --

    fn get_pc(&self) -> u64;
    fn get_flags(&self) -> u32;
    fn gen_code(
        &mut self,
        ir: &mut Self::IrContext,
        pc: u64,
        max_insns: u32,
    ) -> u32;
    fn env_mut(&mut self) -> &mut Self::Env;
    /// Return a mutable reference to the `#[repr(C)]` prefix state at offset 0
    /// of `Self::Env`, proving at runtime that `BaseEnv` shares the exact same
    /// base address as `Env`.
    fn base_env_mut(&mut self) -> &mut Self::BaseEnv;

    // -- Full-system methods (default no-op) --

    fn pending_interrupt(&self) -> bool {
        false
    }
    /// Check if any interrupt is pending for WFI wakeup
    /// (ignores privilege-level delegation checks).
    fn pending_wfi_wakeup(&self) -> bool {
        self.pending_interrupt()
    }
    fn is_halted(&self) -> bool {
        false
    }
    fn set_halted(&mut self, _halted: bool) {}
    fn privilege_level(&self) -> u8 {
        0
    }
    fn set_pc(&mut self, _pc: u64) {}
    fn handle_interrupt(&mut self) {}
    fn handle_exception(&mut self, _cause: u64, _tval: u64) {}
    fn handle_arch_exit(&mut self, code: u64) -> ArchExitAction {
        ArchExitAction::Exit(code as usize)
    }

    /// Check if sfence.vma should trap (TVM=1 in S-mode).
    fn check_sfence_trap(&self) -> bool {
        false
    }
    fn execute_mret(&mut self) {}
    fn execute_sret(&mut self) -> bool {
        true
    }

    fn tlb_flush(&mut self) {}
    fn tlb_flush_page(&mut self, _vpn: u64) {}

    /// Handle a privileged CSR instruction at runtime.
    /// The CPU reads the instruction at the current PC,
    /// decodes it, and executes the CSR operation. Returns
    /// true if successful, false if illegal instruction.
    fn handle_priv_csr(&mut self) -> bool {
        false
    }
    fn take_instret_write_suppression(&mut self) -> bool {
        false
    }

    /// Check whether any interrupt is pending (regardless
    /// of whether it can be delivered in the current
    /// privilege/enable state). Used to keep goto_tb
    /// chains broken while interrupts wait for delivery.
    fn has_pending_irq(&self) -> bool {
        self.pending_interrupt()
    }

    /// Set the exit-request flag (neg_align = -1) to
    /// break goto_tb chains on the next iteration. Used
    /// when interrupts are pending but not yet deliverable.
    fn set_exit_request(&mut self) {}

    /// Reset the exit-request flag (neg_align) so that
    /// goto_tb chains are not immediately broken. Called
    /// at the start of each exec loop iteration.
    fn reset_exit_request(&mut self) {}

    /// Synchronize writable TLB tags with the shared reservation/code-page
    /// epoch before executing cached TBs (including single-step execution).
    fn sync_reservation_tlb(&mut self) {}

    /// Return the active guest RAM backing identity `(ram_block_id, ram_base)`,
    /// or `(0, 0)` when the CPU does not track a backing `RamBlock`.
    ///
    /// Used by `SharedState` to invalidate cached TBs whenever a CPU swaps its
    /// backing RAM (even without a bound `CodePageRegistry` or across engines).
    fn ram_identity(&self) -> (u64, u64) {
        (0, 0)
    }

    /// Validate any CPU-resident inline jump cache against `(engine_id,
    /// tb_gen, invalidate_epoch, tb_flags)`.
    ///
    /// Implementations that maintain an inline jump cache MUST invalidate it
    /// whenever any tuple element differs from the tuple last validated on
    /// this CPU (protecting both A->B->A engine switches and two CPUs
    /// alternating on one `ExecEnv` across `reset_code_cache`).
    fn sync_inline_jmp_cache(
        &mut self,
        _engine_id: u64,
        _tb_gen: usize,
        _invalidate_epoch: u64,
        _tb_flags: u32,
    ) {
        self.invalidate_inline_jmp_cache();
    }

    /// Check whether the execution loop should exit.
    /// Called after each TB to allow external stop.
    fn should_exit(&self) -> bool {
        false
    }

    /// Check monitor pause request. If paused, blocks
    /// until resumed. Returns true if quit requested.
    fn check_monitor_pause(&mut self) -> bool {
        false
    }

    /// Check and deliver any pending memory fault latched
    /// by JIT helpers. Returns true if a fault was handled.
    fn check_mem_fault(&mut self) -> bool {
        false
    }

    /// Tail instructions in the just-executed TB that did not
    /// architecturally retire for `exit_code`.
    fn tb_exit_nonretired_insns(&self, _exit_code: u64) -> u16 {
        0
    }

    /// Advance architecture runtime state after one translated TB executed.
    ///
    /// `guest_size` is the translated guest byte span for the TB.
    /// `guest_insns` is the guest instruction count for retired-instruction
    /// accounting after architecture-specific suppressions.
    fn on_tb_executed(&mut self, _guest_size: u32, _guest_insns: u16) {}

    /// Returns true if all TBs should be invalidated
    /// (e.g. after PMP / RAM rebind). Clears the flag.
    fn take_tb_flush_pending(&mut self) -> bool {
        false
    }

    /// Returns true if per-CPU jump caches and dispatch hints must be cleared
    /// without wiping `TbStore` (e.g. after `satp` write or remote SFENCE).
    fn take_jump_cache_flush_pending(&mut self) -> bool {
        false
    }

    /// Returns the physical PC from the last gen_code()
    /// call (for TB phys_pc recording).
    fn last_phys_pc(&self) -> u64 {
        0
    }

    /// Optional second physical address spanned by the last `gen_code()` TB
    /// (for example when a 32-bit RISC-V instruction crosses a 4 KiB page
    /// boundary onto a distinct physical page).
    fn last_phys_pc_extra(&self) -> Option<u64> {
        None
    }

    /// Translate a virtual PC to physical PC using the
    /// current page table.  Returns `u64::MAX` if the
    /// physical address is unknown (TLB miss / not
    /// applicable).  The exec loop skips phys_pc
    /// validation when MAX is returned.
    fn translate_pc(&self, _vpc: u64) -> u64 {
        u64::MAX
    }

    /// Translate a virtual PC to a physical PC, walking the guest page table
    /// and populating the code TLB on miss without latching a fault.
    fn translate_pc_fill(&mut self, vpc: u64) -> u64 {
        self.translate_pc(vpc)
    }

    /// Take the set of dirty physical pages (for
    /// fence.i page-granularity TB invalidation).
    fn take_dirty_pages(&mut self) -> Vec<u64> {
        Vec::new()
    }

    /// Whether self-modifying writes to translated code pages are tracked
    /// automatically via SoftMMU write protection (`CodePageRegistry` +
    /// `take_dirty_pages`). When true, `fence.i` with an empty dirty list is
    /// already coherent and does not need a global TB invalidation.
    fn tracks_code_page_writes(&self) -> bool {
        false
    }

    /// Wait for an interrupt to arrive (WFI semantics).
    /// Returns true if an interrupt arrived, false if
    /// timed out or not implemented.
    fn wait_for_interrupt(&self) -> bool {
        false
    }

    /// Acquire deterministic virtual time turn ownership before executing a
    /// translation block when multiple vCPUs share a virtual clock.
    ///
    /// Returns `false` if the CPU should halt instead of executing.
    fn acquire_vtime_turn(&mut self) -> bool {
        true
    }

    /// Optional remaining instruction budget for deterministic virtual
    /// time slices. Returns `None` in wall clock mode.
    fn virtual_time_budget(&self) -> Option<u32> {
        None
    }

    /// Hook invoked when tracing guest function entries at `pc`.
    fn on_func_trace(&mut self, _pc: u64) {}

    // -- GDB support (default no-op) --

    /// Check if GDB single-step mode is active.
    fn gdb_single_step(&self) -> bool {
        false
    }

    /// Complete a GDB single step (transition to paused).
    fn gdb_complete_step(&self) {}

    /// Check if a GDB breakpoint is set at `pc`.
    /// Returns true if a breakpoint was hit, in which
    /// case the exec loop should skip TB execution and
    /// proceed to the pause/resume check.
    fn gdb_check_breakpoint(&self, _pc: u64) -> bool {
        false
    }

    /// Check if any GDB breakpoint falls within a TB's
    /// address range (tb_pc, tb_pc + tb_size]. Used to
    /// decide whether to replace a cached multi-insn TB
    /// with a 1-insn ephemeral TB for breakpoint
    /// precision.
    fn gdb_breakpoint_in_tb(&self, _tb_pc: u64, _tb_size: u64) -> bool {
        false
    }

    /// Whether GDB debugging is attached (disables inline indirect-jump cache).
    fn gdb_enabled(&self) -> bool {
        false
    }

    /// Populate an entry in the per-CPU inline JIT indirect-branch cache.
    fn set_inline_jmp_cache(&mut self, _pc: u64, _host_ptr: usize) {}

    /// Clear all entries in the per-CPU inline JIT indirect-branch cache.
    fn invalidate_inline_jmp_cache(&mut self) {}
}
