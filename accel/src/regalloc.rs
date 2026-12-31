use crate::code_buffer::{BufferFull, CodeBuffer};
use crate::constraint::OpConstraint;
use crate::ir::temp::TempKind;
use crate::ir::types::{RegSet, TempVal, Type};
use crate::ir::{Context, OpFlags, Opcode, TempIdx, OPCODE_DEFS};
use crate::HostCodeGen;

/// Register allocator state.
struct RegAllocState {
    reg_to_temp: [Option<TempIdx>; 64],
    free_regs: RegSet,
    allocatable: RegSet,
}

impl RegAllocState {
    fn new(allocatable: RegSet) -> Self {
        Self {
            reg_to_temp: [None; 64],
            free_regs: allocatable,
            allocatable,
        }
    }

    fn free_reg(&mut self, reg: u8) {
        self.reg_to_temp[reg as usize] = None;
        if self.allocatable.contains(reg) {
            self.free_regs = self.free_regs.set(reg);
        }
    }

    fn assign(&mut self, reg: u8, tidx: TempIdx) {
        self.reg_to_temp[reg as usize] = Some(tidx);
        self.free_regs = self.free_regs.clear(reg);
    }
}

// -- Helper functions --

/// Evict the current occupant of `reg`. Globals are synced to
/// memory; locals are moved to a free register.
fn evict_reg(
    ctx: &mut Context,
    state: &mut RegAllocState,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
    reg: u8,
) {
    let Some(tidx) = state.reg_to_temp[reg as usize] else {
        return;
    };
    let temp = ctx.temp(tidx);
    if temp.is_global_or_fixed() {
        // Sync to memory and mark Mem
        temp_sync(ctx, backend, buf, tidx);
        let t = ctx.temp_mut(tidx);
        t.val_type = TempVal::Mem;
        t.reg = None;
        t.mem_coherent = true;
        state.free_reg(reg);
    } else {
        // Local temp: spill to stack frame.
        let ty = temp.ty;
        let offset = ctx.alloc_temp_frame(tidx);
        let frame_reg = ctx.frame_reg.unwrap();
        backend.tcg_out_st(buf, ty, reg, frame_reg, offset);
        state.free_reg(reg);
        let t = ctx.temp_mut(tidx);
        t.val_type = TempVal::Mem;
        t.reg = None;
        t.mem_coherent = true;
    }
}

/// Allocate a register from `required & ~forbidden`, preferring
/// `preferred`. Evicts an occupant if necessary. If all required
/// registers are forbidden (e.g. fixed constraint conflicts with
/// a prior input), evict the forbidden occupant first.
fn reg_alloc(
    ctx: &mut Context,
    state: &mut RegAllocState,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
    required: RegSet,
    forbidden: RegSet,
    preferred: RegSet,
) -> u8 {
    let candidates = required.intersect(state.allocatable).subtract(forbidden);
    // Try preferred & free first
    let pref_free = candidates.intersect(state.free_regs).intersect(preferred);
    if let Some(r) = pref_free.first() {
        return r;
    }
    // Try any free
    let any_free = candidates.intersect(state.free_regs);
    if let Some(r) = any_free.first() {
        return r;
    }
    // Try evicting a non-forbidden occupant
    if let Some(r) = candidates.first() {
        evict_reg(ctx, state, backend, buf, r);
        return r;
    }
    // All required regs are forbidden — must evict a forbidden
    // occupant (e.g. fixed RCX constraint vs prior input in RCX).
    let forced = required.intersect(state.allocatable);
    let r = forced
        .first()
        .expect("no candidate register for allocation");
    evict_reg(ctx, state, backend, buf, r);
    r
}

/// Load a temp into a register satisfying the constraint.
/// Returns the allocated host register.
#[allow(clippy::too_many_arguments)]
fn temp_load_to(
    ctx: &mut Context,
    state: &mut RegAllocState,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
    tidx: TempIdx,
    required: RegSet,
    forbidden: RegSet,
    preferred: RegSet,
) -> u8 {
    let temp = ctx.temp(tidx);
    match temp.val_type {
        TempVal::Reg => {
            let cur = temp.reg.unwrap();
            if required.contains(cur) && !forbidden.contains(cur) {
                return cur;
            }
            // Fixed temps (e.g. ENV) must never leave their home register
            // or have their home register freed. Materialize a scratch copy
            // without rebinding `tidx`.
            if temp.is_fixed() {
                let ty = temp.ty;
                let dst = reg_alloc(
                    ctx, state, backend, buf, required, forbidden, preferred,
                );
                backend.tcg_out_mov(buf, ty, dst, cur);
                return dst;
            }
            // Current reg doesn't satisfy — move
            let ty = temp.ty;
            let dst = reg_alloc(
                ctx, state, backend, buf, required, forbidden, preferred,
            );
            backend.tcg_out_mov(buf, ty, dst, cur);
            state.free_reg(cur);
            state.assign(dst, tidx);
            let t = ctx.temp_mut(tidx);
            t.reg = Some(dst);
            dst
        }
        TempVal::Const => {
            let val = temp.val;
            let ty = temp.ty;
            let reg = reg_alloc(
                ctx, state, backend, buf, required, forbidden, preferred,
            );
            state.assign(reg, tidx);
            backend.tcg_out_movi(buf, ty, reg, val);
            let t = ctx.temp_mut(tidx);
            t.val_type = TempVal::Reg;
            t.reg = Some(reg);
            reg
        }
        TempVal::Mem => {
            let ty = temp.ty;
            let mem_base = temp.mem_base;
            let mem_offset = temp.mem_offset;
            let mem_allocated = temp.mem_allocated;
            let reg = reg_alloc(
                ctx, state, backend, buf, required, forbidden, preferred,
            );
            state.assign(reg, tidx);
            if let Some(base_idx) = mem_base {
                // Global temp: load from [env + offset]
                let base_reg = ctx.temp(base_idx).reg.unwrap();
                backend.tcg_out_ld(buf, ty, reg, base_reg, mem_offset);
            } else if mem_allocated {
                // Local temp: load from [frame_reg + offset]
                let frame_reg = ctx.frame_reg.unwrap();
                backend.tcg_out_ld(buf, ty, reg, frame_reg, mem_offset);
            }
            let t = ctx.temp_mut(tidx);
            t.val_type = TempVal::Reg;
            t.reg = Some(reg);
            t.mem_coherent = true;
            reg
        }
        TempVal::Dead => {
            panic!("temp_load_to on dead temp {tidx:?}");
        }
    }
}

