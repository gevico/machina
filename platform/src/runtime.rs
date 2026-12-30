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
use std::sync::Arc;

use machina_accel::exec::{ExecEnv, ExitReason, PlatformConsistency};
use machina_accel::new_host_backend;
use machina_accel::softmmu::SoftMmuConfig;
use machina_dt::NodeId;
use machina_guest_loongarch::loongarch::cpu::{
    LoongArchCpu, GUEST_BASE_CPU_OFFSET, NEG_ALIGN_CPU_OFFSET,
};
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_guest_riscv::riscv::csr::PrivLevel;
use machina_hw_char::dt::Uart16550Dt;
use machina_hw_core::dt::PowerRequest;
use machina_hw_intc::dt::ClintDt;
use machina_hw_loongarch::dt::LoongArchCpuDt;
use machina_hw_misc::dt::MemoryDt;
use machina_hw_riscv::dt::RiscvHartDt;
use machina_hw_riscv::sbi::SbiBackend;
use machina_memory::ram::RamBlock;
use machina_memory::AddressSpace;
use machina_system::cpus::{
    fault_cause_offset, fault_pc_offset, machina_mem_read, machina_mem_write,
    neg_align_offset, tlb_offsets, tlb_ptr_offset, FullSystemCpu, TLB_SIZE,
};
use machina_system::loongarch_cpu::{
    loongarch_soft_mmu_config, LoongArchFullSystemCpu,
};
use machina_system::{CpuManager, CpuPowerState, FirmwareCallFn};

use crate::boot::{BiosMode, BootPrivilege, CpuBootState, CpuPower};
use crate::error::PlatformError;
use crate::machine::Machine;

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
}

enum ResolvedCpu {
    Riscv(Arc<RiscvHartDt>),
    LoongArch(Arc<LoongArchCpuDt>),
}

