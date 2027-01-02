#![forbid(unsafe_code)]

// machina-system: CPU management, power state, and GuestCpu bridge.

pub mod aarch64_cpu;
pub mod builtin;
pub mod cpus;
pub mod gdb;
pub mod gdb_csr;
pub mod loongarch_cpu;
pub mod power;

pub use builtin::FirmwareCallFn;
pub use cpus::FullSystemCpu;
pub use power::{CpuPowerState, PowerWaitOutcome, StopSignal, WakeCallback};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

use machina_accel::exec::exec_loop::{cpu_exec_loop, ExitReason};
use machina_accel::exec::{PerCpuState, SharedState};
use machina_accel::GuestCpu;
use machina_accel::HostCodeGen;
use machina_core::time_domain::TimeDomainCoordinator;
use machina_core::vtime::QuantumScheduler;
use machina_core::wfi::WfiWaker;

use crate::aarch64_cpu::Aarch64FullSystemCpu;
use crate::loongarch_cpu::LoongArchFullSystemCpu;

/// Post-join cleanup callback invoked at step 5 of the WP5 stop protocol
/// (after all vCPU threads join and before CPU state is dropped).
pub type StopHookFn = Box<dyn FnMut() + Send>;

enum ManagedCpu {
    Riscv(Box<FullSystemCpu>),
    LoongArch(Box<LoongArchFullSystemCpu>),
    Aarch64(Box<Aarch64FullSystemCpu>),
}

impl ManagedCpu {
    fn set_run_gate(&mut self, run_gate: Option<Arc<AtomicBool>>) {
        match self {
            ManagedCpu::Riscv(cpu) => cpu.set_run_gate(run_gate),
            ManagedCpu::LoongArch(cpu) => cpu.set_run_gate(run_gate),
            ManagedCpu::Aarch64(cpu) => cpu.set_run_gate(run_gate),
        }
    }

    fn power_state(&self) -> Arc<CpuPowerState> {
        match self {
            ManagedCpu::Riscv(cpu) => cpu.power_state(),
            ManagedCpu::LoongArch(cpu) => cpu.power_state(),
            ManagedCpu::Aarch64(cpu) => cpu.power_state(),
        }
    }

    fn exit_request_handle(&self) -> WakeCallback {
        match self {
            ManagedCpu::Riscv(cpu) => cpu.exit_request_handle(),
            ManagedCpu::LoongArch(cpu) => cpu.exit_request_handle(),
            ManagedCpu::Aarch64(cpu) => cpu.exit_request_handle(),
        }
    }

    fn vtime_sched(&self) -> Option<(Arc<QuantumScheduler>, usize)> {
        match self {
            ManagedCpu::Riscv(cpu) => cpu.vtime_sched(),
            ManagedCpu::LoongArch(cpu) => cpu.vtime_sched(),
            ManagedCpu::Aarch64(cpu) => cpu.vtime_sched(),
        }
    }

    fn vtime_coordinator(
        &self,
    ) -> Option<(Arc<TimeDomainCoordinator>, usize, usize)> {
        match self {
            ManagedCpu::Riscv(cpu) => cpu.vtime_coordinator(),
            ManagedCpu::LoongArch(cpu) => cpu.vtime_coordinator(),
            ManagedCpu::Aarch64(cpu) => cpu.vtime_coordinator(),
        }
    }

    fn quantum_scheduler(&self) -> Option<Arc<QuantumScheduler>> {
        match self {
            ManagedCpu::Riscv(cpu) => cpu.quantum_scheduler(),
            ManagedCpu::LoongArch(cpu) => cpu.quantum_scheduler(),
            ManagedCpu::Aarch64(cpu) => cpu.quantum_scheduler(),
        }
    }

    fn clear_vtime_turn(&self) {
        match self {
            ManagedCpu::Riscv(cpu) => cpu.clear_vtime_turn(),
            ManagedCpu::LoongArch(cpu) => cpu.clear_vtime_turn(),
            ManagedCpu::Aarch64(cpu) => cpu.clear_vtime_turn(),
        }
    }

