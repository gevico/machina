//! Multi-cluster runtime execution for a devicetree-assembled [`Machine`].
//!
//! Each enabled CPU node (`RiscvHartDt` or `LoongArchCpuDt`) is grouped into
//! an ISA-homogeneous cluster (from `/cpus/cpu-map` when present, or by ISA
//! otherwise). Every cluster owns an [`ExecEnv`] and a [`CpuManager`] sharing
//! one [`PlatformConsistency`] (cross-engine atomic lock and code-page
//! registry) and the machine's [`StopSignal`], so any guest power request or
//! cluster exit stops every cluster cleanly.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use machina_accel::exec::{ExecEnv, ExitReason, PlatformConsistency};
use machina_accel::new_host_backend;
use machina_accel::HostBackend;
use machina_core::monitor::MonitorState;
use machina_core::rfence::RemoteFenceSlot;
use machina_core::stimulus::{StimulusAction, StimulusQueue};
use machina_core::time_domain::TimeDomainCoordinator;
use machina_core::vtime::{QuantumScheduler, VirtualClock};
use machina_dt::NodeId;
use machina_guest_aarch64::aarch64::cpu::{
    Aarch64Cpu, Aarch64CpuInterruptState,
    EXIT_FLAG_PTR_OFFSET as AARCH64_EXIT_FLAG_PTR_OFFSET,
    GUEST_BASE_OFFSET as AARCH64_GUEST_BASE_OFFSET,
};
use machina_guest_aarch64::aarch64::sysreg::{
    SYS_CNTFRQ_EL0, SYS_CNTPCT_EL0, SYS_CNTP_CTL_EL0, SYS_CNTP_CVAL_EL0,
    SYS_CNTP_TVAL_EL0, SYS_CNTVCT_EL0, SYS_CNTV_CTL_EL0, SYS_CNTV_CVAL_EL0,
    SYS_CNTV_TVAL_EL0, SYS_ICC_EOIR1_EL1, SYS_ICC_IAR1_EL1,
    SYS_ICC_IGRPEN1_EL1, SYS_ICC_PMR_EL1, SYS_ICC_SGI1R_EL1,
};
use machina_guest_loongarch::loongarch::cpu::{
    LoongArchCpu, LoongArchCpuInterruptState, EXIT_FLAG_PTR_CPU_OFFSET,
    GUEST_BASE_CPU_OFFSET,
};
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_guest_riscv::riscv::csr::PrivLevel;
use machina_hw_arm::dt::ArmCpuDt;
use machina_hw_char::dt::Uart16550Dt;
use machina_hw_core::clock::ClockRegistry;
use machina_hw_core::dt::{CpuResetSlot, CpuResetTarget, PowerRequest};
use machina_hw_core::irq::{InterruptSource, IrqSink};
use machina_hw_intc::aclint::Aclint;
use machina_hw_intc::dt::{ClintDt, GicV3Dt};
use machina_hw_intc::gicv3::GicV3;
use machina_hw_loongarch::dt::{EiointcDt, LoongArchCpuDt, LoongArchIpiDt};
use machina_hw_loongarch::iocsr::VirtIocsrBus;
use machina_hw_misc::dt::MemoryDt;
use machina_hw_riscv::dt::RiscvHartDt;
use machina_hw_riscv::sbi::SbiBackend;
use machina_hw_timer::arm_generic::ArmGenericTimer;
use machina_hw_timer::dt::ArmGenericTimerDt;
use machina_memory::ram::RamBlock;
use machina_memory::AddressSpace;
use machina_system::aarch64_cpu::{
    aarch64_soft_mmu_config, Aarch64FullSystemCpu, PsciCpuOnCallback,
    RealtimeClockSync,
};
use machina_system::cpus::{
    exit_flag_ptr_offset, riscv_soft_mmu_config, FullSystemCpu,
};
use machina_system::gdb::GdbState;
use machina_system::loongarch_cpu::{
    loongarch_soft_mmu_config, LoongArchFullSystemCpu,
};
use machina_system::{CpuManager, CpuPowerState, FirmwareCallFn};
use machina_util::symbols::SymbolTable;

use crate::boot::{
    select_boot_cpu, BiosMode, BootPrivilege, CpuBootState, CpuPower,
};
use crate::error::PlatformError;
use crate::machine::Machine;

/// Optional host-side runtime hooks attached when executing a [`Machine`].
#[derive(Default, Clone)]
pub struct RunHooks {
    /// Guest physical address of an HTIF `tohost` word to poll on RISC-V.
    pub htif_tohost: Option<u64>,
    /// Shared monitor state (`-monitor`, Ctrl+A X/C) for pause/resume/quit.
    pub monitor_state: Option<Arc<MonitorState>>,
    /// Shared GDB remote stub state (`-gdb`, `-s`, `-S`).
    pub gdb_state: Option<Arc<GdbState>>,
}

/// Result returned when [`Machine::run`] finishes executing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineRunResult {
    /// Exit reason reported by the first cluster to finish.
    pub exit: ExitReason,
    /// Guest power request if a power/finisher device triggered shutdown,
    /// reset, or failure.
    pub power: Option<PowerRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClusterIsa {
    Riscv,
    LoongArch,
    Aarch64,
}

enum ResolvedCpu {
    Riscv(Arc<RiscvHartDt>),
    LoongArch(Arc<LoongArchCpuDt>),
    Aarch64(Arc<ArmCpuDt>),
}

impl ResolvedCpu {
    fn isa(&self) -> ClusterIsa {
        match self {
            Self::Riscv(_) => ClusterIsa::Riscv,
            Self::LoongArch(_) => ClusterIsa::LoongArch,
            Self::Aarch64(_) => ClusterIsa::Aarch64,
        }
    }
}

struct ClusterSpec {
    isa: ClusterIsa,
    members: Vec<(usize, ResolvedCpu)>,
}

fn downcast_instance<T: 'static + Send + Sync>(
    machine: &Machine,
    node: NodeId,
) -> Option<Arc<T>> {
    let inst = machine.instances().iter().find(|i| i.node == node)?;
    let dev = Arc::clone(&inst.device);
    let any: Arc<dyn Any + Send + Sync> = dev;
    any.downcast::<T>().ok()
}

fn find_first_instance<T: 'static + Send + Sync>(
    machine: &Machine,
) -> Option<Arc<T>> {
    for inst in machine.instances() {
        let dev = Arc::clone(&inst.device);
        let any: Arc<dyn Any + Send + Sync> = dev;
        if let Ok(found) = any.downcast::<T>() {
            return Some(found);
        }
    }
    None
}

/// Maps each CPU node referenced in `/cpus/cpu-map/<cluster>/...` to its
/// cluster name.
fn cpu_map_clusters(machine: &Machine) -> HashMap<NodeId, String> {
    let mut map = HashMap::new();
    let tree = machine.tree();
    let Some(cpu_map) = tree.node_by_path("/cpus/cpu-map") else {
        return map;
    };
    let Ok(clusters) = tree.children(cpu_map) else {
        return map;
    };
    for &cluster in clusters {
        let Ok(name) = tree.name(cluster) else {
            continue;
        };
        let mut stack = vec![cluster];
        while let Some(node) = stack.pop() {
            if let Ok(phandle) = tree.get_u32(node, "cpu") {
                if let Some(cpu_node) = tree.node_by_phandle(phandle) {
                    map.insert(cpu_node, name.to_string());
                }
            }
            if let Ok(children) = tree.children(node) {
                stack.extend(children.iter().copied());
            }
        }
    }
    map
}

