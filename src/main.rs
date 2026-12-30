// machina: QEMU-style full-system emulator entry point.

#[cfg(unix)]
mod difftest;

use std::env;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use machina_accel::exec::{ExecEnv, ExitReason};
use machina_accel::new_host_backend;
use machina_accel::softmmu::SoftMmuConfig;
#[cfg(target_os = "linux")]
use machina_core::machine::NetdevOpts;
use machina_core::machine::{LoaderSpec, Machine, MachineOpts};
use machina_core::wfi::WfiWaker;
use machina_guest_loongarch::loongarch::cpu::{
    GUEST_BASE_CPU_OFFSET, NEG_ALIGN_CPU_OFFSET,
};
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_hw_char::uart::Uart16550;
use machina_hw_core::dt::PowerRequest;
use machina_hw_intc::aclint::Aclint;
use machina_hw_loongarch::virt_machine::LoongArchVirtMachine;
use machina_hw_riscv::k230::{K230Machine, K230MemMap, K230_MEMMAP};
use machina_hw_riscv::ref_machine::{
    RefMachine, RefMemMap, MROM_BASE, MROM_SIZE, RAM_BASE, REF_MEMMAP,
};
use machina_hw_riscv::sbi::SbiBackend;
use machina_hw_riscv::sifive_test::ShutdownReason;
use machina_hw_storage::FileBackend;
use machina_platform::{
    build_machine, build_machine_from_dtb, build_machine_from_dts,
    discover_project_overlays, dump_dts, dump_dts_from_dtb, dump_dts_from_dts,
    list_compatibles, parse_serial_specs, BiosMode, CliFixups, HwRoot,
    LoaderSpec as PlatformLoaderSpec, MachineOptions, RuntimeBackends,
};
#[cfg(unix)]
use machina_system::cpus::LAST_TB_PC;
use machina_system::cpus::{
    machina_mem_read, machina_mem_write, FullSystemCpu,
};
use machina_system::loongarch_cpu::{
    loongarch_soft_mmu_config, LoongArchFullSystemCpu,
};
use machina_system::{CpuManager, FirmwareCallFn};

fn usage() {
    eprintln!("Usage: machina [options]");
    eprintln!("Options:");
    eprintln!(
        "  -M target     Board name (<board>[/<soc>[/<variant>]]), \
         .dts/.dtb file, project dir, or '?' to list"
    );
    eprintln!("  --board-root dir  Add external board / DTS project root");
    eprintln!("  -dt-overlay file  Apply .dts/.dtsi/.overlay/.dtbo overlay");
    eprintln!("  -snippet name     Apply catalog snippet");
    eprintln!(
        "  -serial spec      Serial backend (stdio|null|file:..|pipe:..)"
    );
    eprintln!("  --dump-dts        Print final fixed-up DTS and exit");
    eprintln!("  --list-compatibles  List registered DT device drivers");
    eprintln!("  -m size       RAM size in MiB (default: 128)");
    eprintln!("  -smp cpus     Number of virtual CPUs (default: 1)");
    eprintln!("  -bios path    BIOS/firmware binary");
    eprintln!(
        "  -bios builtin Boot directly in S-mode \
         with host-side SBI"
    );
    eprintln!("  -kernel path  Kernel binary");
    eprintln!("  -dtb path     Device tree blob");
    eprintln!("  -nographic    Disable graphical output");
    eprintln!("  -append args  Kernel command line arguments");
    #[cfg(unix)]
    eprintln!(
        "  --difftest    Instruction-level difftest \
         vs QEMU"
    );
    eprintln!("  -drive file=<path>  Attach raw disk image");
    eprintln!("  -monitor stdio|tcp:host:port  Monitor console");
    eprintln!("  -s            Shorthand for -gdb tcp::1234");
    eprintln!("  -S            Freeze CPU at startup");
    eprintln!(
        "  -gdb dev      GDB server device \
         (e.g. tcp::1234)"
    );
    eprintln!(
        "  -netdev tap,id=<id>,ifname=<name>  \
         TAP network backend"
    );
    eprintln!(
        "  -device virtio-net-device,netdev=<id>\
         [,mac=XX:XX:XX:XX:XX:XX]"
    );
    eprintln!(
        "  -device loader,file=<path>[,addr=<addr>][,cpu-num=<N>]\
         [,force-raw=on]"
    );
    eprintln!("  --trace file  Trace output file");
    eprintln!("  -h, --help    Show this help");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  Boot a kernel with the built-in SBI firmware:");
    eprintln!("    machina -bios builtin -kernel vmlinux");
    eprintln!();
    eprintln!("  Boot with a virtio block disk and TAP networking:");
    eprintln!("    machina -kernel vmlinux -drive file=rootfs.img \\");
    eprintln!("      -netdev tap,id=net0,ifname=tap0 \\");
    eprintln!("      -device virtio-net-device,netdev=net0");
    eprintln!();
    eprintln!("  Pause at startup and wait for a GDB client on tcp::1234:");
    eprintln!("    machina -kernel vmlinux -s -S");
}

struct CliArgs {
    machine: String,
    ram_mib: u64,
    ram_mib_explicit: bool,
    cpu_count: u32,
    cpu_count_explicit: bool,
    bios: Option<PathBuf>,
    bios_builtin: bool,
    kernel: Option<PathBuf>,
    dtb: Option<PathBuf>,
    append: Option<String>,
    nographic: bool,
    #[cfg(unix)]
    difftest: bool,
    drive: Option<PathBuf>,
    monitor: Option<String>,
    gdb: Option<String>,
    start_paused: bool,
    initrd: Option<PathBuf>,
    loaders: Vec<LoaderSpec>,
    raw_loader_args: Vec<String>,
    platform_loaders: Vec<PlatformLoaderSpec>,
    board_roots: Vec<PathBuf>,
    overlays: Vec<PathBuf>,
    snippets: Vec<String>,
    serials: Vec<String>,
    dump_dts: bool,
    list_compatibles: bool,
    #[cfg(target_os = "linux")]
    netdev_raw: Option<String>,
    #[cfg(target_os = "linux")]
    device_net_raw: Option<String>,
    trace: Option<PathBuf>,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            machine: "riscv64-ref".to_string(),
            ram_mib: 128,
            ram_mib_explicit: false,
            cpu_count: 1,
            cpu_count_explicit: false,
            bios: None,
            bios_builtin: false,
            kernel: None,
            dtb: None,
            append: None,
            nographic: false,
            #[cfg(unix)]
            difftest: false,
            drive: None,
            monitor: None,
            gdb: None,
            start_paused: false,
            initrd: None,
            loaders: Vec::new(),
            raw_loader_args: Vec::new(),
            platform_loaders: Vec::new(),
            board_roots: Vec::new(),
            overlays: Vec::new(),
            snippets: Vec::new(),
            serials: Vec::new(),
            dump_dts: false,
            list_compatibles: false,
            #[cfg(target_os = "linux")]
            netdev_raw: None,
            #[cfg(target_os = "linux")]
            device_net_raw: None,
            trace: None,
        }
    }
}