/// Sync a temp back to memory (globals and spilled locals).
fn temp_sync(
    ctx: &Context,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
    tidx: TempIdx,
) {
    let temp = ctx.temp(tidx);
    if temp.mem_coherent {
        return;
    }
    let Some(reg) = temp.reg else { return };
    if let Some(base_idx) = temp.mem_base {
        // Global temp
        let base_reg = ctx.temp(base_idx).reg.unwrap();
        backend.tcg_out_st(buf, temp.ty, reg, base_reg, temp.mem_offset);
    } else if temp.mem_allocated {
        // Local temp with allocated stack slot
        let frame_reg = ctx.frame_reg.unwrap();
        backend.tcg_out_st(buf, temp.ty, reg, frame_reg, temp.mem_offset);
    }
}

/// Mark all globals in caller-saved registers as
/// needing reload from memory. Call after CALL_CLOBBER
/// ops whose inline code may clobber host registers.
///
/// The op's output temp is exempted: the inline fast
/// path and slow path both guarantee the output
/// register holds the correct value at the join point,
/// so it must NOT be invalidated here.
fn clobber_caller_saved(
    ctx: &mut Context,
    state: &mut RegAllocState,
    backend: &impl HostCodeGen,
    output: Option<TempIdx>,
) {
    for &reg in backend.caller_saved_regs() {
        if let Some(tidx) = state.reg_to_temp[reg as usize] {
            // Skip the op's output — its register
            // value is correct and must be preserved.
            if output == Some(tidx) {
                continue;
            }
            let temp = ctx.temp(tidx);
            if temp.is_global_or_fixed() {
                let t = ctx.temp_mut(tidx);
                t.val_type = TempVal::Mem;
                t.reg = None;
                t.mem_coherent = true;
                state.free_reg(reg);
            }
        }
    }
}

/// Flush all non-fixed register mappings at basic block
/// boundaries. At label positions any register-cached
/// value may be stale because the label can be reached
/// from multiple predecessors. Fixed temps (env pointer)
/// are kept; everything else is evicted.
fn bb_boundary(ctx: &mut Context, state: &mut RegAllocState) {
    let nb_temps = ctx.nb_temps() as usize;
    for i in 0..nb_temps {
        let tidx = TempIdx(i as u32);
        let temp = ctx.temp(tidx);
        match temp.kind {
            TempKind::Fixed => {}
            TempKind::Global => {
                if let Some(reg) = temp.reg {
                    state.free_reg(reg);
                }
                let t = ctx.temp_mut(tidx);
                t.val_type = TempVal::Mem;
                t.reg = None;
                t.mem_coherent = true;
            }
            TempKind::Const => {
                if let Some(reg) = temp.reg {
                    state.free_reg(reg);
                }
                let t = ctx.temp_mut(tidx);
                t.val_type = TempVal::Const;
                t.reg = None;
            }
            TempKind::Ebb => {
                if let Some(reg) = temp.reg {
                    state.free_reg(reg);
                }
                let t = ctx.temp_mut(tidx);
                t.val_type = TempVal::Dead;
                t.reg = None;
            }
            TempKind::Tb => {
                if let Some(reg) = temp.reg {
                    state.free_reg(reg);
                }
                let t = ctx.temp_mut(tidx);
                let backed = t.mem_allocated && t.mem_coherent;
                t.val_type = if backed { TempVal::Mem } else { TempVal::Dead };
                t.reg = None;
            }
        }
    }
}

/// Sync all live globals back to memory.
fn sync_globals(
    ctx: &mut Context,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
) {
    let nb_globals = ctx.nb_globals() as usize;
    for i in 0..nb_globals {
        let tidx = TempIdx(i as u32);
        let temp = ctx.temp(tidx);
        if temp.val_type == TempVal::Reg && !temp.mem_coherent {
            temp_sync(ctx, backend, buf, tidx);
            ctx.temp_mut(tidx).mem_coherent = true;
        }
    }
}

