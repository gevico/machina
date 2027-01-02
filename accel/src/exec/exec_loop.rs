use std::sync::atomic::Ordering;

use super::tb_store::ChainOutcome;
use super::{ExecEnv, PerCpuState, SharedState, MIN_CODE_BUF_REMAINING};
use crate::cpu::{ArchExitAction, GuestCpu};
use crate::ir::context::Context;
use crate::ir::opcode::Opcode;
use crate::ir::tb::{
    cflags::{CF_COUNT_MASK, CF_SINGLE_STEP, CF_USE_ICOUNT},
    decode_tb_exit, TranslationBlock, EXCP_ARCH_BASE, EXCP_PRIV_CSR,
    EXCP_UNDEF, EXIT_TARGET_NONE, TB_EXIT_NOCHAIN,
};
use crate::ir::temp::TempKind;
use crate::translate::{translate, TranslateError};
use crate::HostCodeGen;

const SINGLE_STEP_CFLAGS: u32 = CF_SINGLE_STEP | 1;

/// Reason the execution loop exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// TB returned a non-zero exit value (EBREAK, UNDEF, etc.).
    Exit(usize),
    /// ECALL exit with the current privilege level.
    Ecall { priv_level: u8 },
    /// WFI: CPU entered halted state.
    Halted,
    /// Code buffer is full; caller should flush and retry.
    BufferFull,
}

/// Drop stale per-CPU jump-cache entries whenever `reset_code_cache` /
/// `invalidate_all` advanced the TB store generation or `per_cpu` moved to a
/// different `SharedState` engine.
#[inline]
fn sync_jump_cache<B: HostCodeGen>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
) {
    let cur_gen = shared.tb_store.global_gen();
    if per_cpu.last_engine_id != shared.engine_id
        || per_cpu.last_flush_gen != cur_gen
    {
        per_cpu.jump_cache.invalidate();
        per_cpu.last_engine_id = shared.engine_id;
        per_cpu.last_flush_gen = cur_gen;
    }
}

/// Verify that `tb` still matches the active guest RAM identity, primary
/// physical PC (`cur_phys`), and, for cross-page instructions, secondary
/// physical page (`phys_pc2`).
#[inline]
fn tb_phys_matches<C: GuestCpu>(
    cpu: &mut C,
    tb: &TranslationBlock,
    pc: u64,
    cur_phys: u64,
) -> bool {
    let (ram_id, ram_base) = cpu.ram_identity();
    if tb.ram_id != ram_id || tb.ram_base != ram_base || tb.phys_pc != cur_phys
    {
        return false;
    }
    if let Some(expected_p2) = tb.phys_pc2 {
        let next_page_va = (pc & !0xFFF).wrapping_add(0x1000);
        if cpu.translate_pc_fill(next_page_va) != expected_p2 {
            return false;
        }
    }
    true
}

/// Verify that `C::BaseEnv` genuinely shares the base address of `C::Env` and
/// fits inside `C::Env` with compatible alignment.
#[inline]
fn verify_env_prefix_layout<C: GuestCpu>(cpu: &mut C) {
    assert!(
        std::mem::size_of::<C::BaseEnv>() <= std::mem::size_of::<C::Env>()
            && std::mem::align_of::<C::BaseEnv>()
                <= std::mem::align_of::<C::Env>(),
        "GuestCpu::BaseEnv layout incompatible with GuestCpu::Env"
    );
    let env_addr = std::ptr::from_mut(cpu.env_mut()).cast::<u8>() as usize;
    let base_addr =
        std::ptr::from_mut(cpu.base_env_mut()).cast::<u8>() as usize;
    assert_eq!(
        env_addr, base_addr,
        "GuestCpu::BaseEnv must reside at offset 0 of GuestCpu::Env"
    );
}

