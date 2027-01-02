// FullSystemCpu: GuestCpu bridge for full-system emulation.
//
// Owns a RiscvCpu with guest_base set for JIT memory
// access. The machine's IRQ sinks update mip on a shared
// AtomicU64, which the exec loop polls via
// pending_interrupt().

use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use machina_core::event_queue::EventId;
use machina_core::rfence::RemoteFenceSlot;
use machina_core::time_domain::TimeDomainCoordinator;
use machina_core::vtime::{QuantumScheduler, VirtualClock};
use machina_core::wfi::WfiWaker;
use machina_util::symbols::SymbolTable;

use crate::power::CpuPowerState;

use machina_accel::exec::consistency::{
    AtomicTbLock, CodePageRegistry, SharedAtomicLock,
};
use machina_accel::exec::ExitFlagSlot;
use machina_accel::ir::context::Context;
use machina_accel::ir::tb::{EXCP_RISCV_EBREAK, EXCP_RISCV_ECALL, EXCP_UNDEF};
use machina_accel::softmmu::SoftMmuConfig;
use machina_accel::{ArchExitAction, GuestCpu};
use machina_gdbstub::handler::{GdbTarget, StopReason};
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_guest_riscv::riscv::csr::PrivLevel;
use machina_guest_riscv::riscv::exception::Exception;
use machina_guest_riscv::riscv::{RiscvDisasContext, RiscvTranslator};
use machina_guest_riscv::{DisasJumpType, TranslatorOps};
use machina_memory::ram::{GuestCodeView, RamBlock};

const NUM_GPRS: usize = 32;
const NUM_FPRS: usize = 32;
/// Total GDB registers: x0-x31 + pc + f0-f31 = 65.
const GDB_NUM_REGS: usize = NUM_GPRS + 1 + NUM_FPRS;
const MSTATUS_MPRV: u64 = 1 << 17;
const MSTATUS_MPP_MASK: u64 = 0x3 << 11;
const MSTATUS_MPP_SHIFT: u32 = 11;

static NEXT_CPU_OWNER_ID: AtomicU64 = AtomicU64::new(1);

fn effective_data_priv(priv_level: PrivLevel, mstatus: u64) -> PrivLevel {
    if priv_level == PrivLevel::Machine && (mstatus & MSTATUS_MPRV) != 0 {
        return match (mstatus & MSTATUS_MPP_MASK) >> MSTATUS_MPP_SHIFT {
            0 => PrivLevel::User,
            1 => PrivLevel::Supervisor,
            _ => PrivLevel::Machine,
        };
    }
    priv_level
}

/// `mstatus` bits that can affect address translation or page permissions:
/// `MPP` (12:11), `MPRV` (17), `SUM` (18), `MXR` (19).
const MSTATUS_TLB_MASK: u64 =
    (3u64 << 11) | (1u64 << 17) | (1u64 << 18) | (1u64 << 19);

fn should_flush_data_tlb_on_status_write(
    csr_addr: u16,
    old_mstatus: u64,
    new_mstatus: u64,
) -> bool {
    use machina_guest_riscv::riscv::csr::{
        CSR_MENVCFG, CSR_MSECCFG, CSR_MSTATUS, CSR_SSTATUS,
    };
    match csr_addr {
        CSR_MSTATUS | CSR_SSTATUS => {
            ((old_mstatus ^ new_mstatus) & MSTATUS_TLB_MASK) != 0
        }
        CSR_MENVCFG | CSR_MSECCFG => true,
        _ => false,
    }
}

fn writes_instret_counter(csr_addr: u16, funct3: u32, rs1_idx: usize) -> bool {
    use machina_guest_riscv::riscv::csr::{CSR_INSTRET, CSR_MINSTRET};
    const CSR_MINSTRETH: u16 = 0xB82;

    let writes = match funct3 {
        1 | 5 => true,
        2 | 3 | 6 | 7 => rs1_idx != 0,
        _ => false,
    };
    writes && matches!(csr_addr, CSR_INSTRET | CSR_MINSTRET | CSR_MINSTRETH)
}

/// Compute the byte offset of the TLB Box pointer from
/// the start of RiscvCpu (env pointer). Used by the JIT
/// to emit inline TLB lookups.
#[must_use]
pub const fn tlb_ptr_offset() -> usize {
    offset_of!(RiscvCpu, mmu)
        + offset_of!(machina_guest_riscv::riscv::mmu::Mmu, tlb)
}

/// Re-export TLB layout constants for JIT configuration.
pub use machina_guest_riscv::riscv::mmu::tlb_offsets;
pub use machina_guest_riscv::riscv::mmu::TLB_SIZE;

/// Compute the byte offset of `mem_fault_cause` within
/// RiscvCpu. Used by the JIT to check for helper faults.
#[must_use]
pub const fn fault_cause_offset() -> usize {
    offset_of!(RiscvCpu, mem_fault_cause)
}

/// Byte offset of `neg_align` within RiscvCpu (for inline tests).
pub fn neg_align_offset() -> i32 {
    machina_guest_riscv::riscv::cpu::NEG_ALIGN_OFFSET as i32
}

/// Byte offset of `exit_flag_ptr` within RiscvCpu.
#[must_use]
pub const fn exit_flag_ptr_offset() -> i32 {
    machina_guest_riscv::riscv::cpu::EXIT_FLAG_PTR_OFFSET as i32
}

/// Byte offset of `fault_pc` within RiscvCpu.
#[must_use]
pub const fn fault_pc_offset() -> usize {
    offset_of!(RiscvCpu, fault_pc)
}

/// SoftMMU JIT configuration wired to the safe `FullSystemCpu` memory helpers.
#[must_use]
pub fn riscv_soft_mmu_config() -> SoftMmuConfig {
    SoftMmuConfig {
        tlb_ptr_offset: tlb_ptr_offset(),
        entry_size: tlb_offsets::ENTRY_SIZE,
        addr_read_off: tlb_offsets::ADDR_READ,
        addr_write_off: tlb_offsets::ADDR_WRITE,
        addend_off: tlb_offsets::ADDEND,
        index_mask: (TLB_SIZE - 1) as u64,
        load_helper: machina_mem_read_addr(),
        store_helper: machina_mem_write_addr(),
        fault_cause_offset: fault_cause_offset(),
        fault_pc_offset: fault_pc_offset(),
        dirty_offset: tlb_offsets::DIRTY,
        tb_ret_addr: 0,
        fast_tag_mode: true,
    }
}

/// JIT entry address for [`machina_mem_read`].
#[must_use]
pub fn machina_mem_read_addr() -> u64 {
    machina_accel::jit_helper!(FullSystemCpu, machina_mem_read, load)
}

/// JIT entry address for [`machina_mem_write`].
#[must_use]
pub fn machina_mem_write_addr() -> u64 {
    machina_accel::jit_helper!(FullSystemCpu, machina_mem_write, store)
}

/// JIT entry address for [`machina_lr_op`].
#[must_use]
pub fn machina_lr_op_addr() -> u64 {
    machina_accel::jit_helper!(FullSystemCpu, machina_lr_op, 2)
}

/// JIT entry address for [`machina_sc_op`].
#[must_use]
pub fn machina_sc_op_addr() -> u64 {
    machina_accel::jit_helper!(FullSystemCpu, machina_sc_op, 3)
}

/// JIT entry address for [`machina_amo_op`].
#[must_use]
pub fn machina_amo_op_addr() -> u64 {
    machina_accel::jit_helper!(FullSystemCpu, machina_amo_op, 4)
}

/// JIT entry address for [`machina_amocas_op`].
#[must_use]
pub fn machina_amocas_op_addr() -> u64 {
    machina_accel::jit_helper!(FullSystemCpu, machina_amocas_op, 4)
}

/// JIT entry address for [`machina_cbo_op`].
#[must_use]
pub fn machina_cbo_op_addr() -> u64 {
    machina_accel::jit_helper!(FullSystemCpu, machina_cbo_op, 2)
}

/// JIT entry address for [`machina_rvv_mem`].
#[must_use]
pub fn machina_rvv_mem_addr() -> u64 {
    machina_accel::jit_helper!(FullSystemCpu, machina_rvv_mem, 1)
}

/// JIT entry address for [`machina_csr_op`].
#[must_use]
pub fn machina_csr_op_addr() -> u64 {
    machina_accel::jit_helper!(FullSystemCpu, machina_csr_op, 4)
}

/// Last translated TB PC for crash diagnosis.
pub static LAST_TB_PC: AtomicU64 = AtomicU64::new(0);

/// Shared mip register for IRQ delivery from devices.
pub type SharedMip = Arc<AtomicU64>;

struct VtimeBinding {
    clock: Arc<VirtualClock>,
    sched: Arc<QuantumScheduler>,
    vcpu_idx: usize,
    cpu_freq_hz: u64,
    holds_turn: Arc<AtomicBool>,
    coordinator: Option<(Arc<TimeDomainCoordinator>, usize)>,
}

struct VtimePauseGuard {
    vtime: Option<(Arc<QuantumScheduler>, usize)>,
}

impl VtimePauseGuard {
    fn enter(
        vtime: Option<(Arc<QuantumScheduler>, usize)>,
        holds_turn: Option<&Arc<AtomicBool>>,
    ) -> Self {
        if let Some(flag) = holds_turn {
            flag.store(false, Ordering::Relaxed);
        }
        if let Some((ref sched, vcpu_idx)) = vtime {
            sched.enter_pause(vcpu_idx);
        }
        Self { vtime }
    }
}

impl Drop for VtimePauseGuard {
    fn drop(&mut self) {
        if let Some((ref sched, vcpu_idx)) = self.vtime {
            sched.leave_pause(vcpu_idx);
        }
    }
}

pub fn new_shared_mip() -> SharedMip {
    Arc::new(AtomicU64::new(0))
}

/// Full-system CPU wrapper bridging RiscvCpu to the
/// execution loop via the GuestCpu trait.
#[repr(C)]
pub struct FullSystemCpu {
    pub cpu: RiscvCpu,
    ram_block: Arc<RamBlock>,
    mrom_block: Option<(u64, Arc<RamBlock>)>,
    address_space: Option<Arc<AddressSpace>>,
    shared_mip: SharedMip,
    wfi_waker: Arc<WfiWaker>,
    stop_flag: Arc<AtomicBool>,
    run_gate: Option<Arc<AtomicBool>>,
    power_state: Arc<CpuPowerState>,
    monitor_state: Option<Arc<machina_core::monitor::MonitorState>>,
    gdb_state: Option<Arc<crate::gdb::GdbState>>,
    gdb_cpu_idx: usize,
    exit_slot: ExitFlagSlot,
    owner_id: u64,
    // HTIF tohost: offset within RAM to poll for exit.
    htif_tohost_off: Option<u64>,
    htif_exit_code: Arc<AtomicU64>,
    /// When true, ACLINT MTI/MSI are converted to STIP/SSIP so S-mode sees
    /// supervisor timer and software interrupts without M-mode trap firmware.
    /// Set by builtin mode.
    pub builtin_mode: bool,
    instret_write_suppression: bool,
    atomic_lock: Option<SharedAtomicLock>,
    code_pages_registry: Option<Arc<CodePageRegistry>>,
    rfence_slot: Option<Arc<RemoteFenceSlot>>,
    last_res_epoch: u64,
    inline_jmp_cache_key: (u64, usize, u64, u32, u64, u64),
    peer_waker_registered: bool,
    peer_waker_handle: Option<Arc<dyn Fn() + Send + Sync>>,
    timebase_hz: u64,
    vtime: Option<VtimeBinding>,
    vtime_remaining: u64,
    vtime_sstc_event: Mutex<Option<EventId>>,
    symbols: Option<Arc<SymbolTable>>,
}

impl Drop for FullSystemCpu {
    fn drop(&mut self) {
        if let Some(ref vt) = self.vtime {
            if let Ok(mut slot) = self.vtime_sstc_event.lock() {
                if let Some(eid) = slot.take() {
                    vt.clock.event_queue().cancel(eid);
                }
            }
            self.wfi_waker.set_wake_hook(None);
            self.wfi_waker.clear_virtual_clock();
        }
        self.mark_vtime_exited();
        self.clear_cpu_reservation();
    }
}