fn parse_args() -> Result<CliArgs, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut cli = CliArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-M" | "-machine" => {
                i += 1;
                cli.machine =
                    args.get(i).ok_or("-M requires argument")?.clone();
            }
            "-m" => {
                i += 1;
                let s = args.get(i).ok_or("-m requires argument")?;
                cli.ram_mib = s
                    .trim_end_matches('M')
                    .parse::<u64>()
                    .map_err(|e| format!("-m: {}", e))?;
                if cli.ram_mib == 0 {
                    return Err(
                        "-m: RAM size must be greater than 0".to_string()
                    );
                }
                cli.ram_mib_explicit = true;
            }
            "-smp" => {
                i += 1;
                let s = args.get(i).ok_or("-smp requires argument")?;
                cli.cpu_count =
                    s.parse::<u32>().map_err(|e| format!("-smp: {}", e))?;
                if cli.cpu_count == 0 {
                    return Err(
                        "-smp: CPU count must be greater than 0".to_string()
                    );
                }
                cli.cpu_count_explicit = true;
            }
            "--board-root" => {
                i += 1;
                let s = args.get(i).ok_or("--board-root requires argument")?;
                cli.board_roots.push(PathBuf::from(s));
            }
            "-dt-overlay" => {
                i += 1;
                let s = args.get(i).ok_or("-dt-overlay requires argument")?;
                cli.overlays.push(PathBuf::from(s));
            }
            "-snippet" => {
                i += 1;
                let s = args.get(i).ok_or("-snippet requires argument")?;
                cli.snippets.push(s.clone());
            }
            "-serial" => {
                i += 1;
                let s = args.get(i).ok_or("-serial requires argument")?;
                cli.serials.push(s.clone());
            }
            "--dump-dts" => {
                cli.dump_dts = true;
            }
            "--list-compatibles" => {
                cli.list_compatibles = true;
            }
            "-bios" => {
                i += 1;
                let arg = args.get(i).ok_or("-bios requires argument")?.clone();
                if cli.bios_builtin || cli.bios.is_some() {
                    // Repeated -bios silently dropped earlier values,
                    // which let users believe both took effect. Reject
                    // outright so the conflict surfaces immediately.
                    return Err(
                        "-bios: already specified; pass -bios at most once"
                            .to_string(),
                    );
                }
                if arg == "builtin" {
                    cli.bios_builtin = true;
                    cli.bios = None;
                } else {
                    cli.bios_builtin = false;
                    cli.bios = Some(arg.into());
                }
            }
            "-kernel" => {
                i += 1;
                let path: PathBuf = args
                    .get(i)
                    .ok_or("-kernel requires argument")?
                    .clone()
                    .into();
                match path.try_exists() {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(format!(
                            "-kernel: file not found: {}",
                            path.display()
                        ));
                    }
                    Err(e) => {
                        return Err(format!(
                            "-kernel: cannot access {}: {}",
                            path.display(),
                            e
                        ));
                    }
                }
                cli.kernel = Some(path);
            }
            "-dtb" => {
                i += 1;
                let s = args.get(i).ok_or("-dtb requires argument")?;
                cli.dtb = Some(PathBuf::from(s));
            }
            "-nographic" => {
                cli.nographic = true;
            }
            "-append" => {
                i += 1;
                cli.append = Some(
                    args.get(i).ok_or("-append requires argument")?.clone(),
                );
            }
            #[cfg(unix)]
            "--difftest" => {
                cli.difftest = true;
            }
            "-drive" => {
                i += 1;
                let s = args.get(i).ok_or("-drive requires argument")?;
                // Only file=<path> is honoured today. Warn on every
                // other suboption so users do not silently get a raw
                // image when they asked for, say, format=qcow2.
                let mut path = None;
                for part in s.split(',') {
                    if part.is_empty() {
                        continue;
                    }
                    if let Some(p) = part.strip_prefix("file=") {
                        path = Some(p.to_string());
                    } else {
                        let key = part.split('=').next().unwrap_or(part);
                        eprintln!(
                            "machina: warning: -drive {}: suboption is \
                             not implemented; ignoring",
                            key,
                        );
                    }
                }
                cli.drive = path.map(PathBuf::from);
                if cli.drive.is_none() {
                    return Err("-drive: missing file=<path>".to_string());
                }
            }
            #[cfg(target_os = "linux")]
            "-netdev" => {
                i += 1;
                cli.netdev_raw = Some(
                    args.get(i).ok_or("-netdev requires argument")?.clone(),
                );
            }
            // TAP networking needs Linux /dev/net/tun; reject
            // the option up front elsewhere with a clear reason.
            #[cfg(not(target_os = "linux"))]
            "-netdev" => {
                return Err("-netdev tap requires a Linux host (the TAP \
                     backend uses /dev/net/tun)"
                    .to_string());
            }
            "-device" => {
                i += 1;
                let val = args.get(i).ok_or("-device requires argument")?;
                if val.starts_with("loader,") {
                    let parsed = PlatformLoaderSpec::parse_device_arg(val)
                        .map_err(|e| e.to_string())?
                        .expect("loader prefix checked");
                    cli.raw_loader_args.push(val.clone());
                    cli.platform_loaders.push(parsed);
                    i += 1;
                    continue;
                }
                // virtio-net-device is Linux-only (TAP backend).
                #[cfg(target_os = "linux")]
                if val.starts_with("virtio-net-device,") {
                    cli.device_net_raw = Some(val.clone());
                    i += 1;
                    continue;
                }
                // On non-Linux hosts virtio-net-device has no
                // backend; give a specific reason rather than the
                // generic unsupported-device error below (#85).
                // Match the exact class only, so unknown names like
                // "virtio-net-device-x" still get the
                // unsupported-device rejection.
                #[cfg(not(target_os = "linux"))]
                if val == "virtio-net-device"
                    || val.starts_with("virtio-net-device,")
                {
                    return Err("-device virtio-net-device requires a \
                         Linux host (TAP backend)"
                        .to_string());
                }
                // Block devices are wired up via -drive, not -device,
                // so the value is otherwise ignored. Warn and point at
                // the right option instead of dropping it silently
                // (#85).
                if val.starts_with("virtio-blk-device") {
                    eprintln!(
                        "machina: warning: -device virtio-blk-device \
                         is ignored; configure block devices via \
                         -drive file=<path>"
                    );
                    i += 1;
                    continue;
                }
                return Err(format!("-device: unsupported device: {val}"));
            }
            "--trace" => {
                i += 1;
                let s = args.get(i).ok_or("--trace requires argument")?;
                cli.trace = Some(PathBuf::from(s));
            }
            "-initrd" => {
                i += 1;
                let path: PathBuf = args
                    .get(i)
                    .ok_or("-initrd requires argument")?
                    .clone()
                    .into();
                match path.try_exists() {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(format!(
                            "-initrd: file not found: {}",
                            path.display()
                        ));
                    }
                    Err(e) => {
                        return Err(format!(
                            "-initrd: cannot access {}: {}",
                            path.display(),
                            e
                        ));
                    }
                }
                cli.initrd = Some(path);
            }
            "-monitor" => {
                i += 1;
                let s = args.get(i).ok_or("-monitor requires argument")?;
                if s == "stdio" || s.starts_with("tcp:") {
                    cli.monitor = Some(s.clone());
                } else {
                    return Err(format!("-monitor: unsupported: {}", s));
                }
            }
            "-s" => {
                cli.gdb = Some("tcp::1234".to_string());
            }
            "-S" => {
                cli.start_paused = true;
            }
            "-gdb" => {
                i += 1;
                let s = args.get(i).ok_or("-gdb requires argument")?;
                if s == "stdio" {
                    // stdio mode was previously accepted at parse time
                    // but the GDB server thread only handles tcp: and
                    // silently dropped stdio, while still printing
                    // "machina: gdb on stdio". Reject it explicitly.
                    return Err("-gdb: stdio transport is not implemented; \
                         use -gdb tcp:<host>:<port>"
                        .to_string());
                }
                if !s.starts_with("tcp:") {
                    return Err(format!("-gdb: unsupported: {}", s));
                }
                cli.gdb = Some(s.clone());
            }
            "-h" | "--help" => {
                usage();
                machina_hw_core::chardev::restore_terminal();
                process::exit(0);
            }
            other => {
                return Err(format!("Unknown option: {}", other));
            }
        }
        i += 1;
    }

    Ok(cli)
}