/// Partitions all enabled CPUs into homogeneous ISA clusters.
fn discover_clusters(
    machine: &Machine,
) -> Result<Vec<ClusterSpec>, PlatformError> {
    let cluster_names = cpu_map_clusters(machine);
    let mut grouped: BTreeMap<String, Vec<(usize, ResolvedCpu)>> =
        BTreeMap::new();

    for cpu_ref in machine.cpus() {
        let resolved = if let Some(rv) =
            downcast_instance::<RiscvHartDt>(machine, cpu_ref.node)
        {
            ResolvedCpu::Riscv(rv)
        } else if let Some(la) =
            downcast_instance::<LoongArchCpuDt>(machine, cpu_ref.node)
        {
            ResolvedCpu::LoongArch(la)
        } else if let Some(arm) =
            downcast_instance::<ArmCpuDt>(machine, cpu_ref.node)
        {
            ResolvedCpu::Aarch64(arm)
        } else {
            return Err(PlatformError::Runtime {
                reason: format!(
                    "enabled CPU {} has no supported runtime driver",
                    cpu_ref.path
                ),
            });
        };

        let cname =
            cluster_names
                .get(&cpu_ref.node)
                .cloned()
                .unwrap_or_else(|| match resolved.isa() {
                    ClusterIsa::Riscv => String::from("riscv"),
                    ClusterIsa::LoongArch => String::from("loongarch"),
                    ClusterIsa::Aarch64 => String::from("aarch64"),
                });
        grouped
            .entry(cname)
            .or_default()
            .push((cpu_ref.index, resolved));
    }

    if grouped.is_empty() {
        return Err(PlatformError::Runtime {
            reason: String::from("machine has no enabled CPUs to run"),
        });
    }

    let mut clusters = Vec::with_capacity(grouped.len());
    for (name, members) in grouped {
        let isa = members[0].1.isa();
        for &(idx, ref cpu) in &members[1..] {
            if cpu.isa() != isa {
                return Err(PlatformError::Runtime {
                    reason: format!(
                        "cluster '{name}' mixes incompatible CPU ISAs \
                         (cpu index {idx})"
                    ),
                });
            }
        }
        clusters.push(ClusterSpec { isa, members });
    }
    Ok(clusters)
}

type RamWindow = (u64, Arc<RamBlock>);

/// Locates the primary writable RAM window and optional read-only boot ROM
/// window from probed `MemoryDt` instances.
fn discover_memory_windows(
    machine: &Machine,
) -> Result<(RamWindow, Option<RamWindow>), PlatformError> {
    let tree = machine.tree();
    let mut main_ram: Option<(u64, Arc<RamBlock>)> = None;
    let mut fallback_ram: Option<(u64, Arc<RamBlock>)> = None;
    let mut boot_rom: Option<(u64, Arc<RamBlock>)> = None;

    for inst in machine.instances() {
        let dev = Arc::clone(&inst.device);
        let any: Arc<dyn Any + Send + Sync> = dev;
        let Ok(mem) = any.downcast::<MemoryDt>() else {
            continue;
        };
        let is_memory_node = tree
            .get_str(inst.node, "device_type")
            .is_ok_and(|t| t == "memory");
        for (base, block) in mem.ranges() {
            if mem.is_writable() {
                if is_memory_node {
                    if main_ram
                        .as_ref()
                        .is_none_or(|(_, b)| block.size() > b.size())
                    {
                        main_ram = Some((*base, Arc::clone(block)));
                    }
                } else if fallback_ram
                    .as_ref()
                    .is_none_or(|(_, b)| block.size() > b.size())
                {
                    fallback_ram = Some((*base, Arc::clone(block)));
                }
            } else if boot_rom.is_none() {
                boot_rom = Some((*base, Arc::clone(block)));
            }
        }
    }

    let ram =
        main_ram
            .or(fallback_ram)
            .ok_or_else(|| {
                PlatformError::Runtime {
            reason: String::from(
                "machine has no writable RAM or SRAM region to execute from",
            ),
        }
            })?;
    Ok((ram, boot_rom))
}

fn apply_riscv_boot_state(
    cpu: &mut RiscvCpu,
    boot: &CpuBootState,
) -> Result<(), PlatformError> {
    cpu.pc = boot.entry;
    // Initialize architectural CSRs in Machine mode before dropping to the
    // target boot privilege level (e.g. Supervisor for builtin SBI).
    cpu.set_priv(PrivLevel::Machine);
    for &(reg, val) in &boot.gprs {
        if reg > 0 && (reg as usize) < cpu.gpr.len() {
            cpu.gpr[reg as usize] = val;
        }
    }
    for &(addr, val) in &boot.csrs {
        cpu.try_csr_write(addr as u16, val).map_err(|_| {
            PlatformError::Runtime {
                reason: format!(
                    "illegal RISC-V CSR write {addr:#x} = {val:#x} during boot"
                ),
            }
        })?;
    }
    cpu.pmp.sync_from_csr(&cpu.csr.pmpcfg, &cpu.csr.pmpaddr);
    match boot.privilege {
        BootPrivilege::Reset | BootPrivilege::Machine => {
            cpu.set_priv(PrivLevel::Machine);
        }
        BootPrivilege::Supervisor => cpu.set_priv(PrivLevel::Supervisor),
    }
    Ok(())
}

fn apply_loongarch_boot_state(cpu: &mut LoongArchCpu, boot: &CpuBootState) {
    cpu.set_pc(boot.entry);
    for &(reg, val) in &boot.gprs {
        if reg > 0 && reg < 32 {
            cpu.write_gpr(reg as usize, val);
        }
    }
}

fn power_state_for(boot: &CpuBootState) -> Arc<CpuPowerState> {
    match boot.power {
        CpuPower::On => Arc::new(CpuPowerState::new_powered_on()),
        CpuPower::Off => Arc::new(CpuPowerState::new_powered_off()),
    }
}

struct PowerStateResetTarget(Arc<CpuPowerState>);

impl CpuResetTarget for PowerStateResetTarget {
    fn power_on(&self, entry_pc: u64) {
        self.0.power_on(entry_pc);
    }

    fn try_power_on_with_arg(&self, entry_pc: u64, opaque: u64) -> bool {
        self.0.try_power_on_with_arg(entry_pc, opaque)
    }

    fn power_off(&self) {
        self.0.power_off();
    }

    fn is_powered_on(&self) -> bool {
        self.0.is_powered_on()
    }
}

struct PreparedCluster {
    mgr: CpuManager,
    env: ExecEnv<machina_accel::HostBackend>,
    /// Shared LoongArch IOCSR bus kept alive for the lifetime of `mgr`
    /// because each `LoongArchCpu` holds a raw pointer to it.
    _iocsr_bus: Option<Arc<VirtIocsrBus>>,
}

/// RAII cleanup guard declared after `Vec<PreparedCluster>` so timers and
/// device exit-request callbacks are unconditionally torn down before any
/// cluster's `CpuManager` (and raw `neg_align` CPU pointers) is dropped.
#[derive(Default)]
struct ClusterCleanup {
    riscv_harts: Vec<Arc<RiscvHartDt>>,
    clints: Vec<Arc<Aclint>>,
    vtime_clocks: Option<Arc<ClockRegistry>>,
    vtime_stimulus: Option<Arc<StimulusQueue>>,
    loongarch_irqs: Vec<Arc<LoongArchCpuInterruptState>>,
    aarch64_irqs: Vec<Arc<Aarch64CpuInterruptState>>,
    reset_slots: Vec<Arc<CpuResetSlot>>,
    rfence_slots: Vec<Arc<RemoteFenceSlot>>,
    monitor_state: Option<Arc<MonitorState>>,
    gdb_state: Option<Arc<GdbState>>,
    address_space: Option<Arc<AddressSpace>>,
    stop_signal: Option<Arc<machina_system::StopSignal>>,
    debug_waiter_ids: Vec<u64>,
}

