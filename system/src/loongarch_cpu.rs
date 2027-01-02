use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::power::CpuPowerState;

use machina_accel::exec::consistency::{CodePageRegistry, SharedAtomicLock};
use machina_accel::exec::ExitFlagSlot;
use machina_accel::ir::context::Context;
use machina_accel::ir::tb::{EXCP_LOONGARCH_DONE, EXCP_LOONGARCH_WFI};
use machina_accel::softmmu::SoftMmuConfig;
use machina_accel::{ArchExitAction, GuestCpu};
use machina_core::address::GPA;
use machina_core::time_domain::TimeDomainCoordinator;
use machina_core::vtime::{QuantumScheduler, VirtualClock, PS_PER_SEC};
use machina_guest_loongarch::loongarch::cpu::{
    LoongArchCpu, LoongArchCpuInterruptState, FAST_TLB_PTR_OFFSET,
    FAULT_PC_OFFSET, MEM_FAULT_CAUSE_OFFSET,
};
use machina_guest_loongarch::loongarch::csr::*;
use machina_guest_loongarch::loongarch::ext::LoongArchCfg;
use machina_guest_loongarch::loongarch::mmu;
use machina_guest_loongarch::loongarch::trans::{
    LoongArchDisasContext, LoongArchTranslator,
};
use machina_guest_loongarch::{DisasJumpType, TranslatorOps};
use machina_memory::address_space::AddressSpace;
use machina_memory::ram::{GuestCodeView, RamBlock};
use machina_util::symbols::SymbolTable;

pub const LOONGARCH_TB_FLAG_PLV_MASK: u32 = 0b0000_0011;
pub const LOONGARCH_TB_FLAG_DA: u32 = 1 << 2;
pub const LOONGARCH_TB_FLAG_PG: u32 = 1 << 3;
pub const LOONGARCH_TB_FLAG_FPE: u32 = 1 << 4;

const TARGET_PAGE_SIZE: u64 = 0x1000;
const TARGET_PAGE_MASK: u64 = !(TARGET_PAGE_SIZE - 1);
const TARGET_PAGE_OFFSET_MASK: u64 = TARGET_PAGE_SIZE - 1;
const LOONGARCH_MAX_TB_INSNS: u32 = 64;

#[must_use]
pub fn loongarch_mem_read_addr() -> u64 {
    machina_accel::jit_helper!(LoongArchFullSystemCpu, loongarch_mem_read, load)
}

#[must_use]
pub fn loongarch_mem_write_addr() -> u64 {
    machina_accel::jit_helper!(
        LoongArchFullSystemCpu,
        loongarch_mem_write,
        store
    )
}

#[must_use]
pub fn loongarch_soft_mmu_config() -> SoftMmuConfig {
    SoftMmuConfig {
        tlb_ptr_offset: FAST_TLB_PTR_OFFSET,
        entry_size: mmu::fast_tlb_offsets::ENTRY_SIZE,
        addr_read_off: mmu::fast_tlb_offsets::ADDR_READ,
        addr_write_off: mmu::fast_tlb_offsets::ADDR_WRITE,
        addend_off: mmu::fast_tlb_offsets::ADDEND,
        index_mask: (mmu::FAST_TLB_SIZE - 1) as u64,
        load_helper: loongarch_mem_read_addr(),
        store_helper: loongarch_mem_write_addr(),
        fault_cause_offset: MEM_FAULT_CAUSE_OFFSET,
        fault_pc_offset: FAULT_PC_OFFSET,
        dirty_offset: mmu::fast_tlb_offsets::DIRTY,
        tb_ret_addr: 0,
        fast_tag_mode: false,
    }
}

struct VtimeBinding {
    clock: Arc<VirtualClock>,
    sched: Arc<QuantumScheduler>,
    vcpu_idx: usize,
    cpu_freq_hz: u64,
    holds_turn: Arc<AtomicBool>,
    coordinator: Option<(Arc<TimeDomainCoordinator>, usize)>,
}

/// Full-system LoongArch CPU wrapper.
///
/// `#[repr(C)]` keeps `cpu: LoongArchCpu` at offset 0 so the JIT env pointer
/// points simultaneously to `LoongArchCpu` (for guest helpers and inline
/// state) and `LoongArchFullSystemCpu` (for SoftMMU slow-path helpers).
#[repr(C)]
pub struct LoongArchFullSystemCpu {
    pub cpu: LoongArchCpu,
    ram_block: Arc<RamBlock>,
    address_space: Option<Arc<AddressSpace>>,
    code_pages: Option<Arc<CodePageRegistry>>,
    stop_flag: Arc<AtomicBool>,
    run_gate: Option<Arc<AtomicBool>>,
    power_state: Arc<CpuPowerState>,
    interrupts: Option<Arc<LoongArchCpuInterruptState>>,
    exit_slot: ExitFlagSlot,
    last_res_epoch: u64,
    peer_waker_handle: Option<Arc<dyn Fn() + Send + Sync>>,
    vtime: Option<VtimeBinding>,
    vtime_remaining: u64,
    symbols: Option<Arc<SymbolTable>>,
}

impl Drop for LoongArchFullSystemCpu {
    fn drop(&mut self) {
        if self.vtime.is_some() {
            if let Some(ref intr) = self.interrupts {
                intr.set_wake_hook(None);
            }
        }
        self.mark_vtime_exited();
    }
}