/// Verify that backend offsets, SoftMMU helpers, global temp offsets, and all
/// `Opcode::Call` targets (plus their first `env` argument for typed helpers)
/// match `Env` (or its verified `#[repr(C)]` `BaseEnv` prefix) before emitting
/// native JIT code.
fn validate_tb_safety<Env: 'static, BaseEnv: 'static, B: HostCodeGen>(
    ir_ctx: &Context,
    backend: &B,
) {
    let env_size = std::mem::size_of::<Env>();

    let gb_off = backend.guest_base_offset();
    assert!(gb_off >= 0, "negative guest_base_offset ({gb_off})");
    assert!(
        (gb_off as usize)
            .checked_add(8)
            .is_some_and(|end| end <= env_size),
        "guest_base_offset ({gb_off}) exceeds Env size ({env_size})"
    );

    let na_off = backend.neg_align_offset();
    assert!(na_off >= 0, "negative neg_align_offset ({na_off})");
    if na_off > 0 {
        assert!(
            (na_off as usize)
                .checked_add(4)
                .is_some_and(|end| end <= env_size),
            "neg_align_offset ({na_off}) exceeds Env size ({env_size})"
        );
    }

    let ef_off = backend.exit_flag_ptr_offset();
    assert!(ef_off >= 0, "negative exit_flag_ptr_offset ({ef_off})");
    if ef_off > 0 {
        assert!(
            (ef_off as usize)
                .checked_add(8)
                .is_some_and(|end| end <= env_size),
            "exit_flag_ptr_offset ({ef_off}) exceeds Env size ({env_size})"
        );
    }

    if let Some(cfg) = backend.soft_mmu_config() {
        assert!(
            cfg.tlb_ptr_offset
                .checked_add(8)
                .is_some_and(|end| end <= env_size),
            "SoftMmuConfig.tlb_ptr_offset out of bounds for Env ({env_size})"
        );
        assert!(
            cfg.fault_cause_offset
                .checked_add(8)
                .is_some_and(|end| end <= env_size),
            "SoftMmuConfig.fault_cause_offset out of bounds for Env ({env_size})"
        );
        assert!(
            cfg.fault_pc_offset
                .checked_add(8)
                .is_some_and(|end| end <= env_size),
            "SoftMmuConfig.fault_pc_offset out of bounds for Env ({env_size})"
        );
        assert!(
            cfg.entry_size > 0
                && cfg
                    .addr_read_off
                    .checked_add(8)
                    .is_some_and(|end| end <= cfg.entry_size)
                && cfg
                    .addr_write_off
                    .checked_add(8)
                    .is_some_and(|end| end <= cfg.entry_size)
                && cfg
                    .addend_off
                    .checked_add(8)
                    .is_some_and(|end| end <= cfg.entry_size)
                && cfg
                    .dirty_offset
                    .checked_add(1)
                    .is_some_and(|end| end <= cfg.entry_size),
            "SoftMmuConfig TLB entry offsets exceed entry_size ({})",
            cfg.entry_size
        );
        assert_eq!(
            crate::helper::registered_helper_requires_env::<Env, BaseEnv>(
                cfg.load_helper
            ),
            Some(true),
            "unregistered or mismatched SoftMMU load_helper: {:#x}",
            cfg.load_helper
        );
        assert_eq!(
            crate::helper::registered_helper_requires_env::<Env, BaseEnv>(
                cfg.store_helper
            ),
            Some(true),
            "unregistered or mismatched SoftMMU store_helper: {:#x}",
            cfg.store_helper
        );
    }

    for i in 0..ir_ctx.nb_globals() {
        let t = ir_ctx.temp(crate::ir::TempIdx(i));
        if t.kind == TempKind::Global {
            assert!(
                t.mem_offset >= 0,
                "negative global temp offset: {}",
                t.mem_offset
            );
            assert!(
                (t.mem_offset as usize)
                    .checked_add(t.ty.size_bytes() as usize)
                    .is_some_and(|end| end <= env_size),
                "global temp offset {} + {} exceeds Env size ({env_size})",
                t.mem_offset,
                t.ty.size_bytes()
            );
        }
    }

    let env_reg = ir_ctx.env_reg();
    for op in ir_ctx.ops() {
        if op.opc == Opcode::Call {
            let cargs = op.cargs();
            let addr = u64::from(cargs[0].0) | (u64::from(cargs[1].0) << 32);
            let requires_env = crate::helper::registered_helper_requires_env::<
                Env,
                BaseEnv,
            >(addr)
            .unwrap_or_else(|| {
                panic!("unregistered or mismatched JIT Call target: {addr:#x}")
            });
            if requires_env {
                let arg0 = ir_ctx.temp(op.iargs()[0]);
                assert!(
                    arg0.kind == TempKind::Fixed && arg0.reg == Some(env_reg),
                    "typed JIT helper {addr:#x} must pass pinned env register \
                     as arg0"
                );
            }
        }
    }
}

/// Convenience wrapper: runs `cpu_exec_loop` using an `ExecEnv`.
pub fn cpu_exec_loop_env<B, C>(env: &mut ExecEnv<B>, cpu: &mut C) -> ExitReason
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    cpu_exec_loop(&env.shared, &mut env.per_cpu, cpu)
}

/// Core CPU execution loop.
///
/// Takes shared state (Arc'd across vCPU threads) and
/// per-vCPU state (owned by each thread). Supports both
/// single-threaded serial and multi-threaded concurrent
/// vCPU execution.
pub fn cpu_exec_loop<B, C>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
    cpu: &mut C,
) -> ExitReason
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    let _cache_read = shared.enter_code_cache_read();
    shared.bind_env_type::<C::Env>();
    verify_env_prefix_layout(cpu);
    let mut dummy_hint = None;
    flush_pending_tbs(shared, per_cpu, cpu, &mut dummy_hint);
    cpu_exec_loop_inner(shared, per_cpu, cpu)
}