impl FullSystemCpu {
    /// Create a full-system CPU bridge backed by safe `Arc<RamBlock>` and
    /// optional `Arc<AddressSpace>` handles.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mut cpu: RiscvCpu,
        ram: Arc<RamBlock>,
        ram_base: u64,
        shared_mip: SharedMip,
        wfi_waker: Arc<WfiWaker>,
        address_space: Option<Arc<AddressSpace>>,
        stop_flag: Arc<AtomicBool>,
    ) -> Self {
        let exit_slot = cpu.exit_slot().clone();
        let ram_size = ram.size();
        cpu.guest_base = ram.host_addr().wrapping_sub(ram_base as usize) as u64;
        cpu.ram_base = ram_base;
        cpu.ram_end = ram_base + ram_size;
        cpu.set_ram(Arc::clone(&ram), ram_base);
        Self {
            cpu,
            ram_block: ram,
            mrom_block: None,
            address_space,
            shared_mip,
            wfi_waker,
            stop_flag,
            run_gate: None,
            power_state: Arc::new(CpuPowerState::new_powered_on()),
            monitor_state: None,
            gdb_state: None,
            gdb_cpu_idx: 0,
            exit_slot,
            owner_id: NEXT_CPU_OWNER_ID.fetch_add(1, Ordering::Relaxed),
            htif_tohost_off: None,
            htif_exit_code: Arc::new(AtomicU64::new(0)),
            builtin_mode: false,
            instret_write_suppression: false,
            atomic_lock: None,
            code_pages_registry: None,
            rfence_slot: None,
            last_res_epoch: 0,
            inline_jmp_cache_key: (0, usize::MAX, u64::MAX, u32::MAX, 0, 0),
            peer_waker_registered: false,
            peer_waker_handle: None,
            timebase_hz: 10_000_000,
            vtime: None,
            vtime_remaining: 0,
            vtime_sstc_event: Mutex::new(None),
            symbols: None,
        }
    }

    /// Configure HTIF tohost polling address (GPA).
    /// The address must be 8-byte aligned and lie completely within RAM.
    pub fn set_htif_tohost(&mut self, gpa: u64) {
        let Some(off) = gpa.checked_sub(self.cpu.ram_base) else {
            return;
        };
        if off.is_multiple_of(8)
            && off
                .checked_add(8)
                .is_some_and(|end| end <= self.ram_block.size())
        {
            self.htif_tohost_off = Some(off);
        }
    }

    /// Return a clone of the HTIF exit code atomic.
    /// Value 0 = not exited.  1 = pass.
    /// Other (test_num << 1 | 1) = fail.
    pub fn htif_exit_code(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.htif_exit_code)
    }

    /// Attach the shared platform [`CodePageRegistry`] for both lock-free
    /// below-4 GiB bitmap checks and above-4 GiB high-page SMC tracking.
    pub fn set_code_pages_registry(&mut self, registry: Arc<CodePageRegistry>) {
        self.code_pages_registry = Some(registry);
    }

    /// Attach the platform-wide shared atomic lock so direct helper
    /// invocations serialize with all engines sharing this lock.
    pub fn set_atomic_lock(&mut self, lock: SharedAtomicLock) {
        self.last_res_epoch = lock.reservation_epoch();
        self.peer_waker_registered = false;
        self.peer_waker_handle = None;
        self.atomic_lock = Some(lock);
        self.register_atomic_peer_waker();
    }

    /// Register this CPU's exit-request callback with the shared atomic lock
    /// so sibling-hart LR reservations break direct `goto_tb` chains and flush
    /// writable TLB tags.
    #[inline]
    pub fn register_atomic_peer_waker(&mut self) {
        if self.peer_waker_registered {
            return;
        }
        let Some(lock) = self.atomic_lock.as_ref().map(Arc::clone) else {
            return;
        };
        let waker = self.exit_request_handle();
        lock.register_peer_waker(self.owner_id, Arc::downgrade(&waker));
        self.peer_waker_handle = Some(waker);
        self.peer_waker_registered = true;
    }

    /// Set the timebase frequency in Hz used to compute Sstc WFI deadlines.
    pub fn set_timebase_hz(&mut self, hz: u64) {
        if hz > 0 {
            self.timebase_hz = hz;
        }
    }

    /// Attach a deterministic virtual clock and quantum scheduler for this
    /// vCPU slot.
    pub fn set_virtual_time(
        &mut self,
        clock: Arc<VirtualClock>,
        sched: Arc<QuantumScheduler>,
        vcpu_idx: usize,
    ) {
        if let Some(ref prev_vt) = self.vtime {
            if let Ok(mut slot) = self.vtime_sstc_event.lock() {
                if let Some(eid) = slot.take() {
                    prev_vt.clock.event_queue().cancel(eid);
                }
            }
        }
        let cpu_freq_hz = clock.config().cpu_freq_hz.max(1);
        self.vtime_remaining = sched.quantum_insns().max(1);
        self.wfi_waker.set_virtual_clock(Arc::clone(&clock));
        let weak_sched = Arc::downgrade(&sched);
        self.wfi_waker.set_wake_hook(Some(Arc::new(move || {
            if let Some(s) = weak_sched.upgrade() {
                s.wake_all();
            }
        })));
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

    fn rfence_reenter_active(&mut self) {
        if let Some(rf) = self.rfence_slot.as_ref().map(Arc::clone) {
            self.cpu.mmu.flush();
            self.invalidate_inline_jmp_cache();
            let ops = rf.enter_active();
            if ops.sfence_vma {
                self.cpu.mmu.flush();
            }
            if ops.sfence_vma || ops.fence_i {
                self.invalidate_inline_jmp_cache();
                self.cpu.jmp_cache_flush_pending = true;
            }
            if ops.fence_i && self.code_pages_registry.is_none() {
                self.cpu.tb_flush_pending = true;
            }
        }
    }

    fn wait_coordinator_horizon(
        &mut self,
        now_ps: u128,
        min_target_ps: u128,
        desired_target_ps: u128,
    ) {
        let Some(ref vt) = self.vtime else {
            return;
        };
        let Some((ref coord, domain_id)) = vt.coordinator else {
            return;
        };
        let coordinator = Arc::clone(coord);
        let clock = Arc::clone(&vt.clock);

        if let Some(ref rf) = self.rfence_slot {
            rf.leave_active();
        }
        coordinator.wait_for_horizon(
            domain_id,
            now_ps,
            min_target_ps,
            desired_target_ps,
        );
        clock.dispatch_due_events();
        self.rfence_reenter_active();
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
                    self.wait_coordinator_horizon(
                        now_ps,
                        projected_ps,
                        projected_ps,
                    );
                }
            }
            clock.advance_by_insns_at_hz(insns, cpu_freq_hz);
        } else {
            clock.dispatch_due_events();
        }

        self.vtime_remaining = self.vtime_remaining.saturating_sub(insns);
        if self.vtime_remaining == 0 {
            self.vtime_remaining = sched.quantum_insns().max(1);
            if let Some(ref rf) = self.rfence_slot {
                rf.leave_active();
            }
            clock.pace_to_host(|| self.should_exit());
            if let Some((ref coordinator, domain_id)) = coord {
                coordinator.sync_domain(domain_id, clock.now_ps());
                clock.dispatch_due_events();
            }
            self.rfence_reenter_active();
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
                    self.wait_coordinator_horizon(
                        now_ps,
                        min_next_ps,
                        desired_next_ps,
                    );
                }
            }
        }
    }

    /// Attach monitor state for pause/resume control.
    pub fn set_monitor_state(
        &mut self,
        ms: Arc<machina_core::monitor::MonitorState>,
    ) {
        self.monitor_state = Some(ms);
    }

    /// Attach GDB state for debug control.
    pub fn set_gdb_state(&mut self, gs: Arc<crate::gdb::GdbState>) {
        self.gdb_state = Some(gs);
    }

    /// Set the global 0-indexed CPU slot used in [`crate::gdb::GdbState`]
    /// snapshots and register restores.
    pub fn set_gdb_cpu_idx(&mut self, idx: usize) {
        self.gdb_cpu_idx = idx;
    }

    /// Install or clear the transient run gate used by `CpuManager` for
    /// `BufferFull` TB flush barriers.
    pub fn set_run_gate(&mut self, run_gate: Option<Arc<AtomicBool>>) {
        self.run_gate = run_gate;
    }

    /// Replace the per-vCPU power state (for example, to start powered off).
    pub fn set_power_state(&mut self, power_state: Arc<CpuPowerState>) {
        self.power_state = power_state;
    }

    /// Return a shareable handle to this vCPU's power state.
    pub fn power_state(&self) -> Arc<CpuPowerState> {
        Arc::clone(&self.power_state)
    }

    /// Apply a fresh power-on entry PC (and optional SBI HSM opaque argument)
    /// before re-entering the exec loop.
    pub(crate) fn apply_power_on_entry(
        &mut self,
        entry_pc: u64,
        opaque: Option<u64>,
    ) {
        self.cpu.pc = entry_pc;
        self.cpu.halted.store(false, Ordering::Relaxed);
        self.cpu.mem_fault_cause = 0;
        self.cpu.mem_fault_tval = 0;
        self.cpu.fault_pc = 0;
        if let Some(arg) = opaque {
            // SBI HSM HART_START entry contract: S-mode, satp=0, sstatus.SIE=0,
            // a0=hartid, a1=opaque, with open PMP and delegated traps in
            // builtin SBI mode.
            self.cpu.set_priv(PrivLevel::Machine);
            self.cpu.csr.satp = 0;
            self.cpu.mmu.set_satp(0);
            self.cpu.csr.mstatus &= !(1u64 << 1);
            if self.builtin_mode {
                for (addr, val) in [
                    (0x3A0u16, 0x1Fu64),
                    (0x3B0u16, u64::MAX),
                    (0x302u16, 0xB1FFu64),
                    (0x303u16, 0x0222u64),
                    (0x304u16, 1u64 << 7),
                ] {
                    let _ = self.cpu.try_csr_write(addr, val);
                }
                self.cpu
                    .pmp
                    .sync_from_csr(&self.cpu.csr.pmpcfg, &self.cpu.csr.pmpaddr);
            }
            self.cpu.gpr[10] = self.cpu.csr.hart_id;
            self.cpu.gpr[11] = arg;
            self.cpu.set_priv(PrivLevel::Supervisor);
        }
        self.cpu.mmu.flush();
    }

    fn run_gate_open(&self) -> bool {
        self.run_gate
            .as_ref()
            .is_none_or(|gate| gate.load(Ordering::Acquire))
    }

    fn should_exit_control(&self) -> bool {
        !self.stop_flag.load(Ordering::Acquire)
            || !self.run_gate_open()
            || !self.power_state.should_run()
    }

    /// Compute effective `mip` incorporating shared device IRQs and Sstc STIP.
    fn effective_mip(&self) -> u64 {
        let mut dev_mip = self.shared_mip.load(Ordering::Relaxed);
        // In builtin mode, treat ACLINT MTIP (bit 7) as STIP (bit 5) and
        // MSIP (bit 3) as SSIP (bit 1) so S-mode guests with STIE/SSIE
        // enabled receive timer interrupts and IPIs without M-mode firmware.
        if self.builtin_mode {
            if dev_mip & (1 << 7) != 0 {
                dev_mip = (dev_mip & !(1u64 << 7)) | (1u64 << 5);
            }
            if dev_mip & (1 << 3) != 0 {
                dev_mip = (dev_mip & !(1u64 << 3)) | (1u64 << 1);
            }
        }
        let mut mip = self.cpu.csr.mip | dev_mip;
        if self.cpu.csr.sstc_active(self.cpu.profile()) {
            if self.cpu.csr.stimecmp != u64::MAX
                && self.read_time_mmio() >= self.cpu.csr.stimecmp
            {
                mip |= 1u64 << 5;
            } else {
                mip &= !(1u64 << 5);
            }
        }
        mip
    }

    /// Synchronize shared device IRQ lines into `cpu.csr.mip`, translating
    /// ACLINT MTIP/MSIP into STIP/SSIP in builtin SBI mode.
    fn sync_shared_mip_into_csr(&mut self) {
        let hw_mask: u64 = (1 << 3) | (1 << 7) | (1 << 9) | (1 << 11);
        let mut shared = self.shared_mip.load(Ordering::SeqCst);

        // In builtin mode emulate what M-mode firmware does when MTIP or MSIP
        // fires: consume the M-mode bit and raise STIP (cause 5) or SSIP
        // (cause 1) so S-mode handles and clears it directly.
        if self.builtin_mode {
            if shared & (1 << 7) != 0 {
                self.shared_mip.fetch_and(!(1u64 << 7), Ordering::SeqCst);
                shared &= !(1u64 << 7);
                self.cpu.csr.mip |= 1 << 5;
            }
            if shared & (1 << 3) != 0 {
                self.shared_mip.fetch_and(!(1u64 << 3), Ordering::SeqCst);
                shared &= !(1u64 << 3);
                self.cpu.csr.mip |= 1 << 1;
            }
        }

        self.cpu.csr.mip = (self.cpu.csr.mip & !hw_mask) | (shared & hw_mask);
        if self.cpu.csr.sstc_active(self.cpu.profile()) {
            if self.read_time_mmio() >= self.cpu.csr.stimecmp {
                self.cpu.csr.mip |= 1u64 << 5;
            } else {
                self.cpu.csr.mip &= !(1u64 << 5);
            }
        }
    }

    /// Attaches the per-hart remote fence mailbox used by builtin SBI RFENCE.
    pub fn set_rfence_slot(&mut self, slot: Arc<RemoteFenceSlot>) {
        self.rfence_slot = Some(slot);
    }

    /// Returns a clone of the attached remote fence mailbox, if any.
    #[must_use]
    pub fn rfence_slot(&self) -> Option<Arc<RemoteFenceSlot>> {
        self.rfence_slot.as_ref().map(Arc::clone)
    }

    /// Executes any pending remote fence requests (`sfence.vma` / `fence.i`)
    /// targeted at this vCPU.
    fn service_remote_fence(&mut self) {
        let Some(slot) = self.rfence_slot.as_ref().map(Arc::clone) else {
            return;
        };
        slot.service(|ops| {
            if ops.sfence_vma {
                self.cpu.mmu.flush();
            }
            if ops.fence_i || ops.sfence_vma {
                self.invalidate_inline_jmp_cache();
                self.cpu.jmp_cache_flush_pending = true;
            }
            if ops.fence_i && self.code_pages_registry.is_none() {
                self.cpu.tb_flush_pending = true;
            }
        });
    }

    fn clear_cpu_reservation(&self) {
        if let Some(ref lock) = self.atomic_lock {
            lock.clear_reservation(self.owner_id);
        }
    }

    /// Flush writable TLB tags whenever any hart has installed a new LR
    /// reservation so subsequent stores route through the reservation-aware
    /// store helper.
    fn sync_reservation_tlb(&mut self) {
        self.register_atomic_peer_waker();
        if let Some(ref lock) = self.atomic_lock {
            let epoch = lock.reservation_epoch();
            if epoch != self.last_res_epoch {
                self.last_res_epoch = epoch;
                self.cpu.mmu.flush_write_tags();
            }
        }
    }

    /// Synchronize `WfiWaker`'s supervisor Sstc timer deadline with `stimecmp`
    /// without clobbering the machine ACLINT `mtimecmp` deadline.
    pub fn sync_sstc_wfi_deadline(&self) {
        if let Some(ref vt) = self.vtime {
            let eq = vt.clock.event_queue();
            if let Ok(mut slot) = self.vtime_sstc_event.lock() {
                if let Some(prev) = slot.take() {
                    eq.cancel(prev);
                }
            }
            if !self.cpu.csr.sstc_active(self.cpu.profile())
                || (self.cpu.csr.mie & (1u64 << 5)) == 0
                || self.cpu.csr.stimecmp == u64::MAX
            {
                self.wfi_waker.clear_virtual_sstc_deadline();
                return;
            }
            let vc_now_ticks = vt.clock.ticks();
            let now_ticks = if self.cpu.time_mmio_addr != 0 {
                self.read_time_mmio()
            } else {
                vc_now_ticks
            };
            if now_ticks >= self.cpu.csr.stimecmp {
                self.wfi_waker.clear_virtual_sstc_deadline();
                self.wfi_waker.wake();
                vt.sched.wake_all();
                return;
            }
            let delta_ticks = self.cpu.csr.stimecmp - now_ticks;
            let target_tick = vc_now_ticks.saturating_add(delta_ticks);
            let at_ps = VirtualClock::ps_for_ticks(
                target_tick,
                vt.clock.config().freq_hz,
            );
            let tag = format!("sstc-hart-{}", self.cpu.csr.hart_id);
            let exit_req = self.exit_request_handle();
            let waker = Arc::clone(&self.wfi_waker);
            let sched = Arc::clone(&vt.sched);
            let eid = eq.schedule_ps(
                at_ps,
                Some(&tag),
                Arc::new(move |_now_ps| {
                    exit_req();
                    waker.clear_virtual_sstc_deadline();
                    waker.wake();
                    sched.wake_all();
                }),
            );
            if let Ok(mut slot) = self.vtime_sstc_event.lock() {
                *slot = Some(eid);
            }
            self.wfi_waker.set_virtual_sstc_deadline_ps(at_ps);
            return;
        }
        if !self.cpu.csr.sstc_active(self.cpu.profile())
            || (self.cpu.csr.mie & (1u64 << 5)) == 0
        {
            self.wfi_waker.clear_sstc_deadline();
            return;
        }
        let now_ticks = self.read_time_mmio();
        if now_ticks >= self.cpu.csr.stimecmp {
            self.wfi_waker.clear_sstc_deadline();
            self.wfi_waker.wake();
            return;
        }
        let delta_ticks = self.cpu.csr.stimecmp - now_ticks;
        let nanos = (u128::from(delta_ticks) * 1_000_000_000u128)
            / u128::from(self.timebase_hz.max(1));
        let capped = nanos.min(u128::from(u64::MAX / 2)) as u64;
        let dur = std::time::Duration::from_nanos(capped.max(1));
        if let Some(deadline) = std::time::Instant::now().checked_add(dur) {
            self.wfi_waker.set_sstc_deadline(deadline);
        }
    }

    /// Read the board-configured time CSR source via MMIO.
    fn read_time_mmio(&self) -> u64 {
        let addr = self.cpu.time_mmio_addr;
        if addr == 0 {
            return 0;
        }
        self.address_space
            .as_ref()
            .map_or(0, |as_| as_.read(GPA::new(addr), 8))
    }

    /// Return the currently active RAM block, preferring `cpu.ram_window` so
    /// direct `cpu.set_ram(...)` calls stay synchronized with fetch and MMIO.
    #[inline]
    fn active_ram_block(&self) -> &Arc<RamBlock> {
        self.cpu
            .ram_window
            .as_ref()
            .map_or(&self.ram_block, |(b, _)| b)
    }

    /// Replace the backing guest RAM window, flushing TLB addends, cached
    /// translation blocks overlapping the old or new RAM window, and both
    /// local and shared LR/SC reservations.
    pub fn set_ram(&mut self, block: Arc<RamBlock>, base: u64) {
        let old_base = self.cpu.ram_base;
        let old_end = self.cpu.ram_end;
        let new_end = base.saturating_add(block.size());
        self.ram_block = Arc::clone(&block);
        self.cpu.set_ram(block, base);
        self.cpu.tb_flush_pending = true;
        self.clear_cpu_reservation();
        if let Some(ref reg) = self.code_pages_registry {
            reg.invalidate_phys_range(old_base, old_end);
            reg.invalidate_phys_range(base, new_end);
        }
    }

    /// Resolve a physical address to `(block, block_offset, base_gpa, size)`
    /// for instruction fetch.
    fn resolve_fetch_region(
        &self,
        pa: u64,
    ) -> Option<(Arc<RamBlock>, u64, u64, u64)> {
        let ram_block = self.active_ram_block();
        let ram_size = ram_block.size();
        let ram_off = pa.wrapping_sub(self.cpu.ram_base);
        if ram_off < ram_size {
            return Some((
                Arc::clone(ram_block),
                0,
                self.cpu.ram_base,
                ram_size,
            ));
        }
        if let Some((mrom_base, ref block)) = self.mrom_block {
            let mrom_size = block.size();
            let mrom_off = pa.wrapping_sub(mrom_base);
            if mrom_off < mrom_size {
                return Some((Arc::clone(block), 0, mrom_base, mrom_size));
            }
        }
        self.address_space
            .as_ref()
            .and_then(|as_| as_.code_window(GPA::new(pa), 2))
    }

    /// Register MROM region for instruction fetch.
    pub fn set_mrom(&mut self, block: Arc<RamBlock>, base: u64) {
        self.mrom_block = Some((base, block));
    }

    /// Translate a virtual PC to physical address for
    /// instruction fetch. Returns u64::MAX on fault
    /// (fault cause is latched).
    fn translate_pc(&mut self, vpc: u64) -> u64 {
        // M-mode always uses BARE (physical addressing),
        // regardless of satp setting.
        let mode = if self.cpu.priv_level == PrivLevel::Machine {
            0
        } else {
            self.cpu.mmu.satp_mode()
        };
        if mode == 0 {
            // BARE mode: VA == PA. PMP check for execute.
            use machina_guest_riscv::riscv::mmu::AccessType;
            match self.cpu.pmp.check_access(
                vpc,
                2, // minimum fetch size
                AccessType::Execute,
                self.cpu.priv_level,
            ) {
                Ok(()) => vpc,
                Err(_) => {
                    self.cpu.mem_fault_cause = 1;
                    self.cpu.mem_fault_tval = vpc;
                    u64::MAX
                }
            }
        } else {
            // Sv39+: translate via MMU using disjoint field borrows.
            use machina_guest_riscv::riscv::mmu::AccessType;
            let ram = Arc::clone(self.active_ram_block());
            let mem = PhysMemCtx {
                ram: &ram,
                ram_base: self.cpu.ram_base,
                ram_end: self.cpu.ram_end,
                address_space: self.address_space.as_deref(),
                atomic_lock: self.atomic_lock.as_deref(),
                code_pages: self.code_pages_registry.as_deref(),
                exit_slot: &self.exit_slot,
            };
            let priv_level = self.cpu.priv_level;
            let mstatus = self.cpu.csr.mstatus;
            let ram_base = self.cpu.ram_base;
            let ram_end = self.cpu.ram_end;
            let gb = self.cpu.guest_base as usize;
            let mmu = &mut self.cpu.mmu;
            let pmp = &self.cpu.pmp;
            let dirty = &mut self.cpu.dirty_pages;
            let mem_read = |pa: u64| -> u64 { mem.read_phys_sized(pa, 8) };
            let mut mem_cas = |pa: u64, old_pte: u64, new_pte: u64| -> bool {
                mem.write_phys_pte_cas(pa, old_pte, new_pte, dirty)
            };
            match mmu.translate_miss_cas(
                vpc,
                AccessType::Execute,
                priv_level,
                mstatus,
                2,
                Some(pmp),
                &mem_read,
                &mut mem_cas,
            ) {
                Ok(pa) => {
                    // Fill TLB addend for data accesses on
                    // the same page (code shares TLB entry).
                    let addend = if pa >= ram_base && pa < ram_end {
                        let gva_page =
                            vpc & machina_guest_riscv::riscv::mmu::PAGE_MASK;
                        let pa_page =
                            pa & machina_guest_riscv::riscv::mmu::PAGE_MASK;
                        gb.wrapping_add(pa_page as usize)
                            .wrapping_sub(gva_page as usize)
                    } else {
                        TLB_MMIO_ADDEND
                    };
                    mmu.fill_addend(vpc, addend);
                    mem.protect_tlb_write_tag(mmu, vpc, pa);
                    pa
                }
                Err(e) => {
                    self.cpu.mem_fault_cause = match e {
                        Exception::InstructionPageFault => 12,
                        Exception::InstructionAccessFault => 1,
                        _ => 12,
                    };
                    self.cpu.mem_fault_tval = vpc;
                    u64::MAX
                }
            }
        }
    }

    /// Return the safe cross-thread exit-flag slot for this hart.
    #[must_use]
    pub fn exit_slot(&self) -> &ExitFlagSlot {
        &self.exit_slot
    }

    /// Return a shareable callback that safely requests an exec-loop exit.
    #[must_use]
    pub fn exit_request_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        self.exit_slot.callback()
    }

    pub fn shared_mip(&self) -> SharedMip {
        self.shared_mip.clone()
    }

    pub fn wfi_waker(&self) -> Arc<WfiWaker> {
        self.wfi_waker.clone()
    }

    /// Fetch a 32-bit instruction at virtual address `vpc`, handling
    /// instructions that straddle a 4 KiB page boundary (`vpc & 0xFFF == 0xFFE`).
    /// When `latch_fault` is `false`, any fault fields written during
    /// translation are restored before returning.
    fn fetch_insn32_at(&mut self, vpc: u64, latch_fault: bool) -> Option<u32> {
        let saved_fc = self.cpu.mem_fault_cause;
        let saved_ft = self.cpu.mem_fault_tval;
        let saved_fp = self.cpu.fault_pc;
        let restore = |cpu: &mut RiscvCpu| {
            if !latch_fault {
                cpu.mem_fault_cause = saved_fc;
                cpu.mem_fault_tval = saved_ft;
                cpu.fault_pc = saved_fp;
            }
        };

        let phys_pc = self.translate_pc(vpc);
        if phys_pc == u64::MAX {
            restore(&mut self.cpu);
            return None;
        }
        let Some((block, block_off, rb, rs)) =
            self.resolve_fetch_region(phys_pc)
        else {
            if latch_fault {
                self.cpu.mem_fault_cause = 1;
                self.cpu.mem_fault_tval = vpc;
            } else {
                restore(&mut self.cpu);
            }
            return None;
        };
        let off = phys_pc.wrapping_sub(rb);
        if (phys_pc & 0xFFF) <= 0xFFC {
            if off.saturating_add(4) > rs {
                if latch_fault {
                    self.cpu.mem_fault_cause = 1;
                    self.cpu.mem_fault_tval = vpc;
                } else {
                    restore(&mut self.cpu);
                }
                return None;
            }
            let insn = block.read_u32_le(block_off.saturating_add(off));
            restore(&mut self.cpu);
            return insn;
        }

        // Cross-page 32-bit instruction starting at page offset 0xFFE.
        if off.saturating_add(2) > rs {
            if latch_fault {
                self.cpu.mem_fault_cause = 1;
                self.cpu.mem_fault_tval = vpc;
            } else {
                restore(&mut self.cpu);
            }
            return None;
        }
        let lo = block.read_u16_le(block_off.saturating_add(off))?;
        let next_vpc = vpc.wrapping_add(2);
        let next_phys = self.translate_pc(next_vpc);
        if next_phys == u64::MAX {
            restore(&mut self.cpu);
            return None;
        }
        let Some((nblk, nblk_off, nb, ns)) =
            self.resolve_fetch_region(next_phys)
        else {
            if latch_fault {
                self.cpu.mem_fault_cause = 1;
                self.cpu.mem_fault_tval = next_vpc;
            } else {
                restore(&mut self.cpu);
            }
            return None;
        };
        let noff = next_phys.wrapping_sub(nb);
        if noff.saturating_add(2) > ns {
            if latch_fault {
                self.cpu.mem_fault_cause = 1;
                self.cpu.mem_fault_tval = next_vpc;
            } else {
                restore(&mut self.cpu);
            }
            return None;
        }
        let hi = nblk.read_u16_le(nblk_off.saturating_add(noff))?;
        restore(&mut self.cpu);
        Some(u32::from(lo) | (u32::from(hi) << 16))
    }

    /// Fetch a 32-bit instruction at the current PC,
    /// going through MMU translation. Returns 0 on
    /// failure.
    pub fn fetch_insn_at_pc(&mut self) -> u32 {
        let pc = self.cpu.pc;
        self.fetch_insn32_at(pc, false).unwrap_or(0)
    }

    /// Return encoded RVV fast-path SEW (`1=8b, 2=16b, 3=32b, 4=64b`) when
    /// `VS != Off`, `VLEN == 128`, `LMUL == 1`, `vstart == 0`, `!vill`, and
    /// `vl == VLMAX`; otherwise `0`.
    fn rvv_fast_sew_code(&self) -> u32 {
        let cfg = &self.cpu.profile.cfg;
        if !cfg.has_vector() || cfg.effective_vlen() != 128 {
            return 0;
        }
        let vs = (self.cpu.csr.mstatus >> 9) & 3;
        if vs == 0 || self.cpu.csr.vstart != 0 {
            return 0;
        }
        let vtype = self.cpu.csr.vtype;
        if (vtype >> 63) != 0 || (vtype & !0xff) != 0 || (vtype & 0x7) != 0 {
            return 0;
        }
        let vsew = ((vtype >> 3) & 0x7) as u32;
        if vsew > 3 {
            return 0;
        }
        let sew_bits = 8usize << vsew;
        if sew_bits > cfg.effective_elen() {
            return 0;
        }
        let vlmax = (128 / sew_bits) as u64;
        if self.cpu.csr.vl != vlmax {
            return 0;
        }
        vsew + 1
    }
}