// parse_netdev_opts moved to NetdevOpts::parse() in
// core/src/machine.rs for testability.

trait RiscvRuntimeMachine: Machine {
    fn take_cpu(&self, idx: usize) -> Option<RiscvCpu>;
    fn ram_base(&self) -> u64;
    fn time_mmio_addr(&self) -> u64;
    fn ram_ptr(&self) -> *const u8;
    fn bootrom_ptr(&self) -> *const u8;
    fn bootrom_base(&self) -> u64;
    fn bootrom_size(&self) -> u64;
    fn address_space(&self) -> &machina_memory::address_space::AddressSpace;
    fn shared_mip(&self) -> Arc<AtomicU64>;
    fn wfi_waker(&self) -> Arc<WfiWaker>;
    fn connect_timer_exit_request(
        &self,
        hart: u32,
        request: Arc<dyn Fn() + Send + Sync>,
    );
    fn cancel_timers(&self);
    fn uart_for_sbi(&self) -> Option<Arc<Uart16550>>;
    fn aclint_for_sbi(&self) -> Option<Arc<Aclint>>;
    fn install_shutdown_handler(
        &self,
        _handler: Box<dyn Fn(ShutdownReason) + Send + Sync>,
    ) {
    }
    fn set_quit_cb_if_supported(&mut self, _cb: Arc<dyn Fn() + Send + Sync>) {}
    fn set_monitor_cb_if_supported(
        &mut self,
        _cb: Arc<std::sync::Mutex<dyn FnMut(u8) + Send>>,
    ) {
    }
}

impl RiscvRuntimeMachine for RefMachine {
    fn take_cpu(&self, idx: usize) -> Option<RiscvCpu> {
        self.take_cpu(idx)
    }

    fn ram_base(&self) -> u64 {
        RAM_BASE
    }

    fn time_mmio_addr(&self) -> u64 {
        REF_MEMMAP[RefMemMap::Aclint as usize].base + 0xBFF8
    }

    fn ram_ptr(&self) -> *const u8 {
        self.ram_ptr()
    }

    fn bootrom_ptr(&self) -> *const u8 {
        self.mrom_block().as_ptr() as *const u8
    }

    fn bootrom_base(&self) -> u64 {
        MROM_BASE
    }

    fn bootrom_size(&self) -> u64 {
        MROM_SIZE
    }

    fn address_space(&self) -> &machina_memory::address_space::AddressSpace {
        self.address_space()
    }

    fn shared_mip(&self) -> Arc<AtomicU64> {
        self.shared_mip()
    }

    fn wfi_waker(&self) -> Arc<WfiWaker> {
        self.wfi_waker()
    }

    fn connect_timer_exit_request(
        &self,
        hart: u32,
        request: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.connect_exit_request(hart, request);
    }

    fn cancel_timers(&self) {
        self.aclint().cancel_timers();
        self.clear_exit_requests();
    }

    fn uart_for_sbi(&self) -> Option<Arc<Uart16550>> {
        Some(self.uart().clone())
    }

    fn aclint_for_sbi(&self) -> Option<Arc<Aclint>> {
        Some(self.aclint().clone())
    }

    fn install_shutdown_handler(
        &self,
        handler: Box<dyn Fn(ShutdownReason) + Send + Sync>,
    ) {
        self.sifive_test().set_shutdown_handler(handler);
    }

    fn set_quit_cb_if_supported(&mut self, cb: Arc<dyn Fn() + Send + Sync>) {
        self.set_quit_cb(cb);
    }

    fn set_monitor_cb_if_supported(
        &mut self,
        cb: Arc<std::sync::Mutex<dyn FnMut(u8) + Send>>,
    ) {
        self.set_monitor_cb(cb);
    }
}

impl RiscvRuntimeMachine for K230Machine {
    fn take_cpu(&self, idx: usize) -> Option<RiscvCpu> {
        self.take_cpu(idx)
    }

    fn ram_base(&self) -> u64 {
        K230_MEMMAP[K230MemMap::Ddr as usize].base
    }

    fn time_mmio_addr(&self) -> u64 {
        K230_MEMMAP[K230MemMap::Clint as usize].base + 0xBFF8
    }

    fn ram_ptr(&self) -> *const u8 {
        self.ram_ptr()
    }

    fn bootrom_ptr(&self) -> *const u8 {
        self.bootrom_block().as_ptr() as *const u8
    }

    fn bootrom_base(&self) -> u64 {
        K230_MEMMAP[K230MemMap::Bootrom as usize].base
    }

    fn bootrom_size(&self) -> u64 {
        K230_MEMMAP[K230MemMap::Bootrom as usize].size
    }

    fn address_space(&self) -> &machina_memory::address_space::AddressSpace {
        self.address_space()
    }

    fn shared_mip(&self) -> Arc<AtomicU64> {
        self.shared_mip()
    }

    fn wfi_waker(&self) -> Arc<WfiWaker> {
        self.wfi_waker()
    }

    fn connect_timer_exit_request(
        &self,
        hart: u32,
        request: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.connect_exit_request(hart, request);
    }

    fn cancel_timers(&self) {
        self.aclint().cancel_timers();
        self.clear_exit_requests();
    }

    fn uart_for_sbi(&self) -> Option<Arc<Uart16550>> {
        self.uart(0).cloned()
    }

    fn aclint_for_sbi(&self) -> Option<Arc<Aclint>> {
        Some(self.aclint().clone())
    }

    fn set_quit_cb_if_supported(&mut self, cb: Arc<dyn Fn() + Send + Sync>) {
        self.set_quit_cb(cb);
    }

    fn set_monitor_cb_if_supported(
        &mut self,
        cb: Arc<std::sync::Mutex<dyn FnMut(u8) + Send>>,
    ) {
        self.set_monitor_cb(cb);
    }
}

/// Install a SIGSEGV handler that prints the last TB PC
/// and host register state before exiting.
/// On Windows there is no SIGSEGV; this is a no-op.
#[cfg(unix)]
fn install_crash_handler() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = crash_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
        libc::sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut());
    }
}

#[cfg(not(unix))]
fn install_crash_handler() {
    // No POSIX signals on Windows; crash handler not installed.
}

/// Read the faulting RIP/RBP from the signal context.
///
/// The mcontext layout differs per OS and arch; each arm below
/// uses the register names defined for that platform's libc.
/// Returns (rip, rbp); platforms without a known layout return
/// (0, 0) and the caller prints only the fault address.
#[cfg(target_os = "linux")]
#[cfg(target_arch = "x86_64")]
unsafe fn crash_regs(ctx: *const libc::ucontext_t) -> (u64, u64) {
    // SAFETY: the kernel populates the ucontext for the faulting
    // frame before delivering the signal.
    let mctx = &(*ctx).uc_mcontext;
    (
        mctx.gregs[libc::REG_RIP as usize] as u64,
        mctx.gregs[libc::REG_RBP as usize] as u64,
    )
}