impl Drop for ClusterCleanup {
    fn drop(&mut self) {
        if let Some(ref as_) = self.address_space {
            as_.clear_write_observer();
        }
        if let Some(ref stop) = self.stop_signal {
            stop.unregister_waiters(&self.debug_waiter_ids);
        }
        if let Some(ref ms) = self.monitor_state {
            // Synchronously clear all raw neg_align pointers and waker refs
            // before CpuManager drops its vCPUs.
            ms.clear_runtime_hooks();
        }
        if let Some(ref gs) = self.gdb_state {
            // Synchronously revoke guest RAM / AddressSpace access, waiting
            // for any in-flight GDB read_memory/write_memory to finish before
            // `Machine::run_with_hooks` returns.
            gs.clear_mem_access();
            gs.clear_runtime_hooks();
        }
        if let Some(ref sq) = self.vtime_stimulus {
            sq.set_on_due(None);
        }
        for slot in &self.reset_slots {
            slot.detach();
        }
        for slot in &self.rfence_slots {
            slot.detach_waker();
        }
        if let Some(ref clocks) = self.vtime_clocks {
            clocks.bind_virtual_clock(None);
        }
        for clint in &self.clints {
            clint.cancel_timers();
            clint.clear_exit_requests();
        }
        for hart in &self.riscv_harts {
            hart.set_exit_request(None);
            hart.wfi_waker().set_wake_hook(None);
            hart.wfi_waker().clear_virtual_clock();
        }
        for irq_state in &self.loongarch_irqs {
            irq_state.set_exit_request(None);
            irq_state.set_wake_hook(None);
        }
        for irq_state in &self.aarch64_irqs {
            irq_state.set_exit_request(None);
            irq_state.set_wake_hook(None);
        }
    }
}

struct VtimeRuntime {
    vclock: Arc<VirtualClock>,
    sched: Arc<QuantumScheduler>,
    next_vcpu_idx: usize,
    coordinator: Option<(Arc<TimeDomainCoordinator>, usize)>,
}