impl LoongArchFullSystemCpu {
    pub fn new(
        mut cpu: LoongArchCpu,
        ram: Arc<RamBlock>,
        ram_base: u64,
        address_space: Option<Arc<AddressSpace>>,
        stop_flag: Arc<AtomicBool>,
    ) -> Self {
        let exit_slot = cpu.exit_slot().clone();
        cpu.set_ram(Arc::clone(&ram), ram_base);
        Self {
            cpu,
            ram_block: ram,
            address_space,
            code_pages: None,
            stop_flag,
            run_gate: None,
            power_state: Arc::new(CpuPowerState::new_powered_on()),
            interrupts: None,
            exit_slot,
            last_res_epoch: 0,
            peer_waker_handle: None,
            vtime: None,
            vtime_remaining: 0,
            symbols: None,
        }
    }

    pub fn new_with_interrupts(
        mut cpu: LoongArchCpu,
        ram: Arc<RamBlock>,
        ram_base: u64,
        address_space: Option<Arc<AddressSpace>>,
        stop_flag: Arc<AtomicBool>,
        interrupts: Arc<LoongArchCpuInterruptState>,
    ) -> Self {
        let exit_slot = cpu.exit_slot().clone();
        cpu.set_ram(Arc::clone(&ram), ram_base);
        Self {
            cpu,
            ram_block: ram,
            address_space,
            code_pages: None,
            stop_flag,
            run_gate: None,
            power_state: Arc::new(CpuPowerState::new_powered_on()),
            interrupts: Some(interrupts),
            exit_slot,
            last_res_epoch: 0,
            peer_waker_handle: None,
            vtime: None,
            vtime_remaining: 0,
            symbols: None,
        }
    }

    pub fn set_run_gate(&mut self, run_gate: Option<Arc<AtomicBool>>) {
        self.run_gate = run_gate;
    }

    /// Replace the per-vCPU power state (for example, to start powered off).
    pub fn set_power_state(&mut self, power_state: Arc<CpuPowerState>) {
        self.power_state = power_state;
    }

    /// Return a shareable handle to this vCPU's power state.
    #[must_use]
    pub fn power_state(&self) -> Arc<CpuPowerState> {
        Arc::clone(&self.power_state)
    }

    /// Return the safe cross-thread exit-flag slot for this vCPU.
    #[must_use]
    pub fn exit_slot(&self) -> &ExitFlagSlot {
        &self.exit_slot
    }