#[cfg(target_os = "linux")]
#[cfg(target_arch = "aarch64")]
unsafe fn crash_regs(ctx: *const libc::ucontext_t) -> (u64, u64) {
    // SAFETY: the kernel populates the ucontext for the faulting
    // frame before delivering the signal.
    let mctx = &(*ctx).uc_mcontext;
    (mctx.pc as u64, mctx.regs[29] as u64)
}

#[cfg(target_os = "macos")]
#[cfg(target_arch = "x86_64")]
unsafe fn crash_regs(ctx: *const libc::ucontext_t) -> (u64, u64) {
    // SAFETY: the signal handler contract guarantees ctx points
    // at a valid ucontext_t whose mcontext is populated by the
    // kernel for the faulting frame.
    let mctx = &*(*ctx).uc_mcontext;
    (mctx.__ss.__rip, mctx.__ss.__rbp)
}

#[cfg(target_os = "macos")]
#[cfg(target_arch = "aarch64")]
unsafe fn crash_regs(ctx: *const libc::ucontext_t) -> (u64, u64) {
    // SAFETY: the signal handler contract guarantees ctx points
    // at a valid ucontext_t whose mcontext is populated by the
    // kernel for the faulting frame.
    let mctx = &*(*ctx).uc_mcontext;
    (mctx.__ss.__pc, mctx.__ss.__fp)
}

#[cfg(all(
    unix,
    not(any(
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "macos",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    ))
))]
unsafe fn crash_regs(_ctx: *const libc::ucontext_t) -> (u64, u64) {
    (0, 0)
}

#[cfg(unix)]
extern "C" fn crash_handler(
    _sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    let pc = LAST_TB_PC.load(Ordering::Relaxed);
    let fault_addr = unsafe { (*info).si_addr() };
    // SAFETY: ctx is a valid ucontext_t supplied by the kernel;
    // crash_regs only reads platform-specific register fields.
    let (rip, rbp) = unsafe { crash_regs(ctx as *const libc::ucontext_t) };
    machina_hw_core::chardev::restore_terminal();
    if rip != 0 || rbp != 0 {
        eprintln!(
            "\nmachina: SIGSEGV at host {:#x}\n\
             rip={:#x} rbp={:#x}\n\
             last TB pc={:#x}",
            fault_addr as u64, rip, rbp, pc,
        );
    } else {
        eprintln!(
            "\nmachina: SIGSEGV at host {:#x}\n\
             last TB pc={:#x}",
            fault_addr as u64, pc,
        );
    }
    machina_hw_core::chardev::restore_terminal();
    std::process::exit(139);
}

/// Run one machine cycle: init, boot, execute.
/// Returns the ShutdownReason if SiFive Test or HTIF
/// triggered, or None if execution ended without either.
fn run_machine_cycle(
    machine_name: &str,
    opts: &MachineOpts,
    ram_size: u64,
    monitor_state: Option<Arc<machina_core::monitor::MonitorState>>,
    monitor_svc: Arc<
        std::sync::Mutex<machina_monitor::service::MonitorService>,
    >,
    htif_tohost: Option<u64>,
    gdb_state: Option<Arc<machina_system::gdb::GdbState>>,
) -> Option<ShutdownReason> {
    let mut machine: Box<dyn RiscvRuntimeMachine> = match machine_name {
        "riscv64-ref" => Box::new(RefMachine::new()),
        "k230" => Box::new(K230Machine::new()),
        other => {
            return Some(ShutdownReason::Fail(
                u32::try_from(other.len()).unwrap_or(u32::MAX),
            ));
        }
    };

    // Set Ctrl+A X quit callback + Ctrl+A C monitor mux.
    if let Some(ref ms) = monitor_state {
        let ms_quit = Arc::clone(ms);
        machine.set_quit_cb_if_supported(Arc::new(move || {
            ms_quit.request_quit();
        }));

        // Ctrl+A C: route input bytes to HMP console.
        // Buffer bytes into lines, dispatch via HMP.
        let mon_svc = Arc::clone(&monitor_svc);
        let line_buf = Arc::new(std::sync::Mutex::new(String::new()));
        let mon_cb: Arc<std::sync::Mutex<dyn FnMut(u8) + Send>> =
            Arc::new(std::sync::Mutex::new(move |byte: u8| {
                use std::io::Write;
                let ch = byte as char;
                let mut buf = line_buf.lock().unwrap();
                if ch == '\r' || ch == '\n' {
                    let line = buf.clone();
                    buf.clear();
                    // quit handled
                    if let Some(output) =
                        machina_monitor::hmp::handle_line(&line, &mon_svc)
                    {
                        let mut out = std::io::stderr().lock();
                        let _ = write!(out, "\r{}", output);
                        let _ = write!(out, "{}", machina_monitor::hmp::PROMPT);
                        let _ = out.flush();
                    }
                } else if byte == 0x7f || byte == 0x08 {
                    // Backspace.
                    buf.pop();
                    eprint!("\x08 \x08");
                } else {
                    buf.push(ch);
                    eprint!("{}", ch);
                }
            }));
        machine.set_monitor_cb_if_supported(mon_cb);
    }

    if let Err(e) = machine.init(opts) {
        machina_hw_core::chardev::restore_terminal();
        eprintln!("machina: init failed: {}", e);
        machina_hw_core::chardev::restore_terminal();
        process::exit(1);
    }

    if let Err(e) = machine.boot() {
        eprintln!("machina: boot failed: {}", e);
        machina_hw_core::chardev::restore_terminal();
        process::exit(1);
    }

    // JIT backend with SoftMMU/TLB config.
    let mut backend = new_host_backend();
    #[allow(unused_imports)]
    use machina_system::cpus::fault_pc_offset;
    use machina_system::cpus::{
        fault_cause_offset, tlb_offsets, tlb_ptr_offset, TLB_SIZE,
    };
    backend.mmio = Some(SoftMmuConfig {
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
    });
    backend.neg_align_off = machina_system::cpus::neg_align_offset();
    let env = ExecEnv::new(backend);
    let shared = env.shared.clone();

    let shared_mip = machine.shared_mip();
    let cpu0 = machine.take_cpu(0).expect("cpu0 must exist after boot");

    let ram_ptr = machine.ram_ptr();
    let wfi_waker = machine.wfi_waker();
    let as_ptr = machine.address_space()
        as *const machina_memory::address_space::AddressSpace;

    let mut cpu_mgr = CpuManager::new();
    cpu_mgr.set_wfi_waker(wfi_waker.clone());

    let stop_flag = cpu_mgr.running_flag();
    let ram_base = machine.ram_base();
    let mut fs_cpu = unsafe {
        FullSystemCpu::new(
            cpu0,
            ram_ptr,
            ram_base,
            ram_size,
            shared_mip,
            wfi_waker.clone(),
            as_ptr,
            Arc::clone(&stop_flag),
        )
    };
    fs_cpu.cpu.time_mmio_addr = machine.time_mmio_addr();
    fs_cpu.set_mrom(
        machine.bootrom_ptr(),
        machine.bootrom_base(),
        machine.bootrom_size(),
    );
    // Configure HTIF tohost polling if provided.
    if let Some(tohost_gpa) = htif_tohost {
        fs_cpu.set_htif_tohost(tohost_gpa);
    }
    // Set platform code-page bitmap and shared atomic lock.
    fs_cpu.set_code_pages(shared.code_pages_ptr(), shared.code_pages_len());
    fs_cpu.set_atomic_lock(Arc::clone(&shared.atomic_lock));
    let htif_exit = fs_cpu.htif_exit_code();
    if let Some(ref ms) = monitor_state {
        ms.set_wfi_waker(wfi_waker.clone());
        ms.set_stop_flag(Arc::clone(&stop_flag));
        fs_cpu.set_monitor_state(Arc::clone(ms));
    }
    if let Some(ref gs) = gdb_state {
        fs_cpu.set_gdb_state(Arc::clone(gs));
        gs.set_mem_access(ram_ptr, ram_size, ram_base, as_ptr as u64);
    }
    cpu_mgr.add_cpu(fs_cpu);
    // Connect ACLINT timer exit request after add_cpu,
    // because the move changes the RiscvCpu field address
    // used by the exec-loop break handle.
    {
        let ptr = cpu_mgr.cpu(0).neg_align_ptr();
        let exit_request = cpu_mgr.cpu(0).exit_request_handle();
        machine.connect_timer_exit_request(0, exit_request);
        // Also give the pointer to MonitorState so
        // request_quit can break goto_tb chains.
        if let Some(ref ms) = monitor_state {
            ms.set_neg_align_ptr(ptr);
        }
    }

    // Shared shutdown reason slot (used by both SBI
    // and SiFive Test).
    let shutdown_reason: Arc<std::sync::Mutex<Option<ShutdownReason>>> =
        Arc::new(std::sync::Mutex::new(None));

    // Wire builtin SBI backend (-bios builtin).
    if opts.bios_builtin {
        let uart = machine
            .uart_for_sbi()
            .expect("RISC-V builtin SBI requires a UART");
        let aclint = machine
            .aclint_for_sbi()
            .expect("RISC-V builtin SBI requires ACLINT");
        let sbi_stop = Arc::clone(&stop_flag);
        let sbi_wk = machine.wfi_waker();
        let sbi_reason = Arc::clone(&shutdown_reason);
        let shutdown_cb: Arc<dyn Fn(u32) + Send + Sync> =
            Arc::new(move |reset_type| {
                let reason = match reset_type {
                    1 | 2 => ShutdownReason::Reset,
                    _ => ShutdownReason::Pass,
                };
                *sbi_reason.lock().unwrap() = Some(reason);
                sbi_stop.store(false, Ordering::SeqCst);
                sbi_wk.stop();
            });
        let backend = Arc::new(SbiBackend::new(uart, aclint, shutdown_cb));
        let fw_fn: FirmwareCallFn =
            Arc::new(move |cpu| backend.handle_call(cpu));
        cpu_mgr.set_firmware_handler(fw_fn);
        cpu_mgr.cpu_mut(0).builtin_mode = true;
    }

    // Wire SiFive Test to execution control.
    {
        let reason_slot = Arc::clone(&shutdown_reason);
        let flag = Arc::clone(&stop_flag);
        let wk = wfi_waker;
        machine.install_shutdown_handler(Box::new(move |reason| {
            *reason_slot.lock().unwrap() = Some(reason);
            flag.store(false, Ordering::SeqCst);
            wk.stop();
        }));
    }

    let _exit = unsafe { cpu_mgr.run(&shared) };

    // Cancel all pending ACLINT timer threads immediately
    // so they do not write through the neg_align pointer
    // after cpu_mgr is dropped at function return.
    // Any sleeping timer thread that wakes up after this
    // point will see a bumped cancel generation and exit
    // without touching the CPU's neg_align field.
    machine.cancel_timers();

    // Invalidate the CPU pointer in MonitorState so
    // a late quit does not dereference freed memory.
    if let Some(ref ms) = monitor_state {
        ms.set_neg_align_ptr(0);
    }

    // Check SiFive Test first.
    let result = shutdown_reason.lock().unwrap().take();
    if result.is_some() {
        return result;
    }
    // Check HTIF tohost exit code.
    let code = htif_exit.load(Ordering::SeqCst);
    if code != 0 {
        if code == 1 {
            return Some(ShutdownReason::Pass);
        } else {
            return Some(ShutdownReason::Fail(code as u32));
        }
    }
    None
}