fn cpu_exec_loop_inner<B, C>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
    cpu: &mut C,
) -> ExitReason
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    let mut next_tb_hint: Option<usize> = None;
    let mut inline_invalidated = false;

    'dispatch: loop {
        per_cpu.stats.loop_iters += 1;

        // Check monitor/GDB pause BEFORE interrupt delivery or executing the
        // first TB so `-S` freezes at the true initial architectural state.
        if cpu.check_monitor_pause() {
            return ExitReason::Halted;
        }

        if !cpu.acquire_vtime_turn() {
            return ExitReason::Halted;
        }

        let stepping = cpu.gdb_single_step();
        let func_trace = machina_util::trace::func_trace_enabled();
        let vtime_budget = cpu.virtual_time_budget();
        let break_chains = func_trace || vtime_budget.is_some();

        // Suppress interrupts during GDB single-step
        // (IRQ delivery would corrupt step semantics).
        if !stepping && cpu.pending_interrupt() {
            cpu.reset_exit_request();
            cpu.handle_interrupt();
            next_tb_hint = None;
            if break_chains {
                cpu.set_exit_request();
            }
        } else if !stepping && (cpu.has_pending_irq() || break_chains) {
            // Keep neg_align set so goto_tb chains and pinned self loops break
            // on every iteration for pending interrupts, function tracing, or
            // deterministic virtual time accounting.
            cpu.set_exit_request();
        } else {
            cpu.reset_exit_request();
        }
        flush_pending_tbs(shared, per_cpu, cpu, &mut next_tb_hint);

        let pc = cpu.get_pc();
        let flags = cpu.get_flags();
        let cur_epoch = shared.invalidate_epoch.load(Ordering::Acquire);
        let cur_gen = shared.tb_store.global_gen();
        if stepping || cpu.gdb_enabled() || break_chains {
            if !inline_invalidated || per_cpu.last_inline_engine_id != 0 {
                cpu.invalidate_inline_jmp_cache();
                per_cpu.last_inline_engine_id = 0;
                inline_invalidated = true;
            }
        } else {
            inline_invalidated = false;
            cpu.sync_inline_jmp_cache(
                shared.engine_id,
                cur_gen,
                cur_epoch,
                flags,
            );
            per_cpu.last_inline_engine_id = shared.engine_id;
            per_cpu.last_inline_flags = flags;
            per_cpu.last_inline_epoch = cur_epoch;
            per_cpu.last_inline_gen = cur_gen;
        }

        let tb_idx = if stepping {
            // GDB single-step: translate a fresh 1-insn TB,
            // bypassing all caches (QEMU CF_SINGLE_STEP).
            let cf = CF_SINGLE_STEP | 1;
            match tb_gen_code(shared, per_cpu, cpu, pc, flags, cf) {
                Some(idx) => idx,
                None => {
                    if cpu.check_mem_fault() {
                        continue;
                    }
                    return ExitReason::BufferFull;
                }
            }
        } else {
            // Normal TB lookup (hint or hash table).
            let idx = match next_tb_hint.take().filter(|&idx| {
                let tb = shared.tb_store.get(idx);
                let cur_phys = cpu.translate_pc_fill(pc);
                cur_phys != u64::MAX
                    && !tb.invalid.load(Ordering::Acquire)
                    && tb.gen.load(Ordering::Acquire) == cur_gen
                    && tb.pc == pc
                    && tb.flags == flags
                    && tb.cflags == 0
                    && tb_phys_matches(cpu, tb, pc, cur_phys)
            }) {
                Some(idx) => {
                    per_cpu.stats.hint_used += 1;
                    idx
                }
                None => match tb_find(shared, per_cpu, cpu, pc, flags) {
                    Some(idx) => idx,
                    None => {
                        if cpu.check_mem_fault() {
                            continue;
                        }
                        return ExitReason::BufferFull;
                    }
                },
            };

            // GDB breakpoint within TB: if the found TB
            // spans a breakpoint address, replace it with
            // a 1-insn ephemeral TB so the exec loop can
            // check breakpoints at each instruction
            // boundary. The original TB stays in cache for
            // non-debug execution (QEMU cflags approach).
            let tb = shared.tb_store.get(idx);
            if cpu.gdb_breakpoint_in_tb(tb.pc, tb.size as u64) {
                let cf = CF_SINGLE_STEP | 1;
                match tb_gen_code(shared, per_cpu, cpu, pc, flags, cf) {
                    Some(ss_idx) => ss_idx,
                    None => {
                        if cpu.check_mem_fault() {
                            continue;
                        }
                        return ExitReason::BufferFull;
                    }
                }
            } else if let Some(budget) = vtime_budget {
                let max_allowed = budget.max(1);
                if u32::from(tb.icount) > max_allowed {
                    let cf = CF_USE_ICOUNT | max_allowed.min(CF_COUNT_MASK);
                    match tb_gen_code(shared, per_cpu, cpu, pc, flags, cf) {
                        Some(vt_idx) => vt_idx,
                        None => {
                            if cpu.check_mem_fault() {
                                continue;
                            }
                            return ExitReason::BufferFull;
                        }
                    }
                } else {
                    idx
                }
            } else {
                idx
            }
        };

        // GDB breakpoint check: if a breakpoint is set at
        // the current PC, skip TB execution and park.
        // Skip during single-step: the current instruction
        // must execute before breakpoints take effect.
        if !stepping && cpu.gdb_check_breakpoint(cpu.get_pc()) {
            // Save snapshot and park via check_monitor_pause.
            if cpu.check_monitor_pause() {
                return ExitReason::Halted;
            }
            continue;
        }

        if !stepping && func_trace {
            cpu.on_func_trace(pc);
        }

        let raw_exit = if shared.tb_store.get(tb_idx).contains_atomic {
            let _atomic_guard = shared.atomic_lock.lock();
            // SAFETY: `tb_idx` was allocated and translated in `shared`, and
            // `cpu.env_ptr()` points to the guest CPU state for this call.
            unsafe { cpu_tb_exec(shared, cpu, tb_idx) }
        } else {
            // SAFETY: `tb_idx` was allocated and translated in `shared`, and
            // `cpu.env_ptr()` points to the guest CPU state for this call.
            unsafe { cpu_tb_exec(shared, cpu, tb_idx) }
        };
        let (last_tb, exit_code) = decode_tb_exit(raw_exit);

        let src_tb = last_tb.unwrap_or(tb_idx);
        let tb = shared.tb_store.get(src_tb);
        let tb_size = tb.size;
        let nonretired = cpu.tb_exit_nonretired_insns(exit_code as u64);
        let instret = tb
            .icount
            .saturating_sub(tb.instret_discarded)
            .saturating_sub(nonretired);
        let account_after_arch_exit = exit_code == EXCP_PRIV_CSR as usize;
        if !account_after_arch_exit {
            cpu.on_tb_executed(tb_size, instret);
        }

        // Self-modifying code detection: if stores wrote
        // to pages containing translated code, invalidate
        // the affected TBs immediately.  Only code pages
        // are tracked (store helper checks the code-page
        // bitmap), so this is a no-op when the guest only
        // writes to data pages.
        //
        // This is the machina equivalent of QEMU's
        // PAGE_WRITE_INV / notdirty_write mechanism and
        // provides the Ziccid guarantee (I-cache coherence
        // for instruction data) unconditionally.
        {
            let dirty = cpu.take_dirty_pages();
            if !dirty.is_empty() {
                for page in &dirty {
                    // Notify all engines when writing to any tracked
                    // code page. Data-only writes do not affect TBs.
                    if shared.code_pages.is_code_page(*page) {
                        shared.notify_code_page_write(*page);
                    }
                }
                per_cpu.jump_cache.invalidate();
                cpu.invalidate_inline_jmp_cache();
                next_tb_hint = None;
            }
        }

        match exit_code {
            v @ 0..=1 => {
                let slot = v;
                per_cpu.stats.chain_exit[slot] += 1;

                if cpu.check_mem_fault() {
                    continue;
                }
                if flush_pending_tbs(shared, per_cpu, cpu, &mut next_tb_hint) {
                    continue 'dispatch;
                }

                let pc = cpu.get_pc();
                let flags = cpu.get_flags();
                let dst = match tb_find(shared, per_cpu, cpu, pc, flags) {
                    Some(idx) => idx,
                    None => {
                        if cpu.check_mem_fault() {
                            continue;
                        }
                        return ExitReason::BufferFull;
                    }
                };

                if !break_chains {
                    tb_add_jump(shared, per_cpu, src_tb, slot, dst);
                }
                next_tb_hint = Some(dst);
            }
            v if v == TB_EXIT_NOCHAIN as usize => {
                per_cpu.stats.nochain_exit += 1;
                if cpu.check_mem_fault() {
                    continue 'dispatch;
                }
                if flush_pending_tbs(shared, per_cpu, cpu, &mut next_tb_hint) {
                    continue 'dispatch;
                }

                let pc = cpu.get_pc();
                let flags = cpu.get_flags();

                // Check exit_target cache for indirect
                // jumps (goto_ptr / jalr).
                'cached_hit: {
                    let cached = shared
                        .tb_store
                        .get(src_tb)
                        .exit_target
                        .load(Ordering::Relaxed);
                    if cached == EXIT_TARGET_NONE {
                        break 'cached_hit;
                    }
                    let tb = shared.tb_store.get(cached);
                    let cur_phys = cpu.translate_pc(pc);
                    let tb_valid = cur_phys != u64::MAX
                        && !tb.invalid.load(Ordering::Acquire)
                        && tb.gen.load(Ordering::Acquire)
                            == shared.tb_store.global_gen()
                        && tb.pc == pc
                        && tb.flags == flags
                        && tb.cflags == 0
                        && tb_phys_matches(cpu, tb, pc, cur_phys);
                    if !tb_valid {
                        break 'cached_hit;
                    }
                    if cpu.pending_interrupt() {
                        cpu.handle_interrupt();
                        continue 'dispatch;
                    }
                    if cpu.has_pending_irq() {
                        cpu.set_exit_request();
                        continue 'dispatch;
                    }
                    // GDB breakpoint check:
                    // exit_target cache bypasses
                    // the main-loop breakpoint
                    // gate. Must check here to
                    // catch breakpoints at TB
                    // entry PCs (AC-3).
                    if cpu.gdb_check_breakpoint(pc) {
                        if cpu.check_monitor_pause() {
                            return ExitReason::Halted;
                        }
                        continue 'dispatch;
                    }
                    if cpu.should_exit() {
                        return ExitReason::Halted;
                    }
                    let dst_tb = shared.tb_store.get(cached);
                    if !stepping
                        && !cpu.gdb_enabled()
                        && !break_chains
                        && !dst_tb.contains_atomic
                    {
                        let host_ptr = shared
                            .code_buf()
                            .ptr_at(dst_tb.host_offset.load(Ordering::Acquire))
                            as usize;
                        cpu.set_inline_jmp_cache(pc, host_ptr);
                    }
                    next_tb_hint = Some(cached);
                    continue 'dispatch;
                }

                let dst = match tb_find(shared, per_cpu, cpu, pc, flags) {
                    Some(idx) => idx,
                    None => {
                        if cpu.check_mem_fault() {
                            continue 'dispatch;
                        }
                        return ExitReason::BufferFull;
                    }
                };
                let dst_tb = shared.tb_store.get(dst);
                if !stepping
                    && !cpu.gdb_enabled()
                    && !break_chains
                    && !dst_tb.contains_atomic
                {
                    let host_ptr = shared
                        .code_buf()
                        .ptr_at(dst_tb.host_offset.load(Ordering::Acquire))
                        as usize;
                    cpu.set_inline_jmp_cache(pc, host_ptr);
                }
                let stb = shared.tb_store.get(src_tb);
                stb.exit_target.store(dst, Ordering::Relaxed);
                next_tb_hint = Some(dst);
            }
            v if v >= EXCP_ARCH_BASE as usize => {
                per_cpu.stats.real_exit += 1;
                let action = cpu.handle_arch_exit(v as u64);
                if account_after_arch_exit {
                    let (post_discarded, post_nonretired) = match &action {
                        ArchExitAction::FlushPendingTbInstretDiscarded => {
                            (tb.icount, 0)
                        }
                        ArchExitAction::FlushPendingTbNonRetired(n) => (0, *n),
                        _ => (0, 0),
                    };
                    cpu.on_tb_executed(
                        tb_size,
                        instret
                            .saturating_sub(post_discarded)
                            .saturating_sub(post_nonretired),
                    );
                }
                match action {
                    ArchExitAction::Continue => {}
                    ArchExitAction::Halted => return ExitReason::Halted,
                    ArchExitAction::Ecall { priv_level } => {
                        return ExitReason::Ecall { priv_level };
                    }
                    ArchExitAction::Exit(code) => {
                        return ExitReason::Exit(code);
                    }
                    ArchExitAction::FlushAllTb => {
                        shared
                            .tb_store
                            .invalidate_all(shared.code_buf(), &shared.backend);
                        per_cpu.jump_cache.invalidate();
                        cpu.invalidate_inline_jmp_cache();
                        next_tb_hint = None;
                    }
                    ArchExitAction::FlushJumpCache => {
                        per_cpu.jump_cache.invalidate();
                        cpu.invalidate_inline_jmp_cache();
                        next_tb_hint = None;
                    }
                    ArchExitAction::FlushDirtyTbPages(dirty) => {
                        if dirty.is_empty() {
                            if !cpu.tracks_code_page_writes() {
                                shared.tb_store.invalidate_all(
                                    shared.code_buf(),
                                    &shared.backend,
                                );
                                per_cpu.jump_cache.invalidate();
                                cpu.invalidate_inline_jmp_cache();
                                next_tb_hint = None;
                            }
                        } else {
                            for page in &dirty {
                                shared.notify_code_page_write(*page);
                            }
                            per_cpu.jump_cache.invalidate();
                            cpu.invalidate_inline_jmp_cache();
                            next_tb_hint = None;
                        }
                    }
                    ArchExitAction::FlushPendingTb
                    | ArchExitAction::FlushPendingTbInstretDiscarded
                    | ArchExitAction::FlushPendingTbNonRetired(_) => {
                        flush_pending_tbs(
                            shared,
                            per_cpu,
                            cpu,
                            &mut next_tb_hint,
                        );
                    }
                }
            }
            v if v == EXCP_UNDEF as usize => {
                // Illegal instruction — raise exception
                // cause=2 so the guest kernel can handle.
                // tval=0 per RISC-V spec (mtval is either 0
                // or the faulting insn word; we use 0).
                cpu.handle_exception(2, 0);
            }
            _ => {
                per_cpu.stats.real_exit += 1;
                return ExitReason::Exit(exit_code);
            }
        }

        // GDB single-step: complete step immediately
        // after the 1-insn TB executes, before any
        // interrupt delivery or monitor checks.
        if stepping {
            cpu.gdb_complete_step();
            continue;
        }

        // Deliver latched memory faults from JIT helpers.
        // Must precede interrupt check: faults have higher
        // priority and must be delivered precisely.
        if !cpu.check_mem_fault() && cpu.pending_interrupt() {
            cpu.handle_interrupt();
            next_tb_hint = None;
        } else if cpu.has_pending_irq() {
            cpu.set_exit_request();
        }

        // External stop check BEFORE monitor pause.
        if cpu.should_exit() {
            return ExitReason::Halted;
        }

        // Monitor pause check (blocks if paused).
        if cpu.check_monitor_pause() {
            return ExitReason::Halted;
        }
    }
}