    /// Return a shareable callback that safely requests an exec-loop exit.
    #[must_use]
    pub fn exit_request_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        self.exit_slot.callback()
    }

    /// Apply a fresh power-on entry PC before re-entering the exec loop.
    pub(crate) fn apply_power_on_entry(&mut self, entry_pc: u64) {
        self.cpu.set_pc(entry_pc);
        self.cpu.set_halted_flag(false);
        let _ = self.cpu.take_translation_fault_pending();
    }

    /// Attach the shared platform [`CodePageRegistry`] for SMC dirty tracking.
    pub fn set_code_pages_registry(&mut self, registry: Arc<CodePageRegistry>) {
        self.code_pages = Some(registry);
    }

    /// Attach a deterministic virtual clock and quantum scheduler for this
    /// vCPU slot.
    pub fn set_virtual_time(
        &mut self,
        clock: Arc<VirtualClock>,
        sched: Arc<QuantumScheduler>,
        vcpu_idx: usize,
    ) {
        let cpu_freq_hz = clock.config().cpu_freq_hz.max(1);
        self.vtime_remaining = sched.quantum_insns().max(1);
        if let Some(ref intr) = self.interrupts {
            let weak_sched = Arc::downgrade(&sched);
            intr.set_wake_hook(Some(Arc::new(move || {
                if let Some(s) = weak_sched.upgrade() {
                    s.wake_all();
                }
            })));
        }
        self.vtime = Some(VtimeBinding {
            clock,
            sched,
            vcpu_idx,
            cpu_freq_hz,
            holds_turn: Arc::new(AtomicBool::new(false)),
            coordinator: None,
        });
    }

    /// Override the virtual CPU instruction clock frequency in Hz for
    /// heterogeneous core timing.
    pub fn set_vtime_cpu_freq_hz(&mut self, hz: u64) {
        if let Some(ref mut vt) = self.vtime {
            vt.cpu_freq_hz = hz.max(1);
        }
    }

    /// Attach a [`TimeDomainCoordinator`] binding for cross domain causal
    /// synchronization at quantum boundaries and WFI entry.
    pub fn set_time_domain_coordinator(
        &mut self,
        coordinator: Arc<TimeDomainCoordinator>,
        domain_id: usize,
    ) {
        if let Some(ref mut vt) = self.vtime {
            vt.coordinator = Some((coordinator, domain_id));
        }
    }

    /// Attach an ELF symbol table for function entry tracing.
    pub fn set_symbol_table(&mut self, table: Arc<SymbolTable>) {
        self.symbols = Some(table);
    }

    /// Return the attached virtual clock, if virtual time is enabled.
    #[must_use]
    pub fn virtual_clock(&self) -> Option<Arc<VirtualClock>> {
        self.vtime.as_ref().map(|vt| Arc::clone(&vt.clock))
    }

    /// Return the attached quantum scheduler, if virtual time is enabled.
    #[must_use]
    pub fn quantum_scheduler(&self) -> Option<Arc<QuantumScheduler>> {
        self.vtime.as_ref().map(|vt| Arc::clone(&vt.sched))
    }

    pub(crate) fn vtime_sched(&self) -> Option<(Arc<QuantumScheduler>, usize)> {
        self.vtime
            .as_ref()
            .map(|vt| (Arc::clone(&vt.sched), vt.vcpu_idx))
    }

    pub(crate) fn vtime_coordinator(
        &self,
    ) -> Option<(Arc<TimeDomainCoordinator>, usize, usize)> {
        self.vtime.as_ref().and_then(|vt| {
            vt.coordinator
                .as_ref()
                .map(|(c, id)| (Arc::clone(c), *id, vt.vcpu_idx))
        })
    }

    /// Return the attached symbol table, if any.
    #[must_use]
    pub fn symbol_table(&self) -> Option<Arc<SymbolTable>> {
        self.symbols.as_ref().map(Arc::clone)
    }

    pub(crate) fn clear_vtime_turn(&self) {
        if let Some(ref vt) = self.vtime {
            vt.holds_turn.store(false, Ordering::Relaxed);
        }
    }

    /// Mark this vCPU exited in its quantum scheduler and time domain
    /// coordinator so sibling vCPUs and linked domains do not block.
    pub fn mark_vtime_exited(&self) {
        if let Some(ref vt) = self.vtime {
            vt.holds_turn.store(false, Ordering::Relaxed);
            if let Some((ref coord, domain_id)) = vt.coordinator {
                coord.exit_vcpu(domain_id, vt.vcpu_idx);
            }
            vt.sched.mark_exited(vt.vcpu_idx);
        }
    }

    fn advance_virtual_time(&mut self, insns: u64) {
        let Some(ref vt) = self.vtime else {
            return;
        };
        let clock = Arc::clone(&vt.clock);
        let sched = Arc::clone(&vt.sched);
        let holds_turn = Arc::clone(&vt.holds_turn);
        let vcpu_idx = vt.vcpu_idx;
        let cpu_freq_hz = vt.cpu_freq_hz;
        let coord = vt.coordinator.as_ref().map(|(c, id)| (Arc::clone(c), *id));

        if insns > 0 {
            if let Some((ref coordinator, domain_id)) = coord {
                let projected_ps =
                    clock.projected_ps_after_insns(insns, cpu_freq_hz);
                if coordinator
                    .safe_horizon_ps(domain_id)
                    .is_some_and(|h| projected_ps > h)
                {
                    let now_ps = clock.now_ps();
                    coordinator.wait_for_horizon(
                        domain_id,
                        now_ps,
                        projected_ps,
                        projected_ps,
                    );
                    clock.dispatch_due_events();
                }
            }
            clock.advance_by_insns_at_hz(insns, cpu_freq_hz);
        } else {
            clock.dispatch_due_events();
        }

        self.vtime_remaining = self.vtime_remaining.saturating_sub(insns);
        if self.vtime_remaining == 0 {
            self.vtime_remaining = sched.quantum_insns().max(1);
            clock.pace_to_host(|| self.should_exit());
            if let Some((ref coordinator, domain_id)) = coord {
                coordinator.sync_domain(domain_id, clock.now_ps());
                clock.dispatch_due_events();
            }
            if sched.vcpu_count() > 1 {
                holds_turn.store(false, Ordering::Relaxed);
                sched.yield_turn(vcpu_idx);
                return;
            }
        }

        if let Some((ref coordinator, domain_id)) = coord {
            if let Some(horizon_ps) = coordinator.safe_horizon_ps(domain_id) {
                let min_next_ps =
                    clock.projected_ps_after_insns(1, cpu_freq_hz);
                if min_next_ps > horizon_ps && !self.should_exit() {
                    let now_ps = clock.now_ps();
                    let desired_insns = self.vtime_remaining.max(1);
                    let desired_next_ps = clock
                        .projected_ps_after_insns(desired_insns, cpu_freq_hz);
                    coordinator.wait_for_horizon(
                        domain_id,
                        now_ps,
                        min_next_ps,
                        desired_next_ps,
                    );
                    clock.dispatch_due_events();
                }
            }
        }
    }

    /// Attach the shared platform [`SharedAtomicLock`] for cross-core/GDB
    /// LL/SC reservation tracking.
    pub fn set_atomic_lock(&mut self, lock: SharedAtomicLock) {
        self.last_res_epoch = lock.reservation_epoch();
        let waker = self.exit_request_handle();
        lock.register_peer_waker(self.cpu.owner_id(), Arc::downgrade(&waker));
        self.peer_waker_handle = Some(waker);
        self.cpu.set_atomic_lock(lock);
    }

    /// Flush writable fast-TLB tags whenever any hart has installed a new
    /// LL/LR reservation or marked a code page.
    fn sync_reservation_tlb(&mut self) {
        if let Some(lock) = self.cpu.atomic_lock() {
            let epoch = lock.reservation_epoch();
            if epoch != self.last_res_epoch {
                self.last_res_epoch = epoch;
                self.cpu.flush_fast_tlb_writes();
            }
        }
    }

    /// Replace the backing guest RAM window, flushing fast TLB, cached
    /// translation blocks overlapping the old or new RAM window, and LL/SC
    /// reservation state.
    pub fn set_ram(&mut self, block: Arc<RamBlock>, base: u64) {
        let old_base = self.cpu.ram_base_val();
        let old_end = self.cpu.ram_end_val();
        let new_end = base.saturating_add(block.size());
        self.ram_block = Arc::clone(&block);
        self.cpu.set_ram(block, base);
        self.cpu.request_tb_flush();
        if let Some(ref reg) = self.code_pages {
            reg.invalidate_phys_range(old_base, old_end);
            reg.invalidate_phys_range(base, new_end);
        }
    }

    #[inline]
    fn active_ram_block(&self) -> &Arc<RamBlock> {
        self.cpu
            .ram_window
            .as_ref()
            .map_or(&self.ram_block, |(b, _)| b)
    }

    fn run_gate_open(&self) -> bool {
        self.run_gate
            .as_ref()
            .is_none_or(|gate| gate.load(Ordering::Acquire))
    }

    fn apply_async_interrupts(&mut self) {
        if let Some(interrupts) = &self.interrupts {
            interrupts.apply_to_cpu(&mut self.cpu);
        }
    }

    fn async_pending_interrupt(&self) -> bool {
        self.interrupts
            .as_ref()
            .is_some_and(|interrupts| interrupts.pending_interrupt(&self.cpu))
    }

    fn async_has_pending_irq(&self) -> bool {
        self.interrupts
            .as_ref()
            .is_some_and(|interrupts| interrupts.has_pending_irq())
    }

    pub fn wake_waiters(&self) {
        if let Some(interrupts) = &self.interrupts {
            interrupts.wake_waiters();
        }
    }

    #[must_use]
    pub fn interrupt_state(&self) -> Option<Arc<LoongArchCpuInterruptState>> {
        self.interrupts.as_ref().map(Arc::clone)
    }

    fn wait_for_interrupt_inner(
        &self,
        extra_wake: Option<&AtomicBool>,
    ) -> bool {
        if let Some(ref vt) = self.vtime {
            let has_wake = || {
                self.pending_interrupt()
                    || self.async_has_pending_irq()
                    || self.should_exit()
                    || extra_wake
                        .is_some_and(|flag| flag.load(Ordering::Acquire))
            };
            if let Some((ref coord, domain_id)) = vt.coordinator {
                if has_wake() {
                    return !self.should_exit();
                }
                struct CoordWfiGuard<'a> {
                    sched: &'a QuantumScheduler,
                    vcpu_idx: usize,
                    coord: &'a TimeDomainCoordinator,
                    domain_id: usize,
                }
                impl Drop for CoordWfiGuard<'_> {
                    fn drop(&mut self) {
                        self.coord
                            .leave_vcpu_wfi(self.domain_id, self.vcpu_idx);
                        self.sched.leave_pause(self.vcpu_idx);
                    }
                }
                vt.holds_turn.store(false, Ordering::Relaxed);
                let wake_seq = vt.sched.enter_pause_seq(vt.vcpu_idx);
                let _guard = CoordWfiGuard {
                    sched: &vt.sched,
                    vcpu_idx: vt.vcpu_idx,
                    coord,
                    domain_id,
                };
                coord.enter_vcpu_wfi(domain_id, vt.vcpu_idx);
                let woken =
                    vt.sched.wait_paused_since(vt.vcpu_idx, wake_seq, has_wake);
                if woken {
                    return !self.should_exit();
                }
                return false;
            }
            vt.holds_turn.store(false, Ordering::Relaxed);
            let woken = vt.sched.enter_wfi(vt.vcpu_idx, has_wake);
            if woken {
                return !self.should_exit();
            }
            return false;
        }
        self.interrupts.as_ref().is_some_and(|interrupts| {
            interrupts.wait_for_irq_until(|| self.should_exit())
        })
    }

    fn handle_wfi(&mut self) -> ArchExitAction {
        self.cpu.set_halted_flag(true);
        self.apply_async_interrupts();
        if !self.cpu.pending_interrupt() {
            let tcfg = self.cpu.csr_read(CSR_TCFG);
            let tval = self.cpu.tval();
            let timer_active = tcfg & 1 != 0 && tval != 0;
            if let Some(ref vt) = self.vtime {
                if timer_active {
                    let clock = Arc::clone(&vt.clock);
                    let sched = Arc::clone(&vt.sched);
                    let cpu_freq_hz = vt.cpu_freq_hz;
                    let start_ps = clock.now_ps();
                    let deadline_ps = start_ps.saturating_add(
                        VirtualClock::ps_for_ticks(tval, cpu_freq_hz),
                    );
                    let timer_fired = Arc::new(AtomicBool::new(false));
                    let fired_cb = Arc::clone(&timer_fired);
                    let sched_cb = Arc::clone(&sched);
                    let eid = clock.event_queue().schedule_ps(
                        deadline_ps,
                        Some("loongarch-idle-timer"),
                        Arc::new(move |_| {
                            fired_cb.store(true, Ordering::Release);
                            sched_cb.wake_all();
                        }),
                    );
                    let mut halted = false;
                    while !self.cpu.pending_interrupt()
                        && !timer_fired.load(Ordering::Acquire)
                    {
                        if !self.wait_for_interrupt_inner(Some(&timer_fired)) {
                            halted = true;
                            break;
                        }
                        self.apply_async_interrupts();
                    }
                    clock.event_queue().cancel(eid);
                    if halted {
                        self.cpu.set_halted_flag(false);
                        return ArchExitAction::Halted;
                    }
                    if timer_fired.load(Ordering::Acquire) {
                        self.cpu.timer_tick(tval);
                    } else {
                        let elapsed_ps =
                            clock.now_ps().saturating_sub(start_ps);
                        let f = u128::from(cpu_freq_hz);
                        let secs = elapsed_ps / PS_PER_SEC;
                        let rem = elapsed_ps % PS_PER_SEC;
                        let elapsed_ticks = secs
                            .saturating_mul(f)
                            .saturating_add((rem * f) / PS_PER_SEC)
                            .min(u128::from(tval.saturating_sub(1)))
                            as u64;
                        if elapsed_ticks > 0 {
                            self.cpu.timer_tick(elapsed_ticks);
                        }
                    }
                } else {
                    if !self.wait_for_interrupt_inner(None) {
                        self.cpu.set_halted_flag(false);
                        return ArchExitAction::Halted;
                    }
                    self.apply_async_interrupts();
                }
            } else {
                if timer_active {
                    self.cpu.timer_tick(tval);
                }
                if !self.cpu.pending_interrupt() {
                    if !self.wait_for_interrupt_inner(None) {
                        self.cpu.set_halted_flag(false);
                        return ArchExitAction::Halted;
                    }
                    self.apply_async_interrupts();
                }
            }
        }
        self.cpu.set_halted_flag(false);
        if self.cpu.pending_interrupt() {
            loongarch_handle_interrupt(&mut self.cpu);
        }
        ArchExitAction::Continue
    }
}