fn run_loongarch_machine_cycle(
    opts: &MachineOpts,
    ram_size: u64,
) -> Option<ShutdownReason> {
    let mut machine = LoongArchVirtMachine::new();
    if let Err(e) = machine.init(opts) {
        machina_hw_core::chardev::restore_terminal();
        eprintln!("machina: init failed: {}", e);
        machina_hw_core::chardev::restore_terminal();
        process::exit(1);
    }
    if let Err(e) = machine.boot() {
        eprintln!("machina: boot failed: {}", e);
        machina_hw_core::chardev::restore_terminal();
        process::exit(1);
    }

    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.neg_align_off = i32::try_from(NEG_ALIGN_CPU_OFFSET).unwrap();
    let env = ExecEnv::new(backend);
    let shared = env.shared.clone();

    let mut cpu_mgr = CpuManager::new();
    let stop_flag = cpu_mgr.running_flag();

    // Wire the test-finisher device to execution control: a guest MMIO
    // write records the pass/fail result and stops the CPU loop.
    let finish_result: Arc<std::sync::Mutex<Option<bool>>> =
        Arc::new(std::sync::Mutex::new(None));
    {
        let slot = Arc::clone(&finish_result);
        let flag = Arc::clone(&stop_flag);
        machine.install_finish_handler(Box::new(move |pass| {
            *slot.lock().unwrap() = Some(pass);
            flag.store(false, Ordering::SeqCst);
        }));
    }

    let cpu_states = match machine.take_runtime_cpu_states() {
        Ok(parts) => parts,
        Err(e) => {
            eprintln!("machina: runtime CPU setup failed: {}", e);
            machina_hw_core::chardev::restore_terminal();
            process::exit(1);
        }
    };
    for (cpu_state, interrupts) in cpu_states {
        let mut cpu = unsafe {
            // The guest-visible LoongArch RAM window starts at physical 0.
            // VIRT_RAM_BASE is the high direct-map boot alias; DA/MMU
            // translation canonicalizes it back to low physical RAM here.
            LoongArchFullSystemCpu::new_with_interrupts(
                cpu_state,
                machine.ram_block().as_ptr(),
                0,
                ram_size,
                machine.address_space() as *const _ as u64,
                Arc::clone(&stop_flag),
                interrupts,
            )
        };
        cpu.set_code_pages(shared.code_pages_ptr(), shared.code_pages_len());
        cpu_mgr.add_loongarch_cpu(cpu);
    }

    let exit = unsafe { cpu_mgr.run(&shared) };
    if let Some(pass) = finish_result.lock().unwrap().take() {
        return if pass {
            Some(ShutdownReason::Pass)
        } else {
            Some(ShutdownReason::Fail(1))
        };
    }
    loongarch_shutdown_reason(exit)
}

fn loongarch_shutdown_reason(exit: ExitReason) -> Option<ShutdownReason> {
    match exit {
        ExitReason::Halted => None,
        ExitReason::Exit(code) => Some(ShutdownReason::Fail(
            u32::try_from(code).unwrap_or(u32::MAX),
        )),
        ExitReason::Ecall { priv_level } => {
            Some(ShutdownReason::Fail(0xec00 | u32::from(priv_level)))
        }
        ExitReason::BufferFull => Some(ShutdownReason::Fail(0xffff_fffe)),
    }
}