fn flush_pending_tbs<B, C>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
    cpu: &mut C,
    next_tb_hint: &mut Option<usize>,
) -> bool
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    let mut flushed = false;
    if cpu.take_tb_flush_pending() {
        shared
            .tb_store
            .invalidate_all(shared.code_buf(), &shared.backend);
        per_cpu.jump_cache.invalidate();
        cpu.invalidate_inline_jmp_cache();
        *next_tb_hint = None;
        flushed = true;
    }
    if cpu.take_jump_cache_flush_pending() {
        per_cpu.jump_cache.invalidate();
        cpu.invalidate_inline_jmp_cache();
        *next_tb_hint = None;
        flushed = true;
    }
    flushed
}

/// Find a TB for the given (pc, flags), translating if needed.
fn tb_find<B, C>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
    cpu: &mut C,
    pc: u64,
    flags: u32,
) -> Option<usize>
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    // Translate current virtual PC to physical for TB
    // validation. After sfence.vma, the TLB is flushed
    // so this triggers a page walk in gen_code.
    // cur_phys == pc means bare/M-mode (no translation).
    // cur_phys == u64::MAX means the code TLB does not
    // currently know this VA's physical page; do not reuse
    // a cached TB for the same VA because the mapping may
    // have changed after sfence.vma/satp activity.
    sync_jump_cache(shared, per_cpu);

    let cur_phys = cpu.translate_pc_fill(pc);
    if cur_phys == u64::MAX {
        per_cpu.stats.translate += 1;
        return tb_gen_code(shared, per_cpu, cpu, pc, flags, 0);
    }

    // Fast path: jump cache (per-CPU, no lock needed)
    if let Some(idx) = per_cpu.jump_cache.lookup(pc) {
        let tb = shared.tb_store.get(idx);
        if !tb.invalid.load(Ordering::Acquire)
            && tb.gen.load(Ordering::Acquire) == shared.tb_store.global_gen()
            && tb.pc == pc
            && tb.flags == flags
            && tb.cflags == 0
            && tb_phys_matches(cpu, tb, pc, cur_phys)
        {
            per_cpu.stats.jc_hit += 1;
            return Some(idx);
        }
    }

    // Slow path: hash table (keyed on virtual PC, flags, RAM, and phys_pc).
    let (ram_id, ram_base) = cpu.ram_identity();
    if let Some(idx) = shared
        .tb_store
        .lookup_with_cflags_and_ram(pc, flags, 0, ram_id, ram_base, cur_phys)
    {
        let tb = shared.tb_store.get(idx);
        if tb_phys_matches(cpu, tb, pc, cur_phys) {
            per_cpu.jump_cache.insert(pc, idx);
            per_cpu.stats.ht_hit += 1;
            return Some(idx);
        }
    }

    // Miss: translate a new TB.
    per_cpu.stats.translate += 1;
    tb_gen_code(shared, per_cpu, cpu, pc, flags, 0)
}