    fn transient_wfi_waker(&self) -> WakeCallback {
        let vtime = self.quantum_scheduler();
        match self {
            ManagedCpu::Riscv(cpu) => {
                let wk = cpu.wfi_waker();
                Arc::new(move || {
                    wk.notify();
                    if let Some(ref sched) = vtime {
                        sched.wake_all();
                    }
                })
            }
            ManagedCpu::LoongArch(cpu) => {
                let intr = cpu.interrupt_state();
                Arc::new(move || {
                    if let Some(ref state) = intr {
                        state.wake_waiters();
                    }
                    if let Some(ref sched) = vtime {
                        sched.wake_all();
                    }
                })
            }
            ManagedCpu::Aarch64(cpu) => {
                let intr = cpu.interrupt_state();
                Arc::new(move || {
                    if let Some(ref state) = intr {
                        state.wake();
                    }
                    if let Some(ref sched) = vtime {
                        sched.wake_all();
                    }
                })
            }
        }
    }

    fn transient_pause_waiter(&self) -> WakeCallback {
        let wake_wfi = self.transient_wfi_waker();
        let power = self.power_state();
        Arc::new(move || {
            wake_wfi();
            power.wake_waiters();
        })
    }

    fn permanent_stop_waiter(&self) -> WakeCallback {
        let power = self.power_state();
        let vtime = self.vtime_sched();
        match self {
            ManagedCpu::Riscv(cpu) => {
                let wk = cpu.wfi_waker();
                Arc::new(move || {
                    wk.stop();
                    if let Some((ref sched, vcpu_idx)) = vtime {
                        sched.mark_exited(vcpu_idx);
                    }
                    power.request_stop();
                })
            }
            ManagedCpu::LoongArch(cpu) => {
                let intr = cpu.interrupt_state();
                Arc::new(move || {
                    if let Some(ref state) = intr {
                        state.wake_waiters();
                    }
                    if let Some((ref sched, vcpu_idx)) = vtime {
                        sched.mark_exited(vcpu_idx);
                    }
                    power.request_stop();
                })
            }
            ManagedCpu::Aarch64(cpu) => {
                let intr = cpu.interrupt_state();
                Arc::new(move || {
                    if let Some(ref state) = intr {
                        state.wake();
                    }
                    if let Some((ref sched, vcpu_idx)) = vtime {
                        sched.mark_exited(vcpu_idx);
                    }
                    power.request_stop();
                })
            }
        }
    }