fn open_hw_root(extra_roots: &[PathBuf]) -> Result<HwRoot, String> {
    let mut root = HwRoot::embedded();
    root.add_roots_from_env().map_err(|e| e.to_string())?;
    for dir in extra_roots {
        root.add_root(dir).map_err(|e| e.to_string())?;
    }
    Ok(root)
}

enum PlatformTarget {
    Dts {
        path: PathBuf,
        auto_overlays: Vec<PathBuf>,
    },
    Dtb(PathBuf),
    Catalog {
        root: HwRoot,
        target: Box<machina_platform::ResolvedTarget>,
        auto_overlays: Vec<PathBuf>,
    },
}

fn resolve_dir_target(
    dir: &Path,
    base_root: HwRoot,
) -> Result<PlatformTarget, String> {
    if dir.join("board.yml").is_file() {
        let mut root = HwRoot::open(dir).map_err(|e| e.to_string())?;
        for d in base_root.dirs().map_err(|e| e.to_string())? {
            root.add_root(d).map_err(|e| e.to_string())?;
        }
        let target_canon =
            std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let boards = root.list_boards().map_err(|e| e.to_string())?;
        let entry = boards
            .into_iter()
            .find(|b| {
                std::fs::canonicalize(&b.dir).unwrap_or_else(|_| b.dir.clone())
                    == target_canon
            })
            .ok_or_else(|| {
                format!("no board definition found in {}", dir.display())
            })?;
        let name = entry.file.board.name.clone();
        let target = root.resolve_target(&name).map_err(|e| e.to_string())?;
        let auto_overlays = discover_project_overlays(
            dir,
            &target.board.file.board.name,
            Some(&target.soc),
            target.variant.as_deref(),
        );
        return Ok(PlatformTarget::Catalog {
            root,
            target: Box::new(target),
            auto_overlays,
        });
    }

    if let Some(stem) = dir.file_name().and_then(|n| n.to_str()) {
        let named = dir.join(format!("{stem}.dts"));
        if named.is_file() {
            let auto_overlays =
                discover_project_overlays(dir, stem, None, None);
            return Ok(PlatformTarget::Dts {
                path: named,
                auto_overlays,
            });
        }
    }

    let mut dts_files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("dts")
        })
        .collect();
    dts_files.sort();
    match dts_files.len() {
        1 => {
            let dts_path = dts_files.remove(0);
            let board_stem = dts_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("app");
            let auto_overlays =
                discover_project_overlays(dir, board_stem, None, None);
            Ok(PlatformTarget::Dts {
                path: dts_path,
                auto_overlays,
            })
        }
        0 => Err(format!(
            "directory {} contains no board.yml or .dts file",
            dir.display()
        )),
        n => Err(format!(
            "directory {} contains {n} .dts files; pass a specific .dts \
             file or use --board-root {}",
            dir.display(),
            dir.display()
        )),
    }
}

fn is_legacy_machine_name(name: &str) -> bool {
    matches!(name, "riscv64-ref" | "k230" | "loongarch64-ref")
}

fn should_use_platform_path(cli: &CliArgs) -> bool {
    if cli.dump_dts
        || !cli.board_roots.is_empty()
        || !cli.overlays.is_empty()
        || !cli.snippets.is_empty()
        || cli.platform_loaders.iter().any(|l| l.cpu_num.is_some())
    {
        return true;
    }
    let path = Path::new(&cli.machine);
    if cli.machine.ends_with(".dts")
        || cli.machine.ends_with(".dtb")
        || path.is_file()
        || path.is_dir()
    {
        return true;
    }
    !is_legacy_machine_name(&cli.machine)
}

fn build_platform_options(
    cli: &CliArgs,
    auto_overlays: &[PathBuf],
    netdev_present: bool,
) -> Result<MachineOptions, String> {
    let serials = parse_serial_specs(&cli.serials)
        .map_err(|e| format!("-serial: {e}"))?;
    let bios = if cli.bios_builtin {
        BiosMode::Builtin
    } else if let Some(ref p) = cli.bios {
        BiosMode::parse(&p.to_string_lossy())
    } else {
        BiosMode::Default
    };
    let mut overlays = auto_overlays.to_vec();
    overlays.extend(cli.overlays.iter().cloned());
    let mut drives = std::collections::BTreeSet::new();
    if cli.drive.is_some() {
        drives.insert(0);
    }
    let mut netdevs = std::collections::BTreeSet::new();
    if netdev_present {
        netdevs.insert(0);
    }
    let fixups = CliFixups {
        smp: cli.cpu_count_explicit.then_some(cli.cpu_count),
        memory_size: cli.ram_mib_explicit.then_some(cli.ram_mib * 1024 * 1024),
        drives,
        netdevs,
    };
    Ok(MachineOptions {
        snippets: cli.snippets.clone(),
        overlays,
        fixups,
        serials,
        nographic: cli.nographic,
        bios,
        kernel: cli.kernel.clone(),
        initrd: cli.initrd.clone(),
        cmdline: cli.append.clone(),
        dtb: cli.dtb.clone(),
        loaders: cli.platform_loaders.clone(),
    })
}

fn check_platform_unsupported_flags(cli: &CliArgs) -> Result<(), String> {
    if cli.start_paused {
        return Err("-S is not yet supported on devicetree platform targets"
            .to_string());
    }
    if cli.gdb.is_some() {
        return Err(
            "-gdb/-s is not yet supported on devicetree platform targets"
                .to_string(),
        );
    }
    if cli.monitor.is_some() {
        return Err(
            "-monitor is not yet supported on devicetree platform targets"
                .to_string(),
        );
    }
    #[cfg(unix)]
    if cli.difftest {
        return Err(
            "--difftest is not yet supported on devicetree platform targets"
                .to_string(),
        );
    }
    Ok(())
}