impl GuestCpu for LoongArchFullSystemCpu {
    type IrContext = Context;
    type Env = Self;
    type BaseEnv = LoongArchCpu;

    fn get_pc(&self) -> u64 {
        self.cpu.pc()
    }

    fn get_flags(&self) -> u32 {
        loongarch_tb_flags(&self.cpu)
    }

    fn gen_code(&mut self, ir: &mut Context, pc: u64, max_insns: u32) -> u32 {
        self.sync_reservation_tlb();
        self.apply_async_interrupts();
        loongarch_gen_code(self, ir, pc, max_insns)
    }

    fn env_mut(&mut self) -> &mut Self::Env {
        self
    }

    fn base_env_mut(&mut self) -> &mut Self::BaseEnv {
        &mut self.cpu
    }

    fn pending_interrupt(&self) -> bool {
        self.cpu.pending_interrupt() || self.async_pending_interrupt()
    }

    fn has_pending_irq(&self) -> bool {
        self.cpu.masked_interrupt_line().is_some()
            || self.async_has_pending_irq()
            || loongarch_timer_counting(&self.cpu)
    }

    fn is_halted(&self) -> bool {
        self.cpu.is_halted()
    }

    fn set_halted(&mut self, halted: bool) {
        self.cpu.set_halted_flag(halted);
    }