/// Dedicated register allocation for Call ops.
///
/// Unlike `regalloc_op`, this function:
/// - Syncs globals before the call (helper reads CPU state)
/// - Loads inputs into fixed regs without altering temp state
/// - Clobbers caller-saved regs after the call
/// - Restores Fixed temps to their original registers
///
/// Mirrors QEMU's `tcg_reg_alloc_call()`.
#[allow(clippy::needless_range_loop)]
fn regalloc_call(
    ctx: &mut Context,
    state: &mut RegAllocState,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
    op: &crate::ir::Op,
    ct: &OpConstraint,
) {
    let def = &OPCODE_DEFS[op.opc as usize];
    let nb_oargs = def.nb_oargs as usize;
    let nb_iargs = def.nb_iargs as usize;
    let nb_cargs = def.nb_cargs as usize;
    let life = op.life;

    // 1. Sync all globals to memory (helper reads
    //    CPU state via env pointer).
    sync_globals(ctx, backend, buf);

    // 2. Spill any live local temps in caller-saved
    //    regs (they will be clobbered by the call).
    for &reg in backend.caller_saved_regs() {
        if let Some(tidx) = state.reg_to_temp[reg as usize] {
            let temp = ctx.temp(tidx);
            if !temp.is_global_or_fixed() {
                evict_reg(ctx, state, backend, buf, reg);
            }
        }
    }

    // 3. Load each input into its fixed register.
    //    Two-pass approach to avoid source-target
    //    overlap: resolve reg-to-reg moves first, then
    //    load const/mem args so they cannot clobber a
    //    live source register needed by a later move.
    let mut i_regs = [0u8; 10];
    let mut pending_nonreg: Vec<(TempIdx, u8)> = Vec::new();

    // Collect (src_reg, target_reg, type) for reg-
    // sourced inputs. Load const/mem inputs first
    // since they don't risk overwriting source regs.
    struct RegMove {
        _idx: usize,
        src: u8,
        dst: u8,
        ty: Type,
    }
    let mut moves: Vec<RegMove> = Vec::new();

    let arg_regs = backend.call_arg_regs();
    for i in 0..nb_iargs {
        let tidx = op.args[nb_oargs + i];
        let target = arg_regs[i];
        let temp = ctx.temp(tidx);
        match temp.val_type {
            TempVal::Reg => {
                let src = temp.reg.unwrap();
                if src != target {
                    moves.push(RegMove {
                        _idx: i,
                        src,
                        dst: target,
                        ty: temp.ty,
                    });
                }
                // Already in target — nothing to do.
            }
            TempVal::Const | TempVal::Mem | TempVal::Dead => {
                pending_nonreg.push((tidx, target));
            }
        }
        i_regs[i] = target;
    }

    // Resolve reg-to-reg moves with overlap detection.
    // Use a topological-sort approach: emit moves
    // whose dst is not any remaining src, then repeat.
    // For cycles, break with the scratch register.
    let mut done = vec![false; moves.len()];
    let mut progress = true;
    while progress {
        progress = false;
        for mi in 0..moves.len() {
            if done[mi] {
                continue;
            }
            let m = &moves[mi];
            // Check if m.dst is a source of any
            // remaining undone move.
            let blocked = moves
                .iter()
                .enumerate()
                .any(|(j, other)| !done[j] && j != mi && other.src == m.dst);
            if !blocked {
                backend.tcg_out_mov(buf, m.ty, m.dst, m.src);
                done[mi] = true;
                progress = true;
            }
        }
    }
    // Any remaining undone moves form a cycle.
    // Break cycles using the backend scratch register.
    let scratch = backend.scratch_reg();
    for mi in 0..moves.len() {
        if done[mi] {
            continue;
        }
        let m = &moves[mi];
        backend.tcg_out_mov(buf, m.ty, scratch, m.src);
        // Follow the cycle from m.dst.
        let mut cur_dst = m.dst;
        loop {
            let next = moves
                .iter()
                .enumerate()
                .find(|(j, other)| !done[*j] && other.src == cur_dst);
            match next {
                Some((j, _)) => {
                    let n = &moves[j];
                    backend.tcg_out_mov(buf, n.ty, n.dst, n.src);
                    done[j] = true;
                    cur_dst = n.dst;
                }
                None => break,
            }
        }
        backend.tcg_out_mov(buf, m.ty, m.dst, scratch);
        done[mi] = true;
    }

    for (tidx, target) in pending_nonreg {
        let temp = ctx.temp(tidx);
        match temp.val_type {
            TempVal::Const => {
                backend.tcg_out_movi(buf, temp.ty, target, temp.val);
            }
            TempVal::Mem => {
                if let Some(base_idx) = temp.mem_base {
                    let base_reg = ctx.temp(base_idx).reg.unwrap();
                    backend.tcg_out_ld(
                        buf,
                        temp.ty,
                        target,
                        base_reg,
                        temp.mem_offset,
                    );
                } else if temp.mem_allocated {
                    let frame_reg = ctx.frame_reg.unwrap();
                    backend.tcg_out_ld(
                        buf,
                        temp.ty,
                        target,
                        frame_reg,
                        temp.mem_offset,
                    );
                }
            }
            TempVal::Dead => {
                backend.tcg_out_movi(buf, temp.ty, target, 0);
            }
            TempVal::Reg => unreachable!(),
        }
    }

    // 4. Free dead inputs.
    for i in 0..nb_iargs {
        if life.is_dead((nb_oargs + i) as u32) {
            let tidx = op.args[nb_oargs + i];
            temp_dead_input(ctx, state, tidx);
        }
    }

    // 5. Clobber all caller-saved registers AND
    // invalidate all globals. Helpers may modify CPU
    // state in memory, so cached register values for
    // globals are stale. QEMU does this with
    // save_globals() which sets all globals to
    // TEMP_VAL_MEM.
    for &reg in backend.caller_saved_regs() {
        if let Some(tidx) = state.reg_to_temp[reg as usize] {
            let temp = ctx.temp(tidx);
            if temp.is_global_or_fixed() {
                let t = ctx.temp_mut(tidx);
                t.val_type = TempVal::Mem;
                t.reg = None;
                t.mem_coherent = true;
            }
            state.free_reg(reg);
        }
    }
    // Invalidate globals in callee-saved registers too:
    // the helper may have modified CPU state via env ptr.
    // Skip Fixed temps (env pointer stays in RBP).
    let nb_globals = ctx.nb_globals() as usize;
    for i in 0..nb_globals {
        let tidx = TempIdx(i as u32);
        let temp = ctx.temp(tidx);
        if temp.kind == TempKind::Fixed {
            continue;
        }
        if temp.val_type == TempVal::Reg {
            if let Some(reg) = temp.reg {
                let t = ctx.temp_mut(tidx);
                t.val_type = TempVal::Mem;
                t.reg = None;
                t.mem_coherent = true;
                state.free_reg(reg);
            }
        }
    }

    // 6. Collect cargs and emit call.
    let cstart = nb_oargs + nb_iargs;
    let cargs: Vec<u32> =
        (0..nb_cargs).map(|i| op.args[cstart + i].0).collect();
    let out_reg = ct.args[0].regs.first().unwrap();
    backend.tcg_out_op(buf, ctx, op, &[out_reg], &i_regs[..nb_iargs], &cargs);

    // 7. Assign output to the return register.
    let dst_tidx = op.args[0];
    state.assign(out_reg, dst_tidx);
    let t = ctx.temp_mut(dst_tidx);
    t.val_type = TempVal::Reg;
    t.reg = Some(out_reg);
    t.mem_coherent = false;

    // 8. Free dead output.
    if life.is_dead(0) {
        temp_dead(ctx, state, dst_tidx);
    }
}

/// Free a temp's register if it's dead after this op.
fn temp_dead(ctx: &mut Context, state: &mut RegAllocState, tidx: TempIdx) {
    let temp = ctx.temp(tidx);
    if temp.is_global_or_fixed() {
        return;
    }
    if let Some(reg) = temp.reg {
        state.free_reg(reg);
    }
    let t = ctx.temp_mut(tidx);
    t.val_type = TempVal::Dead;
    t.reg = None;
}

fn temp_dead_input(
    ctx: &mut Context,
    state: &mut RegAllocState,
    tidx: TempIdx,
) {
    let temp = ctx.temp(tidx);
    if temp.is_global_or_fixed() {
        return;
    }
    if let Some(reg) = temp.reg {
        if state.reg_to_temp[reg as usize] == Some(tidx) {
            state.free_reg(reg);
        }
    }
    let t = ctx.temp_mut(tidx);
    t.val_type = TempVal::Dead;
    t.reg = None;
}

struct SelfLoopPlan {
    br_idx: usize,
    pinned_globals: Vec<(TempIdx, u8)>,
    written_globals: Vec<(TempIdx, u8)>,
    pin_map: Vec<Option<u8>>,
    read_tlb_cache: Option<(u8, u8)>,
    write_tlb_cache: Option<(u8, u8)>,
    iter_reg: Option<u8>,
}

