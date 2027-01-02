//! Full-system AArch64 CPU wrapper implementing [`GuestCpu`], SoftMMU
//! memory helpers, WFI/virtual-time support, and PSCI power-control hooks.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use machina_accel::exec::consistency::{CodePageRegistry, SharedAtomicLock};
use machina_accel::exec::ExitFlagSlot;
use machina_accel::ir::context::Context;
use machina_accel::ir::tb::{
    EXCP_AARCH64_DONE, EXCP_AARCH64_PSCI, EXCP_AARCH64_WFI,
};
use machina_accel::softmmu::SoftMmuConfig;
use machina_accel::{ArchExitAction, GuestCpu};
use machina_core::address::GPA;
use machina_core::time_domain::TimeDomainCoordinator;
use machina_core::vtime::{
    QuantumScheduler, VirtualClock, PS_PER_NS, PS_PER_SEC,
};
use machina_guest_aarch64::aarch64::cpu::{
    Aarch64Cpu, Aarch64CpuInterruptState, PsciAction, FAST_TLB_PTR_OFFSET,
    FAULT_PC_OFFSET, MEM_FAULT_CAUSE_OFFSET, PSTATE_DAIF_MASK, PSTATE_EL_SHIFT,
    PSTATE_I, PSTATE_SPSEL,
};
use machina_guest_aarch64::aarch64::exception::{
    EC_DABT_CUR, EC_DABT_LOW, EC_IABT_CUR, EC_IABT_LOW, VEC_CUR_SPX_IRQ,
    VEC_LOW_A64_IRQ,
};
use machina_guest_aarch64::aarch64::mmu::{
    self, AccessType, MmuRegs, FAST_TLB_INVALID, FAST_TLB_MMIO_ADDEND,
    FAST_TLB_PAGE_MASK, FAST_TLB_SIZE,
};
use machina_guest_aarch64::aarch64::trans::{
    Aarch64DisasContext, Aarch64Translator,
};
use machina_guest_aarch64::{DisasJumpType, TranslatorOps};
use machina_memory::address_space::AddressSpace;
use machina_memory::ram::{GuestCodeView, RamBlock};
use machina_util::symbols::SymbolTable;

use crate::power::CpuPowerState;

const TARGET_PAGE_SIZE: u64 = 0x1000;
const TARGET_PAGE_MASK: u64 = !(TARGET_PAGE_SIZE - 1);
const TARGET_PAGE_OFFSET_MASK: u64 = TARGET_PAGE_SIZE - 1;
const AARCH64_MAX_TB_INSNS: u32 = 64;

/// Callback fired on PSCI `SYSTEM_OFF` (`0`) or `SYSTEM_RESET` (`1`).
pub type PsciPowerCallback = Arc<dyn Fn(u32) + Send + Sync>;

/// Callback fired on PSCI `CPU_ON_64` `(target_mpidr, entry_pc, context_id)`.
/// Returns a PSCI status code (`0` success, `-2` invalid, `-4` already on).
pub type PsciCpuOnCallback = Arc<dyn Fn(u64, u64, u64) -> i64 + Send + Sync>;

/// Wall-clock driver that advances a machine's shared [`VirtualClock`] in
/// real-time mode (when deterministic virtual time is not enabled) so
/// `ClockSource`-based timers progress and fire interrupts smoothly.
pub struct RealtimeClockSync {
    clock: Arc<VirtualClock>,
    origin: Instant,
    last_synced_ns: AtomicU64,
}

impl RealtimeClockSync {
    /// Create a real-time sync handle attached to `clock`.
    #[must_use]
    pub fn new(clock: Arc<VirtualClock>) -> Self {
        Self {
            clock,
            origin: Instant::now(),
            last_synced_ns: AtomicU64::new(0),
        }
    }

    /// Advance the backing clock by any newly elapsed wall-clock nanoseconds.
    pub fn sync(&self) {
        let elapsed_ns =
            self.origin.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        let prev = self.last_synced_ns.load(Ordering::Acquire);
        if elapsed_ns <= prev {
            return;
        }
        if self
            .last_synced_ns
            .compare_exchange(
                prev,
                elapsed_ns,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            let delta_ns = elapsed_ns - prev;
            let delta_ps = u128::from(delta_ns).saturating_mul(PS_PER_NS);
            let _ = self.clock.advance_ps(delta_ps);
        }
    }
}