    fn set_pc(&mut self, pc: u64) {
        self.apply_async_interrupts();
        self.cpu.set_pc(pc);
    }

    fn handle_interrupt(&mut self) {
        self.apply_async_interrupts();
        loongarch_handle_interrupt(&mut self.cpu);
    }

    fn handle_exception(&mut self, _cause: u64, _tval: u64) {
        loongarch_handle_exception(&mut self.cpu);
    }

    fn handle_arch_exit(&mut self, code: u64) -> ArchExitAction {
        self.apply_async_interrupts();
        match code {
            EXCP_LOONGARCH_DONE => ArchExitAction::Continue,
            EXCP_LOONGARCH_WFI => self.handle_wfi(),
            _ => ArchExitAction::Exit(code as usize),
        }
    }

    fn check_mem_fault(&mut self) -> bool {
        self.apply_async_interrupts();
        self.cpu.take_translation_fault_pending()
    }

    fn on_tb_executed(&mut self, _guest_size: u32, guest_insns: u16) {
        self.apply_async_interrupts();
        let insns = u32::from(guest_insns).max(1);
        self.cpu.timer_tick(u64::from(insns));
        self.advance_virtual_time(u64::from(guest_insns));
    }

    fn set_exit_request(&mut self) {
        self.sync_reservation_tlb();
        self.exit_slot.request_exit();
    }

    fn reset_exit_request(&mut self) {
        self.sync_reservation_tlb();
        self.apply_async_interrupts();
        if self.cpu.masked_interrupt_line().is_some()
            || self.async_has_pending_irq()
            || loongarch_timer_counting(&self.cpu)
            || self.should_exit()
        {
            self.exit_slot.request_exit();
        } else {
            self.exit_slot.reset();
            // Re-check after clearing the exit flag (Dekker's protocol) so a
            // concurrent LL reservation, newly marked code page, stop,
            // run_gate pause, or power_off cannot be missed.
            self.sync_reservation_tlb();
            if self.should_exit() {
                self.exit_slot.request_exit();
            }
        }
    }