#[allow(clippy::too_many_arguments)]
fn prepare_riscv_cluster(
    machine: &Machine,
    members: Vec<(usize, ResolvedCpu)>,
    ram: &(u64, Arc<RamBlock>),
    boot_rom: Option<&(u64, Arc<RamBlock>)>,
    address_space: &Arc<AddressSpace>,
    consistency: PlatformConsistency,
    hooks: &RunHooks,
    vtime: &mut Option<VtimeRuntime>,
    symbol_table: Option<&Arc<SymbolTable>>,
    next_gdb_cpu_idx: &mut usize,
    htif_exits: &mut Vec<Arc<AtomicU64>>,
    rfence_slots: &mut HashMap<u32, Arc<RemoteFenceSlot>>,
    cleanup: &mut ClusterCleanup,
) -> Result<PreparedCluster, PlatformError> {
    let mut backend = new_host_backend();
    backend.set_fflags_offset(
        machina_guest_riscv::riscv::cpu::FFLAGS_OFFSET as usize,
    );
    backend.set_instret_offsets(
        machina_guest_riscv::riscv::cpu::JIT_EXTRA_INSNS_OFFSET as usize,
        machina_guest_riscv::riscv::cpu::JIT_EXTRA_BYTES_OFFSET as usize,
    );
    backend.mmio = Some(riscv_soft_mmu_config());
    backend.exit_flag_ptr_off = exit_flag_ptr_offset();
    let env = ExecEnv::new_with_consistency(backend, consistency);
    let shared = env.shared.clone();

    let stop_signal = Arc::clone(machine.stop_signal());
    let running_flag = stop_signal.running_flag();
    let mut mgr = CpuManager::with_stop_signal(Arc::clone(&stop_signal));

    let clint_dt = find_first_instance::<ClintDt>(machine);
    let mtime_addr = clint_dt.as_ref().map_or(0, |c| c.mtime_addr());
    let builtin_sbi = matches!(machine.bios(), BiosMode::Builtin);

    let mut harts: Vec<Arc<RiscvHartDt>> = Vec::with_capacity(members.len());
    for (cpu_idx, resolved) in members {
        let ResolvedCpu::Riscv(hart) = resolved else {
            unreachable!("RISC-V cluster contains only RISC-V harts");
        };
        let boot_cpu = &machine.boot().cpus[cpu_idx];
        let mut cpu = RiscvCpu::new_with_model(hart.model());
        cpu.csr.hart_id = u64::from(hart.hart_id());
        cpu.time_mmio_addr = mtime_addr;
        apply_riscv_boot_state(&mut cpu, boot_cpu)?;
        if builtin_sbi
            && boot_cpu.power == CpuPower::Off
            && boot_cpu.privilege == BootPrivilege::Reset
            && boot_cpu.csrs.is_empty()
        {
            // Secondary harts started via SBI HSM enter S-mode with open PMP
            // and delegated S-mode traps matching the boot hart.
            let hsm_csrs = [
                (0x3A0u16, 0x1Fu64),   // pmpcfg0
                (0x3B0u16, u64::MAX),  // pmpaddr0
                (0x302u16, 0xB1FFu64), // medeleg
                (0x303u16, 0x0222u64), // mideleg
                (0x304u16, 1u64 << 7), // mie (MTIE)
            ];
            for (addr, val) in hsm_csrs {
                let _ = cpu.try_csr_write(addr, val);
            }
            cpu.pmp.sync_from_csr(&cpu.csr.pmpcfg, &cpu.csr.pmpaddr);
            cpu.gpr[10] = u64::from(hart.hart_id());
            cpu.set_priv(PrivLevel::Supervisor);
        }

        let mut fs_cpu = FullSystemCpu::new(
            cpu,
            Arc::clone(&ram.1),
            ram.0,
            Arc::clone(hart.mip()),
            Arc::clone(hart.wfi_waker()),
            Some(Arc::clone(address_space)),
            Arc::clone(&running_flag),
        );
        if let Some((rom_base, rom_block)) = boot_rom {
            fs_cpu.set_mrom(Arc::clone(rom_block), *rom_base);
        }
        let power_state = power_state_for(boot_cpu);
        hart.reset_slot()
            .attach(Arc::new(PowerStateResetTarget(Arc::clone(&power_state))));
        cleanup.reset_slots.push(Arc::clone(hart.reset_slot()));
        fs_cpu.set_power_state(power_state);
        fs_cpu.set_code_pages_registry(Arc::clone(&shared.code_pages));
        fs_cpu.set_atomic_lock(Arc::clone(&shared.atomic_lock));
        if let Some(tohost_gpa) = hooks.htif_tohost {
            fs_cpu.set_htif_tohost(tohost_gpa);
            htif_exits.push(fs_cpu.htif_exit_code());
        }
        let gdb_idx = *next_gdb_cpu_idx;
        *next_gdb_cpu_idx += 1;
        fs_cpu.set_gdb_cpu_idx(gdb_idx);
        if let Some(ref ms) = hooks.monitor_state {
            ms.add_wfi_waker(Arc::clone(hart.wfi_waker()));
            fs_cpu.set_monitor_state(Arc::clone(ms));
        }
        if let Some(ref gs) = hooks.gdb_state {
            gs.add_wfi_waker(Arc::clone(hart.wfi_waker()));
            fs_cpu.set_gdb_state(Arc::clone(gs));
        }
        if let Some(ref mut vt) = vtime {
            let slot = vt.next_vcpu_idx;
            vt.next_vcpu_idx += 1;
            fs_cpu.set_virtual_time(
                Arc::clone(&vt.vclock),
                Arc::clone(&vt.sched),
                slot,
            );
            if let Some((ref coord, domain_id)) = vt.coordinator {
                fs_cpu
                    .set_time_domain_coordinator(Arc::clone(coord), domain_id);
            }
        }
        if let Some(sym) = symbol_table {
            fs_cpu.set_symbol_table(Arc::clone(sym));
        }
        if builtin_sbi {
            fs_cpu.builtin_mode = true;
        }
        mgr.add_cpu(fs_cpu);
        harts.push(hart);
    }

    // Attach per-hart exit requests and remote fence mailboxes after all
    // `add_cpu` moves finish so `neg_align` pointers remain stable for the
    // lifetime of `mgr`.
    for (local_idx, hart) in harts.iter().enumerate() {
        let exit_req = mgr.cpu(local_idx).exit_request_handle();
        let rfence_slot = Arc::new(RemoteFenceSlot::new());
        let rf_exit = Arc::clone(&exit_req);
        let rf_waker = Arc::clone(hart.wfi_waker());
        rfence_slot.attach_waker(Arc::new(move || {
            rf_exit();
            rf_waker.wake();
        }));
        mgr.cpu_mut(local_idx)
            .set_rfence_slot(Arc::clone(&rfence_slot));
        cleanup.rfence_slots.push(Arc::clone(&rfence_slot));
        rfence_slots.insert(hart.hart_id(), rfence_slot);

        hart.set_exit_request(Some(Arc::clone(&exit_req)));
        if let Some(ref clint) = clint_dt {
            let hid = hart.hart_id();
            clint
                .device()
                .connect_hart_wfi_waker(hid, Arc::clone(hart.wfi_waker()));
            clint.device().connect_exit_request(hid, exit_req);
        }
        if let Some(ref ms) = hooks.monitor_state {
            ms.add_exit_request(mgr.cpu(local_idx).exit_request_handle());
        }
        if let Some(ref gs) = hooks.gdb_state {
            gs.add_exit_request(mgr.cpu(local_idx).exit_request_handle());
        }
    }

    cleanup.riscv_harts.extend(harts);
    if let Some(clint) = clint_dt {
        let dev = Arc::clone(clint.device());
        if !cleanup.clints.iter().any(|c| Arc::ptr_eq(c, &dev)) {
            cleanup.clints.push(dev);
        }
    }

    Ok(PreparedCluster {
        mgr,
        env,
        _iocsr_bus: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn prepare_loongarch_cluster(
    machine: &Machine,
    members: Vec<(usize, ResolvedCpu)>,
    ram: &(u64, Arc<RamBlock>),
    address_space: &Arc<AddressSpace>,
    consistency: PlatformConsistency,
    vtime: &mut Option<VtimeRuntime>,
    symbol_table: Option<&Arc<SymbolTable>>,
    cleanup: &mut ClusterCleanup,
) -> PreparedCluster {
    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.set_fflags_offset(0);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.exit_flag_ptr_off = i32::try_from(EXIT_FLAG_PTR_CPU_OFFSET)
        .expect("LoongArch exit_flag_ptr offset fits in i32");
    let env = ExecEnv::new_with_consistency(backend, consistency);
    let shared = env.shared.clone();

    let stop_signal = Arc::clone(machine.stop_signal());
    let running_flag = stop_signal.running_flag();
    let mut mgr = CpuManager::with_stop_signal(stop_signal);

    // Wire shared IOCSR bus when either IPI or EIOINTC (or both) is present
    // in the devicetree so IPI-only multi-core boards can still route IOCSR
    // mailboxes between cores.
    let ipi = find_first_instance::<LoongArchIpiDt>(machine).map(|d| d.ipi());
    let eiointc =
        find_first_instance::<EiointcDt>(machine).map(|d| d.eiointc());
    let iocsr_bus = if ipi.is_some() || eiointc.is_some() {
        Some(VirtIocsrBus::from_optional(ipi, eiointc))
    } else {
        None
    };

    let mut irq_states: Vec<Arc<LoongArchCpuInterruptState>> =
        Vec::with_capacity(members.len());
    for (cpu_idx, resolved) in members {
        let ResolvedCpu::LoongArch(la_dt) = resolved else {
            unreachable!("LoongArch cluster contains only LoongArch CPUs");
        };
        let boot_cpu = &machine.boot().cpus[cpu_idx];
        let mut cpu = LoongArchCpu::new();
        cpu.set_cpuid(u64::from(la_dt.cpu_id()));
        apply_loongarch_boot_state(&mut cpu, boot_cpu);
        if let Some(ref bus) = iocsr_bus {
            bus.install_on(&mut cpu);
        }

        let interrupts = Arc::clone(la_dt.interrupt_state());
        let mut fs_cpu = LoongArchFullSystemCpu::new_with_interrupts(
            cpu,
            Arc::clone(&ram.1),
            ram.0,
            Some(Arc::clone(address_space)),
            Arc::clone(&running_flag),
            Arc::clone(&interrupts),
        );
        let power_state = power_state_for(boot_cpu);
        la_dt
            .reset_slot()
            .attach(Arc::new(PowerStateResetTarget(Arc::clone(&power_state))));
        cleanup.reset_slots.push(Arc::clone(la_dt.reset_slot()));
        fs_cpu.set_power_state(power_state);
        fs_cpu.set_code_pages_registry(Arc::clone(&shared.code_pages));
        fs_cpu.set_atomic_lock(Arc::clone(&shared.atomic_lock));
        if let Some(ref mut vt) = vtime {
            let slot = vt.next_vcpu_idx;
            vt.next_vcpu_idx += 1;
            fs_cpu.set_virtual_time(
                Arc::clone(&vt.vclock),
                Arc::clone(&vt.sched),
                slot,
            );
            if let Some((ref coord, domain_id)) = vt.coordinator {
                fs_cpu
                    .set_time_domain_coordinator(Arc::clone(coord), domain_id);
            }
        }
        if let Some(sym) = symbol_table {
            fs_cpu.set_symbol_table(Arc::clone(sym));
        }
        mgr.add_loongarch_cpu(fs_cpu);
        irq_states.push(interrupts);
    }

    for (local_idx, irq_state) in irq_states.iter().enumerate() {
        let exit_req = mgr.loongarch_cpu(local_idx).exit_request_handle();
        irq_state.set_exit_request(Some(exit_req));
    }
    cleanup.loongarch_irqs.extend(irq_states);

    PreparedCluster {
        mgr,
        env,
        _iocsr_bus: iocsr_bus,
    }
}

struct Aarch64CpuIrqSink(Arc<Aarch64CpuInterruptState>);

impl IrqSink for Aarch64CpuIrqSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.0.set_irq(level);
    }
}

struct GicPpiSink {
    gic: Arc<GicV3>,
    cpu: usize,
    ppi: u32,
}

impl IrqSink for GicPpiSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.gic.set_ppi(self.cpu, self.ppi, level);
    }
}