impl ResolvedCpu {
    fn isa(&self) -> ClusterIsa {
        match self {
            Self::Riscv(_) => ClusterIsa::Riscv,
            Self::LoongArch(_) => ClusterIsa::LoongArch,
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

fn riscv_soft_mmu_config() -> SoftMmuConfig {
    SoftMmuConfig {
        tlb_ptr_offset: tlb_ptr_offset(),
        entry_size: tlb_offsets::ENTRY_SIZE,
        addr_read_off: tlb_offsets::ADDR_READ,
        addr_write_off: tlb_offsets::ADDR_WRITE,
        addend_off: tlb_offsets::ADDEND,
        index_mask: (TLB_SIZE - 1) as u64,
        load_helper: machina_mem_read as *const () as u64,
        store_helper: machina_mem_write as *const () as u64,
        fault_cause_offset: fault_cause_offset(),
        fault_pc_offset: fault_pc_offset(),
        dirty_offset: tlb_offsets::DIRTY,
        tb_ret_addr: 0,
    }
}

fn apply_riscv_boot_state(cpu: &mut RiscvCpu, boot: &CpuBootState) {
    cpu.pc = boot.entry;
    match boot.privilege {
        BootPrivilege::Reset => {}
        BootPrivilege::Machine => cpu.set_priv(PrivLevel::Machine),
        BootPrivilege::Supervisor => cpu.set_priv(PrivLevel::Supervisor),
    }
    for &(reg, val) in &boot.gprs {
        if reg > 0 && (reg as usize) < cpu.gpr.len() {
            cpu.gpr[reg as usize] = val;
        }
    }
    for &(addr, val) in &boot.csrs {
        cpu.csr_write(addr as u16, val);
    }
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

struct PreparedCluster {
    mgr: CpuManager,
    env: ExecEnv<machina_accel::HostBackend>,
}

fn prepare_riscv_cluster(
    machine: &Machine,
    members: Vec<(usize, ResolvedCpu)>,
    ram: &(u64, Arc<RamBlock>),
    boot_rom: Option<&(u64, Arc<RamBlock>)>,
    as_ptr: *const AddressSpace,
    consistency: PlatformConsistency,
) -> PreparedCluster {
    let mut backend = new_host_backend();
    backend.mmio = Some(riscv_soft_mmu_config());
    backend.neg_align_off = neg_align_offset();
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
        apply_riscv_boot_state(&mut cpu, boot_cpu);

        // SAFETY: `ram`, `boot_rom`, and `as_ptr` live inside `machine`
        // for the full duration of `Machine::run`.
        let mut fs_cpu = unsafe {
            FullSystemCpu::new(
                cpu,
                ram.1.as_ptr(),
                ram.0,
                ram.1.size(),
                Arc::clone(hart.mip()),
                Arc::clone(hart.wfi_waker()),
                as_ptr,
                Arc::clone(&running_flag),
            )
        };
        if let Some((rom_base, rom_block)) = boot_rom {
            fs_cpu.set_mrom(rom_block.as_ptr(), *rom_base, rom_block.size());
        }
        fs_cpu.set_power_state(power_state_for(boot_cpu));
        fs_cpu.set_code_pages(shared.code_pages_ptr(), shared.code_pages_len());
        fs_cpu.set_atomic_lock(Arc::clone(&shared.atomic_lock));
        if builtin_sbi {
            fs_cpu.builtin_mode = true;
        }
        mgr.add_cpu(fs_cpu);
        harts.push(hart);
    }

    // Attach per-hart exit requests after all `add_cpu` moves finish so
    // `neg_align` pointers remain stable for the lifetime of `mgr`.
    for (local_idx, hart) in harts.iter().enumerate() {
        let exit_req = mgr.cpu(local_idx).exit_request_handle();
        hart.set_exit_request(Some(Arc::clone(&exit_req)));
        if let Some(ref clint) = clint_dt {
            let hid = hart.hart_id();
            clint
                .device()
                .connect_hart_wfi_waker(hid, Arc::clone(hart.wfi_waker()));
            clint.device().connect_exit_request(hid, exit_req);
        }
    }

    if builtin_sbi {
        if let (Some(uart), Some(clint)) = (
            find_first_instance::<Uart16550Dt>(machine),
            clint_dt.as_ref(),
        ) {
            let sbi_stop = Arc::clone(&stop_signal);
            let shutdown_cb: Arc<dyn Fn(u32) + Send + Sync> =
                Arc::new(move |_reset_type| {
                    sbi_stop.stop();
                });
            let sbi = Arc::new(SbiBackend::new(
                Arc::clone(uart.device()),
                Arc::clone(clint.device()),
                shutdown_cb,
            ));
            let fw_fn: FirmwareCallFn =
                Arc::new(move |cpu| sbi.handle_call(cpu));
            mgr.set_firmware_handler(fw_fn);
        }
    }

    // Post-join cleanup: cancel ACLINT timer threads and drop hart exit
    // callbacks before `CpuManager` drops its `FullSystemCpu` storage.
    let cleanup_harts = harts;
    let cleanup_clint = clint_dt.map(|c| Arc::clone(c.device()));
    mgr.add_stop_hook(Box::new(move || {
        if let Some(ref clint) = cleanup_clint {
            clint.cancel_timers();
            clint.clear_exit_requests();
        }
        for hart in &cleanup_harts {
            hart.set_exit_request(None);
        }
    }));

    PreparedCluster { mgr, env }
}

fn prepare_loongarch_cluster(
    machine: &Machine,
    members: Vec<(usize, ResolvedCpu)>,
    ram: &(u64, Arc<RamBlock>),
    as_ptr: *const AddressSpace,
    consistency: PlatformConsistency,
) -> PreparedCluster {
    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.neg_align_off = i32::try_from(NEG_ALIGN_CPU_OFFSET)
        .expect("LoongArch neg_align offset fits in i32");
    let env = ExecEnv::new_with_consistency(backend, consistency);
    let shared = env.shared.clone();

    let stop_signal = Arc::clone(machine.stop_signal());
    let running_flag = stop_signal.running_flag();
    let mut mgr = CpuManager::with_stop_signal(stop_signal);

    for (cpu_idx, resolved) in members {
        let ResolvedCpu::LoongArch(la_dt) = resolved else {
            unreachable!("LoongArch cluster contains only LoongArch CPUs");
        };
        let boot_cpu = &machine.boot().cpus[cpu_idx];
        let mut cpu = LoongArchCpu::new();
        cpu.set_cpuid(u64::from(la_dt.cpu_id()));
        apply_loongarch_boot_state(&mut cpu, boot_cpu);

        // SAFETY: `ram` and `as_ptr` live inside `machine` for the full
        // duration of `Machine::run`.
        let mut fs_cpu = unsafe {
            LoongArchFullSystemCpu::new(
                cpu,
                ram.1.as_ptr(),
                ram.0,
                ram.1.size(),
                as_ptr as u64,
                Arc::clone(&running_flag),
            )
        };
        fs_cpu.set_power_state(power_state_for(boot_cpu));
        fs_cpu.set_code_pages(shared.code_pages_ptr(), shared.code_pages_len());
        mgr.add_loongarch_cpu(fs_cpu);
    }

    PreparedCluster { mgr, env }
}

impl Machine {
    /// Executes all enabled CPU clusters of this machine until a guest
    /// power request, CPU halt/exit, or external stop signal terminates
    /// execution.
    ///
    /// Every cluster runs on its own [`ExecEnv`] and [`CpuManager`] in
    /// parallel, sharing one [`PlatformConsistency`] and [`StopSignal`].
    /// When any cluster finishes or any power/finisher device signals
    /// shutdown/reset/fail, every sibling cluster is stopped and joined
    /// before returning.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::Runtime`] when the machine has no enabled
    /// CPUs, has no powered-on CPU, has no writable memory region, or mixes
    /// ISAs inside a single `cpu-map` cluster.
    pub fn run(&mut self) -> Result<MachineRunResult, PlatformError> {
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
        let as_ptr: *const AddressSpace = self.address_space();
        let consistency = PlatformConsistency::new();

        let mut prepared = Vec::with_capacity(clusters.len());
        for cluster in clusters {
            let item = match cluster.isa {
                ClusterIsa::Riscv => prepare_riscv_cluster(
                    self,
                    cluster.members,
                    &ram,
                    boot_rom.as_ref(),
                    as_ptr,
                    consistency.clone(),
                ),
                ClusterIsa::LoongArch => prepare_loongarch_cluster(
                    self,
                    cluster.members,
                    &ram,
                    as_ptr,
                    consistency.clone(),
                ),
            };
            prepared.push(item);
        }

        let stop_signal = Arc::clone(self.stop_signal());
        let first_exit = std::sync::Mutex::new(None::<ExitReason>);
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(prepared.len());
            for mut cluster in prepared {
                let stop = Arc::clone(&stop_signal);
                let exit_slot = &first_exit;
                handles.push(scope.spawn(move || {
                    let shared = cluster.env.shared.clone();
                    // SAFETY: `self` (holding `AddressSpace`, RAM, ROM, and
                    // all devices) outlives this scoped thread.
                    let exit = unsafe { cluster.mgr.run(&shared) };
                    {
                        let mut slot =
                            exit_slot.lock().expect("first_exit lock");
                        slot.get_or_insert(exit);
                    }
                    // Any cluster finishing stops sibling clusters cleanly.
                    stop.stop();
                }));
            }
            for handle in handles {
                handle.join().expect("cluster thread panicked");
            }
        });

        let exit = first_exit
            .into_inner()
            .expect("first_exit lock")
            .unwrap_or(ExitReason::Halted);
        Ok(MachineRunResult {
            exit,
            power: self.power_request(),
        })
    }
}