    fn sync_reservation_tlb(&mut self) {
        LoongArchFullSystemCpu::sync_reservation_tlb(self);
    }

    fn ram_identity(&self) -> (u64, u64) {
        (self.active_ram_block().version(), self.cpu.ram_base_val())
    }

    fn last_phys_pc(&self) -> u64 {
        self.cpu.last_phys_pc_val()
    }

    fn translate_pc(&self, vpc: u64) -> u64 {
        match self.cpu.translate_address(vpc, mmu::AccessType::Fetch) {
            mmu::TlbLookupResult::Hit { pa, .. } => pa,
            _ => u64::MAX,
        }
    }

    fn should_exit(&self) -> bool {
        !self.stop_flag.load(Ordering::Acquire)
            || !self.run_gate_open()
            || !self.power_state.should_run()
    }

    fn wait_for_interrupt(&self) -> bool {
        self.wait_for_interrupt_inner(None)
    }

    fn acquire_vtime_turn(&mut self) -> bool {
        let Some(ref vt) = self.vtime else {
            return true;
        };
        if vt.holds_turn.load(Ordering::Relaxed) {
            return !self.should_exit();
        }
        let sched = Arc::clone(&vt.sched);
        let holds_turn = Arc::clone(&vt.holds_turn);
        let vcpu_idx = vt.vcpu_idx;
        let ok = sched.acquire_turn(vcpu_idx, || self.should_exit());
        if ok {
            holds_turn.store(true, Ordering::Relaxed);
        }
        ok
    }

    fn virtual_time_budget(&self) -> Option<u32> {
        let vt = self.vtime.as_ref()?;
        let mut budget = self.vtime_remaining.max(1);
        if let Some(until_ev) = vt.clock.insns_until_next_event(vt.cpu_freq_hz)
        {
            budget = budget.min(until_ev);
        }
        if let Some((ref coord, domain_id)) = vt.coordinator {
            if let Some(horizon_ps) = coord.safe_horizon_ps(domain_id) {
                let until_horizon =
                    vt.clock.max_insns_within_ps(horizon_ps, vt.cpu_freq_hz);
                budget = budget.min(until_horizon);
            }
        }
        Some(budget.max(1).min(u64::from(u32::MAX)) as u32)
    }

    fn on_func_trace(&mut self, pc: u64) {
        let Some(ref sym) = self.symbols else {
            return;
        };
        let Some(name) = sym.lookup_exact(pc) else {
            return;
        };
        let vtime_ticks = self.vtime.as_ref().map(|vt| vt.clock.ticks());
        machina_util::trace::trace_func_entry(
            self.cpu.csr_read(CSR_CPUID) as u32,
            pc,
            name,
            vtime_ticks,
        );
    }

    fn take_tb_flush_pending(&mut self) -> bool {
        self.apply_async_interrupts();
        self.cpu.take_tb_flush()
    }

    fn take_dirty_pages(&mut self) -> Vec<u64> {
        self.cpu.take_dirty_pages()
    }

    fn tracks_code_page_writes(&self) -> bool {
        self.code_pages.is_some()
    }
}

fn loongarch_tb_flags(cpu: &LoongArchCpu) -> u32 {
    let crmd = cpu.crmd();
    let plv = (crmd & CRMD_PLV_MASK) as u32 & LOONGARCH_TB_FLAG_PLV_MASK;
    let da = if crmd & CRMD_DA != 0 {
        LOONGARCH_TB_FLAG_DA
    } else {
        0
    };
    let pg = if crmd & CRMD_PG != 0 {
        LOONGARCH_TB_FLAG_PG
    } else {
        0
    };
    let fpe = if cpu.euen() & EUEN_FPE != 0 {
        LOONGARCH_TB_FLAG_FPE
    } else {
        0
    };
    plv | da | pg | fpe
}

fn loongarch_timer_counting(cpu: &LoongArchCpu) -> bool {
    cpu.csr_read(CSR_TCFG) & 1 != 0 && cpu.tval() != 0
}

fn resolve_loongarch_fetch_window(
    fs: &LoongArchFullSystemCpu,
    phys_pc: u64,
) -> Option<(Arc<RamBlock>, u64, u64, u64)> {
    let ram_block = fs.active_ram_block();
    let ram_base = fs.cpu.ram_base_val();
    let ram_size = ram_block.size();
    let ram_end = ram_base.saturating_add(ram_size);
    if phys_pc >= ram_base
        && phys_pc.checked_add(4).is_some_and(|end| end <= ram_end)
    {
        return Some((Arc::clone(ram_block), 0, ram_base, ram_size));
    }
    if let Some(ref as_) = fs.address_space {
        return as_.code_window(GPA::new(phys_pc), 4);
    }
    None
}