fn apply_aarch64_boot_state(cpu: &mut Aarch64Cpu, boot: &CpuBootState) {
    cpu.pc = boot.entry;
    for &(reg, val) in &boot.gprs {
        if (reg as usize) < cpu.xregs.len() {
            cpu.xregs[reg as usize] = val;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_aarch64_cluster(
    machine: &Machine,
    members: Vec<(usize, ResolvedCpu)>,
    ram: &(u64, Arc<RamBlock>),
    address_space: &Arc<AddressSpace>,
    consistency: PlatformConsistency,
    vtime: &mut Option<VtimeRuntime>,
    realtime_clock: Option<&Arc<RealtimeClockSync>>,
    symbol_table: Option<&Arc<SymbolTable>>,
    cleanup: &mut ClusterCleanup,
) -> PreparedCluster {
    let mut backend = new_host_backend();
    backend.set_guest_base_offset(AARCH64_GUEST_BASE_OFFSET);
    backend.set_fflags_offset(0);
    backend.mmio = Some(aarch64_soft_mmu_config());
    backend.exit_flag_ptr_off = i32::try_from(AARCH64_EXIT_FLAG_PTR_OFFSET)
        .expect("AArch64 exit_flag_ptr offset fits in i32");
    let env = ExecEnv::new_with_consistency(backend, consistency);
    let shared = env.shared.clone();

    let stop_signal = Arc::clone(machine.stop_signal());
    let running_flag = stop_signal.running_flag();
    let psci_stop = Arc::clone(&stop_signal);
    let power_slot = machine.power_request_slot();
    let psci_cb: Arc<dyn Fn(u32) + Send + Sync> = Arc::new(move |kind| {
        let req = match kind {
            0 => PowerRequest::Shutdown,
            1 => PowerRequest::Reset,
            other => PowerRequest::Fail(other),
        };
        *power_slot.lock().expect("power_request lock") = Some(req);
        psci_stop.stop();
    });
    let mut mgr = CpuManager::with_stop_signal(stop_signal);

    let gic =
        find_first_instance::<GicV3Dt>(machine).map(|d| Arc::clone(d.device()));
    let timer = find_first_instance::<ArmGenericTimerDt>(machine)
        .map(|d| Arc::clone(d.device()));

    let mut cpu_reset_map: HashMap<u64, Arc<CpuResetSlot>> = HashMap::new();
    for (_, resolved) in &members {
        if let ResolvedCpu::Aarch64(arm_dt) = resolved {
            cpu_reset_map.insert(
                u64::from(arm_dt.cpu_id() & 0xFF),
                Arc::clone(arm_dt.reset_slot()),
            );
        }
    }
    let psci_cpu_on_cb: PsciCpuOnCallback =
        Arc::new(move |target_mpidr, entry_pc, context_id| {
            let aff0 = target_mpidr & 0xFF;
            let Some(slot) = cpu_reset_map.get(&aff0) else {
                return -2; // PSCI_INVALID_PARAMETERS
            };
            if slot.try_power_on_with_arg(entry_pc, context_id) {
                0 // PSCI_SUCCESS
            } else {
                -4 // PSCI_ALREADY_ON
            }
        });

    let mut irq_states: Vec<Arc<Aarch64CpuInterruptState>> =
        Vec::with_capacity(members.len());
    for (local_idx, (cpu_idx, resolved)) in members.into_iter().enumerate() {
        let ResolvedCpu::Aarch64(arm_dt) = resolved else {
            unreachable!("AArch64 cluster contains only AArch64 CPUs");
        };
        let boot_cpu = &machine.boot().cpus[cpu_idx];
        let mut cpu = Aarch64Cpu::new();
        cpu.set_cpu_id(arm_dt.cpu_id());
        apply_aarch64_boot_state(&mut cpu, boot_cpu);

        if let Some(ref gic_dev) = gic {
            let gic_ref = Arc::clone(gic_dev);
            let cpu_slot = local_idx;
            cpu.gic_hook =
                Some(Arc::new(move |id, write_val| match (id, write_val) {
                    (SYS_ICC_IAR1_EL1, None) => {
                        u64::from(gic_ref.ack_irq(cpu_slot))
                    }
                    (SYS_ICC_EOIR1_EL1, Some(v)) => {
                        gic_ref.eoi_irq(cpu_slot, v as u32);
                        0
                    }
                    (SYS_ICC_SGI1R_EL1, Some(v)) => {
                        gic_ref.send_sgi(cpu_slot, v);
                        0
                    }
                    (SYS_ICC_PMR_EL1, Some(v)) => {
                        gic_ref.set_cpu_pmr(cpu_slot, v as u8);
                        0
                    }
                    (SYS_ICC_IGRPEN1_EL1, Some(v)) => {
                        gic_ref.set_cpu_igrpen1(cpu_slot, (v & 1) != 0);
                        0
                    }
                    _ => 0,
                }));
        }

        if let Some(ref timer_dev) = timer {
            let t_ref = if local_idx == 0 {
                Arc::clone(timer_dev)
            } else {
                let cpu_timer = ArmGenericTimer::new(
                    timer_dev.freq_hz(),
                    machine.clocks().clock_source(),
                );
                if let Some(ref gic_dev) = gic {
                    cpu_timer.connect_phys_irq(InterruptSource::new(
                        Arc::new(GicPpiSink {
                            gic: Arc::clone(gic_dev),
                            cpu: local_idx,
                            ppi: 30,
                        }),
                        0,
                    ));
                    cpu_timer.connect_virt_irq(InterruptSource::new(
                        Arc::new(GicPpiSink {
                            gic: Arc::clone(gic_dev),
                            cpu: local_idx,
                            ppi: 27,
                        }),
                        0,
                    ));
                }
                cpu_timer
            };
            let rt_hook = realtime_clock.map(Arc::clone);
            cpu.cntfrq_el0 = t_ref.freq_hz();
            cpu.timer_hook = Some(Arc::new(move |id, write_val| {
                if let Some(ref rt) = rt_hook {
                    rt.sync();
                }
                match (id, write_val) {
                    (SYS_CNTFRQ_EL0, None) => t_ref.freq_hz(),
                    (SYS_CNTPCT_EL0 | SYS_CNTVCT_EL0, None) => {
                        t_ref.counter_ticks()
                    }
                    (SYS_CNTP_CTL_EL0, None) => t_ref.read_ctl(false),
                    (SYS_CNTP_CTL_EL0, Some(v)) => {
                        t_ref.write_ctl(false, v);
                        0
                    }
                    (SYS_CNTP_CVAL_EL0, None) => t_ref.read_cval(false),
                    (SYS_CNTP_CVAL_EL0, Some(v)) => {
                        t_ref.write_cval(false, v);
                        0
                    }
                    (SYS_CNTP_TVAL_EL0, None) => t_ref.read_tval(false),
                    (SYS_CNTP_TVAL_EL0, Some(v)) => {
                        t_ref.write_tval(false, v);
                        0
                    }
                    (SYS_CNTV_CTL_EL0, None) => t_ref.read_ctl(true),
                    (SYS_CNTV_CTL_EL0, Some(v)) => {
                        t_ref.write_ctl(true, v);
                        0
                    }
                    (SYS_CNTV_CVAL_EL0, None) => t_ref.read_cval(true),
                    (SYS_CNTV_CVAL_EL0, Some(v)) => {
                        t_ref.write_cval(true, v);
                        0
                    }
                    (SYS_CNTV_TVAL_EL0, None) => t_ref.read_tval(true),
                    (SYS_CNTV_TVAL_EL0, Some(v)) => {
                        t_ref.write_tval(true, v);
                        0
                    }
                    _ => 0,
                }
            }));
        }

        let interrupts = Arc::clone(arm_dt.interrupt_state());
        if let Some(ref gic_dev) = gic {
            gic_dev.connect_cpu_output(
                local_idx,
                InterruptSource::new(
                    Arc::new(Aarch64CpuIrqSink(Arc::clone(&interrupts))),
                    0,
                ),
            );
        }

        let mut fs_cpu = Aarch64FullSystemCpu::new_with_interrupts(
            cpu,
            Arc::clone(&ram.1),
            ram.0,
            Some(Arc::clone(address_space)),
            Arc::clone(&running_flag),
            Arc::clone(&interrupts),
        );
        fs_cpu.set_psci_power_callback(Arc::clone(&psci_cb));
        fs_cpu.set_psci_cpu_on_callback(Arc::clone(&psci_cpu_on_cb));
        if let Some(rt) = realtime_clock {
            fs_cpu.set_realtime_clock(Arc::clone(rt));
        }
        let power_state = power_state_for(boot_cpu);
        arm_dt
            .reset_slot()
            .attach(Arc::new(PowerStateResetTarget(Arc::clone(&power_state))));
        cleanup.reset_slots.push(Arc::clone(arm_dt.reset_slot()));
        fs_cpu.set_power_state(power_state);
        fs_cpu.set_code_pages_registry(Arc::clone(&shared.code_pages));
        fs_cpu.set_atomic_lock(Arc::clone(&shared.atomic_lock));
        if let Some(ref mut vt) = vtime {
            let slot = vt.next_vcpu_idx;
            vt.next_vcpu_idx += 1;
            fs_cpu.set_virtual_time(
                Arc::clone(&vt.vclock),
                Arc::clone(&vt.sched),
                slot,
            );
            if let Some((ref coord, domain_id)) = vt.coordinator {
                fs_cpu
                    .set_time_domain_coordinator(Arc::clone(coord), domain_id);
            }
        }
        if let Some(sym) = symbol_table {
            fs_cpu.set_symbol_table(Arc::clone(sym));
        }
        mgr.add_aarch64_cpu(fs_cpu);
        irq_states.push(interrupts);
    }

    for (local_idx, irq_state) in irq_states.iter().enumerate() {
        let exit_req = mgr.aarch64_cpu(local_idx).exit_request_handle();
        irq_state.set_exit_request(Some(exit_req));
    }
    cleanup.aarch64_irqs.extend(irq_states);

    PreparedCluster {
        mgr,
        env,
        _iocsr_bus: None,
    }
}

fn exit_severity(reason: ExitReason) -> u8 {
    match reason {
        ExitReason::Halted => 0,
        ExitReason::Exit(0) => 1,
        ExitReason::Exit(_) => 3,
        ExitReason::Ecall { .. } | ExitReason::BufferFull => 2,
    }
}

fn panic_payload_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        String::from("unknown panic payload")
    }
}

/// Lifetime-bound handle owning a prepared RISC-V difftest CPU together with
/// its [`ExecEnv`]. Field declaration order guarantees `cpu` drops before
/// `env` so `code_pages_ptr` never dangles, and `'m` ties all guest-memory
/// pointers to the borrowed [`Machine`].
pub struct DifftestRiscvCpu<'m> {
    cpu: FullSystemCpu,
    env: ExecEnv<HostBackend>,
    ram_base: u64,
    _machine: PhantomData<&'m Machine>,
}