/// Analyze whether a `ctx.self_loop` TB qualifies for register-pinned in-TB
/// looping and assign pinned registers to all loop-carried globals.
fn plan_self_loop(
    ctx: &Context,
    backend: &impl HostCodeGen,
    allocatable: RegSet,
) -> Option<SelfLoopPlan> {
    if !ctx.self_loop || !backend.supports_self_loop() {
        return None;
    }
    let ops = ctx.ops();
    let br_idx = ops.iter().position(|o| o.opc == Opcode::BrCond)?;
    let br_op = &ops[br_idx];
    let cond_u32 = br_op.cargs()[0].0;
    if cond_u32 < 8 {
        return None;
    }

    let nb_globals = ctx.nb_globals() as usize;
    let mut touched = vec![false; nb_globals];
    let mut written = vec![false; nb_globals];
    let mut has_ld = false;
    let mut has_st = false;

    for op in &ops[..br_idx] {
        if matches!(
            op.opc,
            Opcode::SetLabel
                | Opcode::Br
                | Opcode::BrCond
                | Opcode::Call
                | Opcode::GotoTb
                | Opcode::GotoPtr
                | Opcode::ExitTb
        ) {
            return None;
        }
        if matches!(op.opc, Opcode::QemuLd | Opcode::QemuLd128) {
            has_ld = true;
        } else if matches!(op.opc, Opcode::QemuSt | Opcode::QemuSt128) {
            has_st = true;
        }
        let def = &OPCODE_DEFS[op.opc as usize];
        if def.flags.contains(OpFlags::CALL_CLOBBER) {
            if matches!(
                op.opc,
                Opcode::QemuLd
                    | Opcode::QemuSt
                    | Opcode::QemuLd128
                    | Opcode::QemuSt128
                    | Opcode::VecFp128
            ) {
                if !backend.supports_lazy_sync() {
                    return None;
                }
            } else {
                return None;
            }
        }
        let nb_oargs = def.nb_oargs as usize;
        let nb_iargs = def.nb_iargs as usize;
        for &tidx in &op.args[..nb_oargs] {
            let idx = tidx.0 as usize;
            if idx < nb_globals && ctx.temp(tidx).kind == TempKind::Global {
                touched[idx] = true;
                written[idx] = true;
            }
        }
        for &tidx in &op.args[nb_oargs..nb_oargs + nb_iargs] {
            let idx = tidx.0 as usize;
            if idx < nb_globals && ctx.temp(tidx).kind == TempKind::Global {
                touched[idx] = true;
            }
        }
    }
    let br_def = &OPCODE_DEFS[br_op.opc as usize];
    for &tidx in &br_op.args[..br_def.nb_iargs as usize] {
        let idx = tidx.0 as usize;
        if idx < nb_globals && ctx.temp(tidx).kind == TempKind::Global {
            touched[idx] = true;
        }
    }

    let touched_list: Vec<TempIdx> = (0..nb_globals)
        .filter(|&i| touched[i])
        .map(|i| TempIdx(i as u32))
        .collect();
    if touched_list.is_empty()
        || touched_list.len() + 6 > allocatable.count() as usize
    {
        return None;
    }

    let mut avail_regs: Vec<u8> = (0..64u8)
        .rev()
        .filter(|&r| allocatable.contains(r))
        .collect();
    let mut pin_map = vec![None; nb_globals];
    let mut pinned_globals = Vec::with_capacity(touched_list.len());
    let mut written_globals = Vec::new();
    for tidx in touched_list {
        let reg = avail_regs.remove(0);
        pin_map[tidx.0 as usize] = Some(reg);
        pinned_globals.push((tidx, reg));
        if written[tidx.0 as usize] {
            written_globals.push((tidx, reg));
        }
    }

    let iter_reg = if backend.has_instret_accounting()
        && ctx.tb_icount > 0
        && avail_regs.len() >= 7
    {
        Some(avail_regs.remove(0))
    } else {
        None
    };

    let mut read_tlb_cache = None;
    let mut write_tlb_cache = None;
    if backend.supports_loop_tlb_cache() {
        if has_ld && avail_regs.len() >= 8 {
            let vpn = avail_regs.remove(0);
            let add = avail_regs.remove(0);
            read_tlb_cache = Some((vpn, add));
        }
        if has_st && avail_regs.len() >= 8 {
            let vpn = avail_regs.remove(0);
            let add = avail_regs.remove(0);
            write_tlb_cache = Some((vpn, add));
        }
    }

    Some(SelfLoopPlan {
        br_idx,
        pinned_globals,
        written_globals,
        pin_map,
        read_tlb_cache,
        write_tlb_cache,
        iter_reg,
    })
}