fn loongarch_gen_code(
    fs: &mut LoongArchFullSystemCpu,
    ir: &mut Context,
    pc: u64,
    max_insns: u32,
) -> u32 {
    machina_util::trace::trace_tb(pc, loongarch_tb_flags(&fs.cpu));
    let phys_pc = match fs.cpu.translate_address_or_exception(
        pc,
        mmu::AccessType::Fetch,
        pc,
    ) {
        Ok(pa) => pa,
        Err(vec) => {
            fs.cpu.set_pc(vec);
            fs.cpu.set_translation_fault_pending();
            return 0;
        }
    };
    fs.cpu.set_last_phys_pc(phys_pc);
    let Some((block, block_off, region_base, region_size)) =
        resolve_loongarch_fetch_window(fs, phys_pc)
    else {
        return 0;
    };
    let phys_offset = phys_pc.wrapping_sub(region_base);
    let region_remain = region_size.saturating_sub(phys_offset);
    let page_remain = TARGET_PAGE_SIZE - (phys_pc & TARGET_PAGE_OFFSET_MASK);
    let avail_bytes = region_remain.min(page_remain);
    let avail_insns = (avail_bytes / 4) as u32;
    if avail_insns == 0 {
        return 0;
    }

    let code_view = GuestCodeView::from_ram_window(
        block,
        block_off.saturating_add(phys_offset),
        pc,
        avail_bytes,
    );
    let cfg = LoongArchCfg::default();
    let mut ctx = LoongArchDisasContext::new(pc, code_view, cfg);
    ctx.base.max_insns = max_insns.min(LOONGARCH_MAX_TB_INSNS).min(avail_insns);

    if ir.nb_globals() == 0 {
        LoongArchTranslator::init_disas_context(&mut ctx, ir);
    } else {
        ctx.bind_existing_globals(ir);
    }
    LoongArchTranslator::tb_start(&mut ctx, ir);

    loop {
        LoongArchTranslator::insn_start(&mut ctx, ir);
        LoongArchTranslator::translate_insn(&mut ctx, ir);
        if ctx.base.is_jmp != DisasJumpType::Next {
            break;
        }
        if (ctx.base.pc_next & TARGET_PAGE_MASK) != (pc & TARGET_PAGE_MASK) {
            ctx.base.is_jmp = DisasJumpType::TooMany;
            break;
        }
        if ctx.base.num_insns >= ctx.base.max_insns {
            ctx.base.is_jmp = DisasJumpType::TooMany;
            break;
        }
    }

    LoongArchTranslator::tb_stop(&mut ctx, ir);
    ctx.base.num_insns * 4
}

fn loongarch_handle_interrupt(cpu: &mut LoongArchCpu) {
    let Some(irq) = cpu.pending_interrupt_line() else {
        return;
    };
    machina_util::trace::trace_exception(0, cpu.pc());
    let vec = machina_guest_loongarch::loongarch::trans::helpers
        ::loongarch_helper_raise_exception(
            cpu,
            0, // ECODE_INT
            0,
        );
    cpu.set_pc(cpu.external_interrupt_vector(irq, vec));
}

fn loongarch_handle_exception(cpu: &mut LoongArchCpu) {
    // LoongArch EXCP_UNDEF -> raise INE (illegal instruction).
    machina_util::trace::trace_exception(0x0D, cpu.pc());
    let vec = machina_guest_loongarch::loongarch::trans::helpers
        ::loongarch_helper_raise_exception(
            cpu,
            0x0D, // ECODE_INE
            0,
        );
    cpu.set_pc(vec);
}

fn translate_for_helper(
    fs: &mut LoongArchFullSystemCpu,
    gva: u64,
    access: mmu::AccessType,
    size: u32,
) -> Option<u64> {
    let fault_pc = fs.cpu.fault_pc_val();
    let pa = match fs.cpu.translate_address_or_exception(gva, access, fault_pc)
    {
        Ok(pa) => pa,
        Err(vector) => {
            fs.cpu.set_pc(vector);
            fs.cpu.set_memory_fault_pending(fault_pc);
            return None;
        }
    };

    let addend = helper_fast_tlb_addend(fs, gva, pa, size);
    fs.cpu
        .fill_fast_tlb_for_translation(gva, access, pa, addend);
    let phys_page = pa >> 12;
    let must_trap_writes = fs
        .cpu
        .atomic_lock()
        .is_some_and(|lock| lock.is_page_reserved(phys_page))
        || fs
            .code_pages
            .as_ref()
            .is_some_and(|reg| reg.is_code_page(phys_page));
    if must_trap_writes {
        fs.cpu.clear_fast_tlb_write_tag(gva);
    }
    Some(pa)
}

fn helper_fast_tlb_addend(
    fs: &LoongArchFullSystemCpu,
    gva: u64,
    pa: u64,
    _size: u32,
) -> usize {
    let pa_page = pa & mmu::FAST_TLB_PAGE_MASK;
    if let Some(ref as_) = fs.address_space {
        if as_.has_non_ram_in_range(GPA::new(pa_page), TARGET_PAGE_SIZE) {
            return mmu::FAST_TLB_MMIO_ADDEND;
        }
    }
    let ram_base = fs.cpu.ram_base_val();
    let ram_end = fs.cpu.ram_end_val();
    if pa_page >= ram_base
        && pa_page
            .checked_add(TARGET_PAGE_SIZE)
            .is_some_and(|end| end <= ram_end)
    {
        return fs
            .cpu
            .guest_base_val()
            .wrapping_add(pa_page)
            .wrapping_sub(gva & mmu::FAST_TLB_PAGE_MASK)
            as usize;
    }
    mmu::FAST_TLB_MMIO_ADDEND
}