/// Translate guest code at `pc` into a new TB.
///
/// When `cflags == 0` (normal path), the TB is inserted
/// into the hash table and jump cache.  When `cflags != 0`
/// (ephemeral single-step), it is NOT inserted.
fn tb_gen_code<B, C>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
    cpu: &mut C,
    pc: u64,
    flags: u32,
    cflags: u32,
) -> Option<usize>
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    let ephemeral = cflags != 0;

    // Acquire translate_lock for exclusive code generation before inspecting
    // the remaining code buffer capacity so concurrent translators cannot
    // race on the check.
    let mut guard = shared.translate_lock.lock().unwrap();

    if shared.code_buf().remaining() < MIN_CODE_BUF_REMAINING {
        return None;
    }

    let (ram_id, ram_base) = cpu.ram_identity();

    // Double-check: another thread may have translated this
    // PC while we waited for the lock.
    if !ephemeral {
        let cur_phys = cpu.translate_pc_fill(pc);
        if cur_phys != u64::MAX {
            if let Some(idx) = shared.tb_store.lookup_with_cflags_and_ram(
                pc, flags, 0, ram_id, ram_base, cur_phys,
            ) {
                let tb = shared.tb_store.get(idx);
                if tb_phys_matches(cpu, tb, pc, cur_phys) {
                    per_cpu.jump_cache.insert(pc, idx);
                    return Some(idx);
                }
            }
        }
    }

    // Translation with overflow retry (QEMU
    // tcg_raise_tb_overflow equivalent).  If the backend
    // emits more code than fits in the buffer, translate
    // reports BufferFull and we retry with halved max_insns.
    // The TB slot is only published to `TbStore` after all
    // fields and host bytes are finalized, and `global_gen`
    // is captured before fetch and verified before publish so
    // a concurrent global flush cannot stamp stale code with
    // the new generation.
    let mut orig_max = TranslationBlock::max_insns(cflags);
    if (cflags & CF_USE_ICOUNT) != 0 {
        if let Some(budget) = cpu.virtual_time_budget() {
            orig_max = orig_max.min(budget.max(1));
        }
    }
    let mut cur_max = orig_max;
    let saved_offset = shared.code_buf().offset();

    let (tb_idx, flush_tlb) = loop {
        let tb_idx = shared.tb_store.next_slot()?;
        let gen_before = shared.tb_store.global_gen();

        guard.ir_ctx.reset();
        guard.ir_ctx.tb_idx = tb_idx as u32;
        let guest_size = cpu.gen_code(&mut guard.ir_ctx, pc, cur_max);
        if guest_size == 0 {
            return None;
        }
        validate_tb_safety::<C::Env, C::BaseEnv, B>(
            &guard.ir_ctx,
            &shared.backend,
        );
        let guest_insns = count_guest_insns(&guard.ir_ctx);
        let phys_pc = cpu.last_phys_pc();
        let phys_pc2 = cpu.last_phys_pc_extra();

        shared.backend.clear_goto_tb_offsets();

        let code_buf_mut = unsafe { shared.code_buf_mut() };
        match translate(&mut guard.ir_ctx, &shared.backend, code_buf_mut) {
            Ok(host_offset) => {
                let host_size = code_buf_mut.offset() - host_offset;
                let offsets = shared.backend.goto_tb_offsets();
                let mut tb = TranslationBlock::new(pc, flags, cflags);
                tb.size = guest_size;
                tb.icount = guest_insns;
                tb.instret_discarded = guard.ir_ctx.instret_discarded;
                tb.phys_pc = phys_pc;
                tb.phys_pc2 = phys_pc2;
                tb.ram_id = ram_id;
                tb.ram_base = ram_base;
                tb.host_offset.store(host_offset, Ordering::Relaxed);
                tb.host_size = host_size;
                tb.contains_atomic = guard.ir_ctx.contains_atomic;
                for (i, offset) in offsets.iter().enumerate() {
                    if let Some((jmp, reset)) = offset {
                        tb.set_jmp_insn_offset(i, *jmp as u32);
                        tb.set_jmp_reset_offset(i, *reset as u32);
                    }
                }
                tb.gen.store(gen_before, Ordering::Relaxed);
                // SAFETY: `translate_lock` is held exclusively; `publish_if_gen`
                // checks `global_gen == gen_before`, publishes the complete TB,
                // and marks code pages atomically under `TbStore::pages`.
                let Some((published_idx, flush_tlb)) = (unsafe {
                    shared
                        .tb_store
                        .publish_if_gen(tb_idx, gen_before, tb, !ephemeral)
                }) else {
                    code_buf_mut.set_offset(saved_offset);
                    continue;
                };
                break (published_idx, flush_tlb);
            }
            Err(TranslateError::BufferFull) => {
                code_buf_mut.set_offset(saved_offset);
                cur_max = (cur_max / 2).max(1);
                let give_up = if ephemeral {
                    cur_max == 1 && orig_max == 1
                } else {
                    cur_max == 1
                };
                if give_up {
                    return None;
                }
            }
        }
    };

    if ephemeral {
        per_cpu.stats.translate += 1;
    } else {
        if flush_tlb {
            shared.atomic_lock.notify_tlb_write_flush();
        }
        shared.tb_store.insert(tb_idx);
        per_cpu.jump_cache.insert(pc, tb_idx);
    }

    Some(tb_idx)
}