impl GuestCpu for FullSystemCpu {
    type IrContext = Context;
    type Env = Self;
    type BaseEnv = RiscvCpu;

    fn get_pc(&self) -> u64 {
        self.cpu.pc
    }

    fn get_flags(&self) -> u32 {
        let priv_bits = self.cpu.priv_level as u32;
        let fs = ((self.cpu.csr.mstatus >> 13) & 3) as u32;
        let vs = ((self.cpu.csr.mstatus >> 9) & 3) as u32;
        let frm = (self.cpu.frm & 7) as u32;
        let rvv_fast = self.rvv_fast_sew_code();
        let state_bits =
            (fs << 22) | (vs << 24) | (frm << 26) | (rvv_fast << 29);
        let satp = self.cpu.mmu.get_satp();
        let satp_mode = (satp >> 60) as u32 & 0xF;
        if satp_mode == 0 {
            // BARE mode: no address space tagging.
            return priv_bits | state_bits;
        }
        // Sv39+: omit satp.PPN from tb_flags so kernel text and shared
        // mappings share compiled TBs across processes (matching QEMU TCG).
        // Physical address identity is verified via tb.phys_pc / phys_pc2
        // on lookup, and goto_tb only chains within the same 4 KiB page.
        priv_bits | (satp_mode << 2) | state_bits
    }