impl DifftestRiscvCpu<'_> {
    /// Returns the guest RAM base address of the primary RAM window.
    #[must_use]
    pub fn ram_base(&self) -> u64 {
        self.ram_base
    }

    /// Returns a reference to the prepared [`FullSystemCpu`].
    #[must_use]
    pub fn cpu(&self) -> &FullSystemCpu {
        &self.cpu
    }

    /// Returns mutable access to `(shared_state, per_cpu_state, cpu)` while
    /// keeping `env` alive for the lifetime of the borrow.
    pub fn parts_mut(
        &mut self,
    ) -> (
        Arc<machina_accel::exec::SharedState<HostBackend>>,
        &mut machina_accel::exec::PerCpuState,
        &mut FullSystemCpu,
    ) {
        (
            self.env.shared.clone(),
            &mut self.env.per_cpu,
            &mut self.cpu,
        )
    }
}

/// Prepared LoongArch CPU handle together with its interrupt state and
/// optional IOCSR bus.
pub struct PreparedLoongArchCpu<'m> {
    cpu: LoongArchFullSystemCpu,
    interrupts: Arc<LoongArchCpuInterruptState>,
    _iocsr_bus: Option<Arc<VirtIocsrBus>>,
    _machine: PhantomData<&'m Machine>,
}

impl PreparedLoongArchCpu<'_> {
    /// Returns a reference to the prepared LoongArch CPU.
    #[must_use]
    pub fn cpu(&self) -> &LoongArchFullSystemCpu {
        &self.cpu
    }

    /// Returns a mutable reference to the prepared LoongArch CPU.
    pub fn cpu_mut(&mut self) -> &mut LoongArchFullSystemCpu {
        &mut self.cpu
    }

    /// Returns a clone of the shared interrupt state.
    #[must_use]
    pub fn interrupts(&self) -> Arc<LoongArchCpuInterruptState> {
        Arc::clone(&self.interrupts)
    }

    /// Unpacks the CPU and its supporting IOCSR bus for callers transferring
    /// ownership into a [`CpuManager`].
    #[allow(clippy::type_complexity)]
    pub fn into_parts(
        self,
    ) -> (
        LoongArchFullSystemCpu,
        Arc<LoongArchCpuInterruptState>,
        Option<Arc<VirtIocsrBus>>,
    ) {
        (self.cpu, self.interrupts, self._iocsr_bus)
    }
}

impl Machine {
    /// Returns true if the machine has at least one enabled RISC-V hart.
    #[must_use]
    pub fn has_riscv_cpus(&self) -> bool {
        self.cpus()
            .iter()
            .any(|c| downcast_instance::<RiscvHartDt>(self, c.node).is_some())
    }

    /// Returns true if the machine has at least one enabled LoongArch CPU.
    #[must_use]
    pub fn has_loongarch_cpus(&self) -> bool {
        self.cpus().iter().any(|c| {
            downcast_instance::<LoongArchCpuDt>(self, c.node).is_some()
        })
    }

    /// Returns the primary writable RAM window `(base, RamBlock)` chosen for
    /// CPU execution, if any.
    #[must_use]
    pub fn primary_ram_window(&self) -> Option<(u64, Arc<RamBlock>)> {
        discover_memory_windows(self).ok().map(|(ram, _)| ram)
    }

    /// Prepares a single-CPU RISC-V [`DifftestRiscvCpu`] backed by this
    /// machine for instruction-level difftest stepping.
    ///
    /// Selects the configured boot CPU (`machina,boot-cpu` or first enabled
    /// CPU) and bundles `ExecEnv` with `FullSystemCpu` so drop order and
    /// borrow lifetime `'m` remain sound.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] if the machine has no enabled
    /// RISC-V boot hart, no writable RAM window, or fails boot CSR setup.
    pub fn prepare_difftest_riscv_cpu(
        &self,
        stop_flag: Arc<AtomicBool>,
    ) -> Result<DifftestRiscvCpu<'_>, PlatformError> {
        let (ram, boot_rom) = discover_memory_windows(self)?;
        let boot_node = select_boot_cpu(self.tree()).ok().map(|c| c.node);
        let Some((cpu_idx, cpu_ref)) = self
            .cpus()
            .iter()
            .enumerate()
            .find(|(_, c)| Some(c.node) == boot_node)
            .or_else(|| self.cpus().iter().enumerate().next())
        else {
            return Err(PlatformError::Runtime {
                reason: String::from("machine has no enabled CPUs"),
            });
        };
        let Some(hart) = downcast_instance::<RiscvHartDt>(self, cpu_ref.node)
        else {
            return Err(PlatformError::Runtime {
                reason: String::from("difftest requires a RISC-V boot CPU"),
            });
        };

        let mut backend = new_host_backend();
        backend.set_fflags_offset(
            machina_guest_riscv::riscv::cpu::FFLAGS_OFFSET as usize,
        );
        backend.set_instret_offsets(
            machina_guest_riscv::riscv::cpu::JIT_EXTRA_INSNS_OFFSET as usize,
            machina_guest_riscv::riscv::cpu::JIT_EXTRA_BYTES_OFFSET as usize,
        );
        backend.mmio = Some(riscv_soft_mmu_config());
        backend.exit_flag_ptr_off = exit_flag_ptr_offset();
        let env = ExecEnv::new(backend);
        let shared = env.shared.clone();

        let clint_dt = find_first_instance::<ClintDt>(self);
        let mtime_addr = clint_dt.as_ref().map_or(0, |c| c.mtime_addr());
        let mut cpu = RiscvCpu::new_with_model(hart.model());
        cpu.csr.hart_id = u64::from(hart.hart_id());
        cpu.time_mmio_addr = mtime_addr;
        apply_riscv_boot_state(&mut cpu, &self.boot().cpus[cpu_idx])?;