fn count_guest_insns(ir: &Context) -> u16 {
    let count = ir
        .ops()
        .iter()
        .filter(|op| op.opc == Opcode::InsnStart)
        .count();
    u16::try_from(count).unwrap_or(u16::MAX).max(1)
}

/// Translate (or look up) a 1-instruction TB at the current PC and execute it,
/// returning the decoded TB exit code. Returns `None` if translation produced
/// zero bytes (for example on fetch fault or full code buffer).
pub fn exec_single_insn<B, C>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
    cpu: &mut C,
) -> Option<usize>
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    let _cache_read = shared.enter_code_cache_read();
    shared.bind_env_type::<C::Env>();
    verify_env_prefix_layout(cpu);
    let mut dummy_hint = None;
    flush_pending_tbs(shared, per_cpu, cpu, &mut dummy_hint);
    cpu.invalidate_inline_jmp_cache();
    per_cpu.last_inline_engine_id = 0;
    cpu.sync_reservation_tlb();
    let pc = cpu.get_pc();
    let flags = cpu.get_flags();
    let tb_idx = tb_find_single(shared, per_cpu, cpu, pc, flags)?;
    let raw_exit = if shared.tb_store.get(tb_idx).contains_atomic {
        let _atomic_guard = shared.atomic_lock.lock();
        // SAFETY: `tb_idx` was translated and validated against `C::Env` in
        // `shared`, and `cpu.env_mut()` borrows the guest CPU state exclusively.
        unsafe { cpu_tb_exec(shared, cpu, tb_idx) }
    } else {
        // SAFETY: `tb_idx` was translated and validated against `C::Env` in
        // `shared`, and `cpu.env_mut()` borrows the guest CPU state exclusively.
        unsafe { cpu_tb_exec(shared, cpu, tb_idx) }
    };
    let (_last_tb, exit_code) = decode_tb_exit(raw_exit);
    Some(exit_code)
}