    fn gen_code(&mut self, ir: &mut Context, pc: u64, max_insns: u32) -> u32 {
        LAST_TB_PC.store(pc, Ordering::Relaxed);
        if self.cpu.load_res == u64::MAX {
            self.clear_cpu_reservation();
        }
        self.sync_reservation_tlb();

        // Clear fault_pc so fetch faults don't inherit
        // a stale value from a prior data instruction.
        self.cpu.fault_pc = 0;

        // Translate virtual PC to physical PC via MMU.
        let phys_pc = self.translate_pc(pc);
        if phys_pc == u64::MAX {
            // Fetch fault — latched in mem_fault_cause.
            return 0;
        }

        // Store phys_pc for the exec loop to record in TB.
        self.cpu.last_phys_pc = phys_pc;
        self.cpu.last_phys_pc2 = None;

        // Resolve phys_pc to safe RAM/ROM block and region size.
        let Some((region_block, region_block_off, region_base, region_size)) =
            self.resolve_fetch_region(phys_pc)
        else {
            self.cpu.mem_fault_cause = 1;
            self.cpu.mem_fault_tval = pc;
            return 0;
        };
        let phys_offset = phys_pc.wrapping_sub(region_base);

        // TB must not cross physical page boundary
        // (AC-10). Limit avail to remaining bytes in
        // the current 4K page.
        let page_remain = 4096 - (phys_pc & 0xFFF);
        let avail_bytes = page_remain.min(region_size - phys_offset);
        // Allow 2-byte (compressed) instructions.
        let avail = avail_bytes / 2;
        let limit = max_insns.min(avail as u32);
        if limit == 0 {
            return 0;
        }

        // AC-11: Pre-fetch a cross-page 32-bit instruction ONLY when the TB
        // itself starts at the final 2 bytes of page A (`page_remain == 2`).
        // Earlier instructions in page A break the TB before `0xffe` when a
        // 32-bit instruction sits there, avoiding speculative page-B faults.
        let cross_page = if page_remain == 2 {
            let lo = region_block
                .read_u16_le(region_block_off.saturating_add(phys_offset))
                .unwrap_or(0);
            if (lo & 0x3) == 0x3 {
                let next_vpc = pc.wrapping_add(2);
                let sfc = self.cpu.mem_fault_cause;
                let sft = self.cpu.mem_fault_tval;
                let sfp = self.cpu.fault_pc;
                let next_phys = self.translate_pc(next_vpc);
                if next_phys == u64::MAX {
                    0u32
                } else {
                    self.cpu.mem_fault_cause = sfc;
                    self.cpu.mem_fault_tval = sft;
                    self.cpu.fault_pc = sfp;
                    if let Some((nblk, nblk_off, nb, ns)) =
                        self.resolve_fetch_region(next_phys)
                    {
                        let noff = next_phys.wrapping_sub(nb);
                        if noff.saturating_add(2) > ns {
                            self.cpu.mem_fault_cause = 1;
                            self.cpu.mem_fault_tval = next_vpc;
                            0u32
                        } else {
                            let hi = nblk
                                .read_u16_le(nblk_off.saturating_add(noff))
                                .unwrap_or(0);
                            self.cpu.last_phys_pc2 = Some(next_phys);
                            self.cpu
                                .mmu
                                .mark_phys_page_notdirty(next_phys >> 12);
                            u32::from(lo) | (u32::from(hi) << 16)
                        }
                    } else {
                        self.cpu.mem_fault_cause = 1;
                        self.cpu.mem_fault_tval = next_vpc;
                        0u32
                    }
                }
            } else {
                0u32
            }
        } else {
            0u32
        };

        // If page B fetch failed, a fault is latched
        // (mem_fault_cause != 0). Return immediately
        // to prevent the translator from reading past the page.
        if self.cpu.mem_fault_cause != 0 {
            return 0;
        }

        // Ensure writes to the translated physical code page(s) route through
        // the store helper for self-modifying code tracking in fast-tag mode.
        self.cpu
            .mmu
            .mark_phys_page_notdirty(self.cpu.last_phys_pc >> 12);

        let cfg = self.cpu.profile().cfg;

        // The virtual PC of the boundary instruction
        // (last 2 bytes of page A).
        let xpage_pc = if cross_page != 0 {
            pc + page_remain - 2
        } else {
            0
        };

        let tb_fs = Some(((self.cpu.csr.mstatus >> 13) & 3) as u8);
        let tb_vs = Some(((self.cpu.csr.mstatus >> 9) & 3) as u8);
        let tb_frm = Some((self.cpu.frm & 7) as u8);
        let tb_rvv_fast_sew = self.rvv_fast_sew_code() as u8;
        let use_native_fp = cfg!(target_arch = "aarch64");
        let use_native_rvv = cfg!(target_arch = "aarch64");

        let code_view = GuestCodeView::from_ram_window(
            region_block,
            region_block_off.saturating_add(phys_offset),
            pc,
            avail_bytes,
        );
        if ir.nb_globals() == 0 {
            let mut d = RiscvDisasContext::new(pc, code_view, cfg);
            d.csr_helper = machina_csr_op_addr();
            d.lr_helper = machina_lr_op_addr();
            d.sc_helper = machina_sc_op_addr();
            d.amo_helper = machina_amo_op_addr();
            d.amocas_helper = machina_amocas_op_addr();
            d.cbo_helper = machina_cbo_op_addr();
            d.vmem_helper = machina_rvv_mem_addr();
            d.jmp_cache_offset = if max_insns > 1
                && self.gdb_state.is_none()
                && self.vtime.is_none()
            {
                machina_guest_riscv::riscv::cpu::JMP_CACHE_OFFSET
            } else {
                0
            };
            d.tb_priv = self.cpu.priv_level as u8;
            d.tb_fs = tb_fs;
            d.tb_vs = tb_vs;
            d.tb_frm = tb_frm;
            d.tb_rvv_fast_sew = tb_rvv_fast_sew;
            d.use_native_fp = use_native_fp;
            d.use_native_rvv = use_native_rvv;
            d.base.max_insns = limit;
            d.cross_page_insn = cross_page;
            d.cross_page_pc = xpage_pc;
            d.env = ir.new_fixed(
                machina_accel::ir::types::Type::I64,
                ir.env_reg(),
                "env",
            );
            for (i, slot) in d.gpr.iter_mut().enumerate() {
                *slot = ir.new_global(
                    machina_accel::ir::types::Type::I64,
                    d.env,
                    machina_guest_riscv::riscv::cpu::gpr_offset(i),
                    "gpr",
                );
            }
            d.pc = ir.new_global(
                machina_accel::ir::types::Type::I64,
                d.env,
                machina_guest_riscv::riscv::cpu::PC_OFFSET,
                "pc",
            );
            d.load_res = ir.new_global(
                machina_accel::ir::types::Type::I64,
                d.env,
                machina_guest_riscv::riscv::cpu::LOAD_RES_OFFSET,
                "load_res",
            );
            d.load_val = ir.new_global(
                machina_accel::ir::types::Type::I64,
                d.env,
                machina_guest_riscv::riscv::cpu::LOAD_VAL_OFFSET,
                "load_val",
            );
            d.fault_pc = ir.new_global(
                machina_accel::ir::types::Type::I64,
                d.env,
                fault_pc_offset() as i64,
                "fault_pc",
            );
            for (i, slot) in d.fpr.iter_mut().enumerate() {
                *slot = ir.new_global(
                    machina_accel::ir::types::Type::I64,
                    d.env,
                    machina_guest_riscv::riscv::cpu::fpr_offset(i),
                    "fpr",
                );
            }
            RiscvTranslator::tb_start(&mut d, ir);
            loop {
                RiscvTranslator::insn_start(&mut d, ir);
                RiscvTranslator::translate_insn(&mut d, ir);
                if d.base.is_jmp != DisasJumpType::Next {
                    break;
                }
                if d.base.num_insns >= d.base.max_insns {
                    d.base.is_jmp = DisasJumpType::TooMany;
                    break;
                }
            }
            RiscvTranslator::tb_stop(&mut d, ir);
            (d.base.pc_next - d.base.pc_first) as u32
        } else {
            let mut d = RiscvDisasContext::new(pc, code_view, cfg);
            d.csr_helper = machina_csr_op_addr();
            d.lr_helper = machina_lr_op_addr();
            d.sc_helper = machina_sc_op_addr();
            d.amo_helper = machina_amo_op_addr();
            d.amocas_helper = machina_amocas_op_addr();
            d.cbo_helper = machina_cbo_op_addr();
            d.vmem_helper = machina_rvv_mem_addr();
            d.jmp_cache_offset = if max_insns > 1
                && self.gdb_state.is_none()
                && self.vtime.is_none()
            {
                machina_guest_riscv::riscv::cpu::JMP_CACHE_OFFSET
            } else {
                0
            };
            d.tb_priv = self.cpu.priv_level as u8;
            d.tb_fs = tb_fs;
            d.tb_vs = tb_vs;
            d.tb_frm = tb_frm;
            d.tb_rvv_fast_sew = tb_rvv_fast_sew;
            d.use_native_fp = use_native_fp;
            d.use_native_rvv = use_native_rvv;
            d.base.max_insns = limit;
            d.cross_page_insn = cross_page;
            d.cross_page_pc = xpage_pc;
            d.bind_existing_globals(true);
            RiscvTranslator::tb_start(&mut d, ir);
            loop {
                RiscvTranslator::insn_start(&mut d, ir);
                RiscvTranslator::translate_insn(&mut d, ir);
                if d.base.is_jmp != DisasJumpType::Next {
                    break;
                }
                if d.base.num_insns >= d.base.max_insns {
                    d.base.is_jmp = DisasJumpType::TooMany;
                    break;
                }
            }
            RiscvTranslator::tb_stop(&mut d, ir);
            (d.base.pc_next - d.base.pc_first) as u32
        }
    }

    fn env_mut(&mut self) -> &mut Self::Env {
        self
    }

    fn base_env_mut(&mut self) -> &mut Self::BaseEnv {
        &mut self.cpu
    }

    // -- Full-system hooks --

    fn pending_interrupt(&self) -> bool {
        let pending = self.effective_mip() & self.cpu.csr.mie;
        if pending == 0 {
            return false;
        }
        self.cpu
            .csr
            .select_deliverable_irq(
                pending,
                self.cpu.priv_level,
                self.cpu.profile.cfg.ext_smaia,
                self.cpu.profile.cfg.ext_ssaia,
            )
            .is_some()
    }

    fn pending_wfi_wakeup(&self) -> bool {
        (self.effective_mip() & self.cpu.csr.mie) != 0
    }

    fn is_halted(&self) -> bool {
        self.cpu.halted.load(Ordering::Relaxed)
    }

    fn set_halted(&mut self, halted: bool) {
        self.cpu.halted.store(halted, Ordering::Relaxed);
    }

    fn privilege_level(&self) -> u8 {
        self.cpu.priv_level as u8
    }

    fn handle_interrupt(&mut self) {
        self.sync_shared_mip_into_csr();
        self.clear_cpu_reservation();
        self.cpu.handle_interrupt();
    }

    fn handle_exception(&mut self, excp: u64, tval: u64) {
        machina_util::trace::trace_exception(excp, self.cpu.pc);
        let e = match excp {
            0 => Exception::InstructionMisaligned,
            1 => Exception::InstructionAccessFault,
            2 => Exception::IllegalInstruction,
            3 => Exception::Breakpoint,
            4 => Exception::LoadMisaligned,
            5 => Exception::LoadAccessFault,
            6 => Exception::StoreMisaligned,
            7 => Exception::StoreAccessFault,
            8 => Exception::EcallFromU,
            9 => Exception::EcallFromS,
            11 => Exception::EcallFromM,
            12 => Exception::InstructionPageFault,
            13 => Exception::LoadPageFault,
            15 => Exception::StorePageFault,
            _ => Exception::IllegalInstruction,
        };
        self.clear_cpu_reservation();
        self.cpu.raise_exception(e, tval);
    }

    fn handle_arch_exit(&mut self, code: u64) -> ArchExitAction {
        machina_accel::exec::handle_riscv_arch_exit(self, code)
    }

    fn set_pc(&mut self, pc: u64) {
        self.cpu.pc = pc;
    }

    fn execute_mret(&mut self) {
        self.clear_cpu_reservation();
        self.cpu.execute_mret();
    }

    fn execute_sret(&mut self) -> bool {
        self.clear_cpu_reservation();
        self.cpu.execute_sret()
    }

    fn check_sfence_trap(&self) -> bool {
        use machina_guest_riscv::riscv::csr::PrivLevel;
        const MSTATUS_TVM: u64 = 1 << 20;
        self.cpu.priv_level == PrivLevel::User
            || (self.cpu.priv_level == PrivLevel::Supervisor
                && (self.cpu.csr.mstatus & MSTATUS_TVM) != 0)
    }

    fn tlb_flush(&mut self) {
        self.cpu.mmu.flush();
    }

    fn tlb_flush_page(&mut self, vpn: u64) {
        self.cpu.mmu.flush_page(vpn);
    }

    fn has_pending_irq(&self) -> bool {
        (self.effective_mip() & self.cpu.csr.mie) != 0
    }

    fn set_exit_request(&mut self) {
        self.sync_reservation_tlb();
        self.service_remote_fence();
        self.exit_slot.request_exit();
    }

    fn reset_exit_request(&mut self) {
        self.sync_reservation_tlb();
        self.service_remote_fence();
        self.exit_slot.reset();
        // Dekker re-check after clearing the exit flag so a concurrent LR
        // reservation, remote fence, newly translated code page, stop,
        // run_gate pause, or power_off cannot be missed.
        self.sync_reservation_tlb();
        self.service_remote_fence();
        if self.should_exit_control() {
            self.exit_slot.request_exit();
        }
    }

    fn sync_reservation_tlb(&mut self) {
        FullSystemCpu::sync_reservation_tlb(self);
    }

    fn ram_identity(&self) -> (u64, u64) {
        (self.active_ram_block().version(), self.cpu.ram_base)
    }

    fn sync_inline_jmp_cache(
        &mut self,
        engine_id: u64,
        tb_gen: usize,
        invalidate_epoch: u64,
        tb_flags: u32,
    ) {
        let (ram_id, ram_base) = self.ram_identity();
        let key = (
            engine_id,
            tb_gen,
            invalidate_epoch,
            tb_flags,
            ram_id,
            ram_base,
        );
        if self.inline_jmp_cache_key != key {
            self.invalidate_inline_jmp_cache();
            self.inline_jmp_cache_key = key;
        }
    }

    fn should_exit(&self) -> bool {
        if self.should_exit_control() {
            return true;
        }
        // Poll HTIF tohost for riscv-tests exit.
        if let Some(off) = self.htif_tohost_off {
            if off.is_multiple_of(8) {
                if let Some(val) = self.active_ram_block().read_atomic(off, 8) {
                    if val != 0 {
                        self.htif_exit_code.store(val, Ordering::SeqCst);
                        self.stop_flag.store(false, Ordering::SeqCst);
                        self.wfi_waker.stop();
                        if let Some(ref vt) = self.vtime {
                            vt.sched.mark_exited(vt.vcpu_idx);
                        }
                        return true;
                    }
                }
            }
        }
        false
    }

    fn check_monitor_pause(&mut self) -> bool {
        if let Some(gs) = self.gdb_state.as_ref().map(Arc::clone) {
            if gs.is_connected() {
                let state = gs.run_state();
                if state == crate::gdb::GdbRunState::Paused
                    || state == crate::gdb::GdbRunState::PauseRequested
                {
                    let csrs = self.collect_gdb_csrs();
                    gs.save_snapshot(
                        self.gdb_cpu_idx,
                        &self.cpu.gpr,
                        &self.cpu.fpr,
                        self.cpu.pc,
                        self.cpu.priv_level as u8,
                        &csrs,
                    );
                    if let Some(ref rf) = self.rfence_slot {
                        rf.leave_active();
                    }
                    let _vtime_pause = VtimePauseGuard::enter(
                        self.vtime
                            .as_ref()
                            .map(|vt| (Arc::clone(&vt.sched), vt.vcpu_idx)),
                        self.vtime.as_ref().map(|vt| &vt.holds_turn),
                    );
                    let quit = gs.check_and_wait();
                    drop(_vtime_pause);
                    if let Some(rf) = self.rfence_slot.as_ref().map(Arc::clone)
                    {
                        self.cpu.mmu.flush();
                        self.invalidate_inline_jmp_cache();
                        let ops = rf.enter_active();
                        if ops.sfence_vma {
                            self.cpu.mmu.flush();
                        }
                        if ops.sfence_vma || ops.fence_i {
                            self.invalidate_inline_jmp_cache();
                            self.cpu.jmp_cache_flush_pending = true;
                        }
                        if ops.fence_i && self.code_pages_registry.is_none() {
                            self.cpu.tb_flush_pending = true;
                        }
                    }
                    if let Some(snap) = gs.take_dirty_snapshot(self.gdb_cpu_idx)
                    {
                        for i in 1..32 {
                            self.cpu.gpr[i] = snap.gpr[i];
                        }
                        self.cpu.pc = snap.pc;
                        for i in 0..32 {
                            self.cpu.fpr[i] = snap.fpr[i];
                        }
                        self.restore_csrs(&snap.csr);
                    }
                    return quit;
                }
            }
        }
        if let Some(ref ms) = self.monitor_state {
            // Fast path: when neither pause nor quit is pending, skip all
            // monitor locks (`should_exit()` already checked `stop_flag`).
            if !ms.is_pause_requested() {
                return ms.is_quit_requested();
            }
            // Save CPU snapshot before parking.
            ms.store_snapshot(machina_core::monitor::CpuSnapshot {
                gpr: self.cpu.gpr,
                pc: self.cpu.pc,
                priv_level: self.cpu.priv_level as u8,
                halted: self.cpu.halted.load(Ordering::Relaxed),
            });
            if let Some(ref rf) = self.rfence_slot {
                rf.leave_active();
            }
            let _vtime_pause = VtimePauseGuard::enter(
                self.vtime
                    .as_ref()
                    .map(|vt| (Arc::clone(&vt.sched), vt.vcpu_idx)),
                self.vtime.as_ref().map(|vt| &vt.holds_turn),
            );
            let quit = ms.check_pause();
            drop(_vtime_pause);
            if let Some(rf) = self.rfence_slot.as_ref().map(Arc::clone) {
                self.cpu.mmu.flush();
                self.invalidate_inline_jmp_cache();
                let ops = rf.enter_active();
                if ops.sfence_vma {
                    self.cpu.mmu.flush();
                }
                if ops.sfence_vma || ops.fence_i {
                    self.invalidate_inline_jmp_cache();
                    self.cpu.jmp_cache_flush_pending = true;
                }
                if ops.fence_i && self.code_pages_registry.is_none() {
                    self.cpu.tb_flush_pending = true;
                }
            }
            return quit;
        }
        false
    }

    fn check_mem_fault(&mut self) -> bool {
        let cause = self.cpu.mem_fault_cause;
        if cause != 0 {
            let tval = self.cpu.mem_fault_tval;
            self.cpu.mem_fault_cause = 0;
            self.cpu.mem_fault_tval = 0;
            // Use fault_pc for precise mepc.
            if self.cpu.fault_pc != 0 {
                self.cpu.pc = self.cpu.fault_pc;
                self.cpu.fault_pc = 0;
            }
            self.handle_exception(cause, tval);
            true
        } else {
            false
        }
    }

