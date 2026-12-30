use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use machina_accel::exec::{ExecEnv, ExitReason};
use machina_accel::new_host_backend;
use machina_accel::GuestCpu;
use machina_core::address::GPA;
use machina_guest_loongarch::loongarch::cpu::{
    LoongArchCpu, GUEST_BASE_CPU_OFFSET, NEG_ALIGN_CPU_OFFSET,
};
use machina_guest_loongarch::loongarch::csr::{
    CRMD_DA, CRMD_IE, CSR_CRMD, CSR_ECFG, CSR_EENTRY,
};
use machina_guest_loongarch::loongarch::mmu::{AccessType, TlbLookupResult};
use machina_hw_char::dt::Uart16550Dt;
use machina_hw_loongarch::dt::{EiointcDt, LoongArchCpuDt, LoongArchIpiDt};
use machina_hw_loongarch::interrupt::LOONGARCH_DEVICE_HWI;
use machina_platform::{
    build_machine, HwRoot, Machine, MachineOptions, RuntimeBackends,
};
use machina_system::loongarch_cpu::{
    loongarch_mem_read, loongarch_mem_write, loongarch_soft_mmu_config,
    LoongArchFullSystemCpu,
};
use machina_system::CpuManager;

const IDLE_OP: u32 = 0b00000110010010001;
const VIRT_UART_BASE: u64 = 0x1FE0_01E0;
const VIRT_IPI_BASE: u64 = 0x0100_0000;
const VIRT_EIOINTC_BASE: u64 = 0x0200_0000;
const VIRT_RAM_BASE: u64 = 0x9000_0000_0000_0000;

fn code15_insn(op: u32, code: u32) -> u32 {
    (op << 15) | (code & 0x7FFF)
}

fn build_la(opts: &MachineOptions) -> Machine {
    let root = HwRoot::embedded();
    let target = root.resolve_target("loongarch64-ref").expect("target");
    build_machine(&root, &target, opts, &RuntimeBackends::new())
        .expect("build loongarch64-ref")
}

fn write_raw_kernel(insns: &[u32]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    for insn in insns {
        file.write_all(&insn.to_le_bytes()).unwrap();
    }
    file.flush().unwrap();
    file
}

#[test]
fn task45_loongarch_full_system_cpu_sets_address_space_pointer() {
    let code = [code15_insn(IDLE_OP, 0)];
    let cpu = unsafe {
        LoongArchFullSystemCpu::new(
            LoongArchCpu::new(),
            code.as_ptr().cast::<u8>(),
            0,
            4,
            0x1234_5678,
            Arc::new(AtomicBool::new(true)),
        )
    };
    assert_eq!(cpu.cpu.address_space_ptr(), 0x1234_5678);
}

#[test]
fn task45_loongarch_virt_cpu_runs_under_cpu_manager() {
    let kernel = write_raw_kernel(&[code15_insn(IDLE_OP, 0)]);
    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel.path().to_path_buf());

    let machine = build_la(&opts);

    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.neg_align_off = i32::try_from(NEG_ALIGN_CPU_OFFSET).unwrap();
    let env = ExecEnv::new(backend);
    let shared = env.shared.clone();

    let mut manager = CpuManager::new();
    let stop_flag = manager.running_flag();
    let (cpu, interrupts, _bus) = unsafe {
        machine
            .prepare_loongarch_cpu(0, Arc::clone(&stop_flag))
            .unwrap()
            .into_parts()
    };
    let wake_interrupts = Arc::clone(&interrupts);
    manager.add_loongarch_cpu(cpu);

    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let exit = unsafe { manager.run(&shared) };
        tx.send(exit).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());

    stop_flag.store(false, Ordering::SeqCst);
    wake_interrupts.set_hwi_interrupt_pending(0, true);
    let exit = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(exit, ExitReason::Halted);
    handle.join().unwrap();
}