fn tb_find_single<B, C>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
    cpu: &mut C,
    pc: u64,
    flags: u32,
) -> Option<usize>
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    sync_jump_cache(shared, per_cpu);

    let cur_phys = cpu.translate_pc_fill(pc);
    if cur_phys == u64::MAX {
        return tb_gen_single(shared, per_cpu, cpu, pc, flags);
    }

    if let Some(idx) = per_cpu.jump_cache.lookup(pc) {
        let tb = shared.tb_store.get(idx);
        if !tb.invalid.load(Ordering::Acquire)
            && tb.gen.load(Ordering::Acquire) == shared.tb_store.global_gen()
            && tb.pc == pc
            && tb.flags == flags
            && tb.cflags == SINGLE_STEP_CFLAGS
            && tb_phys_matches(cpu, tb, pc, cur_phys)
        {
            return Some(idx);
        }
    }
    let (ram_id, ram_base) = cpu.ram_identity();
    if let Some(idx) = shared.tb_store.lookup_with_cflags_and_ram(
        pc,
        flags,
        SINGLE_STEP_CFLAGS,
        ram_id,
        ram_base,
        cur_phys,
    ) {
        let tb = shared.tb_store.get(idx);
        if tb_phys_matches(cpu, tb, pc, cur_phys) {
            per_cpu.jump_cache.insert(pc, idx);
            return Some(idx);
        }
    }
    tb_gen_single(shared, per_cpu, cpu, pc, flags)
}