    fn tb_exit_nonretired_insns(&self, exit_code: u64) -> u16 {
        if matches!(
            exit_code,
            EXCP_RISCV_ECALL | EXCP_RISCV_EBREAK | EXCP_UNDEF
        ) {
            1
        } else {
            0
        }
    }

    fn on_tb_executed(&mut self, guest_size: u32, guest_insns: u16) {
        let extra_insns = self.cpu.jit_extra_insns;
        let extra_bytes = self.cpu.jit_extra_bytes;
        self.cpu.jit_extra_insns = 0;
        self.cpu.jit_extra_bytes = 0;
        let cycles = u64::from(guest_size).max(1).wrapping_add(extra_bytes);
        let insns = u64::from(guest_insns).wrapping_add(extra_insns);
        self.cpu.csr.cycle = self.cpu.csr.cycle.wrapping_add(cycles);
        self.cpu.csr.instret = self.cpu.csr.instret.wrapping_add(insns);
        self.cpu.csr.advance_hpm_counters(
            cycles,
            insns,
            self.cpu.priv_level,
            self.cpu.profile.cfg.ext_sscofpmf,
        );
        self.advance_virtual_time(insns);
    }

    fn take_tb_flush_pending(&mut self) -> bool {
        let pending = self.cpu.tb_flush_pending;
        self.cpu.tb_flush_pending = false;
        pending
    }

    fn take_jump_cache_flush_pending(&mut self) -> bool {
        let pending = self.cpu.jmp_cache_flush_pending;
        self.cpu.jmp_cache_flush_pending = false;
        pending
    }

    fn last_phys_pc(&self) -> u64 {
        self.cpu.last_phys_pc
    }

    fn last_phys_pc_extra(&self) -> Option<u64> {
        self.cpu.last_phys_pc2
    }

    fn translate_pc(&self, vpc: u64) -> u64 {
        // In M-mode with satp=0 (bare addressing),
        // virtual == physical.
        use machina_guest_riscv::riscv::csr::PrivLevel;
        if self.cpu.priv_level == PrivLevel::Machine {
            return vpc;
        }
        let satp = self.cpu.csr.satp;
        if (satp >> 60) == 0 {
            return vpc; // Bare mode
        }
        // TLB lookup: return guest physical address.
        if let Some(pa) = self.cpu.mmu.tlb_lookup_code_phys(vpc) {
            return pa;
        }
        u64::MAX
    }

    fn translate_pc_fill(&mut self, vpc: u64) -> u64 {
        let fast = GuestCpu::translate_pc(self, vpc);
        if fast != u64::MAX {
            return fast;
        }
        // Code TLB miss under paging: walk the page table and populate the
        // code TLB without latching a fault so tb_find can hit existing TBs
        // in TbStore instead of re-translating on every sfence.vma/TLB miss.
        let saved_cause = self.cpu.mem_fault_cause;
        let saved_tval = self.cpu.mem_fault_tval;
        let saved_pc = self.cpu.fault_pc;
        let pa = FullSystemCpu::translate_pc(self, vpc);
        if pa == u64::MAX {
            self.cpu.mem_fault_cause = saved_cause;
            self.cpu.mem_fault_tval = saved_tval;
            self.cpu.fault_pc = saved_pc;
        }
        pa
    }

    fn take_dirty_pages(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.cpu.dirty_pages)
    }

    fn tracks_code_page_writes(&self) -> bool {
        self.code_pages_registry.is_some()
    }

    fn wait_for_interrupt(&self) -> bool {
        self.sync_sstc_wfi_deadline();
        if let Some(ref vt) = self.vtime {
            let has_wake = || {
                self.pending_wfi_wakeup()
                    || self.pending_interrupt()
                    || self.should_exit()
                    || self
                        .rfence_slot
                        .as_ref()
                        .is_some_and(|s| s.has_pending())
                    || self.monitor_state.as_ref().is_some_and(|ms| {
                        ms.is_pause_requested() || ms.is_quit_requested()
                    })
                    || self.gdb_state.as_ref().is_some_and(|gs| {
                        gs.is_connected()
                            && matches!(
                                gs.run_state(),
                                crate::gdb::GdbRunState::Paused
                                    | crate::gdb::GdbRunState::PauseRequested
                            )
                    })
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
        self.wfi_waker.wait_until(|| {
            self.should_exit_control()
                || self.rfence_slot.as_ref().is_some_and(|s| s.has_pending())
        })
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
        if let Some(ref rf) = self.rfence_slot {
            rf.leave_active();
        }
        let ok = sched.acquire_turn(vcpu_idx, || self.should_exit());
        self.rfence_reenter_active();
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
            self.cpu.csr.hart_id as u32,
            pc,
            name,
            vtime_ticks,
        );
    }

    fn gdb_single_step(&self) -> bool {
        self.gdb_is_stepping()
    }

    fn gdb_complete_step(&self) {
        if let Some(ref gs) = self.gdb_state {
            let csrs = self.collect_gdb_csrs();
            gs.save_snapshot(
                self.gdb_cpu_idx,
                &self.cpu.gpr,
                &self.cpu.fpr,
                self.cpu.pc,
                self.cpu.priv_level as u8,
                &csrs,
            );
            gs.set_stop_reason(machina_gdbstub::handler::StopReason::Step);
            gs.complete_step();
        }
    }

    fn gdb_check_breakpoint(&self, pc: u64) -> bool {
        if let Some(ref gs) = self.gdb_state {
            if gs.is_connected()
                && gs.has_breakpoints()
                && gs.hit_breakpoint(pc)
            {
                gs.set_stop_reason(
                    machina_gdbstub::handler::StopReason::Breakpoint,
                );
                gs.request_pause();
                return true;
            }
        }
        false
    }

    fn gdb_breakpoint_in_tb(&self, tb_pc: u64, tb_size: u64) -> bool {
        if let Some(ref gs) = self.gdb_state {
            if gs.is_connected() && gs.has_breakpoints() {
                return gs.breakpoint_in_range(tb_pc, tb_pc + tb_size);
            }
        }
        false
    }

    fn gdb_enabled(&self) -> bool {
        self.gdb_state.is_some()
    }

    fn set_inline_jmp_cache(&mut self, pc: u64, host_ptr: usize) {
        use machina_guest_riscv::riscv::cpu::JMP_CACHE_MASK;
        let idx = ((pc >> 1) & JMP_CACHE_MASK) as usize;
        self.cpu.jmp_cache[idx].guest_pc = pc;
        self.cpu.jmp_cache[idx].host_ptr = host_ptr as u64;
    }

    fn invalidate_inline_jmp_cache(&mut self) {
        for entry in &mut self.cpu.jmp_cache {
            entry.host_ptr = 0;
            entry.guest_pc = u64::MAX;
        }
        self.inline_jmp_cache_key = (0, usize::MAX, u64::MAX, u32::MAX, 0, 0);
    }

    fn handle_priv_csr(&mut self) -> bool {
        if self.cpu.jit_extra_insns != 0 || self.cpu.jit_extra_bytes != 0 {
            let extra_insns = self.cpu.jit_extra_insns;
            let extra_bytes = self.cpu.jit_extra_bytes;
            self.cpu.jit_extra_insns = 0;
            self.cpu.jit_extra_bytes = 0;
            self.cpu.csr.cycle = self.cpu.csr.cycle.wrapping_add(extra_bytes);
            self.cpu.csr.instret =
                self.cpu.csr.instret.wrapping_add(extra_insns);
            self.cpu.csr.advance_hpm_counters(
                extra_bytes,
                extra_insns,
                self.cpu.priv_level,
                self.cpu.profile.cfg.ext_sscofpmf,
            );
        }
        let pc = self.cpu.pc;
        self.instret_write_suppression = false;
        self.cpu.fault_pc = 0;
        let Some(insn) = self.fetch_insn32_at(pc, true) else {
            return self.cpu.mem_fault_cause != 0;
        };
        // Decode CSR instruction fields:
        //   [31:20] = csr, [19:15] = rs1, [14:12] = funct3,
        //   [11:7] = rd, [6:0] = opcode
        let opcode = insn & 0x7F;
        if opcode != 0x73 {
            return false; // not SYSTEM opcode
        }
        let funct3 = (insn >> 12) & 0x7;
        if funct3 == 0 {
            return false; // ECALL/EBREAK, not CSR
        }
        let rd = ((insn >> 7) & 0x1F) as usize;
        let rs1_idx = ((insn >> 15) & 0x1F) as usize;
        let csr_addr = (insn >> 20) as u16;

        let priv_level = self.cpu.priv_level;
        let rs1_val = if funct3 >= 5 {
            // Immediate forms: rs1 field is the zimm.
            rs1_idx as u64
        } else {
            if rs1_idx == 0 {
                0
            } else {
                self.cpu.gpr[rs1_idx]
            }
        };

        if matches!(
            csr_addr,
            machina_guest_riscv::riscv::csr::CSR_MIP
                | machina_guest_riscv::riscv::csr::CSR_SIP
                | machina_guest_riscv::riscv::csr::CSR_MTOPI
                | machina_guest_riscv::riscv::csr::CSR_STOPI
        ) {
            self.sync_shared_mip_into_csr();
        }

        // Write only if rs1 != 0 for RS/RC variants,
        // always for RW.
        let do_write = match funct3 {
            1 | 5 => true,
            2 | 3 | 6 | 7 => rs1_idx != 0,
            _ => false,
        };

        // Zkr: read-only access to CSR_SEED is illegal.
        if csr_addr == machina_guest_riscv::riscv::csr::CSR_SEED && !do_write {
            return false;
        }

        let old = match csr_addr {
            machina_guest_riscv::riscv::csr::CSR_TIME
            | machina_guest_riscv::riscv::csr::CSR_CYCLE => {
                self.read_time_mmio()
            }
            machina_guest_riscv::riscv::csr::CSR_INSTRET => {
                self.cpu.csr.instret
            }
            _ => match self.cpu.csr.read_for_profile(
                csr_addr,
                priv_level,
                self.cpu.profile(),
            ) {
                Ok(v) => v,
                Err(_) => return false,
            },
        };
        // Compute new value based on funct3.
        let new_val = match funct3 {
            1 | 5 => rs1_val,        // CSRRW / CSRRWI
            2 | 6 => old | rs1_val,  // CSRRS / CSRRSI
            3 | 7 => old & !rs1_val, // CSRRC / CSRRCI
            _ => return false,
        };

        let old_mstatus = self.cpu.csr.mstatus;
        if do_write {
            let profile = *self.cpu.profile();
            if self
                .cpu
                .csr
                .write_for_profile(csr_addr, new_val, priv_level, &profile)
                .is_err()
            {
                return false;
            }
            if writes_instret_counter(csr_addr, funct3, rs1_idx) {
                self.instret_write_suppression = true;
            }
        }

        if do_write && machina_util::trace::trace_enabled() {
            machina_util::trace::trace_csr(
                &format!("0x{:03x}", csr_addr),
                new_val,
            );
        }

        // Sync runtime state after privileged CSR writes.
        if do_write {
            use machina_guest_riscv::riscv::csr::{
                CSR_MENVCFG, CSR_MSECCFG, CSR_PMPADDR0, CSR_PMPCFG0, CSR_SATP,
                CSR_STIMECMP, PMP_COUNT,
            };
            let is_pmp = (CSR_PMPCFG0..=CSR_PMPCFG0 + 3).contains(&csr_addr)
                || (CSR_PMPADDR0..CSR_PMPADDR0 + PMP_COUNT as u16)
                    .contains(&csr_addr);
            if is_pmp {
                self.cpu
                    .pmp
                    .sync_from_csr(&self.cpu.csr.pmpcfg, &self.cpu.csr.pmpaddr);
                self.cpu.mmu.flush();
                self.cpu.tb_flush_pending = true;
            }
            if matches!(csr_addr, CSR_MENVCFG | CSR_MSECCFG) {
                self.cpu.sync_csr_runtime();
                if csr_addr == CSR_MSECCFG {
                    self.cpu.tb_flush_pending = true;
                }
            }
            if matches!(csr_addr, CSR_STIMECMP | CSR_MENVCFG)
                && self.cpu.csr.sstc_active(self.cpu.profile())
            {
                if self.read_time_mmio() >= self.cpu.csr.stimecmp {
                    self.cpu.csr.mip |= 1u64 << 5;
                } else {
                    self.cpu.csr.mip &= !(1u64 << 5);
                }
                self.sync_sstc_wfi_deadline();
            }
            if csr_addr == CSR_SATP {
                // Use csr.satp (post-validation) not
                // new_val, which may have been rejected
                // for unsupported modes (e.g. Sv48/Sv57).
                self.cpu.mmu.set_satp(self.cpu.csr.satp);
                self.cpu.mmu.flush();
                self.invalidate_inline_jmp_cache();
                self.cpu.jmp_cache_flush_pending = true;
            } else if should_flush_data_tlb_on_status_write(
                csr_addr,
                old_mstatus,
                self.cpu.csr.mstatus,
            ) {
                self.cpu.mmu.flush();
            }
        }

        if rd != 0 {
            self.cpu.gpr[rd] = old;
        }

        self.cpu.pc += 4;
        true
    }

    fn take_instret_write_suppression(&mut self) -> bool {
        let suppression = self.instret_write_suppression;
        self.instret_write_suppression = false;
        suppression
    }
}

// ---- JIT memory helpers ----
//
// The TLB fast path in JIT-generated code checks the TLB
// tag and addend inline. On TLB miss (or MMIO sentinel),
// the slow path helper is called. It translates the
// guest virtual address through the MMU, fills the TLB
// entry with the host addend (or MMIO sentinel), and
// performs the actual memory access.

use machina_core::address::GPA;
use machina_guest_riscv::riscv::mmu::{
    AccessType, Mmu, PAGE_MASK, TLB_MMIO_ADDEND,
};
use machina_memory::address_space::AddressSpace;

/// Safe borrowed view of physical memory, synchronization, and code-page
/// tracking owned by [`FullSystemCpu`], disjoint from `FullSystemCpu::cpu`.
struct PhysMemCtx<'a> {
    ram: &'a RamBlock,
    ram_base: u64,
    ram_end: u64,
    address_space: Option<&'a AddressSpace>,
    atomic_lock: Option<&'a AtomicTbLock>,
    code_pages: Option<&'a CodePageRegistry>,
    exit_slot: &'a ExitFlagSlot,
}