fn run_platform_cli(
    cli: &CliArgs,
    netdev: Option<machina_core::machine::NetdevOpts>,
) -> i32 {
    if !cli.dump_dts {
        if let Err(e) = check_platform_unsupported_flags(cli) {
            eprintln!("machina: {e}");
            return 1;
        }
    }
    let root = match open_hw_root(&cli.board_roots) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("machina: {e}");
            return 1;
        }
    };

    let path = Path::new(&cli.machine);
    let target = if path.is_dir() {
        match resolve_dir_target(path, root) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("machina: {e}");
                return 1;
            }
        }
    } else if cli.machine.ends_with(".dts") {
        PlatformTarget::Dts {
            path: path.to_path_buf(),
            auto_overlays: Vec::new(),
        }
    } else if cli.machine.ends_with(".dtb") {
        PlatformTarget::Dtb(path.to_path_buf())
    } else {
        match root.resolve_target(&cli.machine) {
            Ok(resolved) => {
                let auto_overlays = discover_project_overlays(
                    &resolved.board.dir,
                    &resolved.board.file.board.name,
                    Some(&resolved.soc),
                    resolved.variant.as_deref(),
                );
                PlatformTarget::Catalog {
                    root,
                    target: Box::new(resolved),
                    auto_overlays,
                }
            }
            Err(err) => {
                eprintln!("machina: unknown machine: {} ({err})", cli.machine);
                return 1;
            }
        }
    };

    let auto_overlays = match &target {
        PlatformTarget::Dts { auto_overlays, .. }
        | PlatformTarget::Catalog { auto_overlays, .. } => {
            auto_overlays.as_slice()
        }
        PlatformTarget::Dtb(_) => &[],
    };
    let options =
        match build_platform_options(cli, auto_overlays, netdev.is_some()) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("machina: {e}");
                return 1;
            }
        };

    if cli.dump_dts {
        let rendered = match &target {
            PlatformTarget::Dts { path, .. } => {
                let inc_root = open_hw_root(&cli.board_roots).ok();
                dump_dts_from_dts(path, inc_root.as_ref(), &options)
            }
            PlatformTarget::Dtb(path) => dump_dts_from_dtb(path, &options),
            PlatformTarget::Catalog { root, target, .. } => {
                dump_dts(root, target, &options)
            }
        };
        return match rendered {
            Ok(text) => {
                print!("{text}");
                0
            }
            Err(e) => {
                eprintln!("machina: {e}");
                1
            }
        };
    }

    let mut backends = RuntimeBackends::new();
    if let Some(ref drive_path) = cli.drive {
        match FileBackend::open(drive_path, false) {
            Ok(fb) => backends.drives.push(Arc::new(fb)),
            Err(e) => {
                eprintln!(
                    "machina: cannot open drive {}: {e}",
                    drive_path.display()
                );
                return 1;
            }
        }
    }
    if let Some(nd) = netdev {
        backends.netdevs.push(nd);
    }

    let inc_root = open_hw_root(&cli.board_roots).ok();
    let mut machine = match &target {
        PlatformTarget::Dts { path, .. } => {
            build_machine_from_dts(path, inc_root.as_ref(), &options, &backends)
        }
        PlatformTarget::Dtb(path) => {
            build_machine_from_dtb(path, &options, &backends)
        }
        PlatformTarget::Catalog { root, target, .. } => {
            build_machine(root, target, &options, &backends)
        }
    };
    let machine = match &mut machine {
        Ok(m) => m,
        Err(e) => {
            eprintln!("machina: {e}");
            return 1;
        }
    };

    loop {
        match machine.run() {
            Ok(res) => match res.power {
                Some(PowerRequest::Reset) => {
                    if let Err(e) = machine.reset_and_reload(&options) {
                        eprintln!("machina: reset failed: {e}");
                        return 1;
                    }
                    continue;
                }
                Some(PowerRequest::Shutdown) => return 0,
                Some(PowerRequest::Fail(code)) => {
                    return i32::try_from(code.clamp(1, 255)).unwrap_or(1);
                }
                None => match res.exit {
                    ExitReason::Halted => return 0,
                    ExitReason::Exit(code) => {
                        return i32::try_from(code).unwrap_or(1);
                    }
                    _ => return 1,
                },
            },
            Err(e) => {
                eprintln!("machina: {e}");
                return 1;
            }
        }
    }
}