/// Generic constraint-driven register allocation for one op.
///
/// Mirrors QEMU's `tcg_reg_alloc_op()`.
#[allow(clippy::needless_range_loop, clippy::too_many_arguments)]
fn regalloc_op(
    ctx: &mut Context,
    state: &mut RegAllocState,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
    op: &crate::ir::Op,
    ct: &OpConstraint,
    pin_map: &[Option<u8>],
    in_pinned_loop: bool,
) {
    let def = &OPCODE_DEFS[op.opc as usize];
    let nb_oargs = def.nb_oargs as usize;
    let nb_iargs = def.nb_iargs as usize;
    let nb_cargs = def.nb_cargs as usize;
    let life = op.life;

    let mut i_regs = [0u8; 10];
    let mut i_const = [false; 10];
    let mut i_allocated = RegSet::EMPTY;
    // Track which aliased inputs can be reused for output
    let mut i_reusable = [false; 10];
    // Track Fixed temps moved away from their home register
    // so we can restore them after the op.
    let mut fixed_moves: Vec<(TempIdx, u8, u8)> = Vec::new();

    // 1. Process inputs
    for i in 0..nb_iargs {
        let arg_ct = &ct.args[nb_oargs + i];
        let tidx = op.args[nb_oargs + i];
        let required = arg_ct.regs;
        let is_dead = life.is_dead((nb_oargs + i) as u32);
        let temp = ctx.temp(tidx);
        let is_readonly = temp.is_global_or_fixed() || temp.is_const();
        let orig_fixed = if temp.is_fixed() { temp.reg } else { None };

        if temp.val_type == TempVal::Const
            && !arg_ct.ialias
            && backend.can_use_const_arg(op.opc, op.op_type, i, temp.val)
        {
            i_regs[i] = u8::MAX;
            i_const[i] = true;
            continue;
        }

        if arg_ct.ialias && is_dead && !is_readonly {
            // Can reuse this input's register for the
            // aliased output.
            let preferred = op.output_pref[arg_ct.alias_index as usize];
            let reg = temp_load_to(
                ctx,
                state,
                backend,
                buf,
                tidx,
                required,
                i_allocated,
                preferred,
            );
            i_regs[i] = reg;
            i_allocated = i_allocated.set(reg);
            i_reusable[i] = true;
        } else {
            let reg = temp_load_to(
                ctx,
                state,
                backend,
                buf,
                tidx,
                required,
                i_allocated,
                RegSet::EMPTY,
            );
            i_regs[i] = reg;
            i_allocated = i_allocated.set(reg);
        }

        // Record if a Fixed temp was moved away from
        // its home register.
        if let Some(orig_reg) = orig_fixed {
            if let Some(cur) = ctx.temp(tidx).reg {
                if cur != orig_reg {
                    fixed_moves.push((tidx, orig_reg, cur));
                }
            }
        }
    }

    // Fixup: re-read actual registers after all inputs are
    // processed. A later input's allocation may have evicted
    // an earlier input (e.g. fixed RCX constraint).
    i_allocated = RegSet::EMPTY;
    for i in 0..nb_iargs {
        if i_const[i] {
            continue;
        }
        let tidx = op.args[nb_oargs + i];
        let temp = ctx.temp(tidx);
        if temp.is_fixed() {
            i_allocated = i_allocated.set(i_regs[i]);
        } else if temp.val_type == TempVal::Reg {
            let reg = temp.reg.unwrap();
            i_regs[i] = reg;
            i_allocated = i_allocated.set(reg);
        }
    }

    // For lazy-sync SoftMMU ops, snapshot dirty globals AFTER input loads
    // and evictions so evicted globals are never written back with stale regs.
    let use_lazy_sync = matches!(
        op.opc,
        Opcode::QemuLd
            | Opcode::QemuSt
            | Opcode::QemuLd128
            | Opcode::QemuSt128
            | Opcode::VecFp128
    ) && backend.supports_lazy_sync();
    let pre_dirty: Vec<(TempIdx, crate::ir::Type, u8, i64)> = if use_lazy_sync {
        // Sync a non-pinned dirty destination global before output allocation
        // so its pre-op value survives a fault even if it moves registers.
        if !in_pinned_loop {
            for k in 0..nb_oargs {
                let dst_tidx = op.args[k];
                let t = ctx.temp(dst_tidx);
                if t.kind == TempKind::Global
                    && t.val_type == TempVal::Reg
                    && !t.mem_coherent
                {
                    temp_sync(ctx, backend, buf, dst_tidx);
                    ctx.temp_mut(dst_tidx).mem_coherent = true;
                }
            }
        }
        let nb_globals = ctx.nb_globals() as usize;
        let mut out = Vec::new();
        for i in 0..nb_globals {
            let tidx = TempIdx(i as u32);
            let temp = ctx.temp(tidx);
            if temp.kind == TempKind::Global
                && temp.val_type == TempVal::Reg
                && !temp.mem_coherent
            {
                if let Some(reg) = temp.reg {
                    out.push((tidx, temp.ty, reg, temp.mem_offset));
                }
            }
        }
        out
    } else {
        Vec::new()
    };

    // 2. Process outputs
    let mut o_regs = [0u8; 10];
    let mut o_allocated = RegSet::EMPTY;
    let mut stale_regs: Vec<(TempIdx, u8)> = Vec::new();
    let mut pin_fixups: Vec<(TempIdx, u8, u8)> = Vec::new();
    for k in 0..nb_oargs {
        let arg_ct = &ct.args[k];
        let dst_tidx = op.args[k];
        let pin_reg = if in_pinned_loop {
            pin_map.get(dst_tidx.0 as usize).copied().flatten()
        } else {
            None
        };

        let direct_pin = pin_reg.filter(|&pr| {
            !arg_ct.oalias
                && arg_ct.regs.contains(pr)
                && (!arg_ct.newreg || !i_allocated.contains(pr))
        });

        let reg = if let Some(pr) = direct_pin {
            pr
        } else if arg_ct.oalias {
            let ai = arg_ct.alias_index as usize;
            if i_reusable[ai] {
                // Reuse the dead input's register
                i_regs[ai]
            } else {
                // Input is still live — copy it away,
                // take its register for the output.
                let old_reg = i_regs[ai];
                let src_tidx = op.args[nb_oargs + ai];
                let src_temp = ctx.temp(src_tidx);
                let src_is_pinned = in_pinned_loop
                    && pin_map
                        .get(src_tidx.0 as usize)
                        .copied()
                        .flatten()
                        .is_some();
                if src_temp.is_fixed() {
                    let home = src_temp.reg.unwrap();
                    let ty = src_temp.ty;
                    let shared_with_other = (0..nb_iargs).any(|j| {
                        j != ai && !i_const[j] && i_regs[j] == old_reg
                    });
                    if old_reg != home && !shared_with_other {
                        // `old_reg` is already a dedicated scratch copy of
                        // the Fixed temp; reuse it directly as the output.
                        old_reg
                    } else {
                        let copy_reg = reg_alloc(
                            ctx,
                            state,
                            backend,
                            buf,
                            arg_ct.regs,
                            i_allocated.union(o_allocated),
                            RegSet::EMPTY,
                        );
                        backend.tcg_out_mov(buf, ty, copy_reg, home);
                        i_regs[ai] = copy_reg;
                        i_allocated = i_allocated.set(copy_reg);
                        copy_reg
                    }
                } else if src_is_pinned {
                    // Pinned loop globals must never be clobbered or rebound
                    // away from their pinned home register by an aliased output.
                    let ty = src_temp.ty;
                    if dst_tidx == src_tidx {
                        let shared_with_other = (0..nb_iargs).any(|j| {
                            j != ai && !i_const[j] && i_regs[j] == old_reg
                        });
                        if shared_with_other {
                            let copy_reg = reg_alloc(
                                ctx,
                                state,
                                backend,
                                buf,
                                state.allocatable,
                                i_allocated.union(o_allocated),
                                RegSet::EMPTY,
                            );
                            backend.tcg_out_mov(buf, ty, copy_reg, old_reg);
                            i_allocated = i_allocated.set(copy_reg);
                            for j in 0..nb_iargs {
                                if j != ai && op.args[nb_oargs + j] == src_tidx
                                {
                                    i_regs[j] = copy_reg;
                                }
                            }
                        }
                        old_reg
                    } else {
                        let dst_reg = reg_alloc(
                            ctx,
                            state,
                            backend,
                            buf,
                            arg_ct.regs,
                            i_allocated.union(o_allocated),
                            RegSet::EMPTY,
                        );
                        backend.tcg_out_mov(buf, ty, dst_reg, old_reg);
                        i_regs[ai] = dst_reg;
                        i_allocated = i_allocated.set(dst_reg);
                        dst_reg
                    }
                } else {
                    let ty = src_temp.ty;
                    let copy_reg = reg_alloc(
                        ctx,
                        state,
                        backend,
                        buf,
                        state.allocatable,
                        i_allocated.union(o_allocated),
                        RegSet::EMPTY,
                    );
                    backend.tcg_out_mov(buf, ty, copy_reg, old_reg);
                    state.assign(copy_reg, src_tidx);
                    let t = ctx.temp_mut(src_tidx);
                    t.reg = Some(copy_reg);
                    i_allocated = i_allocated.set(copy_reg);
                    for j in 0..nb_iargs {
                        if j != ai && op.args[nb_oargs + j] == src_tidx {
                            i_regs[j] = copy_reg;
                        }
                    }
                    old_reg
                }
            }
        } else if arg_ct.newreg {
            reg_alloc(
                ctx,
                state,
                backend,
                buf,
                arg_ct.regs,
                i_allocated.union(o_allocated),
                RegSet::EMPTY,
            )
        } else {
            reg_alloc(
                ctx,
                state,
                backend,
                buf,
                arg_ct.regs,
                o_allocated,
                RegSet::EMPTY,
            )
        };

        if let Some(pr) = pin_reg {
            if reg != pr {
                pin_fixups.push((dst_tidx, reg, pr));
            }
        }
        if let Some(prev_reg) = ctx.temp(dst_tidx).reg {
            if prev_reg != reg {
                stale_regs.push((dst_tidx, prev_reg));
            }
        }
        state.assign(reg, dst_tidx);
        let t = ctx.temp_mut(dst_tidx);
        t.val_type = TempVal::Reg;
        t.reg = Some(reg);
        t.mem_coherent = false;
        o_regs[k] = reg;
        o_allocated = o_allocated.set(reg);
    }

    // 3. Collect constant args and finalize lazy-sync list after output
    // evictions.
    if use_lazy_sync {
        let live_dirty: Vec<(crate::ir::Type, u8, i64)> = pre_dirty
            .into_iter()
            .filter(|&(tidx, _, _, _)| ctx.temp(tidx).val_type == TempVal::Reg)
            .map(|(_, ty, reg, off)| (ty, reg, off))
            .collect();
        let ok = backend.set_lazy_sync_globals(&live_dirty);
        debug_assert!(ok);
    }
    let cstart = nb_oargs + nb_iargs;
    let cargs: Vec<u32> =
        (0..nb_cargs).map(|i| op.args[cstart + i].0).collect();

    // 4. Emit host code
    backend.tcg_out_op(
        buf,
        ctx,
        op,
        &o_regs[..nb_oargs],
        &i_regs[..nb_iargs],
        &cargs,
    );

    // Move pinned outputs back to their pinned register if constraint forced
    // a different destination register.
    for (tidx, tmp_reg, pin_reg) in pin_fixups {
        let ty = ctx.temp(tidx).ty;
        backend.tcg_out_mov(buf, ty, pin_reg, tmp_reg);
        if state.reg_to_temp[tmp_reg as usize] == Some(tidx) {
            state.free_reg(tmp_reg);
        }
        state.assign(pin_reg, tidx);
        ctx.temp_mut(tidx).reg = Some(pin_reg);
    }

    // Free old registers of outputs that moved to a new register.
    for (tidx, old_reg) in stale_regs {
        if state.reg_to_temp[old_reg as usize] == Some(tidx)
            && ctx.temp(tidx).reg != Some(old_reg)
        {
            state.free_reg(old_reg);
        }
    }

    // 5. Free dead inputs
    for i in 0..nb_iargs {
        if life.is_dead((nb_oargs + i) as u32) {
            let tidx = op.args[nb_oargs + i];
            let mut aliased = false;
            for k in 0..nb_oargs {
                if op.args[k] == tidx {
                    aliased = true;
                    break;
                }
            }
            if !aliased {
                temp_dead_input(ctx, state, tidx);
            }
        }
    }

    // 6. Restore Fixed temps to their home registers.
    for (tidx, orig_reg, moved_reg) in fixed_moves {
        if ctx.temp(tidx).is_fixed() {
            let t = ctx.temp_mut(tidx);
            t.val_type = TempVal::Reg;
            t.reg = Some(orig_reg);
            state.assign(orig_reg, tidx);
        }
        if state.reg_to_temp[moved_reg as usize] == Some(tidx) {
            state.free_reg(moved_reg);
        }
    }

    // 7. Free dead outputs
    for k in 0..nb_oargs {
        if life.is_dead(k as u32) {
            let tidx = op.args[k];
            temp_dead(ctx, state, tidx);
        }
    }

    // 8. Sync globals if needed (deferred to exits/slow-paths inside a
    // pinned self-loop).
    if !in_pinned_loop {
        for i in 0..nb_iargs {
            let arg_pos = (nb_oargs + i) as u32;
            if life.is_sync(arg_pos) {
                let tidx = op.args[nb_oargs + i];
                temp_sync(ctx, backend, buf, tidx);
                ctx.temp_mut(tidx).mem_coherent = true;
            }
        }
    }
}