impl PhysMemCtx<'_> {
    fn read_phys_sized(&self, pa: u64, size: u32) -> u64 {
        if pa >= self.ram_base
            && pa
                .checked_add(u64::from(size))
                .is_some_and(|end| end <= self.ram_end)
        {
            self.ram.read_atomic(pa - self.ram_base, size).unwrap_or(0)
        } else if let Some(as_) = self.address_space {
            as_.read(GPA::new(pa), size)
        } else {
            0
        }
    }

    fn is_code_page_tracked(&self, page: u64) -> bool {
        self.code_pages.is_some_and(|reg| reg.is_code_page(page))
    }

    fn protect_tlb_write_tag(&self, mmu: &mut Mmu, gva: u64, pa: u64) {
        let phys_page = pa >> 12;
        if self
            .atomic_lock
            .is_some_and(|lock| lock.is_page_reserved(phys_page))
        {
            mmu.clear_write_tag(gva);
        } else if self.is_code_page_tracked(phys_page) {
            mmu.mark_notdirty(gva);
        }
    }

    fn record_code_page_write(&self, pa: u64, dirty: &mut Vec<u64>) {
        let page = pa >> 12;
        if self.is_code_page_tracked(page) {
            if !dirty.contains(&page) {
                dirty.push(page);
            }
            // Break any goto_tb / inline JALR / self-loop back-edge at the end
            // of this TB so `cpu_exec_loop` drains `dirty_pages` and
            // invalidates modified code before it can be re-executed.
            self.exit_slot.request_exit();
        }
    }

    fn write_phys_sized(
        &self,
        pa: u64,
        val: u64,
        size: u32,
        dirty: &mut Vec<u64>,
    ) {
        let _guard = self
            .atomic_lock
            .filter(|l| l.has_active_reservations())
            .and_then(|l| l.lock_if_not_held());
        if pa >= self.ram_base
            && pa
                .checked_add(u64::from(size))
                .is_some_and(|end| end <= self.ram_end)
        {
            let _ = self.ram.write_atomic(pa - self.ram_base, size, val);
            self.record_code_page_write(pa, dirty);
            if size > 1 {
                let end_pa = pa.saturating_add(u64::from(size) - 1);
                if (end_pa >> 12) != (pa >> 12) {
                    self.record_code_page_write(end_pa, dirty);
                }
            }
        } else if let Some(as_) = self.address_space {
            as_.write(GPA::new(pa), size, val);
            self.record_code_page_write(pa, dirty);
        }
        // Invalidate overlapping reservations AFTER committing the write while
        // still holding `_guard`, so `active_reservations` never drops to 0
        // before an SC store finishes writing RAM.
        if let Some(l) = self.atomic_lock {
            l.invalidate_range(pa, size as usize);
        }
    }

    fn write_phys_pte_cas(
        &self,
        pa: u64,
        old_pte: u64,
        new_pte: u64,
        dirty: &mut Vec<u64>,
    ) -> bool {
        let _guard = self.atomic_lock.and_then(|l| l.lock_if_not_held());
        let cur = self.read_phys_sized(pa, 8);
        if cur != old_pte {
            return false;
        }
        self.write_phys_sized(pa, new_pte, 8, dirty);
        true
    }

    fn is_ram_backed(&self, pa: u64, size: u32) -> bool {
        if pa >= self.ram_base
            && pa
                .checked_add(u64::from(size))
                .is_some_and(|end| end <= self.ram_end)
        {
            return true;
        }
        self.address_space.is_some_and(|as_| {
            as_.is_writable_ram(GPA::new(pa), u64::from(size))
        })
    }

    fn is_phys_backed(&self, pa: u64, size: u32) -> bool {
        if pa >= self.ram_base
            && pa
                .checked_add(u64::from(size))
                .is_some_and(|end| end <= self.ram_end)
        {
            return true;
        }
        let Some(as_) = self.address_space else {
            return false;
        };
        if size <= 8 {
            return as_.is_mapped(GPA::new(pa), size);
        }
        // Check wider accesses (e.g. 16-byte AMOCAS.Q or 64-byte CBO) in
        // 8-byte chunks because `AddressSpace::is_mapped` accepts 1/2/4/8.
        let mut off = 0u64;
        let total = u64::from(size);
        while off < total {
            let Some(addr) = pa.checked_add(off) else {
                return false;
            };
            let step = (total - off).min(8) as u32;
            if !as_.is_mapped(GPA::new(addr), step) {
                return false;
            }
            off += u64::from(step);
        }
        true
    }

    /// Translate a guest virtual address to physical, filling the TLB.
    /// Returns the PA on success; on fault, latches cause/tval and returns None.
    fn translate_for_helper(
        &self,
        cpu: &mut RiscvCpu,
        gva: u64,
        access: AccessType,
        size: u32,
    ) -> Option<u64> {
        let eff_priv = effective_data_priv(cpu.priv_level, cpu.csr.mstatus);
        let mode = if eff_priv == PrivLevel::Machine {
            0
        } else {
            cpu.mmu.satp_mode()
        };
        if mode == 0 {
            match cpu.pmp.check_access(gva, size as u64, access, eff_priv) {
                Ok(()) => {}
                Err(e) => {
                    cpu.mem_fault_cause = match e {
                        Exception::LoadAccessFault => 5,
                        Exception::StoreAccessFault => 7,
                        Exception::InstructionAccessFault => 1,
                        _ => 5,
                    };
                    cpu.mem_fault_tval = gva;
                    return None;
                }
            }
            let addend = if gva >= self.ram_base && gva < self.ram_end {
                cpu.guest_base as usize
            } else {
                TLB_MMIO_ADDEND
            };
            if let Some((pr, pw, px)) =
                cpu.pmp.check_page_perms(gva & PAGE_MASK, eff_priv)
            {
                cpu.mmu.fill_identity_with_perms(gva, addend, pr, pw, px);
                self.protect_tlb_write_tag(&mut cpu.mmu, gva, gva);
            } else {
                cpu.mmu
                    .fill_identity_with_perms(gva, addend, false, false, false);
            }
            Some(gva)
        } else {
            let mstatus = cpu.csr.mstatus;
            let guest_base = cpu.guest_base;
            let mmu = &mut cpu.mmu;
            let pmp = &cpu.pmp;
            let dirty = &mut cpu.dirty_pages;
            let mem_read = |pa: u64| -> u64 { self.read_phys_sized(pa, 8) };
            let mut mem_cas = |pa: u64, old_pte: u64, new_pte: u64| -> bool {
                self.write_phys_pte_cas(pa, old_pte, new_pte, dirty)
            };

            match mmu.translate_miss_cas(
                gva,
                access,
                eff_priv,
                mstatus,
                size as u64,
                Some(pmp),
                &mem_read,
                &mut mem_cas,
            ) {
                Ok(pa) => {
                    let addend = if pa >= self.ram_base && pa < self.ram_end {
                        let gva_page = gva & PAGE_MASK;
                        let pa_page = pa & PAGE_MASK;
                        (guest_base as usize)
                            .wrapping_add(pa_page as usize)
                            .wrapping_sub(gva_page as usize)
                    } else {
                        TLB_MMIO_ADDEND
                    };
                    mmu.fill_addend(gva, addend);
                    self.protect_tlb_write_tag(mmu, gva, pa);
                    Some(pa)
                }
                Err(e) => {
                    cpu.mem_fault_cause = match e {
                        Exception::LoadPageFault => 13,
                        Exception::StorePageFault => 15,
                        Exception::InstructionPageFault => 12,
                        Exception::LoadAccessFault => 5,
                        Exception::StoreAccessFault => 7,
                        Exception::InstructionAccessFault => 1,
                        _ => 5,
                    };
                    cpu.mem_fault_tval = gva;
                    None
                }
            }
        }
    }
}

/// JIT slow path: guest load (TLB miss or MMIO).
pub fn machina_mem_read(fs: &mut FullSystemCpu, gva: u64, size: u32) -> u64 {
    let ram = Arc::clone(fs.active_ram_block());
    let mem = PhysMemCtx {
        ram: &ram,
        ram_base: fs.cpu.ram_base,
        ram_end: fs.cpu.ram_end,
        address_space: fs.address_space.as_deref(),
        atomic_lock: fs.atomic_lock.as_deref(),
        code_pages: fs.code_pages_registry.as_deref(),
        exit_slot: &fs.exit_slot,
    };
    match mem.translate_for_helper(&mut fs.cpu, gva, AccessType::Read, size) {
        Some(pa) => {
            if !mem.is_phys_backed(pa, size) {
                fs.cpu.mem_fault_cause = 5;
                fs.cpu.mem_fault_tval = gva;
                return 0;
            }
            let _guard = mem
                .atomic_lock
                .filter(|l| l.has_active_reservations())
                .and_then(|l| l.lock_if_not_held());
            mem.read_phys_sized(pa, size)
        }
        None => 0,
    }
}

/// JIT slow path: guest store (TLB miss or MMIO).
pub fn machina_mem_write(
    fs: &mut FullSystemCpu,
    gva: u64,
    val: u64,
    size: u32,
) {
    let ram = Arc::clone(fs.active_ram_block());
    let mem = PhysMemCtx {
        ram: &ram,
        ram_base: fs.cpu.ram_base,
        ram_end: fs.cpu.ram_end,
        address_space: fs.address_space.as_deref(),
        atomic_lock: fs.atomic_lock.as_deref(),
        code_pages: fs.code_pages_registry.as_deref(),
        exit_slot: &fs.exit_slot,
    };
    if let Some(pa) =
        mem.translate_for_helper(&mut fs.cpu, gva, AccessType::Write, size)
    {
        if !mem.is_phys_backed(pa, size) {
            fs.cpu.mem_fault_cause = 7;
            fs.cpu.mem_fault_tval = gva;
            return;
        }
        mem.write_phys_sized(pa, val, size, &mut fs.cpu.dirty_pages);
    }
}

/// Outcome of a JIT helper that may deliver an exception: the result
/// value, or the exception to raise together with its `tval`.
type HelperResult = Result<u64, (Exception, u64)>;

/// Status returned to generated code by the helpers below.
const HELPER_OK: u64 = 0;
const HELPER_EXCP_PENDING: u64 = 1;

/// Publish the outcome of a helper. On success the value is stored in
/// `helper_result` for the generated code to load. On failure the
/// exception is delivered, and the non-zero status makes the generated
/// code leave the TB.
fn helper_finish(cpu: &mut RiscvCpu, res: HelperResult) -> u64 {
    match res {
        Ok(val) => {
            cpu.helper_result = val;
            HELPER_OK
        }
        Err((excp, tval)) => {
            cpu.raise_exception(excp, tval);
            HELPER_EXCP_PENDING
        }
    }
}

/// JIT helper: RISC-V load-reserved.
///
/// Returns a status; the loaded value is in `helper_result`.
pub fn machina_lr_op(fs: &mut FullSystemCpu, gva: u64, size: u64) -> u64 {
    let res = lr_op(fs, gva, size);
    helper_finish(&mut fs.cpu, res)
}

fn lr_op(fs: &mut FullSystemCpu, gva: u64, size: u64) -> HelperResult {
    let ram = Arc::clone(fs.active_ram_block());
    let mem = PhysMemCtx {
        ram: &ram,
        ram_base: fs.cpu.ram_base,
        ram_end: fs.cpu.ram_end,
        address_space: fs.address_space.as_deref(),
        atomic_lock: fs.atomic_lock.as_deref(),
        code_pages: fs.code_pages_registry.as_deref(),
        exit_slot: &fs.exit_slot,
    };
    let Some(pa) = mem.translate_for_helper(
        &mut fs.cpu,
        gva,
        AccessType::Read,
        size as u32,
    ) else {
        let cause = fs.cpu.mem_fault_cause;
        let tval = fs.cpu.mem_fault_tval;
        fs.cpu.mem_fault_cause = 0;
        fs.cpu.mem_fault_tval = 0;
        let excp = match cause {
            5 => Exception::LoadAccessFault,
            13 => Exception::LoadPageFault,
            _ => Exception::LoadPageFault,
        };
        fs.cpu.load_res = u64::MAX;
        return Err((excp, tval));
    };

    if !mem.is_phys_backed(pa, size as u32) {
        fs.cpu.load_res = u64::MAX;
        return Err((Exception::LoadAccessFault, gva));
    }

    {
        let _guard = mem.atomic_lock.and_then(|l| l.lock_if_not_held());
        let val = if size == 4 {
            (mem.read_phys_sized(pa, 4) as u32 as i32) as i64 as u64
        } else {
            mem.read_phys_sized(pa, 8)
        };
        fs.cpu.load_res = pa;
        fs.cpu.load_val = val;
        if let Some(lock) = mem.atomic_lock {
            lock.reserve(fs.owner_id, pa);
        }
        Ok(val)
    }
}

/// JIT helper: RISC-V store-conditional.
///
/// SC is a store for translation and protection purposes:
/// a valid LR reservation does not permit writing through a
/// read-only TLB entry after Linux has write-protected a COW
/// page.
///
/// Returns a status; the SC result (0 success, 1 failure) is in
/// `helper_result`.
pub fn machina_sc_op(
    fs: &mut FullSystemCpu,
    gva: u64,
    val: u64,
    size: u64,
) -> u64 {
    let res = sc_op(fs, gva, val, size);
    helper_finish(&mut fs.cpu, res)
}

fn sc_op(
    fs: &mut FullSystemCpu,
    gva: u64,
    val: u64,
    size: u64,
) -> HelperResult {
    let ram = Arc::clone(fs.active_ram_block());
    let mem = PhysMemCtx {
        ram: &ram,
        ram_base: fs.cpu.ram_base,
        ram_end: fs.cpu.ram_end,
        address_space: fs.address_space.as_deref(),
        atomic_lock: fs.atomic_lock.as_deref(),
        code_pages: fs.code_pages_registry.as_deref(),
        exit_slot: &fs.exit_slot,
    };
    let Some(pa) = mem.translate_for_helper(
        &mut fs.cpu,
        gva,
        AccessType::Write,
        size as u32,
    ) else {
        let cause = fs.cpu.mem_fault_cause;
        let tval = fs.cpu.mem_fault_tval;
        fs.cpu.mem_fault_cause = 0;
        fs.cpu.mem_fault_tval = 0;
        let excp = match cause {
            7 => Exception::StoreAccessFault,
            15 => Exception::StorePageFault,
            _ => Exception::StorePageFault,
        };
        fs.cpu.load_res = u64::MAX;
        return Err((excp, tval));
    };

    if fs.cpu.load_res != pa {
        fs.cpu.load_res = u64::MAX;
        if let Some(lock) = mem.atomic_lock {
            lock.clear_reservation(fs.owner_id);
        }
        return Ok(1);
    }

    if !mem.is_phys_backed(pa, size as u32) {
        fs.cpu.load_res = u64::MAX;
        if let Some(lock) = mem.atomic_lock {
            lock.clear_reservation(fs.owner_id);
        }
        return Err((Exception::StoreAccessFault, gva));
    }

    {
        let _guard = mem.atomic_lock.and_then(|l| l.lock_if_not_held());
        if let Some(lock) = mem.atomic_lock {
            if !lock.has_reservation(fs.owner_id, pa) {
                lock.clear_reservation(fs.owner_id);
                fs.cpu.load_res = u64::MAX;
                return Ok(1);
            }
        }
        let current = if size == 4 {
            (mem.read_phys_sized(pa, 4) as u32 as i32) as i64 as u64
        } else {
            mem.read_phys_sized(pa, 8)
        };
        if current != fs.cpu.load_val {
            if let Some(lock) = mem.atomic_lock {
                lock.clear_reservation(fs.owner_id);
            }
            fs.cpu.load_res = u64::MAX;
            return Ok(1);
        }

        mem.write_phys_sized(pa, val, size as u32, &mut fs.cpu.dirty_pages);
        if let Some(lock) = mem.atomic_lock {
            lock.clear_reservation(fs.owner_id);
        }
    }
    fs.cpu.load_res = u64::MAX;
    Ok(0)
}

/// JIT helper: RISC-V atomic memory operation.
///
/// Returns a status; the old memory value is in `helper_result`.
pub fn machina_amo_op(
    fs: &mut FullSystemCpu,
    gva: u64,
    val: u64,
    size: u64,
    op: u64,
) -> u64 {
    let res = amo_op(fs, gva, val, size, op);
    helper_finish(&mut fs.cpu, res)
}