#[test]
fn task83_runtime_cpu_owns_jit_state_and_receives_async_uart_irq() {
    let kernel = write_raw_kernel(&[code15_insn(IDLE_OP, 0)]);
    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel.path().to_path_buf());

    let machine = build_la(&opts);
    let cpu_dt = machine
        .device::<LoongArchCpuDt>("/cpus/cpu@0")
        .expect("cpu0 dt");
    let board_cpu = cpu_dt.cpu();
    let mut prepared = machine
        .prepare_loongarch_cpu(0, Arc::new(AtomicBool::new(true)))
        .unwrap();
    // SAFETY: `runtime_cpu` is only borrowed in-place and never swapped out.
    let runtime_cpu = unsafe { prepared.cpu_mut() };
    let runtime_env = runtime_cpu.env_ptr();
    let board_env = {
        let mut board_cpu = board_cpu.lock().unwrap();
        std::ptr::from_mut(&mut *board_cpu).cast::<u8>()
    };
    assert_ne!(runtime_env, board_env);
    runtime_cpu.reset_exit_request();
    assert_eq!(runtime_cpu.cpu.neg_align_val(), 0);

    runtime_cpu.cpu.csr_write(CSR_CRMD, CRMD_DA | CRMD_IE);
    runtime_cpu
        .cpu
        .csr_write(CSR_ECFG, 1_u64 << (2 + u32::from(LOONGARCH_DEVICE_HWI)));
    runtime_cpu.cpu.csr_write(CSR_EENTRY, 0x1000);

    // Route and unmask UART0 (PCH-PIC IRQ 2 -> EIOINTC vector 2 -> core 0
    // HWI1) since interrupt controllers reset masked.
    let space = machine.address_space();
    // PCH_HTMSI_VEC[2] = 2
    space.write(GPA::new(0x1000_0000 + 0x200 + 2), 1, 2);
    // PCH_INT_MASK = 0
    space.write(GPA::new(0x1000_0000 + 0x020), 8, 0);
    // EIO_IPMAP[0] = HWI1
    space.write(GPA::new(VIRT_EIOINTC_BASE + 0x0c0), 1, 1 << 1);
    // COREMAP[2] = core 0
    space.write(GPA::new(VIRT_EIOINTC_BASE + 0x800 + 2), 1, 1 << 0);
    // EIO_ENABLE |= 1<<2
    space.write(GPA::new(VIRT_EIOINTC_BASE + 0x200), 4, 1 << 2);

    space.write(GPA::new(VIRT_UART_BASE + 1), 1, 1);
    let uart = machine
        .device::<Uart16550Dt>("/serial@1fe001e0")
        .expect("uart0");
    uart.device().receive(0x5a);

    assert!(runtime_cpu.has_pending_irq());
    runtime_cpu.reset_exit_request();
    assert_eq!(runtime_cpu.cpu.neg_align_val(), -1);
    assert!(runtime_cpu.pending_interrupt());
    runtime_cpu.handle_interrupt();
    assert_eq!(runtime_cpu.cpu.pc(), 0x1000);
}

#[test]
fn task88_runtime_cpu_uses_low_physical_ram_for_direct_map_alias() {
    let kernel = write_raw_kernel(&[code15_insn(IDLE_OP, 0)]);
    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel.path().to_path_buf());
    let machine = build_la(&opts);
    let (ram_base, ram_block) =
        machine.primary_ram_window().expect("ram window");

    let mut prepared = machine
        .prepare_loongarch_cpu(0, Arc::new(AtomicBool::new(true)))
        .unwrap();
    // SAFETY: `runtime_cpu` is only borrowed in-place and never swapped out.
    let runtime_cpu = unsafe { prepared.cpu_mut() };
    runtime_cpu.cpu.csr_write(CSR_CRMD, CRMD_DA);

    assert_eq!(runtime_cpu.cpu.ram_base_val(), ram_base);
    assert_eq!(runtime_cpu.cpu.ram_end_val(), ram_base + ram_block.size());

    let va = VIRT_RAM_BASE + ram_base + 0x1000;
    match runtime_cpu
        .cpu
        .translate_address_and_cache(va, AccessType::Fetch)
    {
        TlbLookupResult::Hit { pa, .. } => assert_eq!(pa, ram_base + 0x1000),
        fault => {
            panic!("direct-map alias should translate to low RAM: {fault:?}")
        }
    }

    let addend = runtime_cpu
        .cpu
        .fast_tlb_lookup_addend(va, AccessType::Fetch)
        .expect("direct-map RAM fetch should populate fast TLB");
    assert_eq!(
        addend.wrapping_add(va as usize),
        ram_block.as_ptr() as usize + 0x1000,
        "fast TLB must target the low physical RAM backing"
    );
}