fn read_phys_sized(fs: &LoongArchFullSystemCpu, pa: u64, size: u32) -> u64 {
    let _guard = fs
        .cpu
        .atomic_lock()
        .filter(|lock| lock.has_active_reservations())
        .and_then(|lock| lock.lock_if_not_held());
    if let Some(ref as_) = fs.address_space {
        if as_.is_non_ram_mapped(GPA::new(pa), size) {
            return as_.read(GPA::new(pa), size);
        }
    }
    let ram_base = fs.cpu.ram_base_val();
    let ram_end = fs.cpu.ram_end_val();
    if pa >= ram_base
        && pa
            .checked_add(u64::from(size))
            .is_some_and(|end| end <= ram_end)
    {
        fs.active_ram_block()
            .read_atomic(pa - ram_base, size)
            .unwrap_or(0)
    } else if let Some(ref as_) = fs.address_space {
        as_.read(GPA::new(pa), size)
    } else {
        0
    }
}

fn read_phys_bytes(fs: &LoongArchFullSystemCpu, pa: u64, size: u32) -> u64 {
    let mut val = 0_u64;
    for i in 0..size {
        val |= (read_phys_sized(fs, pa.wrapping_add(u64::from(i)), 1) & 0xff)
            << (i * 8);
    }
    val
}

fn record_code_page_write(fs: &mut LoongArchFullSystemCpu, pa: u64) {
    let page = pa >> 12;
    if fs
        .code_pages
        .as_ref()
        .is_some_and(|reg| reg.is_code_page(page))
    {
        fs.cpu.record_dirty_page(page);
    }
}

fn write_phys_sized(
    fs: &mut LoongArchFullSystemCpu,
    pa: u64,
    val: u64,
    size: u32,
) {
    let atomic_lock = fs.cpu.atomic_lock().cloned();
    let _guard = atomic_lock
        .as_deref()
        .filter(|lock| lock.has_active_reservations())
        .and_then(|lock| lock.lock_if_not_held());
    if let Some(ref as_) = fs.address_space {
        if as_.is_non_ram_mapped(GPA::new(pa), size) {
            as_.write(GPA::new(pa), size, val);
            record_code_page_write(fs, pa);
            if let Some(ref lock) = atomic_lock {
                lock.invalidate_range(pa, size as usize);
            }
            return;
        }
    }
    let ram_base = fs.cpu.ram_base_val();
    let ram_end = fs.cpu.ram_end_val();
    if pa >= ram_base
        && pa
            .checked_add(u64::from(size))
            .is_some_and(|end| end <= ram_end)
    {
        let _ = fs.active_ram_block().write_atomic(pa - ram_base, size, val);
        record_code_page_write(fs, pa);
    } else if let Some(ref as_) = fs.address_space {
        as_.write(GPA::new(pa), size, val);
        record_code_page_write(fs, pa);
    }
    if let Some(ref lock) = atomic_lock {
        lock.invalidate_range(pa, size as usize);
    }
}

fn write_phys_bytes(
    fs: &mut LoongArchFullSystemCpu,
    pa: u64,
    val: u64,
    size: u32,
) {
    for i in 0..size {
        write_phys_sized(
            fs,
            pa.wrapping_add(u64::from(i)),
            (val >> (i * 8)) & 0xff,
            1,
        );
    }
}

fn split_page_access(gva: u64, size: u32) -> Option<(u32, u64, u32)> {
    if size == 0 {
        return None;
    }
    let offset = gva & TARGET_PAGE_OFFSET_MASK;
    if offset + u64::from(size) <= TARGET_PAGE_SIZE {
        return None;
    }
    let first_len = (TARGET_PAGE_SIZE - offset) as u32;
    let second_gva = gva.wrapping_add(u64::from(first_len));
    Some((first_len, second_gva, size - first_len))
}

pub fn loongarch_mem_read(
    fs: &mut LoongArchFullSystemCpu,
    gva: u64,
    size: u32,
) -> u64 {
    let Some(pa) = translate_for_helper(fs, gva, mmu::AccessType::Load, size)
    else {
        return 0;
    };
    let Some((first_len, second_gva, second_len)) =
        split_page_access(gva, size)
    else {
        return read_phys_sized(fs, pa, size);
    };
    let Some(second_pa) =
        translate_for_helper(fs, second_gva, mmu::AccessType::Load, second_len)
    else {
        return 0;
    };

    read_phys_bytes(fs, pa, first_len)
        | (read_phys_bytes(fs, second_pa, second_len) << (first_len * 8))
}

pub fn loongarch_mem_write(
    fs: &mut LoongArchFullSystemCpu,
    gva: u64,
    val: u64,
    size: u32,
) {
    let Some(pa) = translate_for_helper(fs, gva, mmu::AccessType::Store, size)
    else {
        return;
    };
    let Some((first_len, second_gva, second_len)) =
        split_page_access(gva, size)
    else {
        write_phys_sized(fs, pa, val, size);
        return;
    };
    let Some(second_pa) = translate_for_helper(
        fs,
        second_gva,
        mmu::AccessType::Store,
        second_len,
    ) else {
        return;
    };

    write_phys_bytes(fs, pa, val, first_len);
    write_phys_bytes(fs, second_pa, val >> (first_len * 8), second_len);
}