fn amo_op(
    fs: &mut FullSystemCpu,
    gva: u64,
    val: u64,
    size: u64,
    op: u64,
) -> HelperResult {
    const AMO_SWAP: u64 = 0;
    const AMO_ADD: u64 = 1;
    const AMO_XOR: u64 = 2;
    const AMO_AND: u64 = 3;
    const AMO_OR: u64 = 4;
    const AMO_MIN: u64 = 5;
    const AMO_MAX: u64 = 6;
    const AMO_MINU: u64 = 7;
    const AMO_MAXU: u64 = 8;

    let size = size as u32;
    if !matches!(size, 1 | 2 | 4 | 8) {
        return Err((Exception::StoreAccessFault, gva));
    }
    if gva & (u64::from(size) - 1) != 0 {
        return Err((Exception::StoreMisaligned, gva));
    }

    let ram = Arc::clone(fs.active_ram_block());
    let mem = PhysMemCtx {
        ram: &ram,
        ram_base: fs.cpu.ram_base,
        ram_end: fs.cpu.ram_end,
        address_space: fs.address_space.as_deref(),
        atomic_lock: fs.atomic_lock.as_deref(),
        code_pages: fs.code_pages_registry.as_deref(),
        exit_slot: &fs.exit_slot,
    };
    let Some(pa) =
        mem.translate_for_helper(&mut fs.cpu, gva, AccessType::Write, size)
    else {
        let cause = fs.cpu.mem_fault_cause;
        let tval = fs.cpu.mem_fault_tval;
        fs.cpu.mem_fault_cause = 0;
        fs.cpu.mem_fault_tval = 0;
        let excp = match cause {
            7 => Exception::StoreAccessFault,
            15 => Exception::StorePageFault,
            _ => Exception::StorePageFault,
        };
        return Err((excp, tval));
    };

    if !mem.is_phys_backed(pa, size) {
        return Err((Exception::StoreAccessFault, gva));
    }
    if op > AMO_MAXU {
        return Err((Exception::IllegalInstruction, 0));
    }

    let _guard = mem.atomic_lock.and_then(|l| l.lock_if_not_held());
    let old_raw = mem.read_phys_sized(pa, size);
    let new_raw = match (op, size) {
        (AMO_SWAP, _) => val,
        (AMO_ADD, 1) => (old_raw as u8).wrapping_add(val as u8) as u64,
        (AMO_ADD, 2) => (old_raw as u16).wrapping_add(val as u16) as u64,
        (AMO_ADD, 4) => (old_raw as u32).wrapping_add(val as u32) as u64,
        (AMO_ADD, _) => old_raw.wrapping_add(val),
        (AMO_XOR, _) => old_raw ^ val,
        (AMO_AND, _) => old_raw & val,
        (AMO_OR, _) => old_raw | val,
        (AMO_MIN, 1) => {
            if (old_raw as u8 as i8) <= (val as u8 as i8) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MIN, 2) => {
            if (old_raw as u16 as i16) <= (val as u16 as i16) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MIN, 4) => {
            if (old_raw as u32 as i32) <= (val as u32 as i32) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MIN, _) => {
            if (old_raw as i64) <= (val as i64) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAX, 1) => {
            if (old_raw as u8 as i8) >= (val as u8 as i8) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAX, 2) => {
            if (old_raw as u16 as i16) >= (val as u16 as i16) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAX, 4) => {
            if (old_raw as u32 as i32) >= (val as u32 as i32) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAX, _) => {
            if (old_raw as i64) >= (val as i64) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MINU, 1) => {
            if (old_raw as u8) <= (val as u8) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MINU, 2) => {
            if (old_raw as u16) <= (val as u16) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MINU, 4) => {
            if (old_raw as u32) <= (val as u32) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MINU, _) => {
            if old_raw <= val {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAXU, 1) => {
            if (old_raw as u8) >= (val as u8) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAXU, 2) => {
            if (old_raw as u16) >= (val as u16) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAXU, 4) => {
            if (old_raw as u32) >= (val as u32) {
                old_raw
            } else {
                val
            }
        }
        (AMO_MAXU, _) => {
            if old_raw >= val {
                old_raw
            } else {
                val
            }
        }
        _ => unreachable!("AMO op was validated before taking the lock"),
    };

    mem.write_phys_sized(pa, new_raw, size, &mut fs.cpu.dirty_pages);
    Ok(match size {
        1 => (old_raw as u8 as i8) as i64 as u64,
        2 => (old_raw as u16 as i16) as i64 as u64,
        4 => (old_raw as u32 as i32) as i64 as u64,
        _ => old_raw,
    })
}

/// JIT helper: RISC-V Zacas atomic compare-and-swap (b/h/w/d/q).
pub fn machina_amocas_op(
    fs: &mut FullSystemCpu,
    gva: u64,
    rd: u64,
    rs2: u64,
    size: u64,
) -> u64 {
    let res = amocas_op(fs, gva, rd as usize, rs2 as usize, size as u32);
    helper_finish(&mut fs.cpu, res)
}

fn amocas_op(
    fs: &mut FullSystemCpu,
    gva: u64,
    rd: usize,
    rs2: usize,
    size: u32,
) -> HelperResult {
    if !matches!(size, 1 | 2 | 4 | 8 | 16) {
        return Err((Exception::StoreAccessFault, gva));
    }
    if gva & (u64::from(size) - 1) != 0 {
        return Err((Exception::StoreMisaligned, gva));
    }
    let ram = Arc::clone(fs.active_ram_block());
    let mem = PhysMemCtx {
        ram: &ram,
        ram_base: fs.cpu.ram_base,
        ram_end: fs.cpu.ram_end,
        address_space: fs.address_space.as_deref(),
        atomic_lock: fs.atomic_lock.as_deref(),
        code_pages: fs.code_pages_registry.as_deref(),
        exit_slot: &fs.exit_slot,
    };
    let Some(pa) =
        mem.translate_for_helper(&mut fs.cpu, gva, AccessType::Write, size)
    else {
        let cause = fs.cpu.mem_fault_cause;
        let tval = fs.cpu.mem_fault_tval;
        fs.cpu.mem_fault_cause = 0;
        fs.cpu.mem_fault_tval = 0;
        let excp = match cause {
            7 => Exception::StoreAccessFault,
            15 => Exception::StorePageFault,
            _ => Exception::StorePageFault,
        };
        return Err((excp, tval));
    };
    if !mem.is_ram_backed(pa, size) {
        return Err((Exception::StoreAccessFault, gva));
    }
    let _guard = mem.atomic_lock.and_then(|l| l.lock_if_not_held());
    let exp_lo = if rd == 0 { 0 } else { fs.cpu.gpr[rd] };
    let des_lo = if rs2 == 0 { 0 } else { fs.cpu.gpr[rs2] };
    match size {
        1 => {
            let old = mem.read_phys_sized(pa, 1) as u8;
            if old == exp_lo as u8 {
                mem.write_phys_sized(pa, des_lo, 1, &mut fs.cpu.dirty_pages);
            }
            Ok((old as i8) as i64 as u64)
        }
        2 => {
            let old = mem.read_phys_sized(pa, 2) as u16;
            if old == exp_lo as u16 {
                mem.write_phys_sized(pa, des_lo, 2, &mut fs.cpu.dirty_pages);
            }
            Ok((old as i16) as i64 as u64)
        }
        4 => {
            let old = mem.read_phys_sized(pa, 4) as u32;
            if old == exp_lo as u32 {
                mem.write_phys_sized(pa, des_lo, 4, &mut fs.cpu.dirty_pages);
            }
            Ok((old as i32) as i64 as u64)
        }
        8 => {
            let old = mem.read_phys_sized(pa, 8);
            if old == exp_lo {
                mem.write_phys_sized(pa, des_lo, 8, &mut fs.cpu.dirty_pages);
            }
            Ok(old)
        }
        16 => {
            let exp_hi = if rd == 0 { 0 } else { fs.cpu.gpr[rd + 1] };
            let des_hi = if rs2 == 0 { 0 } else { fs.cpu.gpr[rs2 + 1] };
            let old_lo = mem.read_phys_sized(pa, 8);
            let old_hi = mem.read_phys_sized(pa + 8, 8);
            if old_lo == exp_lo && old_hi == exp_hi {
                mem.write_phys_sized(pa, des_lo, 8, &mut fs.cpu.dirty_pages);
                mem.write_phys_sized(
                    pa + 8,
                    des_hi,
                    8,
                    &mut fs.cpu.dirty_pages,
                );
            }
            fs.cpu.helper_result_hi = old_hi;
            Ok(old_lo)
        }
        _ => unreachable!(),
    }
}

/// JIT helper: RISC-V Zicbom / Zicboz cache-block operation.
pub fn machina_cbo_op(fs: &mut FullSystemCpu, gva: u64, kind: u64) -> u64 {
    let res = cbo_op(fs, gva, kind);
    helper_finish(&mut fs.cpu, res)
}

fn cbo_op(fs: &mut FullSystemCpu, gva: u64, kind: u64) -> HelperResult {
    use machina_guest_riscv::riscv::csr::{
        MENVCFG_CBCFE, MENVCFG_CBIE_MASK, MENVCFG_CBZE,
    };
    const CBO_INVAL: u64 = 0;
    const CBO_CLEAN: u64 = 1;
    const CBO_FLUSH: u64 = 2;
    const CBO_ZERO: u64 = 3;

    let menv = fs.cpu.csr.menvcfg;
    let senv = fs.cpu.csr.senvcfg;
    let permitted = match kind {
        CBO_INVAL => match fs.cpu.priv_level {
            PrivLevel::Machine => true,
            PrivLevel::Supervisor => (menv & MENVCFG_CBIE_MASK) != 0,
            PrivLevel::User => {
                (menv & MENVCFG_CBIE_MASK) != 0
                    && (senv & MENVCFG_CBIE_MASK) != 0
            }
        },
        CBO_CLEAN | CBO_FLUSH => match fs.cpu.priv_level {
            PrivLevel::Machine => true,
            PrivLevel::Supervisor => (menv & MENVCFG_CBCFE) != 0,
            PrivLevel::User => {
                (menv & MENVCFG_CBCFE) != 0 && (senv & MENVCFG_CBCFE) != 0
            }
        },
        CBO_ZERO => match fs.cpu.priv_level {
            PrivLevel::Machine => true,
            PrivLevel::Supervisor => (menv & MENVCFG_CBZE) != 0,
            PrivLevel::User => {
                (menv & MENVCFG_CBZE) != 0 && (senv & MENVCFG_CBZE) != 0
            }
        },
        _ => false,
    };
    if !permitted {
        return Err((Exception::IllegalInstruction, 0));
    }

    let ram = Arc::clone(fs.active_ram_block());
    let mem = PhysMemCtx {
        ram: &ram,
        ram_base: fs.cpu.ram_base,
        ram_end: fs.cpu.ram_end,
        address_space: fs.address_space.as_deref(),
        atomic_lock: fs.atomic_lock.as_deref(),
        code_pages: fs.code_pages_registry.as_deref(),
        exit_slot: &fs.exit_slot,
    };
    let block_va = gva & !63u64;
    if kind == CBO_ZERO {
        let Some(pa) = mem.translate_for_helper(
            &mut fs.cpu,
            block_va,
            AccessType::Write,
            64,
        ) else {
            let cause = fs.cpu.mem_fault_cause;
            fs.cpu.mem_fault_cause = 0;
            fs.cpu.mem_fault_tval = 0;
            let excp = match cause {
                7 => Exception::StoreAccessFault,
                _ => Exception::StorePageFault,
            };
            return Err((excp, gva));
        };
        if !mem.is_ram_backed(pa, 64) {
            return Err((Exception::StoreAccessFault, gva));
        }
        let _guard = mem.atomic_lock.and_then(|l| l.lock_if_not_held());
        for off in (0..64u64).step_by(8) {
            mem.write_phys_sized(pa + off, 0, 8, &mut fs.cpu.dirty_pages);
        }
        return Ok(0);
    }

    let eff_priv = effective_data_priv(fs.cpu.priv_level, fs.cpu.csr.mstatus);
    let mstatus = fs.cpu.csr.mstatus;
    let mmu = &mut fs.cpu.mmu;
    let pmp = &fs.cpu.pmp;
    let dirty = &mut fs.cpu.dirty_pages;
    let mem_read = |pa: u64| -> u64 { mem.read_phys_sized(pa, 8) };
    let mut mem_cas = |pa: u64, old: u64, new: u64| -> bool {
        mem.write_phys_pte_cas(pa, old, new, dirty)
    };
    match mmu.translate_cbo_mgmt_cas(
        block_va,
        eff_priv,
        mstatus,
        64,
        Some(pmp),
        &mem_read,
        &mut mem_cas,
    ) {
        Ok(pa) => {
            if mem.is_phys_backed(pa, 64) {
                Ok(0)
            } else {
                Err((Exception::StoreAccessFault, gva))
            }
        }
        Err(excp) => Err((excp, gva)),
    }
}

fn translate_rvv_addr(
    mem: &PhysMemCtx<'_>,
    cpu: &mut RiscvCpu,
    gva: u64,
    access: AccessType,
    size: u32,
) -> Result<u64, (Exception, u64)> {
    let Some(pa) = mem.translate_for_helper(cpu, gva, access, size) else {
        let cause = cpu.mem_fault_cause;
        let tval = cpu.mem_fault_tval;
        cpu.mem_fault_cause = 0;
        cpu.mem_fault_tval = 0;
        let excp = match (access, cause) {
            (AccessType::Read, 4) => Exception::LoadMisaligned,
            (AccessType::Read, 5) => Exception::LoadAccessFault,
            (AccessType::Read, _) => Exception::LoadPageFault,
            (_, 6) => Exception::StoreMisaligned,
            (_, 7) => Exception::StoreAccessFault,
            _ => Exception::StorePageFault,
        };
        return Err((excp, tval));
    };
    if !mem.is_phys_backed(pa, size) {
        let excp = if access == AccessType::Read {
            Exception::LoadAccessFault
        } else {
            Exception::StoreAccessFault
        };
        return Err((excp, gva));
    }
    Ok(pa)
}

/// JIT helper: full-system RVV 1.0 vector load/store with MMU, PMP,
/// exact `vstart` restartability, and `vle*ff` fault-only-first support.
///
/// Returns `0` on success, `1` if a memory exception was raised, or `2` on
/// illegal instruction.
pub fn machina_rvv_mem(fs: &mut FullSystemCpu, insn: u64) -> u64 {
    use machina_guest_riscv::riscv::vector::decode::{
        decode_rvv_insn, RvvInsn,
    };
    use machina_guest_riscv::riscv::vector::memory::{
        exec_vector_mem, VecMemErr,
    };

    let Some(RvvInsn::Mem(mem_insn)) =
        decode_rvv_insn(insn as u32, &fs.cpu.profile.cfg)
    else {
        return 2;
    };

    let ram = Arc::clone(fs.active_ram_block());
    let mem = PhysMemCtx {
        ram: &ram,
        ram_base: fs.cpu.ram_base,
        ram_end: fs.cpu.ram_end,
        address_space: fs.address_space.as_deref(),
        atomic_lock: fs.atomic_lock.as_deref(),
        code_pages: fs.code_pages_registry.as_deref(),
        exit_slot: &fs.exit_slot,
    };

    let res = exec_vector_mem(
        &mut fs.cpu,
        mem_insn,
        |cpu, gva, size| {
            let page_off = gva & 0xfff;
            let cross_page = page_off + u64::from(size) > 0x1000;
            if !cross_page {
                let pa =
                    translate_rvv_addr(&mem, cpu, gva, AccessType::Read, size)?;
                let _guard = mem
                    .atomic_lock
                    .filter(|l| l.has_active_reservations())
                    .and_then(|l| l.lock_if_not_held());
                return Ok(mem.read_phys_sized(pa, size));
            }
            let first_len = (0x1000 - page_off) as u32;
            let second_len = size - first_len;
            let second_gva = gva.wrapping_add(u64::from(first_len));
            let pa0 = translate_rvv_addr(
                &mem,
                cpu,
                gva,
                AccessType::Read,
                first_len,
            )?;
            let pa1 = translate_rvv_addr(
                &mem,
                cpu,
                second_gva,
                AccessType::Read,
                second_len,
            )?;
            let _guard = mem
                .atomic_lock
                .filter(|l| l.has_active_reservations())
                .and_then(|l| l.lock_if_not_held());
            let mut val = 0u64;
            for b in 0..first_len {
                let byte = mem.read_phys_sized(pa0 + u64::from(b), 1) & 0xff;
                val |= byte << (b * 8);
            }
            for b in 0..second_len {
                let byte = mem.read_phys_sized(pa1 + u64::from(b), 1) & 0xff;
                val |= byte << ((first_len + b) * 8);
            }
            Ok(val)
        },
        |cpu, gva, val, size| {
            let page_off = gva & 0xfff;
            let cross_page = page_off + u64::from(size) > 0x1000;
            if !cross_page {
                let pa = translate_rvv_addr(
                    &mem,
                    cpu,
                    gva,
                    AccessType::Write,
                    size,
                )?;
                mem.write_phys_sized(pa, val, size, &mut cpu.dirty_pages);
                return Ok(());
            }
            let first_len = (0x1000 - page_off) as u32;
            let second_len = size - first_len;
            let second_gva = gva.wrapping_add(u64::from(first_len));
            // Validate both pages before committing any byte of the store.
            let pa0 = translate_rvv_addr(
                &mem,
                cpu,
                gva,
                AccessType::Write,
                first_len,
            )?;
            let pa1 = translate_rvv_addr(
                &mem,
                cpu,
                second_gva,
                AccessType::Write,
                second_len,
            )?;
            for b in 0..first_len {
                let byte = (val >> (b * 8)) & 0xff;
                mem.write_phys_sized(
                    pa0 + u64::from(b),
                    byte,
                    1,
                    &mut cpu.dirty_pages,
                );
            }
            for b in 0..second_len {
                let byte = (val >> ((first_len + b) * 8)) & 0xff;
                mem.write_phys_sized(
                    pa1 + u64::from(b),
                    byte,
                    1,
                    &mut cpu.dirty_pages,
                );
            }
            Ok(())
        },
    );

    match res {
        Ok(()) => {
            fs.cpu.fault_pc = 0;
            0
        }
        Err(VecMemErr::IllegalInsn) => {
            if fs.cpu.fault_pc != 0 {
                fs.cpu.pc = fs.cpu.fault_pc;
                fs.cpu.fault_pc = 0;
            }
            2
        }
        Err(VecMemErr::Fault(excp, tval)) => {
            if fs.cpu.fault_pc != 0 {
                fs.cpu.pc = fs.cpu.fault_pc;
                fs.cpu.fault_pc = 0;
            }
            fs.cpu.raise_exception(excp, tval);
            1
        }
    }
}

// ---- CSR helper for JIT ----

/// JIT helper: execute a CSR read-modify-write.
///
/// Called from JIT code via gen_call instead of exiting
/// the TB. Returns a status; the old CSR value is in
/// `helper_result`. On illegal CSR access it delivers the
/// exception and returns a non-zero status so the generated
/// code leaves the TB.
pub fn machina_csr_op(
    fs: &mut FullSystemCpu,
    csr: u64,
    rs1_val: u64,
    rs1_idx: u64,
    funct3: u64,
) -> u64 {
    let res = csr_op(fs, csr, rs1_val, rs1_idx, funct3);
    helper_finish(&mut fs.cpu, res)
}

fn csr_op(
    fs: &mut FullSystemCpu,
    csr: u64,
    rs1_val: u64,
    rs1_idx: u64,
    funct3: u64,
) -> HelperResult {
    use machina_guest_riscv::riscv::csr::{
        CSR_MENVCFG, CSR_MSECCFG, CSR_PMPADDR0, CSR_PMPCFG0, CSR_SATP,
        CSR_SEED, CSR_STIMECMP, PMP_COUNT,
    };
    let csr_addr = csr as u16;
    let priv_level = fs.cpu.priv_level;
    let profile = fs.cpu.profile;

    let do_write = match funct3 {
        1 | 5 => true,
        _ => rs1_idx != 0,
    };

    // Zkr: read-only access to CSR_SEED is illegal.
    if csr_addr == CSR_SEED && !do_write {
        return Err((Exception::IllegalInstruction, 0));
    }

    if matches!(
        csr_addr,
        machina_guest_riscv::riscv::csr::CSR_MIP
            | machina_guest_riscv::riscv::csr::CSR_SIP
            | machina_guest_riscv::riscv::csr::CSR_MTOPI
            | machina_guest_riscv::riscv::csr::CSR_STOPI
    ) {
        fs.sync_shared_mip_into_csr();
    }

    let read_time = |fs: &FullSystemCpu| -> u64 { fs.read_time_mmio() };

    let old = match csr_addr {
        machina_guest_riscv::riscv::csr::CSR_TIME
        | machina_guest_riscv::riscv::csr::CSR_CYCLE => read_time(fs),
        machina_guest_riscv::riscv::csr::CSR_INSTRET => fs.cpu.csr.instret,
        _ => {
            match fs.cpu.csr.read_for_profile(csr_addr, priv_level, &profile) {
                Ok(v) => v,
                Err(_) => return Err((Exception::IllegalInstruction, 0)),
            }
        }
    };

    let new_val = match funct3 {
        1 | 5 => rs1_val,
        2 | 6 => old | rs1_val,
        3 | 7 => old & !rs1_val,
        _ => return Ok(old),
    };

    let old_mstatus = fs.cpu.csr.mstatus;
    if do_write {
        if fs
            .cpu
            .csr
            .write_for_profile(csr_addr, new_val, priv_level, &profile)
            .is_err()
        {
            return Err((Exception::IllegalInstruction, 0));
        }
        if machina_util::trace::trace_enabled() {
            machina_util::trace::trace_csr(
                &format!("0x{:03x}", csr_addr),
                new_val,
            );
        }
        let is_pmp = (CSR_PMPCFG0..=CSR_PMPCFG0 + 3).contains(&csr_addr)
            || (CSR_PMPADDR0..CSR_PMPADDR0 + PMP_COUNT as u16)
                .contains(&csr_addr);
        if is_pmp {
            fs.cpu
                .pmp
                .sync_from_csr(&fs.cpu.csr.pmpcfg, &fs.cpu.csr.pmpaddr);
            fs.cpu.mmu.flush();
            fs.cpu.tb_flush_pending = true;
        }
        if matches!(csr_addr, CSR_MENVCFG | CSR_MSECCFG) {
            fs.cpu.sync_csr_runtime();
            if csr_addr == CSR_MSECCFG {
                fs.cpu.tb_flush_pending = true;
            }
        }
        if csr_addr == CSR_STIMECMP && fs.cpu.csr.sstc_active(&profile) {
            if read_time(fs) >= fs.cpu.csr.stimecmp {
                fs.cpu.csr.mip |= 1u64 << 5;
            } else {
                fs.cpu.csr.mip &= !(1u64 << 5);
            }
        }
        if csr_addr == CSR_SATP {
            fs.cpu.mmu.set_satp(fs.cpu.csr.satp);
            fs.cpu.mmu.flush();
            fs.invalidate_inline_jmp_cache();
            fs.cpu.jmp_cache_flush_pending = true;
        } else if should_flush_data_tlb_on_status_write(
            csr_addr,
            old_mstatus,
            fs.cpu.csr.mstatus,
        ) {
            fs.cpu.mmu.flush();
        }
    }

    Ok(old)
}

// ---- GDB register access and GdbTarget implementation ----

/// Helper: read guest memory at physical address.
fn gdb_read_phys(
    ram: &RamBlock,
    ram_base: u64,
    ram_end: u64,
    address_space: Option<&AddressSpace>,
    pa: u64,
    len: usize,
) -> Vec<u8> {
    if pa >= ram_base
        && pa.checked_add(len as u64).is_some_and(|end| end <= ram_end)
    {
        let off = pa.wrapping_sub(ram_base);
        let mut buf = vec![0u8; len];
        let _ = ram.read_bytes(off, &mut buf);
        buf
    } else if let Some(as_) = address_space {
        let mut buf = vec![0u8; len];
        for (i, byte) in buf.iter_mut().enumerate() {
            if let Some(addr) = pa.checked_add(i as u64) {
                *byte = as_.read(GPA::new(addr), 1) as u8;
            }
        }
        buf
    } else {
        vec![0u8; len]
    }
}

/// Helper: write guest memory at physical address.
fn gdb_write_phys(
    ram: &RamBlock,
    ram_base: u64,
    ram_end: u64,
    address_space: Option<&AddressSpace>,
    pa: u64,
    data: &[u8],
) -> bool {
    if pa >= ram_base
        && pa
            .checked_add(data.len() as u64)
            .is_some_and(|end| end <= ram_end)
    {
        let off = pa.wrapping_sub(ram_base);
        ram.write_bytes(off, data)
    } else if let Some(as_) = address_space {
        for (i, &byte) in data.iter().enumerate() {
            let Some(addr) = pa.checked_add(i as u64) else {
                return false;
            };
            as_.write(GPA::new(addr), 1, byte as u64);
        }
        true
    } else {
        false
    }
}

impl FullSystemCpu {
    /// Collect CSR values for GDB snapshot.
    fn collect_gdb_csrs(&self) -> Vec<u64> {
        use crate::gdb_csr::GDB_CSRS;
        let priv_level = self.cpu.priv_level;
        GDB_CSRS
            .iter()
            .map(|entry| {
                self.cpu
                    .csr
                    .read_for_profile(
                        entry.addr,
                        priv_level,
                        self.cpu.profile(),
                    )
                    .unwrap_or(0)
            })
            .collect()
    }

    /// Restore CSR values from GDB snapshot.
    fn restore_csrs(&mut self, csrs: &[u64]) {
        use crate::gdb_csr::GDB_CSRS;
        let priv_level = self.cpu.priv_level;
        let profile = self.cpu.profile;
        for (i, entry) in GDB_CSRS.iter().enumerate() {
            if let Some(&val) = csrs.get(i) {
                let _ = self
                    .cpu
                    .csr
                    .write_for_profile(entry.addr, val, priv_level, &profile);
            }
        }
    }

    /// Check GDB breakpoint at PC. Returns true if hit.
    /// Called from exec loop before executing a TB.
    /// Sets stop_reason=Breakpoint and requests pause as
    /// side effects so check_monitor_pause will park.
    pub fn gdb_check_breakpoint(&self, pc: u64) -> bool {
        if let Some(ref gs) = self.gdb_state {
            if gs.is_connected()
                && gs.has_breakpoints()
                && gs.hit_breakpoint(pc)
            {
                gs.set_stop_reason(
                    machina_gdbstub::handler::StopReason::Breakpoint,
                );
                gs.request_pause();
                return true;
            }
        }
        false
    }

    /// Check if GDB stepping mode is active.
    pub fn gdb_is_stepping(&self) -> bool {
        if let Some(ref gs) = self.gdb_state {
            gs.is_stepping()
        } else {
            false
        }
    }

    /// Complete a single step: transition Stepping -> Paused.
    pub fn gdb_complete_step(&self) {
        if let Some(ref gs) = self.gdb_state {
            gs.complete_step();
        }
    }
}

impl GdbTarget for FullSystemCpu {
    fn read_registers(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(GDB_NUM_REGS * 8);
        // x0-x31
        for &val in &self.cpu.gpr {
            buf.extend_from_slice(&val.to_le_bytes());
        }
        // pc
        buf.extend_from_slice(&self.cpu.pc.to_le_bytes());
        // f0-f31
        for &val in &self.cpu.fpr {
            buf.extend_from_slice(&val.to_le_bytes());
        }
        buf
    }

    fn write_registers(&mut self, data: &[u8]) -> bool {
        if data.len() < GDB_NUM_REGS * 8 {
            return false;
        }
        for (i, slot) in self.cpu.gpr.iter_mut().enumerate() {
            let off = i * 8;
            *slot = u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        }
        self.cpu.pc = u64::from_le_bytes(
            data[NUM_GPRS * 8..NUM_GPRS * 8 + 8].try_into().unwrap(),
        );
        for (i, slot) in self.cpu.fpr.iter_mut().enumerate() {
            let off = (NUM_GPRS + 1 + i) * 8;
            *slot = u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        }
        true
    }

    fn read_register(&self, reg: usize) -> Vec<u8> {
        match reg {
            0..=31 => self.cpu.gpr[reg].to_le_bytes().to_vec(),
            32 => self.cpu.pc.to_le_bytes().to_vec(),
            33..=64 => self.cpu.fpr[reg - 33].to_le_bytes().to_vec(),
            65 => (self.cpu.priv_level as u64).to_le_bytes().to_vec(),
            r if r >= 66 => {
                use crate::gdb_csr::csr_by_gdb_reg;
                match csr_by_gdb_reg(r) {
                    Some(entry) => {
                        let val = self
                            .cpu
                            .csr
                            .read_for_profile(
                                entry.addr,
                                self.cpu.priv_level,
                                self.cpu.profile(),
                            )
                            .unwrap_or(0);
                        val.to_le_bytes().to_vec()
                    }
                    None => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    fn write_register(&mut self, reg: usize, val: &[u8]) -> bool {
        if val.len() < 8 {
            return false;
        }
        let v = u64::from_le_bytes(val[..8].try_into().unwrap());
        match reg {
            0 => {}
            1..=31 => self.cpu.gpr[reg] = v,
            32 => self.cpu.pc = v,
            33..=64 => self.cpu.fpr[reg - 33] = v,
            65 => {}
            r if r >= 66 => {
                use crate::gdb_csr::csr_by_gdb_reg;
                match csr_by_gdb_reg(r) {
                    Some(entry) => {
                        let profile = self.cpu.profile;
                        let _ = self.cpu.csr.write_for_profile(
                            entry.addr,
                            v,
                            self.cpu.priv_level,
                            &profile,
                        );
                    }
                    None => return false,
                }
            }
            _ => return false,
        }
        true
    }

    fn read_memory(&self, addr: u64, len: usize) -> Vec<u8> {
        gdb_read_phys(
            &self.ram_block,
            self.cpu.ram_base,
            self.cpu.ram_end,
            self.address_space.as_deref(),
            addr,
            len,
        )
    }

    fn write_memory(&mut self, addr: u64, data: &[u8]) -> bool {
        gdb_write_phys(
            &self.ram_block,
            self.cpu.ram_base,
            self.cpu.ram_end,
            self.address_space.as_deref(),
            addr,
            data,
        )
    }

    fn set_breakpoint(&mut self, type_: u8, addr: u64, _kind: u32) -> bool {
        if let Some(ref gs) = self.gdb_state {
            match type_ {
                0 | 1 => gs.set_breakpoint(addr),
                _ => false,
            }
        } else {
            false
        }
    }

    fn remove_breakpoint(&mut self, type_: u8, addr: u64, _kind: u32) -> bool {
        if let Some(ref gs) = self.gdb_state {
            match type_ {
                0 | 1 => gs.remove_breakpoint(addr),
                _ => false,
            }
        } else {
            false
        }
    }

    fn resume(&mut self) {
        if let Some(ref gs) = self.gdb_state {
            gs.request_resume();
        }
    }

    fn step(&mut self) {
        if let Some(ref gs) = self.gdb_state {
            gs.request_step();
        }
    }

    fn get_pc(&self) -> u64 {
        self.cpu.pc
    }

    fn get_stop_reason(&self) -> StopReason {
        if let Some(ref gs) = self.gdb_state {
            gs.get_stop_reason()
        } else {
            StopReason::Breakpoint
        }
    }
}