    fn apply_power_on_entry(&mut self, entry_pc: u64, opaque: Option<u64>) {
        match self {
            ManagedCpu::Riscv(cpu) => {
                cpu.apply_power_on_entry(entry_pc, opaque);
            }
            ManagedCpu::LoongArch(cpu) => cpu.apply_power_on_entry(entry_pc),
            ManagedCpu::Aarch64(cpu) => {
                cpu.apply_power_on_entry(entry_pc, opaque);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EpochOutcome {
    Paused,
    Stopped,
    BufferFull,
    Exit(ExitReason),
}

struct RuntimeHooksGuard {
    stop_signal: Arc<StopSignal>,
    exit_reg_ids: Vec<u64>,
    waiter_reg_ids: Vec<u64>,
    power_states: Vec<Arc<CpuPowerState>>,
}

impl RuntimeHooksGuard {
    fn install(
        stop_signal: Arc<StopSignal>,
        extra_wfi: Option<&Arc<WfiWaker>>,
        cpus: &[ManagedCpu],
    ) -> Self {
        let mut exit_reg_ids = Vec::with_capacity(cpus.len());
        let mut waiter_reg_ids = Vec::with_capacity(cpus.len() + 1);
        let mut power_states = Vec::with_capacity(cpus.len());

        for cpu in cpus {
            let ps = cpu.power_state();
            let exit_req = cpu.exit_request_handle();
            let wake_wfi = cpu.transient_wfi_waker();
            let stop_waiter = cpu.permanent_stop_waiter();

            ps.attach_runtime_hooks(Arc::clone(&exit_req), wake_wfi);
            exit_reg_ids.push(stop_signal.register_exit_request(exit_req));
            waiter_reg_ids.push(stop_signal.register_waiter(stop_waiter));
            power_states.push(ps);
        }

        if let Some(wk) = extra_wfi {
            let wk = Arc::clone(wk);
            waiter_reg_ids
                .push(stop_signal.register_waiter(Arc::new(move || wk.stop())));
        }

        Self {
            stop_signal,
            exit_reg_ids,
            waiter_reg_ids,
            power_states,
        }
    }
}

impl Drop for RuntimeHooksGuard {
    fn drop(&mut self) {
        for ps in &self.power_states {
            ps.detach_runtime_hooks();
        }
        self.stop_signal
            .unregister_exit_requests(&self.exit_reg_ids);
        self.stop_signal.unregister_waiters(&self.waiter_reg_ids);
    }
}

pub struct CpuManager {
    stop_signal: Arc<StopSignal>,
    wfi_waker: Option<Arc<WfiWaker>>,
    cpus: Vec<ManagedCpu>,
    /// Optional firmware call handler for builtin mode.
    /// When set, S-mode ecalls are dispatched here instead
    /// of being delivered as CPU trap exceptions.
    firmware_handler: Option<FirmwareCallFn>,
    /// Cleanup hooks invoked after all vCPU threads join (step 5 of stop).
    stop_hooks: Vec<StopHookFn>,
}

impl CpuManager {
    #[must_use]
    pub fn new() -> Self {
        Self::with_stop_signal(Arc::new(StopSignal::new()))
    }

    /// Create a manager sharing a cluster/multi-cluster [`StopSignal`].
    /// When any cluster sharing `stop_signal` shuts down, resets, or exits,
    /// all other clusters sharing it are stopped cleanly in WP5 order.
    #[must_use]
    pub fn with_stop_signal(stop_signal: Arc<StopSignal>) -> Self {
        Self {
            stop_signal,
            wfi_waker: None,
            cpus: Vec::new(),
            firmware_handler: None,
            stop_hooks: Vec::new(),
        }
    }

    /// Return a clone of this manager's [`StopSignal`] so external devices,
    /// shutdown handlers, or sibling clusters can trigger a coordinated stop.
    #[must_use]
    pub fn stop_signal(&self) -> Arc<StopSignal> {
        Arc::clone(&self.stop_signal)
    }

    /// Register a post-join cleanup hook (for example, cancelling ACLINT
    /// device timers) invoked after all vCPU threads join and before `run`
    /// returns.
    pub fn add_stop_hook(&mut self, hook: StopHookFn) {
        self.stop_hooks.push(hook);
    }

    /// Install a firmware call handler for builtin mode.
    /// S-mode ecalls will be dispatched to this handler
    /// instead of being raised as exceptions.
    pub fn set_firmware_handler(&mut self, handler: FirmwareCallFn) {
        self.firmware_handler = Some(handler);
    }

    pub fn set_wfi_waker(&mut self, wk: Arc<WfiWaker>) {
        self.wfi_waker = Some(wk);
    }

    /// Get a clone of the running flag for external stop.
    #[must_use]
    pub fn running_flag(&self) -> Arc<AtomicBool> {
        self.stop_signal.running_flag()
    }

    /// Number of managed vCPUs in this cluster.
    #[must_use]
    pub fn cpu_count(&self) -> usize {
        self.cpus.len()
    }

    /// Add a CPU to be managed. Ownership is transferred.
    pub fn add_cpu(&mut self, cpu: FullSystemCpu) {
        assert!(
            self.cpus.iter().all(|c| matches!(c, ManagedCpu::Riscv(_))),
            "CpuManager cannot mix RISC-V and LoongArch CPUs in one cluster"
        );
        let mut boxed = Box::new(cpu);
        boxed.register_atomic_peer_waker();
        self.cpus.push(ManagedCpu::Riscv(boxed));
    }

    /// Add a LoongArch CPU to be managed. Ownership is transferred.
    pub fn add_loongarch_cpu(&mut self, cpu: LoongArchFullSystemCpu) {
        assert!(
            self.cpus
                .iter()
                .all(|c| matches!(c, ManagedCpu::LoongArch(_))),
            "CpuManager cannot mix RISC-V and LoongArch CPUs in one cluster"
        );
        self.cpus.push(ManagedCpu::LoongArch(Box::new(cpu)));
    }

    /// Add an AArch64 CPU to be managed. Ownership is transferred.
    pub fn add_aarch64_cpu(&mut self, cpu: Aarch64FullSystemCpu) {
        assert!(
            self.cpus
                .iter()
                .all(|c| matches!(c, ManagedCpu::Aarch64(_))),
            "CpuManager cannot mix different ISAs in one cluster"
        );
        self.cpus.push(ManagedCpu::Aarch64(Box::new(cpu)));
    }

    /// Access a managed AArch64 CPU by index.
    pub fn aarch64_cpu(&self, idx: usize) -> &Aarch64FullSystemCpu {
        match &self.cpus[idx] {
            ManagedCpu::Aarch64(cpu) => cpu.as_ref(),
            _ => panic!("managed CPU {idx} is not an AArch64 CPU"),
        }
    }

    /// Access a managed AArch64 CPU mutably by index.
    pub fn aarch64_cpu_mut(&mut self, idx: usize) -> &mut Aarch64FullSystemCpu {
        match &mut self.cpus[idx] {
            ManagedCpu::Aarch64(cpu) => cpu.as_mut(),
            _ => panic!("managed CPU {idx} is not an AArch64 CPU"),
        }
    }

    /// Access a managed LoongArch CPU by index.
    pub fn loongarch_cpu(&self, idx: usize) -> &LoongArchFullSystemCpu {
        match &self.cpus[idx] {
            ManagedCpu::LoongArch(cpu) => cpu.as_ref(),
            ManagedCpu::Riscv(_) | ManagedCpu::Aarch64(_) => {
                panic!("managed CPU {idx} is not a LoongArch CPU")
            }
        }
    }

    /// Access a managed LoongArch CPU mutably by index.
    pub fn loongarch_cpu_mut(
        &mut self,
        idx: usize,
    ) -> &mut LoongArchFullSystemCpu {
        match &mut self.cpus[idx] {
            ManagedCpu::LoongArch(cpu) => cpu.as_mut(),
            ManagedCpu::Riscv(_) | ManagedCpu::Aarch64(_) => {
                panic!("managed CPU {idx} is not a LoongArch CPU")
            }
        }
    }

    /// Access a managed CPU by index.
    pub fn cpu(&self, idx: usize) -> &FullSystemCpu {
        match &self.cpus[idx] {
            ManagedCpu::Riscv(cpu) => cpu.as_ref(),
            ManagedCpu::LoongArch(_) | ManagedCpu::Aarch64(_) => {
                panic!("managed CPU {idx} is not a RISC-V CPU")
            }
        }
    }

    /// Access a managed CPU mutably by index.
    pub fn cpu_mut(&mut self, idx: usize) -> &mut FullSystemCpu {
        match &mut self.cpus[idx] {
            ManagedCpu::Riscv(cpu) => cpu.as_mut(),
            ManagedCpu::LoongArch(_) | ManagedCpu::Aarch64(_) => {
                panic!("managed CPU {idx} is not a RISC-V CPU")
            }
        }
    }

    /// Return a shareable handle to a managed vCPU's [`CpuPowerState`].
    #[must_use]
    pub fn power_state(&self, idx: usize) -> Arc<CpuPowerState> {
        self.cpus[idx].power_state()
    }

    /// Execute WP5 stop steps 1-3:
    /// 1) clear the global running flag,
    /// 2) send exit requests to all managed vCPUs,
    /// 3) wake all WFI wakers and `CpuPowerState` waiters.
    pub fn stop(&self) {
        self.stop_signal.stop();
        for cpu in &self.cpus {
            (cpu.exit_request_handle())();
        }
        if let Some(ref wk) = self.wfi_waker {
            wk.stop();
        }
        for cpu in &self.cpus {
            (cpu.permanent_stop_waiter())();
        }
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.stop_signal.is_running()
    }

    /// Run all owned CPUs using one OS thread per vCPU for both RISC-V and
    /// LoongArch clusters. Blocks until execution exits, joins all vCPU
    /// threads, and invokes all registered stop hooks before returning.
    pub fn run<B>(&mut self, shared: &SharedState<B>) -> ExitReason
    where
        B: HostCodeGen + Send + Sync,
    {
        if self.cpus.is_empty() {
            self.run_stop_hooks();
            return ExitReason::Exit(0);
        }

        let stop_signal = Arc::clone(&self.stop_signal);
        let runtime_guard = RuntimeHooksGuard::install(
            Arc::clone(&stop_signal),
            self.wfi_waker.as_ref(),
            &self.cpus,
        );

        let exit = if !stop_signal.is_running() {
            stop_signal.stop();
            ExitReason::Halted
        } else {
            let firmware_handler = self.firmware_handler.clone();
            Self::run_cpus(
                shared,
                &stop_signal,
                firmware_handler.as_ref(),
                &mut self.cpus,
            )
        };

        // Detach runtime exit/wake hooks before running step-5 cleanup hooks
        // and returning to the caller.
        drop(runtime_guard);

        // Step 5: invoke cleanup hooks (e.g. cancel device timers) after all
        // vCPU threads have joined and before CPU state can be dropped.
        self.run_stop_hooks();

        exit
    }

    fn run_stop_hooks(&mut self) {
        for hook in &mut self.stop_hooks {
            hook();
        }
    }

    fn run_cpus<B>(
        shared: &SharedState<B>,
        stop_signal: &Arc<StopSignal>,
        firmware_handler: Option<&FirmwareCallFn>,
        cpus: &mut [ManagedCpu],
    ) -> ExitReason
    where
        B: HostCodeGen + Sync,
    {
        let pause_exit_requests: Vec<WakeCallback> =
            cpus.iter().map(ManagedCpu::exit_request_handle).collect();
        let pause_waiters: Vec<WakeCallback> = cpus
            .iter()
            .map(ManagedCpu::transient_pause_waiter)
            .collect();
        let run_gate = Arc::new(AtomicBool::new(true));

        for cpu in cpus.iter_mut() {
            cpu.set_run_gate(Some(Arc::clone(&run_gate)));
        }

        let exit = loop {
            if !stop_signal.is_running() {
                stop_signal.stop();
                break ExitReason::Halted;
            }
            run_gate.store(true, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel::<(usize, EpochOutcome)>();

            let first_outcome = std::thread::scope(|scope| {
                for (idx, cpu) in cpus.iter_mut().enumerate() {
                    let tx = tx.clone();
                    let stop_signal = Arc::clone(stop_signal);
                    let run_gate = Arc::clone(&run_gate);
                    scope.spawn(move || {
                        let outcome = Self::run_vcpu_epoch(
                            shared,
                            &stop_signal,
                            &run_gate,
                            firmware_handler,
                            cpu,
                        );
                        let _ = tx.send((idx, outcome));
                    });
                }
                drop(tx);

                let first = rx
                    .recv()
                    .map(|(_, outcome)| outcome)
                    .unwrap_or(EpochOutcome::Stopped);

                match first {
                    EpochOutcome::BufferFull if stop_signal.is_running() => {
                        // Transient pause for BufferFull TB flush:
                        // close run_gate, break goto_tb chains, and wake WFI
                        // and power-state waiters without permanent stop.
                        run_gate.store(false, Ordering::SeqCst);
                        for cb in &pause_exit_requests {
                            cb();
                        }
                        for cb in &pause_waiters {
                            cb();
                        }
                    }
                    _ => {
                        // WP5 stop steps 1-3 across this cluster and any
                        // sibling clusters sharing `stop_signal`.
                        run_gate.store(false, Ordering::SeqCst);
                        stop_signal.stop();
                    }
                }

                first
            });

            // Step 4 complete: all scoped vCPU threads have joined here.
            let mut final_exit: Option<ExitReason> = match first_outcome {
                EpochOutcome::Exit(reason) => Some(reason),
                EpochOutcome::Stopped => Some(ExitReason::Halted),
                EpochOutcome::BufferFull | EpochOutcome::Paused => None,
            };
            let mut saw_stopped =
                matches!(first_outcome, EpochOutcome::Stopped);
            let mut saw_buffer_full =
                matches!(first_outcome, EpochOutcome::BufferFull);

            while let Ok((_, outcome)) = rx.try_recv() {
                match outcome {
                    EpochOutcome::Exit(reason) => {
                        if final_exit.is_none()
                            || matches!(final_exit, Some(ExitReason::Halted))
                        {
                            final_exit = Some(reason);
                        }
                    }
                    EpochOutcome::Stopped => saw_stopped = true,
                    EpochOutcome::BufferFull => saw_buffer_full = true,
                    EpochOutcome::Paused => {}
                }
            }

            if let Some(reason) = final_exit {
                stop_signal.stop();
                break reason;
            }
            if saw_stopped || !stop_signal.is_running() {
                stop_signal.stop();
                break ExitReason::Halted;
            }
            if !saw_buffer_full {
                stop_signal.stop();
                break ExitReason::Halted;
            }

            // All vCPU threads are joined here, so no thread is executing or
            // looking up TBs while the store and code buffer are flushed.
            shared.reset_code_cache();
            for cpu in cpus.iter() {
                if let Some((sched, vcpu_idx)) = cpu.vtime_sched() {
                    sched.mark_running(vcpu_idx);
                }
                if let Some((coord, domain_id, vcpu_idx)) =
                    cpu.vtime_coordinator()
                {
                    coord.mark_vcpu_running(domain_id, vcpu_idx);
                }
            }
        };

        for cpu in cpus.iter_mut() {
            cpu.set_run_gate(None);
        }

        exit
    }

    fn run_vcpu_epoch<B>(
        shared: &SharedState<B>,
        stop_signal: &StopSignal,
        run_gate: &AtomicBool,
        firmware_handler: Option<&FirmwareCallFn>,
        cpu: &mut ManagedCpu,
    ) -> EpochOutcome
    where
        B: HostCodeGen,
    {
        struct RfenceActiveGuard {
            slot: Option<Arc<machina_core::rfence::RemoteFenceSlot>>,
            active: bool,
        }
        impl RfenceActiveGuard {
            fn enter(&mut self, cpu: &mut ManagedCpu) {
                if self.active {
                    return;
                }
                if let Some(ref slot) = self.slot {
                    if let ManagedCpu::Riscv(rv) = cpu {
                        rv.cpu.mmu.flush();
                        rv.invalidate_inline_jmp_cache();
                    }
                    let ops = slot.enter_active();
                    if ops.sfence_vma || ops.fence_i {
                        if let ManagedCpu::Riscv(rv) = cpu {
                            if ops.sfence_vma {
                                rv.cpu.mmu.flush();
                            }
                            rv.invalidate_inline_jmp_cache();
                            rv.cpu.jmp_cache_flush_pending = true;
                            if ops.fence_i && !rv.tracks_code_page_writes() {
                                rv.cpu.tb_flush_pending = true;
                            }
                        }
                    }
                    self.active = true;
                }
            }

            fn leave(&mut self) {
                if self.active {
                    if let Some(ref slot) = self.slot {
                        slot.leave_active();
                    }
                    self.active = false;
                }
            }
        }
        impl Drop for RfenceActiveGuard {
            fn drop(&mut self) {
                self.leave();
            }
        }

        struct VtimeExitGuard {
            vtime: Option<(Arc<QuantumScheduler>, usize)>,
            coord: Option<(Arc<TimeDomainCoordinator>, usize, usize)>,
        }
        impl Drop for VtimeExitGuard {
            fn drop(&mut self) {
                if let Some((ref coord, domain_id, vcpu_idx)) = self.coord {
                    coord.exit_vcpu(domain_id, vcpu_idx);
                }
                if let Some((ref sched, vcpu_idx)) = self.vtime {
                    sched.mark_exited(vcpu_idx);
                }
            }
        }

        let _vtime_exit_guard = VtimeExitGuard {
            vtime: cpu.vtime_sched(),
            coord: cpu.vtime_coordinator(),
        };
        let rfence_slot = match cpu {
            ManagedCpu::Riscv(rv) => rv.rfence_slot(),
            ManagedCpu::LoongArch(_) | ManagedCpu::Aarch64(_) => None,
        };
        let mut rfence_guard = RfenceActiveGuard {
            slot: rfence_slot,
            active: false,
        };
        let mut per_cpu = PerCpuState::new();
        loop {
            if !stop_signal.is_running() {
                return EpochOutcome::Stopped;
            }
            if !run_gate.load(Ordering::Acquire) {
                return EpochOutcome::Paused;
            }

            let wait_outcome = if !cpu.power_state().should_run() {
                rfence_guard.leave();
                if let Some((coord, domain_id, vcpu_idx)) =
                    cpu.vtime_coordinator()
                {
                    struct PoweredOffCoordGuard {
                        sched: Option<(Arc<QuantumScheduler>, usize)>,
                        coord: Arc<TimeDomainCoordinator>,
                        domain_id: usize,
                        vcpu_idx: usize,
                    }
                    impl Drop for PoweredOffCoordGuard {
                        fn drop(&mut self) {
                            self.coord
                                .leave_vcpu_wfi(self.domain_id, self.vcpu_idx);
                            if let Some((ref sched, idx)) = self.sched {
                                sched.leave_pause(idx);
                            }
                        }
                    }
                    let sched = cpu.vtime_sched();
                    if let Some((ref s, idx)) = sched {
                        s.enter_pause(idx);
                    }
                    let _po_guard = PoweredOffCoordGuard {
                        sched,
                        coord: Arc::clone(&coord),
                        domain_id,
                        vcpu_idx,
                    };
                    coord.enter_vcpu_wfi(domain_id, vcpu_idx);
                    cpu.power_state().wait_until_powered_on(
                        stop_signal.running_flag_ref(),
                        Some(run_gate),
                    )
                } else {
                    if let Some((sched, vcpu_idx)) = cpu.vtime_sched() {
                        while !cpu.power_state().should_run()
                            && stop_signal.is_running()
                            && run_gate.load(Ordering::Acquire)
                        {
                            if !sched.enter_wfi(vcpu_idx, || {
                                cpu.power_state().should_run()
                                    || !stop_signal.is_running()
                                    || !run_gate.load(Ordering::Acquire)
                            }) {
                                break;
                            }
                        }
                    }
                    cpu.power_state().wait_until_powered_on(
                        stop_signal.running_flag_ref(),
                        Some(run_gate),
                    )
                }
            } else {
                cpu.power_state().wait_until_powered_on(
                    stop_signal.running_flag_ref(),
                    Some(run_gate),
                )
            };
            match wait_outcome {
                PowerWaitOutcome::Run { entry_pc, opaque } => {
                    if let Some(pc) = entry_pc {
                        cpu.apply_power_on_entry(pc, opaque);
                        per_cpu.jump_cache.invalidate();
                    }
                }
                PowerWaitOutcome::Paused => return EpochOutcome::Paused,
                PowerWaitOutcome::Stopped => return EpochOutcome::Stopped,
            }

            if !stop_signal.is_running() {
                return EpochOutcome::Stopped;
            }
            if !run_gate.load(Ordering::Acquire) {
                return EpochOutcome::Paused;
            }
            rfence_guard.enter(cpu);

            let exit = match cpu {
                ManagedCpu::Riscv(rv) => {
                    cpu_exec_loop(shared, &mut per_cpu, rv.as_mut())
                }
                ManagedCpu::LoongArch(la) => {
                    cpu_exec_loop(shared, &mut per_cpu, la.as_mut())
                }
                ManagedCpu::Aarch64(arm) => {
                    cpu_exec_loop(shared, &mut per_cpu, arm.as_mut())
                }
            };
            cpu.clear_vtime_turn();

            if !stop_signal.is_running() {
                return EpochOutcome::Stopped;
            }
            if !run_gate.load(Ordering::Acquire) {
                return EpochOutcome::Paused;
            }

            match exit {
                ExitReason::BufferFull => return EpochOutcome::BufferFull,
                ExitReason::Halted => {
                    if !cpu.power_state().should_run() {
                        continue;
                    }
                    return EpochOutcome::Exit(ExitReason::Halted);
                }
                ExitReason::Ecall { priv_level } => {
                    if let ManagedCpu::Riscv(rv) = cpu {
                        // In builtin mode, S-mode ecalls (priv 1) are
                        // dispatched to the host firmware handler instead of
                        // being raised as traps.
                        if priv_level == 1 {
                            if let Some(fw) = firmware_handler {
                                fw(&mut rv.cpu);
                                if !stop_signal.is_running() {
                                    return EpochOutcome::Stopped;
                                }
                                continue;
                            }
                        }
                        // Route ECALL as trap exception:
                        // 8=EcallFromU, 9=EcallFromS, 11=EcallFromM.
                        let cause = match priv_level {
                            0 => 8,
                            1 => 9,
                            3 => 11,
                            _ => 11,
                        };
                        rv.handle_exception(cause, 0);
                        continue;
                    }
                    return EpochOutcome::Exit(ExitReason::Ecall {
                        priv_level,
                    });
                }
                other => return EpochOutcome::Exit(other),
            }
        }
    }
}

impl Default for CpuManager {
    fn default() -> Self {
        Self::new()
    }
}