fn main() {
    install_crash_handler();
    let cli = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("machina: {}", e);
            usage();
            machina_hw_core::chardev::restore_terminal();
            process::exit(1);
        }
    };

    if cli.list_compatibles {
        for entry in list_compatibles() {
            println!("{:<36} {}", entry.compatible, entry.description);
        }
        machina_hw_core::chardev::restore_terminal();
        process::exit(0);
    }

    if cli.machine == "?" {
        match open_hw_root(&cli.board_roots)
            .and_then(|r| r.list_boards().map_err(|e| e.to_string()))
        {
            Ok(boards) => {
                eprintln!("Available machines:");
                for b in boards {
                    let desc = if b.file.board.full_name.is_empty() {
                        b.dir.display().to_string()
                    } else {
                        b.file.board.full_name.clone()
                    };
                    eprintln!("  {:<16} {desc}", b.file.board.name);
                }
                machina_hw_core::chardev::restore_terminal();
                process::exit(0);
            }
            Err(e) => {
                eprintln!("machina: {e}");
                machina_hw_core::chardev::restore_terminal();
                process::exit(1);
            }
        }
    }

    // Parse netdev options early if provided so both legacy and platform
    // paths share the same validation.
    #[cfg(target_os = "linux")]
    if cli.device_net_raw.is_some() && cli.netdev_raw.is_none() {
        eprintln!(
            "machina: -device virtio-net-device \
             requires a matching -netdev"
        );
        machina_hw_core::chardev::restore_terminal();
        process::exit(1);
    }

    #[cfg(target_os = "linux")]
    let netdev = if let Some(ref raw) = cli.netdev_raw {
        match NetdevOpts::parse(raw, cli.device_net_raw.as_deref()) {
            Ok(nd) => Some(nd),
            Err(e) => {
                eprintln!("machina: {}", e);
                machina_hw_core::chardev::restore_terminal();
                process::exit(1);
            }
        }
    } else {
        None
    };
    #[cfg(not(target_os = "linux"))]
    let netdev: Option<machina_core::machine::NetdevOpts> = None;

    if should_use_platform_path(&cli) {
        if let Some(ref trace_path) = cli.trace {
            if let Err(e) = machina_util::trace::init_trace(
                trace_path.to_str().unwrap_or(""),
            ) {
                eprintln!("machina: failed to init trace: {}", e);
                machina_hw_core::chardev::restore_terminal();
                process::exit(1);
            }
        }
        let code = run_platform_cli(&cli, netdev);
        machina_hw_core::chardev::restore_terminal();
        process::exit(code);
    }

    if !cli.serials.is_empty() {
        eprintln!(
            "machina: -serial is only supported on devicetree platform targets"
        );
        machina_hw_core::chardev::restore_terminal();
        process::exit(1);
    }

    // Legacy paths do not support omitted-address ELF loaders or `cpu-num=`;
    // validate every `-device loader` explicitly instead of silently dropping.
    let mut cli = cli;
    for raw in &cli.raw_loader_args {
        match LoaderSpec::parse(raw) {
            Ok(spec) => cli.loaders.push(spec),
            Err(e) => {
                eprintln!("machina: {e}");
                machina_hw_core::chardev::restore_terminal();
                process::exit(1);
            }
        }
    }

    if cli.machine == "loongarch64-ref"
        && (cli.start_paused || cli.gdb.is_some())
    {
        eprintln!("machina: loongarch64-ref does not support -S or -gdb");
        machina_hw_core::chardev::restore_terminal();
        process::exit(1);
    }
    if cli.machine == "loongarch64-ref" && cli.monitor.is_some() {
        eprintln!("machina: loongarch64-ref does not support -monitor");
        machina_hw_core::chardev::restore_terminal();
        process::exit(1);
    }

    // Issue #50: surface a clear error when riscv64-ref is launched
    // with no -kernel and no firmware that might supply its own
    // payload, instead of silently sitting inside the bundled SBI
    // firmware with nothing to run.
    if cli.machine == "riscv64-ref"
        && cli.kernel.is_none()
        && cli.loaders.is_empty()
    {
        let bios_external = cli
            .bios
            .as_ref()
            .is_some_and(|p| p.to_str() != Some("none"));
        if !bios_external {
            eprintln!(
                "machina: no kernel specified.\n\
                 Please use -kernel <path/to/kernel.elf> to provide a guest \
                 payload.\nWithout -kernel, machina would sit inside SBI \
                 firmware with nothing to run."
            );
            machina_hw_core::chardev::restore_terminal();
            process::exit(1);
        }
    }

    if let Some(ref trace_path) = cli.trace {
        if let Err(e) =
            machina_util::trace::init_trace(trace_path.to_str().unwrap_or(""))
        {
            eprintln!("machina: --trace: {}", e);
            std::process::exit(1);
        }
    }

    let ram_mib = if cli.machine == "k230" && !cli.ram_mib_explicit {
        K230_MEMMAP[K230MemMap::Ddr as usize].size / 1024 / 1024
    } else {
        cli.ram_mib
    };
    let ram_size = ram_mib * 1024 * 1024;
    let bios_builtin = cli.bios_builtin;
    let opts = MachineOpts {
        ram_size,
        cpu_count: cli.cpu_count,
        kernel: cli.kernel.clone(),
        dtb: cli.dtb.clone(),
        bios: cli.bios.clone(),
        bios_builtin,
        append: cli.append.clone(),
        nographic: cli.nographic,
        drive: cli.drive.clone(),
        initrd: cli.initrd.clone(),
        loaders: cli.loaders.clone(),
        netdev,
    };

    // Check -monitor stdio + -nographic conflict.
    if cli.monitor.as_deref() == Some("stdio") && cli.nographic {
        machina_hw_core::chardev::restore_terminal();
        eprintln!(
            "machina: -monitor stdio and -nographic \
             are mutually exclusive"
        );
        machina_hw_core::chardev::restore_terminal();
        process::exit(1);
    }

    // Find HTIF tohost symbol from kernel ELF.
    let htif_tohost: Option<u64> = if cli.machine == "riscv64-ref" {
        cli.kernel.as_ref().and_then(|p| {
            let data = std::fs::read(p).ok()?;
            let addr =
                machina_hw_core::loader::elf_find_symbol(&data, "tohost")?;
            let bias = if machina_hw_core::loader::elf_is_dyn(&data) {
                use machina_hw_riscv::boot::KERNEL_OFFSET;
                let bios_none = cli
                    .bios
                    .as_ref()
                    .is_some_and(|p| p.to_str() == Some("none"));
                let has_fw = !cli.bios_builtin && !bios_none;
                if has_fw {
                    machina_hw_riscv::ref_machine::RAM_BASE + KERNEL_OFFSET
                } else {
                    machina_hw_riscv::ref_machine::RAM_BASE
                }
            } else {
                0
            };
            Some(addr + bias)
        })
    } else {
        None
    };

    eprintln!("machina: {}, {} MiB RAM", cli.machine, ram_mib,);
    if let Some(addr) = htif_tohost {
        eprintln!("machina: HTIF tohost at {:#x}", addr);
    }

    #[cfg(unix)]
    if cli.difftest {
        if cli.machine != "riscv64-ref" {
            eprintln!("machina: --difftest is only supported by riscv64-ref");
            machina_hw_core::chardev::restore_terminal();
            process::exit(1);
        }
        if bios_builtin {
            eprintln!(
                "machina: --difftest is incompatible \
                 with -bios builtin"
            );
            machina_hw_core::chardev::restore_terminal();
            process::exit(1);
        }
        difftest::run_difftest(&opts, ram_mib);
        return;
    }

    // Create shared monitor state and service.
    let monitor_state = Arc::new(machina_core::monitor::MonitorState::new());
    let monitor_svc = Arc::new(std::sync::Mutex::new(
        machina_monitor::service::MonitorService::new(Arc::clone(
            &monitor_state,
        )),
    ));
    monitor_svc
        .lock()
        .expect("monitor mutex poisoned")
        .set_ram_size(ram_size);

    // Start monitor transport thread (if configured).
    if let Some(ref mon) = cli.monitor {
        let svc = Arc::clone(&monitor_svc);
        if let Some(addr) = mon.strip_prefix("tcp:") {
            let listener =
                std::net::TcpListener::bind(addr).unwrap_or_else(|e| {
                    eprintln!("machina: monitor tcp: {}", e);
                    machina_hw_core::chardev::restore_terminal();
                    process::exit(1);
                });
            let svc2 = Arc::clone(&svc);
            std::thread::spawn(move || {
                machina_monitor::mmp::run_tcp(listener, svc2);
            });
            eprintln!("machina: monitor on tcp:{}", addr);
        } else if mon == "stdio" {
            let svc2 = Arc::clone(&svc);
            std::thread::spawn(move || {
                let stdin = std::io::stdin();
                let stdout = std::io::stdout();
                let mut r = std::io::BufReader::new(stdin.lock());
                let mut w = stdout.lock();
                machina_monitor::hmp::run_interactive(&mut r, &mut w, svc2);
            });
            eprintln!("machina: monitor on stdio");
        }
    }

    // GDB stub setup.
    let gdb_state: Option<Arc<machina_system::gdb::GdbState>> =
        if cli.gdb.is_some() {
            let gs = Arc::new(machina_system::gdb::GdbState::new());
            if cli.start_paused {
                gs.set_connected(true);
            }
            Some(gs)
        } else {
            None
        };

    // GDB accept+server thread.
    if let Some(ref gdb_dev) = cli.gdb {
        if let Some(addr) = gdb_dev.strip_prefix("tcp:") {
            let gs = gdb_state.as_ref().unwrap().clone();
            let addr = addr.to_string();
            std::thread::spawn(move || {
                let listener = std::net::TcpListener::bind(&addr)
                    .unwrap_or_else(|e| {
                        eprintln!("machina: gdb bind: {}", e);
                        process::exit(1);
                    });
                eprintln!("machina: gdbstub waiting on {}", addr);
                let (stream, _) = listener.accept().unwrap();
                eprintln!("machina: gdb client connected");
                // The server runs a simplified RSP loop.
                // It communicates with the exec loop via
                // GdbState (pause/resume/breakpoints).
                // Register access is done while CPU is
                // paused via a shared snapshot.
                gs.set_connected(true);
                if let Err(e) = machina_system::gdb::serve(stream, &gs) {
                    eprintln!("machina: gdb error: {}", e);
                }
                gs.set_connected(false);
            });
            eprintln!("machina: gdb on {}", gdb_dev);
        }
    }

    // Outer loop: supports machine reset via SiFive Test.
    loop {
        eprintln!("machina: entering execution loop");
        let reason = if cli.machine == "loongarch64-ref" {
            run_loongarch_machine_cycle(&opts, ram_size)
        } else {
            let ms = if cli.monitor.is_some() || cli.nographic {
                Some(Arc::clone(&monitor_state))
            } else {
                None
            };
            let gs = gdb_state.as_ref().map(Arc::clone);
            run_machine_cycle(
                &cli.machine,
                &opts,
                ram_size,
                ms,
                Arc::clone(&monitor_svc),
                htif_tohost,
                gs,
            )
        };

        match reason {
            Some(ShutdownReason::Pass) => {
                machina_hw_core::chardev::restore_terminal();
                eprintln!("machina: shutdown (pass)");
                machina_hw_core::chardev::restore_terminal();
                process::exit(0);
            }
            Some(ShutdownReason::Reset) => {
                eprintln!("machina: reset, rebooting...");
            }
            Some(ShutdownReason::Fail(code)) => {
                machina_hw_core::chardev::restore_terminal();
                eprintln!("machina: fail (code {:#x})", code);
                machina_hw_core::chardev::restore_terminal();
                process::exit(1);
            }
            None => {
                machina_hw_core::chardev::restore_terminal();
                eprintln!("machina: execution exited");
                machina_hw_core::chardev::restore_terminal();
                process::exit(0);
            }
        }
    }
}