/// Main register allocation + code generation pass.
pub fn regalloc_and_codegen(
    ctx: &mut Context,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
) -> Result<(), BufferFull> {
    backend.clear_slow_paths();
    let orig_allocatable = backend.allocatable_regs();
    let mut state = RegAllocState::new(orig_allocatable);

    // Initialize fixed temps (always in their register)
    let nb_globals = ctx.nb_globals();
    for i in 0..nb_globals {
        let tidx = TempIdx(i);
        let temp = ctx.temp(tidx);
        if temp.kind == TempKind::Fixed {
            if let Some(reg) = temp.reg {
                state.assign(reg, tidx);
            }
        }
    }

    let self_loop_plan = plan_self_loop(ctx, backend, orig_allocatable);
    let mut in_pinned_loop = false;
    let mut loop_top = 0usize;
    let mut pin_map: Vec<Option<u8>> = Vec::new();
    let mut written_pinned: Vec<(TempIdx, u8)> = Vec::new();
    let mut self_loop_br_idx = usize::MAX;
    let mut loop_iter_reg: Option<u8> = None;

    if ctx.uses_native_fp {
        backend.emit_fp_begin(buf);
    }

    if let Some(plan) = self_loop_plan {
        for &(tidx, pin_reg) in &plan.pinned_globals {
            let temp = ctx.temp(tidx);
            let base_reg = ctx.temp(temp.mem_base.unwrap()).reg.unwrap();
            backend.tcg_out_ld(
                buf,
                temp.ty,
                pin_reg,
                base_reg,
                temp.mem_offset,
            );
            state.allocatable = state.allocatable.clear(pin_reg);
            state.assign(pin_reg, tidx);
            let t = ctx.temp_mut(tidx);
            t.val_type = TempVal::Reg;
            t.reg = Some(pin_reg);
            t.mem_coherent = true;
        }
        if let Some(ireg) = plan.iter_reg {
            backend.tcg_out_movi(buf, Type::I64, ireg, 0);
            state.allocatable = state.allocatable.clear(ireg);
            backend.set_loop_iter_state(Some((
                ireg,
                ctx.tb_icount,
                ctx.tb_size,
            )));
            loop_iter_reg = Some(ireg);
        }
        if let Some((vpn_reg, add_reg)) = plan.read_tlb_cache {
            backend.tcg_out_movi(buf, Type::I64, vpn_reg, u64::MAX);
            state.allocatable = state.allocatable.clear(vpn_reg).clear(add_reg);
        }
        if let Some((vpn_reg, add_reg)) = plan.write_tlb_cache {
            backend.tcg_out_movi(buf, Type::I64, vpn_reg, u64::MAX);
            state.allocatable = state.allocatable.clear(vpn_reg).clear(add_reg);
        }
        backend.set_loop_tlb_cache(plan.read_tlb_cache, plan.write_tlb_cache);
        backend.emit_align_loop(buf);
        loop_top = buf.offset();
        for &(tidx, _) in &plan.written_globals {
            ctx.temp_mut(tidx).mem_coherent = false;
        }
        in_pinned_loop = true;
        pin_map = plan.pin_map;
        written_pinned = plan.written_globals;
        self_loop_br_idx = plan.br_idx;
    }

    let num_ops = ctx.num_ops();
    for oi in 0..num_ops {
        let op = ctx.ops()[oi].clone();
        let def = &OPCODE_DEFS[op.opc as usize];
        let flags = def.flags;

        match op.opc {
            Opcode::Nop => continue,
            Opcode::InsnStart => {
                // Pass through to backend for fault_pc.
                let ca: Vec<u32> = op.cargs().iter().map(|t| t.0).collect();
                backend.tcg_out_op(buf, ctx, &op, &[], &[], &ca);
                // Highwater check: if code buffer is
                // nearly full, report it so tb_gen_code
                // retries with fewer instructions
                // (QEMU tcg_raise_tb_overflow equiv).
                buf.check_highwater()?;
                continue;
            }

            Opcode::Mov => {
                let dst_idx = op.args[0];
                let src_idx = op.args[1];
                let life = op.life;
                let dst_pin = if in_pinned_loop {
                    pin_map.get(dst_idx.0 as usize).copied().flatten()
                } else {
                    None
                };
                let cur_alloc = state.allocatable;
                if let Some(pin_reg) = dst_pin {
                    let src_temp = ctx.temp(src_idx);
                    if src_temp.val_type == TempVal::Const {
                        backend.tcg_out_movi(
                            buf,
                            op.op_type,
                            pin_reg,
                            src_temp.val,
                        );
                    } else {
                        let src_reg = temp_load_to(
                            ctx,
                            &mut state,
                            backend,
                            buf,
                            src_idx,
                            cur_alloc,
                            RegSet::EMPTY,
                            RegSet::EMPTY,
                        );
                        if life.is_dead(1) {
                            temp_dead(ctx, &mut state, src_idx);
                        }
                        if pin_reg != src_reg {
                            backend
                                .tcg_out_mov(buf, op.op_type, pin_reg, src_reg);
                        }
                    }
                    state.assign(pin_reg, dst_idx);
                    let t = ctx.temp_mut(dst_idx);
                    t.val_type = TempVal::Reg;
                    t.reg = Some(pin_reg);
                    t.mem_coherent = false;
                } else {
                    let src_reg = temp_load_to(
                        ctx,
                        &mut state,
                        backend,
                        buf,
                        src_idx,
                        cur_alloc,
                        RegSet::EMPTY,
                        RegSet::EMPTY,
                    );
                    if life.is_dead(1) {
                        temp_dead(ctx, &mut state, src_idx);
                    }
                    let dst_reg = reg_alloc(
                        ctx,
                        &mut state,
                        backend,
                        buf,
                        cur_alloc,
                        RegSet::EMPTY,
                        RegSet::EMPTY,
                    );
                    state.assign(dst_reg, dst_idx);
                    let t = ctx.temp_mut(dst_idx);
                    t.val_type = TempVal::Reg;
                    t.reg = Some(dst_reg);
                    t.mem_coherent = false;
                    if dst_reg != src_reg {
                        backend.tcg_out_mov(buf, op.op_type, dst_reg, src_reg);
                    }
                    if life.is_dead(0) {
                        temp_dead(ctx, &mut state, dst_idx);
                    }
                }
            }

            Opcode::SetLabel => {
                let label_id = op.args[0].0;
                sync_globals(ctx, backend, buf);
                bb_boundary(ctx, &mut state);
                backend.on_bb_boundary();
                let offset = buf.offset();
                let label = ctx.label_mut(label_id);
                label.set_value(offset);
                let uses = std::mem::take(&mut label.uses);
                for u in uses {
                    backend.patch_label_use(buf, u, offset);
                }
            }

            Opcode::Br => {
                let label_id = op.args[0].0;
                sync_globals(ctx, backend, buf);
                let label = ctx.label(label_id);
                if label.has_value {
                    backend.emit_br(buf, label.value);
                } else {
                    let u = backend.emit_br_fwd(buf);
                    ctx.label_mut(label_id).add_use(u);
                }
            }

            Opcode::ExitTb | Opcode::GotoTb => {
                sync_globals(ctx, backend, buf);
                if ctx.uses_native_fp {
                    backend.emit_fp_sync(buf);
                }
                let nb_cargs = def.nb_cargs as usize;
                let cstart = (def.nb_oargs + def.nb_iargs) as usize;
                let cargs: Vec<u32> =
                    (0..nb_cargs).map(|i| op.args[cstart + i].0).collect();
                backend.tcg_out_op(buf, ctx, &op, &[], &[], &cargs);
            }

            Opcode::Call => {
                if ctx.uses_native_fp {
                    backend.emit_fp_sync(buf);
                }
                let ct = backend.op_constraint(op.opc);
                regalloc_call(ctx, &mut state, backend, buf, &op, ct);
                if ctx.uses_native_fp {
                    backend.emit_fp_begin(buf);
                }
            }

            Opcode::GotoPtr => {
                // Load input register, sync globals,
                // then emit indirect jump.
                let ct = backend.op_constraint(op.opc);
                let tidx = op.args[0];
                let arg_ct = &ct.args[0];
                let reg = temp_load_to(
                    ctx,
                    &mut state,
                    backend,
                    buf,
                    tidx,
                    arg_ct.regs,
                    RegSet::EMPTY,
                    RegSet::EMPTY,
                );
                let life = op.life;
                if life.is_dead(0) {
                    temp_dead(ctx, &mut state, tidx);
                }
                sync_globals(ctx, backend, buf);
                if ctx.uses_native_fp {
                    backend.emit_fp_sync(buf);
                }
                backend.tcg_out_op(buf, ctx, &op, &[], &[reg], &[]);
            }

            Opcode::Mb => {
                // NP (NOT_PRESENT): no register allocation,
                // emit directly with the op's barrier arg.
                backend.emit_mb(buf, op.cargs()[0].0);
            }

            Opcode::BrCond => {
                let ct = backend.op_constraint(op.opc);
                let nb_iargs = def.nb_iargs as usize;
                let nb_oargs = def.nb_oargs as usize;
                let nb_cargs = def.nb_cargs as usize;
                let life = op.life;

                let mut iregs = Vec::new();
                let mut i_allocated = RegSet::EMPTY;
                for i in 0..nb_iargs {
                    let tidx = op.args[nb_oargs + i];
                    let arg_ct = &ct.args[nb_oargs + i];
                    let temp = ctx.temp(tidx);
                    if temp.val_type == TempVal::Const
                        && backend
                            .can_use_const_arg(op.opc, op.op_type, i, temp.val)
                    {
                        iregs.push(u8::MAX);
                        continue;
                    }
                    let reg = temp_load_to(
                        ctx,
                        &mut state,
                        backend,
                        buf,
                        tidx,
                        arg_ct.regs,
                        i_allocated,
                        RegSet::EMPTY,
                    );
                    iregs.push(reg);
                    i_allocated = i_allocated.set(reg);
                }

                let cstart = nb_oargs + nb_iargs;
                let cargs: Vec<u32> =
                    (0..nb_cargs).map(|i| op.args[cstart + i].0).collect();

                for i in 0..nb_iargs {
                    let arg_pos = (nb_oargs + i) as u32;
                    if life.is_dead(arg_pos) {
                        let tidx = op.args[nb_oargs + i];
                        temp_dead(ctx, &mut state, tidx);
                    }
                }

                if in_pinned_loop && oi == self_loop_br_idx {
                    let exit_not_taken = ctx.new_label();
                    let mut inv_cargs = cargs.clone();
                    inv_cargs[0] ^= 1;
                    inv_cargs[1] = exit_not_taken;
                    if let Some(u) = backend.tcg_out_op(
                        buf,
                        ctx,
                        &op,
                        &[],
                        &iregs,
                        &inv_cargs,
                    ) {
                        ctx.label_mut(exit_not_taken).add_use(u);
                    }

                    backend.emit_self_loop_back_edge(buf, loop_top);

                    if let Some(ireg) = loop_iter_reg {
                        backend.emit_loop_iter_flush(
                            buf,
                            ireg,
                            ctx.tb_icount,
                            ctx.tb_size,
                        );
                    }
                    for &(tidx, pin_reg) in &written_pinned {
                        let temp = ctx.temp(tidx);
                        let base_reg =
                            ctx.temp(temp.mem_base.unwrap()).reg.unwrap();
                        backend.tcg_out_st(
                            buf,
                            temp.ty,
                            pin_reg,
                            base_reg,
                            temp.mem_offset,
                        );
                    }
                    let taken_lbl = cargs[1];
                    let u_taken = backend.emit_br_fwd(buf);
                    ctx.label_mut(taken_lbl).add_use(u_taken);

                    let exit_off = buf.offset();
                    let lbl = ctx.label_mut(exit_not_taken);
                    lbl.set_value(exit_off);
                    let uses = std::mem::take(&mut lbl.uses);
                    for u in uses {
                        backend.patch_label_use(buf, u, exit_off);
                    }
                    if let Some(ireg) = loop_iter_reg {
                        backend.emit_loop_iter_flush(
                            buf,
                            ireg,
                            ctx.tb_icount,
                            ctx.tb_size,
                        );
                    }
                    for &(tidx, pin_reg) in &written_pinned {
                        let temp = ctx.temp(tidx);
                        let base_reg =
                            ctx.temp(temp.mem_base.unwrap()).reg.unwrap();
                        backend.tcg_out_st(
                            buf,
                            temp.ty,
                            pin_reg,
                            base_reg,
                            temp.mem_offset,
                        );
                    }
                    state.allocatable = orig_allocatable;
                    backend.clear_loop_tlb_cache();
                    backend.set_loop_iter_state(None);
                    backend.on_bb_boundary();
                    bb_boundary(ctx, &mut state);
                    in_pinned_loop = false;
                    loop_iter_reg = None;
                    pin_map.clear();
                    written_pinned.clear();
                    continue;
                }

                sync_globals(ctx, backend, buf);

                let label_id = cargs[1];

                // A branch to an unresolved label yields a
                // LabelUse, registered with the label here.
                if let Some(u) =
                    backend.tcg_out_op(buf, ctx, &op, &[], &iregs, &cargs)
                {
                    ctx.label_mut(label_id).add_use(u);
                }
            }

            _ => {
                if flags.contains(OpFlags::CALL_CLOBBER)
                    && !(matches!(
                        op.opc,
                        Opcode::QemuLd
                            | Opcode::QemuSt
                            | Opcode::QemuLd128
                            | Opcode::QemuSt128
                            | Opcode::VecFp128
                    ) && backend.supports_lazy_sync())
                {
                    sync_globals(ctx, backend, buf);
                }
                let ct = backend.op_constraint(op.opc);
                regalloc_op(
                    ctx,
                    &mut state,
                    backend,
                    buf,
                    &op,
                    ct,
                    &pin_map,
                    in_pinned_loop,
                );
                if flags.contains(OpFlags::CALL_CLOBBER)
                    && !matches!(
                        op.opc,
                        Opcode::QemuLd
                            | Opcode::QemuSt
                            | Opcode::QemuLd128
                            | Opcode::QemuSt128
                            | Opcode::VecFp128
                    )
                {
                    let def = op.opc.def();
                    let out = if def.nb_oargs > 0 {
                        Some(op.args[0])
                    } else {
                        None
                    };
                    clobber_caller_saved(ctx, &mut state, backend, out);
                }
                if flags.contains(OpFlags::BB_END) {
                    sync_globals(ctx, backend, buf);
                }
            }
        }
    }
    backend.emit_slow_paths(buf)?;
    Ok(())
}