fn tb_gen_single<B, C>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
    cpu: &mut C,
    pc: u64,
    flags: u32,
) -> Option<usize>
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    let mut guard = shared.translate_lock.lock().unwrap();

    if shared.code_buf().remaining() < MIN_CODE_BUF_REMAINING {
        return None;
    }

    let (ram_id, ram_base) = cpu.ram_identity();
    let cur_phys = cpu.translate_pc_fill(pc);
    if cur_phys != u64::MAX {
        if let Some(idx) = shared.tb_store.lookup_with_cflags_and_ram(
            pc,
            flags,
            SINGLE_STEP_CFLAGS,
            ram_id,
            ram_base,
            cur_phys,
        ) {
            let tb = shared.tb_store.get(idx);
            if tb_phys_matches(cpu, tb, pc, cur_phys) {
                per_cpu.jump_cache.insert(pc, idx);
                return Some(idx);
            }
        }
    }

    let saved_offset = shared.code_buf().offset();
    let (tb_idx, flush_tlb) = loop {
        let tb_idx = shared.tb_store.next_slot()?;
        let gen_before = shared.tb_store.global_gen();

        guard.ir_ctx.reset();
        guard.ir_ctx.tb_idx = tb_idx as u32;

        let guest_size = cpu.gen_code(&mut guard.ir_ctx, pc, 1);
        if guest_size == 0 {
            return None;
        }
        validate_tb_safety::<C::Env, C::BaseEnv, B>(
            &guard.ir_ctx,
            &shared.backend,
        );
        let guest_insns = count_guest_insns(&guard.ir_ctx);
        let phys_pc = cpu.last_phys_pc();
        let phys_pc2 = cpu.last_phys_pc_extra();

        shared.backend.clear_goto_tb_offsets();

        // SAFETY: `translate_lock` serializes mutable code-buffer writes.
        let code_buf_mut = unsafe { shared.code_buf_mut() };
        let Ok(host_offset) =
            translate(&mut guard.ir_ctx, &shared.backend, code_buf_mut)
        else {
            code_buf_mut.set_offset(saved_offset);
            return None;
        };
        let host_size = code_buf_mut.offset() - host_offset;
        let offsets = shared.backend.goto_tb_offsets();
        let mut tb = TranslationBlock::new(pc, flags, SINGLE_STEP_CFLAGS);
        tb.size = guest_size;
        tb.icount = guest_insns;
        tb.instret_discarded = guard.ir_ctx.instret_discarded;
        tb.phys_pc = phys_pc;
        tb.phys_pc2 = phys_pc2;
        tb.ram_id = ram_id;
        tb.ram_base = ram_base;
        tb.host_offset.store(host_offset, Ordering::Relaxed);
        tb.host_size = host_size;
        tb.contains_atomic = guard.ir_ctx.contains_atomic;
        for (i, offset) in offsets.iter().enumerate() {
            if let Some((jmp, reset)) = offset {
                tb.set_jmp_insn_offset(i, *jmp as u32);
                tb.set_jmp_reset_offset(i, *reset as u32);
            }
        }
        tb.gen.store(gen_before, Ordering::Relaxed);
        // SAFETY: `translate_lock` is held exclusively; `publish_if_gen`
        // checks `global_gen == gen_before`, publishes the complete TB, and
        // marks code pages atomically under `TbStore::pages`.
        let Some((published_idx, flush_tlb)) = (unsafe {
            shared.tb_store.publish_if_gen(tb_idx, gen_before, tb, true)
        }) else {
            code_buf_mut.set_offset(saved_offset);
            continue;
        };
        break (published_idx, flush_tlb);
    };

    if flush_tlb {
        shared.atomic_lock.notify_tlb_write_flush();
    }
    shared.tb_store.insert(tb_idx);
    per_cpu.jump_cache.insert(pc, tb_idx);
    Some(tb_idx)
}

/// Execute a single TB and return the exit value.
unsafe fn cpu_tb_exec<B, C>(
    shared: &SharedState<B>,
    cpu: &mut C,
    tb_idx: usize,
) -> usize
where
    B: HostCodeGen,
    C: GuestCpu<IrContext = Context>,
{
    let tb = shared.tb_store.get(tb_idx);
    let tb_ptr = shared
        .code_buf()
        .ptr_at(tb.host_offset.load(Ordering::Acquire));
    let env_ptr = std::ptr::from_mut(cpu.env_mut()).cast::<u8>();

    // The JIT prologue uses the host JIT ABI declared by
    // `TbEntryFn`: SysV on x86_64 regardless of host OS,
    // so Windows keeps the SysV register mapping.
    let prologue_fn: crate::TbEntryFn =
        core::mem::transmute(shared.code_buf().base_ptr());
    prologue_fn(env_ptr, tb_ptr)
}

/// Patch a goto_tb jump to directly chain src -> dst.
///
/// The whole protocol runs under the chaining lock in
/// [`TbStore::chain`](super::tb_store::TbStore::chain), shared with
/// `TbStore::invalidate`.
fn tb_add_jump<B: HostCodeGen>(
    shared: &SharedState<B>,
    per_cpu: &mut PerCpuState,
    src: usize,
    slot: usize,
    dst: usize,
) {
    match shared.tb_store.chain(
        src,
        slot,
        dst,
        shared.code_buf(),
        &shared.backend,
    ) {
        ChainOutcome::Patched => per_cpu.stats.chain_patched += 1,
        ChainOutcome::Already => per_cpu.stats.chain_already += 1,
        ChainOutcome::Skipped => {}
    }
}