#[test]
fn task85_runtime_low_mmio_dispatches_before_low_ram_fast_path() {
    let kernel = write_raw_kernel(&[code15_insn(IDLE_OP, 0)]);
    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel.path().to_path_buf());
    let machine = build_la(&opts);

    let mut prepared = machine
        .prepare_loongarch_cpu(0, Arc::new(AtomicBool::new(true)))
        .unwrap();
    // SAFETY: `runtime_cpu` is only borrowed in-place and never swapped out.
    let runtime_cpu = unsafe { prepared.cpu_mut() };
    runtime_cpu.cpu.csr_write(CSR_CRMD, CRMD_DA);

    let ipi_enable_pa = VIRT_IPI_BASE + 0x004;
    let eiointc_enable_pa = VIRT_EIOINTC_BASE + 0x0200;
    unsafe {
        loongarch_mem_write(
            runtime_cpu.env_ptr(),
            ipi_enable_pa,
            0xa5a5_5a5a,
            4,
        );
        loongarch_mem_write(
            runtime_cpu.env_ptr(),
            eiointc_enable_pa,
            0x0000_00f0,
            4,
        );
    }

    let ipi = machine
        .device::<LoongArchIpiDt>("/ipi@1000000")
        .expect("ipi");
    let eio = machine
        .device::<EiointcDt>("/eiointc@2000000")
        .expect("eiointc");
    assert_eq!(ipi.ipi().mmio_read_sized(0, 0x004, 4), 0xa5a5_5a5a);
    assert_eq!(eio.eiointc().mmio_read_sized(0, 0x0200, 4), 0xf0);
}

#[test]
fn task96_runtime_low_mmio_read_does_not_populate_ram_fast_tlb() {
    let kernel = write_raw_kernel(&[code15_insn(IDLE_OP, 0)]);
    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel.path().to_path_buf());
    let machine = build_la(&opts);

    let mut prepared = machine
        .prepare_loongarch_cpu(0, Arc::new(AtomicBool::new(true)))
        .unwrap();
    // SAFETY: `runtime_cpu` is only borrowed in-place and never swapped out.
    let runtime_cpu = unsafe { prepared.cpu_mut() };
    runtime_cpu.cpu.csr_write(CSR_CRMD, CRMD_DA);

    let ipi_enable_pa = VIRT_IPI_BASE + 0x004;
    unsafe {
        let _ = loongarch_mem_read(runtime_cpu.env_ptr(), ipi_enable_pa, 4);
    }

    assert_eq!(
        runtime_cpu
            .cpu
            .fast_tlb_lookup_addend(ipi_enable_pa, AccessType::Load),
        None,
        "low MMIO must keep the JIT on the AddressSpace slow path"
    );
}