        let address_space = self.address_space_arc();
        let mut fs_cpu = FullSystemCpu::new(
            cpu,
            Arc::clone(&ram.1),
            ram.0,
            Arc::clone(hart.mip()),
            Arc::clone(hart.wfi_waker()),
            Some(address_space),
            stop_flag,
        );
        if let Some((rom_base, rom_block)) = boot_rom {
            fs_cpu.set_mrom(rom_block, rom_base);
        }
        fs_cpu.set_code_pages_registry(Arc::clone(&shared.code_pages));
        fs_cpu.set_atomic_lock(Arc::clone(&shared.atomic_lock));
        Ok(DifftestRiscvCpu {
            cpu: fs_cpu,
            env,
            ram_base: ram.0,
            _machine: PhantomData,
        })
    }

    /// Prepares a single LoongArch [`PreparedLoongArchCpu`] backed by this
    /// machine for step-level scheduler and checkpoint tests.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] if `cpu_index` is out of range,
    /// not a LoongArch CPU, or the machine has no writable RAM window.
    pub fn prepare_loongarch_cpu(
        &self,
        cpu_index: usize,
        stop_flag: Arc<AtomicBool>,
    ) -> Result<PreparedLoongArchCpu<'_>, PlatformError> {
        let (ram, _) = discover_memory_windows(self)?;
        let Some(cpu_ref) = self.cpus().get(cpu_index) else {
            return Err(PlatformError::Runtime {
                reason: format!("CPU index {cpu_index} out of range"),
            });
        };
        let Some(la_dt) =
            downcast_instance::<LoongArchCpuDt>(self, cpu_ref.node)
        else {
            return Err(PlatformError::Runtime {
                reason: format!("CPU index {cpu_index} is not a LoongArch CPU"),
            });
        };
        let ipi = find_first_instance::<LoongArchIpiDt>(self).map(|d| d.ipi());
        let eiointc =
            find_first_instance::<EiointcDt>(self).map(|d| d.eiointc());
        let iocsr_bus = if ipi.is_some() || eiointc.is_some() {
            Some(VirtIocsrBus::from_optional(ipi, eiointc))
        } else {
            None
        };
        let interrupts = Arc::clone(la_dt.interrupt_state());
        let mut cpu = LoongArchCpu::new();
        cpu.set_cpuid(u64::from(la_dt.cpu_id()));
        apply_loongarch_boot_state(&mut cpu, &self.boot().cpus[cpu_index]);
        if let Some(ref bus) = iocsr_bus {
            bus.install_on(&mut cpu);
        }
        let address_space = self.address_space_arc();
        let fs_cpu = LoongArchFullSystemCpu::new_with_interrupts(
            cpu,
            Arc::clone(&ram.1),
            ram.0,
            Some(address_space),
            stop_flag,
            Arc::clone(&interrupts),
        );
        Ok(PreparedLoongArchCpu {
            cpu: fs_cpu,
            interrupts,
            _iocsr_bus: iocsr_bus,
            _machine: PhantomData,
        })
    }

    /// Executes all enabled CPU clusters of this machine until a guest
    /// power request, CPU halt/exit, or external stop signal terminates
    /// execution.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] when execution cannot start or a
    /// cluster thread panics.
    pub fn run(&mut self) -> Result<MachineRunResult, PlatformError> {
        self.run_with_hooks(&RunHooks::default())
    }

    /// Executes all enabled CPU clusters of this machine with optional
    /// host-side monitor, GDB stub, and HTIF `tohost` hooks attached.
    ///
    /// Every cluster runs on its own [`ExecEnv`] and [`CpuManager`] in
    /// parallel, sharing one [`PlatformConsistency`] and [`StopSignal`].
    /// When any cluster finishes or any power/finisher device signals
    /// shutdown/reset/fail, every sibling cluster is stopped and joined
    /// before timers and callbacks are torn down and CPU storage is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] when the machine has no enabled
    /// CPUs, has no powered-on CPU, has no writable memory region, mixes
    /// ISAs inside a single `cpu-map` cluster, fails boot CSR setup, or a
    /// cluster thread panics.
    pub fn run_with_hooks(
        &mut self,
        hooks: &RunHooks,
    ) -> Result<MachineRunResult, PlatformError> {
        self.clear_power_request();
        let clusters = discover_clusters(self)?;
        if !self.boot().cpus.iter().any(|cpu| cpu.power == CpuPower::On) {
            return Err(PlatformError::Runtime {
                reason: String::from(
                    "no CPU is powered on (pass -kernel or -device loader \
                     with cpu-num)",
                ),
            });
        }
        let (ram, boot_rom) = discover_memory_windows(self)?;
        let address_space = self.address_space_arc();
        let consistency = PlatformConsistency::new();

        // Declare `prepared` before `cleanup` so `cleanup` ALWAYS drops
        // (canceling timers and clearing exit-request callbacks) before any
        // `CpuManager` drops its `FullSystemCpu`/`LoongArchFullSystemCpu`.
        let mut prepared = Vec::with_capacity(clusters.len());
        let mut cleanup = ClusterCleanup::default();
        let obs_consistency = consistency.clone();
        address_space.set_write_observer(Arc::new(move |pa, len| {
            if len == 0 {
                return;
            }
            obs_consistency.atomic_lock.invalidate_range(pa, len);
            let first_page = pa >> 12;
            let last_page = pa.saturating_add((len - 1) as u64) >> 12;
            for page in first_page..=last_page {
                if obs_consistency.code_pages.is_code_page(page) {
                    obs_consistency.code_pages.notify_write(page);
                }
            }
        }));
        cleanup.address_space = Some(Arc::clone(&address_space));
        let mut htif_exits: Vec<Arc<AtomicU64>> = Vec::new();
        let stop_signal = Arc::clone(self.stop_signal());
        let running_flag = stop_signal.running_flag();

        // Install machine-wide monitor and GDB hooks once before preparing
        // clusters so every RISC-V cluster (e.g. K230 little + big clusters)
        // participates in pause/resume/quit and receives a distinct GDB index.
        if clusters.iter().any(|c| c.isa == ClusterIsa::Riscv) {
            cleanup.stop_signal = Some(Arc::clone(&stop_signal));
            if let Some(ref ms) = hooks.monitor_state {
                ms.clear_runtime_hooks();
                ms.set_stop_flag(Arc::clone(&running_flag));
                let stop_on_quit = Arc::clone(&stop_signal);
                ms.set_on_quit(Arc::new(move || stop_on_quit.stop()));
                let ms_wake = Arc::clone(ms);
                let id = stop_signal
                    .register_waiter(Arc::new(move || ms_wake.notify_stop()));
                cleanup.debug_waiter_ids.push(id);
                cleanup.monitor_state = Some(Arc::clone(ms));
            }
            if let Some(ref gs) = hooks.gdb_state {
                gs.clear_runtime_hooks();
                gs.set_stop_flag(Arc::clone(&running_flag));
                gs.set_mem_access_with_consistency(
                    Some((Arc::clone(&ram.1), ram.0)),
                    Some(Arc::clone(&address_space)),
                    Some(consistency.clone()),
                );
                let gs_wake = Arc::clone(gs);
                let id = stop_signal
                    .register_waiter(Arc::new(move || gs_wake.notify_stop()));
                cleanup.debug_waiter_ids.push(id);
                cleanup.gdb_state = Some(Arc::clone(gs));
            }
        }

        let mut vtime = if let Some(ext) = self.external_time_domain() {
            Some(VtimeRuntime {
                vclock: Arc::clone(&ext.domain.clock),
                sched: Arc::clone(&ext.domain.scheduler),
                next_vcpu_idx: ext.base_vcpu_idx,
                coordinator: Some((ext.coordinator, ext.domain.id)),
            })
        } else {
            self.virtual_clock().map(|vc| {
                let sched = Arc::new(QuantumScheduler::new(
                    Arc::clone(&vc),
                    self.cpus().len(),
                ));
                VtimeRuntime {
                    vclock: vc,
                    sched,
                    next_vcpu_idx: 0,
                    coordinator: None,
                }
            })
        };

        if let Some(ref vt) = vtime {
            for aclint in self.aclint_devices() {
                if !cleanup.clints.iter().any(|c| Arc::ptr_eq(c, &aclint)) {
                    cleanup.clints.push(aclint);
                }
            }
            let clocks = Arc::clone(self.clocks());
            clocks.bind_virtual_clock(Some(Arc::clone(&vt.vclock)));
            cleanup.vtime_clocks = Some(clocks);
            if let Some(sq) = self.stimulus_queue() {
                let uart_inj = self.uart_injector();
                let gpio_inj = self.gpio_injector();
                sq.set_on_due(Some(Arc::new(
                    move |event, _now_ps| match event.action {
                        StimulusAction::UartRx { serial, bytes } => {
                            let _ = uart_inj(serial, &bytes);
                        }
                        StimulusAction::GpioPin { device, pin, level } => {
                            let _ = gpio_inj(&device, pin, level);
                        }
                        StimulusAction::Message { target, payload } => {
                            machina_util::trace::trace_reg_diag(
                                &target,
                                0,
                                u32::try_from(payload.len())
                                    .unwrap_or(u32::MAX),
                                0,
                                true,
                                "stimulus_message",
                            );
                        }
                    },
                )));
                sq.attach_virtual_clock(Arc::clone(&vt.vclock));
                cleanup.vtime_stimulus = Some(sq);
            }
        }

        let symbol_table = self.symbol_table();

        let realtime_clock = if vtime.is_none()
            && clusters.iter().any(|c| c.isa == ClusterIsa::Aarch64)
        {
            Some(Arc::new(RealtimeClockSync::new(
                self.clocks().clock_source().active_clock(),
            )))
        } else {
            None
        };

        let mut next_gdb_cpu_idx = 0usize;
        let mut riscv_cluster_indices: Vec<usize> = Vec::new();
        let mut rfence_slots: HashMap<u32, Arc<RemoteFenceSlot>> =
            HashMap::new();
        for cluster in clusters {
            let is_riscv = cluster.isa == ClusterIsa::Riscv;
            let item = match cluster.isa {
                ClusterIsa::Riscv => prepare_riscv_cluster(
                    self,
                    cluster.members,
                    &ram,
                    boot_rom.as_ref(),
                    &address_space,
                    consistency.clone(),
                    hooks,
                    &mut vtime,
                    symbol_table.as_ref(),
                    &mut next_gdb_cpu_idx,
                    &mut htif_exits,
                    &mut rfence_slots,
                    &mut cleanup,
                )?,
                ClusterIsa::LoongArch => prepare_loongarch_cluster(
                    self,
                    cluster.members,
                    &ram,
                    &address_space,
                    consistency.clone(),
                    &mut vtime,
                    symbol_table.as_ref(),
                    &mut cleanup,
                ),
                ClusterIsa::Aarch64 => prepare_aarch64_cluster(
                    self,
                    cluster.members,
                    &ram,
                    &address_space,
                    consistency.clone(),
                    &mut vtime,
                    realtime_clock.as_ref(),
                    symbol_table.as_ref(),
                    &mut cleanup,
                ),
            };
            if is_riscv {
                riscv_cluster_indices.push(prepared.len());
            }
            prepared.push(item);
        }
        if matches!(self.bios(), BiosMode::Builtin)
            && !riscv_cluster_indices.is_empty()
        {
            let uart =
                find_first_instance::<Uart16550Dt>(self).ok_or_else(|| {
                    PlatformError::Runtime {
                        reason: String::from(
                            "builtin SBI requires a probed 16550 UART device",
                        ),
                    }
                })?;
            let clint =
                find_first_instance::<ClintDt>(self).ok_or_else(|| {
                    PlatformError::Runtime {
                        reason: String::from(
                            "builtin SBI requires a probed CLINT/ACLINT device",
                        ),
                    }
                })?;
            let sbi_stop = Arc::clone(&stop_signal);
            let power_slot = self.power_request_slot();
            let shutdown_cb: Arc<dyn Fn(u32) + Send + Sync> =
                Arc::new(move |reset_type| {
                    let req = match reset_type {
                        0 => PowerRequest::Shutdown,
                        1 | 2 => PowerRequest::Reset,
                        other => PowerRequest::Fail(other),
                    };
                    *power_slot.lock().expect("power_request lock") = Some(req);
                    sbi_stop.stop();
                });
            let hart_slots: HashMap<u32, Arc<CpuResetSlot>> = self
                .instances()
                .iter()
                .filter_map(|inst| {
                    let dev = Arc::clone(&inst.device);
                    let any: Arc<dyn Any + Send + Sync> = dev;
                    any.downcast::<RiscvHartDt>().ok()
                })
                .map(|h| (h.hart_id(), Arc::clone(h.reset_slot())))
                .collect();
            let flush_envs: Vec<_> = riscv_cluster_indices
                .iter()
                .map(|&idx| prepared[idx].env.shared.clone())
                .collect();
            // All full-system guest stores to translated code pages already
            // invalidate the affected page via `CodePageRegistry`. Bumping
            // the invalidation epoch flushes every vCPU's inline jump cache
            // without wiping unrelated compiled TBs across the machine.
            let tb_flush_cb: Arc<dyn Fn() + Send + Sync> =
                Arc::new(move || {
                    for shared in &flush_envs {
                        shared.bump_invalidate_epoch();
                    }
                });
            let sbi = Arc::new(
                SbiBackend::new(
                    Arc::clone(uart.device()),
                    Arc::clone(clint.device()),
                    shutdown_cb,
                )
                .with_hart_slots(hart_slots)
                .with_rfence(
                    rfence_slots,
                    tb_flush_cb,
                    Arc::clone(&running_flag),
                ),
            );
            for &idx in &riscv_cluster_indices {
                let sbi_ref = Arc::clone(&sbi);
                let fw_fn: FirmwareCallFn =
                    Arc::new(move |cpu| sbi_ref.handle_call(cpu));
                prepared[idx].mgr.set_firmware_handler(fw_fn);
            }
        }
        if next_gdb_cpu_idx > 0 {
            if let Some(ref gs) = hooks.gdb_state {
                gs.set_cpu_count(next_gdb_cpu_idx);
            }
        }
        let mut exits: Vec<ExitReason> = Vec::with_capacity(prepared.len());
        let mut panic_msg: Option<String> = None;

        std::thread::scope(|scope| {
            let pacemaker = realtime_clock.as_ref().map(|rt| {
                let rt = Arc::clone(rt);
                let running = Arc::clone(&running_flag);
                scope.spawn(move || {
                    while running.load(Ordering::Acquire) {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        rt.sync();
                    }
                })
            });
            let mut handles = Vec::with_capacity(prepared.len());
            for cluster in &mut prepared {
                let stop = Arc::clone(&stop_signal);
                handles.push(scope.spawn(move || {
                    let shared = cluster.env.shared.clone();
                    let exit = cluster.mgr.run(&shared);
                    // Any cluster finishing stops sibling clusters cleanly.
                    stop.stop();
                    exit
                }));
            }
            for handle in handles {
                match handle.join() {
                    Ok(exit) => exits.push(exit),
                    Err(payload) => {
                        stop_signal.stop();
                        panic_msg.get_or_insert_with(|| {
                            panic_payload_message(payload)
                        });
                    }
                }
            }
            if let Some(handle) = pacemaker {
                let _ = handle.join();
            }
        });

        // Explicitly tear down timers and callbacks while every `CpuManager`
        // in `prepared` is still alive.
        drop(cleanup);
        drop(prepared);

        if let Some(msg) = panic_msg {
            return Err(PlatformError::Runtime {
                reason: format!("cluster execution thread panicked: {msg}"),
            });
        }

        let exit = exits
            .into_iter()
            .max_by_key(|&reason| exit_severity(reason))
            .unwrap_or(ExitReason::Halted);
        let mut power = self.power_request();
        if power.is_none() {
            for slot in &htif_exits {
                let code = slot.load(Ordering::SeqCst);
                if code != 0 {
                    power = Some(if code == 1 {
                        PowerRequest::Shutdown
                    } else {
                        PowerRequest::Fail(code as u32)
                    });
                    break;
                }
            }
        }
        Ok(MachineRunResult { exit, power })
    }
}