#[must_use]
pub fn aarch64_mem_read_addr() -> u64 {
    machina_accel::jit_helper!(Aarch64FullSystemCpu, aarch64_mem_read, load)
}

#[must_use]
pub fn aarch64_mem_write_addr() -> u64 {
    machina_accel::jit_helper!(Aarch64FullSystemCpu, aarch64_mem_write, store)
}

#[must_use]
pub fn aarch64_soft_mmu_config() -> SoftMmuConfig {
    SoftMmuConfig {
        tlb_ptr_offset: FAST_TLB_PTR_OFFSET,
        entry_size: mmu::fast_tlb_offsets::ENTRY_SIZE,
        addr_read_off: mmu::fast_tlb_offsets::ADDR_READ,
        addr_write_off: mmu::fast_tlb_offsets::ADDR_WRITE,
        addend_off: mmu::fast_tlb_offsets::ADDEND,
        index_mask: (FAST_TLB_SIZE - 1) as u64,
        load_helper: aarch64_mem_read_addr(),
        store_helper: aarch64_mem_write_addr(),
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

/// Full-system AArch64 CPU wrapper (`#[repr(C)]` with `cpu` at offset 0).
#[repr(C)]
pub struct Aarch64FullSystemCpu {
    pub cpu: Aarch64Cpu,
    ram_block: Arc<RamBlock>,
    ram_base: u64,
    fetch_scratch: Arc<RamBlock>,
    address_space: Option<Arc<AddressSpace>>,
    code_pages: Option<Arc<CodePageRegistry>>,
    stop_flag: Arc<AtomicBool>,
    run_gate: Option<Arc<AtomicBool>>,
    power_state: Arc<CpuPowerState>,
    interrupts: Option<Arc<Aarch64CpuInterruptState>>,
    psci_power_cb: Option<PsciPowerCallback>,
    psci_cpu_on_cb: Option<PsciCpuOnCallback>,
    realtime_clock: Option<Arc<RealtimeClockSync>>,
    rt_tb_counter: u32,
    exit_slot: ExitFlagSlot,
    dirty_pages: Vec<u64>,
    last_phys_pc: u64,
    translation_fault_pending: bool,
    vtime: Option<VtimeBinding>,
    vtime_remaining: u64,
    symbols: Option<Arc<SymbolTable>>,
}

impl Drop for Aarch64FullSystemCpu {
    fn drop(&mut self) {
        if self.vtime.is_some() {
            if let Some(ref intr) = self.interrupts {
                intr.set_wake_hook(None);
            }
        }
        if let Some(ref vt) = self.vtime {
            if vt.holds_turn.swap(false, Ordering::Relaxed) {
                vt.sched.yield_turn(vt.vcpu_idx);
            }
            vt.sched.mark_exited(vt.vcpu_idx);
        }
    }
}

impl Aarch64FullSystemCpu {
    #[must_use]
    pub fn new(
        mut cpu: Aarch64Cpu,
        ram: Arc<RamBlock>,
        ram_base: u64,
        address_space: Option<Arc<AddressSpace>>,
        stop_flag: Arc<AtomicBool>,
    ) -> Self {
        let exit_slot = cpu.exit_slot.clone();
        cpu.guest_base = (ram.host_addr() as u64).wrapping_sub(ram_base);
        Self {
            cpu,
            ram_block: ram,
            ram_base,
            fetch_scratch: Arc::new(RamBlock::new(TARGET_PAGE_SIZE)),
            address_space,
            code_pages: None,
            stop_flag,
            run_gate: None,
            power_state: Arc::new(CpuPowerState::new_powered_on()),
            interrupts: None,
            psci_power_cb: None,
            psci_cpu_on_cb: None,
            realtime_clock: None,
            rt_tb_counter: 0,
            exit_slot,
            dirty_pages: Vec::new(),
            last_phys_pc: 0,
            translation_fault_pending: false,
            vtime: None,
            vtime_remaining: 0,
            symbols: None,
        }
    }

    #[must_use]
    pub fn new_with_interrupts(
        cpu: Aarch64Cpu,
        ram: Arc<RamBlock>,
        ram_base: u64,
        address_space: Option<Arc<AddressSpace>>,
        stop_flag: Arc<AtomicBool>,
        interrupts: Arc<Aarch64CpuInterruptState>,
    ) -> Self {
        let mut s = Self::new(cpu, ram, ram_base, address_space, stop_flag);
        s.interrupts = Some(interrupts);
        s
    }

    pub fn set_psci_power_callback(&mut self, cb: PsciPowerCallback) {
        self.psci_power_cb = Some(cb);
    }

    pub fn set_psci_cpu_on_callback(&mut self, cb: PsciCpuOnCallback) {
        self.psci_cpu_on_cb = Some(cb);
    }

    pub fn set_realtime_clock(&mut self, rt: Arc<RealtimeClockSync>) {
        self.realtime_clock = Some(rt);
    }

    pub fn set_run_gate(&mut self, run_gate: Option<Arc<AtomicBool>>) {
        self.run_gate = run_gate;
    }

    pub fn set_power_state(&mut self, power_state: Arc<CpuPowerState>) {
        self.power_state = power_state;
    }

    #[must_use]
    pub fn power_state(&self) -> Arc<CpuPowerState> {
        Arc::clone(&self.power_state)
    }

    #[must_use]
    pub fn interrupt_state(&self) -> Option<Arc<Aarch64CpuInterruptState>> {
        self.interrupts.as_ref().map(Arc::clone)
    }

    #[must_use]
    pub fn exit_request_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        self.exit_slot.callback()
    }

    pub(crate) fn apply_power_on_entry(
        &mut self,
        entry_pc: u64,
        opaque: Option<u64>,
    ) {
        self.cpu.pc = entry_pc;
        if let Some(ctx_id) = opaque {
            self.cpu.xregs[0] = ctx_id;
            self.cpu.pstate =
                (1 << PSTATE_EL_SHIFT) | PSTATE_SPSEL | PSTATE_DAIF_MASK;
            self.cpu.sctlr_el1 &= !1;
            self.cpu.flush_tlb();
        }
        self.cpu.halted.store(false, Ordering::Release);
        self.translation_fault_pending = false;
    }

    pub fn set_code_pages_registry(&mut self, registry: Arc<CodePageRegistry>) {
        self.code_pages = Some(registry);
    }

    pub fn set_atomic_lock(&mut self, lock: SharedAtomicLock) {
        self.cpu.atomic_lock = Some(lock);
    }

    pub fn set_symbol_table(&mut self, symbols: Arc<SymbolTable>) {
        self.symbols = Some(symbols);
    }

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

    pub fn set_time_domain_coordinator(
        &mut self,
        coordinator: Arc<TimeDomainCoordinator>,
        domain_id: usize,
    ) {
        if let Some(ref mut vt) = self.vtime {
            vt.coordinator = Some((coordinator, domain_id));
        }
    }

    #[must_use]
    pub fn vtime_sched(&self) -> Option<(Arc<QuantumScheduler>, usize)> {
        self.vtime
            .as_ref()
            .map(|vt| (Arc::clone(&vt.sched), vt.vcpu_idx))
    }

    #[must_use]
    pub fn vtime_coordinator(
        &self,
    ) -> Option<(Arc<TimeDomainCoordinator>, usize, usize)> {
        self.vtime.as_ref().and_then(|vt| {
            vt.coordinator
                .as_ref()
                .map(|(c, d)| (Arc::clone(c), *d, vt.vcpu_idx))
        })
    }

    #[must_use]
    pub fn quantum_scheduler(&self) -> Option<Arc<QuantumScheduler>> {
        self.vtime.as_ref().map(|vt| Arc::clone(&vt.sched))
    }

    pub fn clear_vtime_turn(&self) {
        if let Some(ref vt) = self.vtime {
            if vt.holds_turn.swap(false, Ordering::Relaxed) {
                vt.sched.yield_turn(vt.vcpu_idx);
            }
        }
    }

    fn should_exit(&self) -> bool {
        !self.stop_flag.load(Ordering::Acquire)
            || !self.power_state.should_run()
            || self
                .run_gate
                .as_ref()
                .is_some_and(|g| !g.load(Ordering::Acquire))
    }

    fn read_phys_u64_for_walk(&self, pa: u64) -> Option<u64> {
        Some(read_phys_sized(self, pa, 8))
    }

    fn mmu_regs(&self) -> MmuRegs {
        MmuRegs {
            sctlr_el1: self.cpu.sctlr_el1,
            tcr_el1: self.cpu.tcr_el1,
            ttbr0_el1: self.cpu.ttbr0_el1,
            ttbr1_el1: self.cpu.ttbr1_el1,
        }
    }

    fn translate_or_fault(
        &mut self,
        vaddr: u64,
        access: AccessType,
        fault_pc: u64,
    ) -> Option<u64> {
        let el = self.cpu.current_el();
        let regs = self.mmu_regs();
        match mmu::translate_vaddr(vaddr, access, el, regs, |pa| {
            self.read_phys_u64_for_walk(pa)
        }) {
            Ok(res) => Some(res.paddr),
            Err(fault) => {
                let is_insn = access == AccessType::Execute;
                let ec = match (el, is_insn) {
                    (0, true) => EC_IABT_LOW,
                    (_, true) => EC_IABT_CUR,
                    (0, false) => EC_DABT_LOW,
                    (_, false) => EC_DABT_CUR,
                };
                let iss = fault.fsc | if fault.is_write { 1 << 6 } else { 0 };
                machina_util::trace::trace_exception(
                    u64::from(ec) | (u64::from(iss) << 32),
                    vaddr,
                );
                let vec = self.cpu.deliver_exception(
                    ec,
                    iss,
                    Some(vaddr),
                    false,
                    fault_pc,
                );
                self.cpu.pc = vec;
                None
            }
        }
    }

    fn fill_fast_tlb(&mut self, gva: u64, access: AccessType, pa: u64) {
        let idx = ((gva >> 12) as usize) & (FAST_TLB_SIZE - 1);
        let vpn = gva & FAST_TLB_PAGE_MASK;
        let pa_page = pa & FAST_TLB_PAGE_MASK;
        let is_mmio = self
            .address_space
            .as_ref()
            .is_some_and(|a| a.has_non_ram_in_range(GPA::new(pa_page), 0x1000));
        let ram_end = self.ram_base.saturating_add(self.ram_block.size());
        let in_ram = !is_mmio
            && pa_page >= self.ram_base
            && pa_page
                .checked_add(TARGET_PAGE_SIZE)
                .is_some_and(|end| end <= ram_end);
        let addend = if in_ram {
            self.cpu.guest_base.wrapping_add(pa_page).wrapping_sub(vpn)
        } else {
            FAST_TLB_MMIO_ADDEND
        };

        let phys_page = pa >> 12;
        let trap_writes = self
            .code_pages
            .as_ref()
            .is_some_and(|reg| reg.is_code_page(phys_page))
            || self
                .cpu
                .atomic_lock
                .as_ref()
                .is_some_and(|lock| lock.is_page_reserved(phys_page));

        let entry = &mut self.cpu.fast_tlb[idx];
        if !in_ram {
            entry.addr_read = FAST_TLB_INVALID;
            entry.addr_write = FAST_TLB_INVALID;
            entry.addend = FAST_TLB_MMIO_ADDEND;
            entry.dirty = 0;
            return;
        }
        entry.addend = addend;
        entry.addr_read = vpn;
        entry.addr_write = if access == AccessType::Write && !trap_writes {
            vpn
        } else {
            FAST_TLB_INVALID
        };
        entry.dirty = 0;
    }

    fn handle_wfi(&mut self) -> ArchExitAction {
        if self.should_exit() {
            return ArchExitAction::Halted;
        }
        if self.pending_wfi_wakeup() {
            return ArchExitAction::Continue;
        }
        if let Some(ref vt) = self.vtime {
            let clock = Arc::clone(&vt.clock);
            let sched = Arc::clone(&vt.sched);
            let vcpu_idx = vt.vcpu_idx;
            if vt.holds_turn.swap(false, Ordering::Relaxed) {
                sched.yield_turn(vcpu_idx);
            }
            let _ = clock.warp_to_next_event();
            if self.pending_wfi_wakeup() || self.should_exit() {
                return ArchExitAction::Continue;
            }
            let _ = sched.enter_wfi(vcpu_idx, || {
                self.pending_wfi_wakeup() || self.should_exit()
            });
            return ArchExitAction::Continue;
        }
        if let Some(ref rt) = self.realtime_clock {
            rt.sync();
            if self.pending_wfi_wakeup() || self.should_exit() {
                return ArchExitAction::Continue;
            }
        }
        if let Some(ref intr) = self.interrupts {
            intr.wait_wfi_timeout(Duration::from_millis(10));
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
        if let Some(ref rt) = self.realtime_clock {
            rt.sync();
        }
        ArchExitAction::Continue
    }
}

impl GuestCpu for Aarch64FullSystemCpu {
    type IrContext = Context;
    type Env = Aarch64FullSystemCpu;
    type BaseEnv = Aarch64Cpu;

    fn get_pc(&self) -> u64 {
        self.cpu.pc
    }

    fn get_flags(&self) -> u32 {
        let el = u32::from(self.cpu.current_el());
        let mmu_on = u32::from((self.cpu.sctlr_el1 & 1) != 0) << 2;
        el | mmu_on
    }

    fn gen_code(&mut self, ir: &mut Context, pc: u64, max_insns: u32) -> u32 {
        machina_util::trace::trace_tb(pc, self.get_flags());
        self.cpu.refresh_fast_tlb_ptr();
        let Some(phys_pc) =
            self.translate_or_fault(pc, AccessType::Execute, pc)
        else {
            self.translation_fault_pending = true;
            return 0;
        };
        self.last_phys_pc = phys_pc;
        let (code_view, avail_insns) =
            if let Some((block, block_off, region_base, region_size)) =
                resolve_fetch_window(self, phys_pc)
            {
                let phys_offset = phys_pc.wrapping_sub(region_base);
                let region_remain = region_size.saturating_sub(phys_offset);
                let page_remain =
                    TARGET_PAGE_SIZE - (phys_pc & TARGET_PAGE_OFFSET_MASK);
                let avail_bytes = region_remain.min(page_remain);
                let avail_insns = (avail_bytes / 4) as u32;
                if avail_insns == 0 {
                    return 0;
                }
                (
                    GuestCodeView::from_ram_window(
                        block,
                        block_off.saturating_add(phys_offset),
                        pc,
                        avail_bytes,
                    ),
                    avail_insns,
                )
            } else if let Some(ref as_) = self.address_space {
                // Fallback for ROM / CFI flash (MMIO-backed instruction fetch).
                let page_remain =
                    TARGET_PAGE_SIZE - (phys_pc & TARGET_PAGE_OFFSET_MASK);
                let fetch_insns = (page_remain / 4)
                    .min(u64::from(max_insns.min(AARCH64_MAX_TB_INSNS)))
                    as u32;
                if fetch_insns == 0 {
                    return 0;
                }
                for i in 0..u64::from(fetch_insns) {
                    let word =
                        as_.read(GPA::new(phys_pc.wrapping_add(i * 4)), 4);
                    let _ = self.fetch_scratch.write_atomic(i * 4, 4, word);
                }
                (
                    GuestCodeView::from_ram_window(
                        Arc::clone(&self.fetch_scratch),
                        0,
                        pc,
                        u64::from(fetch_insns) * 4,
                    ),
                    fetch_insns,
                )
            } else {
                return 0;
            };
        let mut ctx = Aarch64DisasContext::new(pc, code_view);
        ctx.base.max_insns =
            max_insns.min(AARCH64_MAX_TB_INSNS).min(avail_insns);

        if ir.nb_globals() == 0 {
            Aarch64Translator::init_disas_context(&mut ctx, ir);
        } else {
            ctx.bind_existing_globals(ir);
        }
        Aarch64Translator::tb_start(&mut ctx, ir);
        loop {
            Aarch64Translator::insn_start(&mut ctx, ir);
            Aarch64Translator::translate_insn(&mut ctx, ir);
            if ctx.base.is_jmp != DisasJumpType::Next {
                break;
            }
            if (ctx.base.pc_next & TARGET_PAGE_MASK) != (pc & TARGET_PAGE_MASK)
            {
                ctx.base.is_jmp = DisasJumpType::TooMany;
                break;
            }
            if ctx.base.num_insns >= ctx.base.max_insns {
                ctx.base.is_jmp = DisasJumpType::TooMany;
                break;
            }
        }
        Aarch64Translator::tb_stop(&mut ctx, ir);
        ctx.base.num_insns * 4
    }

    fn env_mut(&mut self) -> &mut Aarch64FullSystemCpu {
        self
    }

    fn base_env_mut(&mut self) -> &mut Aarch64Cpu {
        &mut self.cpu
    }

    fn pending_interrupt(&self) -> bool {
        let irq_pending =
            self.interrupts.as_ref().is_some_and(|i| i.irq_pending());
        irq_pending && (self.cpu.pstate & PSTATE_I) == 0
    }

    fn pending_wfi_wakeup(&self) -> bool {
        self.interrupts.as_ref().is_some_and(|i| i.any_pending())
    }

    fn has_pending_irq(&self) -> bool {
        self.pending_wfi_wakeup()
    }

    fn is_halted(&self) -> bool {
        self.cpu.halted.load(Ordering::Acquire) || self.should_exit()
    }

    fn set_halted(&mut self, halted: bool) {
        self.cpu.halted.store(halted, Ordering::Release);
    }

    fn privilege_level(&self) -> u8 {
        self.cpu.current_el()
    }

    fn set_pc(&mut self, pc: u64) {
        self.cpu.pc = pc;
    }

    fn handle_interrupt(&mut self) {
        if !self.pending_interrupt() {
            return;
        }
        let from_el = self.cpu.current_el();
        let ret_pc = self.cpu.pc;
        self.cpu.spsr_el1 = self.cpu.pstate;
        self.cpu.elr_el1 = ret_pc;
        self.cpu.switch_sp_mode(1, true);
        if from_el != 1 {
            self.cpu.flush_tlb();
        }
        self.cpu.pstate = (self.cpu.pstate & !0x03CD) | 0x03C5;
        let vec_off = if from_el == 0 {
            VEC_LOW_A64_IRQ
        } else {
            VEC_CUR_SPX_IRQ
        };
        self.cpu.pc = self.cpu.vbar_el1.wrapping_add(vec_off);
    }

    fn handle_arch_exit(&mut self, code: u64) -> ArchExitAction {
        match code {
            EXCP_AARCH64_DONE => ArchExitAction::Continue,
            EXCP_AARCH64_WFI => self.handle_wfi(),
            EXCP_AARCH64_PSCI => {
                let action = self.cpu.psci_action;
                self.cpu.psci_action = PsciAction::None;
                match action {
                    PsciAction::SystemOff => {
                        if let Some(ref cb) = self.psci_power_cb {
                            cb(0);
                        }
                        self.cpu.halted.store(true, Ordering::Release);
                        ArchExitAction::Halted
                    }
                    PsciAction::SystemReset => {
                        if let Some(ref cb) = self.psci_power_cb {
                            cb(1);
                        }
                        self.cpu.halted.store(true, Ordering::Release);
                        ArchExitAction::Halted
                    }
                    PsciAction::CpuOff => {
                        self.power_state.power_off();
                        ArchExitAction::Halted
                    }
                    PsciAction::CpuOn {
                        target_mpidr,
                        entry_pc,
                        context_id,
                    } => {
                        let rc =
                            self.psci_cpu_on_cb.as_ref().map_or(-2i64, |cb| {
                                cb(target_mpidr, entry_pc, context_id)
                            });
                        self.cpu.xregs[0] = rc as u64;
                        ArchExitAction::Continue
                    }
                    PsciAction::None => ArchExitAction::Continue,
                }
            }
            other => ArchExitAction::Exit(other as usize),
        }
    }

    fn tlb_flush(&mut self) {
        self.cpu.flush_tlb();
    }

    fn set_exit_request(&mut self) {
        self.exit_slot.request_exit();
    }

    fn reset_exit_request(&mut self) {
        self.exit_slot.reset();
    }

    fn ram_identity(&self) -> (u64, u64) {
        (self.ram_block.version(), self.ram_base)
    }

    fn last_phys_pc(&self) -> u64 {
        self.last_phys_pc
    }

    fn translate_pc(&self, vpc: u64) -> u64 {
        if (self.cpu.sctlr_el1 & 1) == 0 {
            return vpc;
        }
        let regs = self.mmu_regs();
        mmu::translate_vaddr(
            vpc,
            AccessType::Execute,
            self.cpu.current_el(),
            regs,
            |pa| self.read_phys_u64_for_walk(pa),
        )
        .map_or(u64::MAX, |r| r.paddr)
    }

    fn check_mem_fault(&mut self) -> bool {
        let was =
            self.translation_fault_pending || self.cpu.mem_fault_cause != 0;
        self.translation_fault_pending = false;
        self.cpu.mem_fault_cause = 0;
        self.cpu.fault_pc = 0;
        was
    }

    fn on_tb_executed(&mut self, _guest_size: u32, guest_insns: u16) {
        let insns = u64::from(guest_insns);
        let Some(ref vt) = self.vtime else {
            if let Some(ref rt) = self.realtime_clock {
                self.rt_tb_counter = self.rt_tb_counter.wrapping_add(1);
                if (self.rt_tb_counter & 0x3F) == 0 {
                    rt.sync();
                }
            }
            return;
        };
        if insns > 0 {
            let delta_ps = ((u128::from(insns) * PS_PER_SEC)
                / u128::from(vt.cpu_freq_hz))
            .max(1);
            vt.clock.advance_ps(delta_ps);
        }
        if insns >= self.vtime_remaining {
            self.vtime_remaining = vt.sched.quantum_insns().max(1);
            if vt.holds_turn.swap(false, Ordering::Relaxed) {
                vt.sched.yield_turn(vt.vcpu_idx);
            }
        } else {
            self.vtime_remaining -= insns;
        }
    }

    fn take_tb_flush_pending(&mut self) -> bool {
        let flush = self.cpu.tlb_flush_pending;
        if flush {
            self.cpu.flush_tlb();
        }
        flush
    }

    fn take_dirty_pages(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.dirty_pages)
    }

    fn tracks_code_page_writes(&self) -> bool {
        self.code_pages.is_some()
    }

    fn should_exit(&self) -> bool {
        Aarch64FullSystemCpu::should_exit(self)
    }

    fn acquire_vtime_turn(&mut self) -> bool {
        let Some(ref vt) = self.vtime else {
            return !self.should_exit();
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
}

fn resolve_fetch_window(
    fs: &Aarch64FullSystemCpu,
    phys_pc: u64,
) -> Option<(Arc<RamBlock>, u64, u64, u64)> {
    let ram_end = fs.ram_base.saturating_add(fs.ram_block.size());
    if phys_pc >= fs.ram_base
        && phys_pc.checked_add(4).is_some_and(|end| end <= ram_end)
    {
        return Some((
            Arc::clone(&fs.ram_block),
            0,
            fs.ram_base,
            fs.ram_block.size(),
        ));
    }
    if let Some(ref as_) = fs.address_space {
        return as_.code_window(GPA::new(phys_pc), 4);
    }
    None
}

fn read_phys_sized(fs: &Aarch64FullSystemCpu, pa: u64, size: u32) -> u64 {
    if let Some(ref as_) = fs.address_space {
        if as_.is_non_ram_mapped(GPA::new(pa), size) {
            return as_.read(GPA::new(pa), size);
        }
    }
    let ram_end = fs.ram_base.saturating_add(fs.ram_block.size());
    if pa >= fs.ram_base
        && pa
            .checked_add(u64::from(size))
            .is_some_and(|end| end <= ram_end)
    {
        fs.ram_block
            .read_atomic(pa - fs.ram_base, size)
            .unwrap_or(0)
    } else if let Some(ref as_) = fs.address_space {
        as_.read(GPA::new(pa), size)
    } else {
        0
    }
}

fn write_phys_sized(
    fs: &mut Aarch64FullSystemCpu,
    pa: u64,
    val: u64,
    size: u32,
) {
    let page = pa >> 12;
    if let Some(ref as_) = fs.address_space {
        if as_.is_non_ram_mapped(GPA::new(pa), size) {
            as_.write(GPA::new(pa), size, val);
            if fs.code_pages.as_ref().is_some_and(|r| r.is_code_page(page)) {
                fs.dirty_pages.push(page);
            }
            return;
        }
    }
    let ram_end = fs.ram_base.saturating_add(fs.ram_block.size());
    if pa >= fs.ram_base
        && pa
            .checked_add(u64::from(size))
            .is_some_and(|end| end <= ram_end)
    {
        let _ = fs.ram_block.write_atomic(pa - fs.ram_base, size, val);
        if fs.code_pages.as_ref().is_some_and(|r| r.is_code_page(page)) {
            fs.dirty_pages.push(page);
        }
    } else if let Some(ref as_) = fs.address_space {
        as_.write(GPA::new(pa), size, val);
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
    Some((
        first_len,
        gva.wrapping_add(u64::from(first_len)),
        size - first_len,
    ))
}

/// SoftMMU slow-path load helper for AArch64.
pub fn aarch64_mem_read(
    fs: &mut Aarch64FullSystemCpu,
    gva: u64,
    size: u32,
) -> u64 {
    let fault_pc = fs.cpu.fault_pc;
    let Some(pa) = fs.translate_or_fault(gva, AccessType::Read, fault_pc)
    else {
        fs.cpu.mem_fault_cause = 1;
        return 0;
    };
    fs.fill_fast_tlb(gva, AccessType::Read, pa);
    let Some((first_len, second_gva, second_len)) =
        split_page_access(gva, size)
    else {
        return read_phys_sized(fs, pa, size);
    };
    let Some(second_pa) =
        fs.translate_or_fault(second_gva, AccessType::Read, fault_pc)
    else {
        fs.cpu.mem_fault_cause = 1;
        return 0;
    };
    let mut val = 0u64;
    for i in 0..first_len {
        val |= (read_phys_sized(fs, pa.wrapping_add(u64::from(i)), 1) & 0xFF)
            << (i * 8);
    }
    for i in 0..second_len {
        val |= (read_phys_sized(fs, second_pa.wrapping_add(u64::from(i)), 1)
            & 0xFF)
            << ((first_len + i) * 8);
    }
    val
}

/// SoftMMU slow-path store helper for AArch64.
pub fn aarch64_mem_write(
    fs: &mut Aarch64FullSystemCpu,
    gva: u64,
    val: u64,
    size: u32,
) {
    let fault_pc = fs.cpu.fault_pc;
    let Some(pa) = fs.translate_or_fault(gva, AccessType::Write, fault_pc)
    else {
        fs.cpu.mem_fault_cause = 1;
        return;
    };
    fs.fill_fast_tlb(gva, AccessType::Write, pa);
    let Some((first_len, second_gva, second_len)) =
        split_page_access(gva, size)
    else {
        write_phys_sized(fs, pa, val, size);
        return;
    };
    let Some(second_pa) =
        fs.translate_or_fault(second_gva, AccessType::Write, fault_pc)
    else {
        fs.cpu.mem_fault_cause = 1;
        return;
    };
    for i in 0..first_len {
        write_phys_sized(
            fs,
            pa.wrapping_add(u64::from(i)),
            (val >> (i * 8)) & 0xFF,
            1,
        );
    }
    for i in 0..second_len {
        write_phys_sized(
            fs,
            second_pa.wrapping_add(u64::from(i)),
            (val >> ((first_len + i) * 8)) & 0xFF,
            1,
        );
    }
}