#[test]
fn task97_cpu_manager_runs_secondary_loongarch_cpus() {
    let kernel = write_raw_kernel(&[code15_insn(IDLE_OP, 0)]);
    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel.path().to_path_buf());
    opts.fixups.smp = Some(2);
    let machine = build_la(&opts);
    assert_eq!(machine.cpus().len(), 2);

    let mut manager = CpuManager::new();
    let stop_flag = manager.running_flag();
    let (cpu0, _irq0, _bus0) = unsafe {
        machine
            .prepare_loongarch_cpu(0, Arc::clone(&stop_flag))
            .unwrap()
            .into_parts()
    };
    let (cpu1, wake_secondary, _bus1) = unsafe {
        machine
            .prepare_loongarch_cpu(1, Arc::clone(&stop_flag))
            .unwrap()
            .into_parts()
    };
    manager.add_loongarch_cpu(cpu0);
    manager.add_loongarch_cpu(cpu1);

    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.neg_align_off = i32::try_from(NEG_ALIGN_CPU_OFFSET).unwrap();
    let env = ExecEnv::new(backend);
    let shared = env.shared.clone();

    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let exit = unsafe { manager.run(&shared) };
        tx.send(exit).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());

    stop_flag.store(false, Ordering::SeqCst);
    wake_secondary.set_ipi_interrupt_pending(true);
    let exit = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(exit, ExitReason::Halted);
    handle.join().unwrap();
}

#[test]
fn task97_threaded_loongarch_buffer_full_continues_until_stop() {
    // Build a sled of 256 distinct 1-instruction B +4 TBs looping back to
    // kernel entry so even 16 KiB-page hosts overflow the small code buffer
    // repeatedly without parking in IDLE.
    const SLED_LEN: usize = 256;
    let enc_b = |imm26: i32| -> u32 {
        let u = imm26 as u32;
        (0b010100u32 << 26) | ((u & 0xFFFF) << 10) | ((u >> 16) & 0x3FF)
    };
    let mut insns = vec![enc_b(1); SLED_LEN];
    insns.push(enc_b(-(SLED_LEN as i32)));
    let kernel = write_raw_kernel(&insns);

    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel.path().to_path_buf());
    opts.fixups.smp = Some(2);
    let machine = build_la(&opts);

    let mut manager = CpuManager::new();
    let stop_signal = manager.stop_signal();
    let stop_flag = manager.running_flag();
    let (cpu0, _irq0, _bus0) = unsafe {
        machine
            .prepare_loongarch_cpu(0, Arc::clone(&stop_flag))
            .unwrap()
            .into_parts()
    };
    let (cpu1, _irq1, _bus1) = unsafe {
        machine
            .prepare_loongarch_cpu(1, Arc::clone(&stop_flag))
            .unwrap()
            .into_parts()
    };
    manager.add_loongarch_cpu(cpu0);
    manager.add_loongarch_cpu(cpu1);

    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.neg_align_off = i32::try_from(NEG_ALIGN_CPU_OFFSET).unwrap();
    let env = ExecEnv::with_code_buffer_size(backend, 4096);
    let shared = env.shared.clone();

    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let exit = unsafe { manager.run(&shared) };
        tx.send(exit).unwrap();
    });

    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    stop_signal.stop();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ExitReason::Halted
    );
    handle.join().unwrap();
}

#[test]
fn task84_loongarch_idle_waits_for_async_irq_instead_of_exiting_vm() {
    let kernel = write_raw_kernel(&[code15_insn(IDLE_OP, 0)]);
    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel.path().to_path_buf());
    let machine = build_la(&opts);

    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.neg_align_off = i32::try_from(NEG_ALIGN_CPU_OFFSET).unwrap();
    let env = ExecEnv::new(backend);
    let shared = env.shared.clone();

    let mut manager = CpuManager::new();
    let stop_flag = manager.running_flag();
    let (cpu, interrupts, _bus) = unsafe {
        machine
            .prepare_loongarch_cpu(0, Arc::clone(&stop_flag))
            .unwrap()
            .into_parts()
    };
    let wake_interrupts = Arc::clone(&interrupts);
    manager.add_loongarch_cpu(cpu);

    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let exit = unsafe { manager.run(&shared) };
        tx.send(exit).unwrap();
    });

    assert!(
        rx.recv_timeout(Duration::from_millis(100)).is_err(),
        "LoongArch idle returned from CpuManager instead of waiting"
    );
    stop_flag.store(false, Ordering::SeqCst);
    wake_interrupts.set_hwi_interrupt_pending(0, true);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ExitReason::Halted
    );
    handle.join().unwrap();
}
