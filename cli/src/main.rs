#![forbid(unsafe_code)]

// machina: QEMU-style full-system emulator entry point.

#[cfg(unix)]
mod difftest;

use std::env;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;

use machina_accel::exec::ExitReason;
#[cfg(target_os = "linux")]
use machina_core::machine::NetdevOpts;
use machina_core::stimulus::StimulusQueue;
use machina_core::vtime::VirtualTimeConfig;
use machina_hw_core::dt::PowerRequest;
use machina_hw_storage::FileBackend;
use machina_platform::{
    build_machine, build_machine_from_dtb, build_machine_from_dts,
    discover_project_overlays, dump_dts, dump_dts_from_dtb, dump_dts_from_dts,
    inspect_board, inspect_dtb, inspect_dts, list_compatibles,
    load_elf_symbols_from_options, parse_serial_specs, BiosMode, CliFixups,
    DtInspection, HwRoot, LoaderSpec as PlatformLoaderSpec, MachineOptions,
    RunHooks, RuntimeBackends, UnboundKind,
};
use machina_system::cpus::LAST_TB_PC;

const DEFAULT_TRACE_RING_CAP: usize = 4096;

fn usage() {
    eprintln!("Usage: machina [options]");
    eprintln!("Options:");
    eprintln!(
        "  -M board      Board name (<board>[/<soc>[/<variant>]]), or '?' \
         to list"
    );
    eprintln!(
        "  -B, --board-root paths  Project dir or PATH-separated dirs \
         (searched recursively)"
    );
    eprintln!("  --isolated        Ignore env, user, and system board roots");
    eprintln!(
        "  --overlay file    Apply .dts/.dtsi/.overlay/.dtbo overlay \
         (-dt-overlay)"
    );
    eprintln!("  --snippet name    Apply catalog snippet (-snippet)");
    eprintln!("  --list-boards     List available boards and root precedence");
    eprintln!("  --list-roots      List active board catalog roots");
    eprintln!(
        "  --export-board name dir  Export board into a standalone project dir"
    );
    eprintln!(
        "  -serial spec      Serial backend (stdio|null|file:..|pipe:..)"
    );
    eprintln!("  --dump-dts        Print final fixed-up DTS and exit");
    eprintln!(
        "  --inspect-dts [path]  Report bound and missing DT drivers and exit"
    );
    eprintln!("  --list-compatibles  List registered DT device drivers");
    eprintln!(
        "  --json            Emit JSON output for --inspect-dts or \
         --list-compatibles"
    );
    eprintln!("  -m size       RAM size in MiB (default: 128)");
    eprintln!("  -smp cpus     Number of virtual CPUs (default: 1)");
    eprintln!("  -cpu model    CPU model override (rv64|c908|rva22|rva23|max)");
    eprintln!("  -bios path    BIOS/firmware binary");
    eprintln!(
        "  -bios builtin Boot directly in S-mode \
         with host-side SBI"
    );
    eprintln!("  -kernel path  Kernel binary");
    eprintln!("  -dtb path     Device tree blob");
    eprintln!("  -nographic    Disable graphical output");
    eprintln!("  --display m   Display mode: none | native (winit window)");
    eprintln!("  --screenshot path  Save final display framebuffer as PPM");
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
    eprintln!(
        "  --virtual-time [spec]  Deterministic virtual time \
         (quantum=N,cpu-freq=H,freq=F,pacing=on|off)"
    );
    eprintln!(
        "  --trace-device name  Enable per device MMIO tracing (repeatable)"
    );
    eprintln!(
        "  --trace-funcs  Trace ELF function entries from kernel/loader ELFs"
    );
    eprintln!("  --trace-log path  Shared cross thread trace log output file");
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
    cpu_model: Option<String>,
    bios: Option<PathBuf>,
    bios_builtin: bool,
    kernel: Option<PathBuf>,
    dtb: Option<PathBuf>,
    append: Option<String>,
    nographic: bool,
    display_native: bool,
    screenshot: Option<PathBuf>,
    #[cfg(unix)]
    difftest: bool,
    drives: Vec<PathBuf>,
    monitor: Option<String>,
    gdb: Option<String>,
    start_paused: bool,
    initrd: Option<PathBuf>,
    platform_loaders: Vec<PlatformLoaderSpec>,
    board_roots: Vec<PathBuf>,
    isolated: bool,
    overlays: Vec<PathBuf>,
    snippets: Vec<String>,
    serials: Vec<String>,
    dump_dts: bool,
    inspect_dts: bool,
    json_output: bool,
    list_boards: bool,
    list_roots: bool,
    catalog_version: bool,
    export_board: Option<(String, PathBuf)>,
    list_compatibles: bool,
    #[cfg(target_os = "linux")]
    netdev_raw: Option<String>,
    #[cfg(target_os = "linux")]
    device_net_raw: Option<String>,
    trace: Option<PathBuf>,
    virtual_time: Option<VirtualTimeConfig>,
    trace_devices: Vec<String>,
    trace_funcs: bool,
    trace_log: Option<PathBuf>,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            machine: "riscv64-ref".to_string(),
            ram_mib: 128,
            ram_mib_explicit: false,
            cpu_count: 1,
            cpu_count_explicit: false,
            cpu_model: None,
            bios: None,
            bios_builtin: false,
            kernel: None,
            dtb: None,
            append: None,
            nographic: false,
            display_native: false,
            screenshot: None,
            #[cfg(unix)]
            difftest: false,
            drives: Vec::new(),
            monitor: None,
            gdb: None,
            start_paused: false,
            initrd: None,
            platform_loaders: Vec::new(),
            board_roots: Vec::new(),
            isolated: false,
            overlays: Vec::new(),
            snippets: Vec::new(),
            serials: Vec::new(),
            dump_dts: false,
            inspect_dts: false,
            json_output: false,
            list_boards: false,
            list_roots: false,
            catalog_version: false,
            export_board: None,
            list_compatibles: false,
            #[cfg(target_os = "linux")]
            netdev_raw: None,
            #[cfg(target_os = "linux")]
            device_net_raw: None,
            trace: None,
            virtual_time: None,
            trace_devices: Vec::new(),
            trace_funcs: false,
            trace_log: None,
        }
    }
}

fn parse_virtual_time_spec(spec: &str) -> Result<VirtualTimeConfig, String> {
    let mut cfg = VirtualTimeConfig::default();
    if spec.is_empty() || spec == "default" || spec == "auto" {
        return Ok(cfg);
    }
    for part in spec.split(',') {
        if part.is_empty() {
            continue;
        }
        let Some((key, raw)) = part.split_once('=') else {
            return Err(format!(
                "--virtual-time: invalid option '{part}' \
                 (expected quantum=N, cpu-freq=H, freq=F, or pacing=on|off)"
            ));
        };
        if key == "pacing" {
            cfg.real_time_pacing = match raw {
                "on" | "true" | "1" => true,
                "off" | "false" | "0" => false,
                _ => {
                    return Err(format!(
                        "--virtual-time: invalid pacing value '{raw}' \
                         (expected on or off)"
                    ));
                }
            };
            continue;
        }
        let val = raw.parse::<u64>().map_err(|_| {
            format!("--virtual-time: invalid integer for {key}: '{raw}'")
        })?;
        if val == 0 {
            return Err(format!(
                "--virtual-time: {key} must be greater than 0"
            ));
        }
        match key {
            "quantum" => cfg.quantum_insns = val,
            "cpu-freq" | "cpu_freq" => cfg.cpu_freq_hz = val,
            "freq" => cfg.freq_hz = val,
            _ => {
                return Err(format!(
                    "--virtual-time: unknown key '{key}' \
                     (expected quantum, cpu-freq, freq, or pacing)"
                ));
            }
        }
    }
    Ok(cfg)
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
            "-cpu" => {
                i += 1;
                let s = args.get(i).ok_or("-cpu requires argument")?;
                cli.cpu_model = Some(s.clone());
            }
            "-B" | "--board-root" => {
                i += 1;
                let s = args.get(i).ok_or("--board-root requires argument")?;
                let mut added = 0usize;
                for dir in env::split_paths(s) {
                    if !dir.as_os_str().is_empty() {
                        cli.board_roots.push(dir);
                        added += 1;
                    }
                }
                if added == 0 {
                    return Err(
                        "--board-root requires at least one path".to_string()
                    );
                }
            }
            "--isolated" => {
                cli.isolated = true;
            }
            "-dt-overlay" | "--overlay" => {
                i += 1;
                let s = args.get(i).ok_or("--overlay requires argument")?;
                cli.overlays.push(PathBuf::from(s));
            }
            "-snippet" | "--snippet" => {
                i += 1;
                let s = args.get(i).ok_or("--snippet requires argument")?;
                cli.snippets.push(s.clone());
            }
            "--list-boards" => {
                cli.list_boards = true;
            }
            "--list-roots" => {
                cli.list_roots = true;
            }
            "--catalog-version" => {
                cli.catalog_version = true;
            }
            "--export-board" => {
                i += 1;
                let name = args
                    .get(i)
                    .ok_or("--export-board requires <name> <dir>")?
                    .clone();
                i += 1;
                let dir = args
                    .get(i)
                    .ok_or("--export-board requires <name> <dir>")?;
                cli.export_board = Some((name, PathBuf::from(dir)));
            }
            "-serial" => {
                i += 1;
                let s = args.get(i).ok_or("-serial requires argument")?;
                cli.serials.push(s.clone());
            }
            "--dump-dts" => {
                cli.dump_dts = true;
            }
            "--inspect-dts" => {
                cli.inspect_dts = true;
                if let Some(next) = args.get(i + 1) {
                    if !next.starts_with('-') {
                        i += 1;
                        cli.machine = next.clone();
                    }
                }
            }
            "--json" => {
                cli.json_output = true;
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
            "--display" => {
                i += 1;
                let mode = args.get(i).ok_or("--display requires argument")?;
                match mode.as_str() {
                    "none" => {
                        cli.display_native = false;
                    }
                    "native" => {
                        cli.display_native = true;
                    }
                    other => {
                        return Err(format!(
                            "unknown --display mode '{other}' \
                             (expected none or native)"
                        ));
                    }
                }
            }
            "--screenshot" => {
                i += 1;
                let path =
                    args.get(i).ok_or("--screenshot requires argument")?;
                cli.screenshot = Some(PathBuf::from(path));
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
                match path {
                    Some(p) => cli.drives.push(PathBuf::from(p)),
                    None => {
                        return Err("-drive: missing file=<path>".to_string());
                    }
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
            "--virtual-time" => {
                let spec = match args.get(i + 1) {
                    Some(next) if !next.starts_with('-') => {
                        i += 1;
                        next.as_str()
                    }
                    _ => "",
                };
                cli.virtual_time = Some(parse_virtual_time_spec(spec)?);
            }
            arg if arg.starts_with("--virtual-time=") => {
                let spec = arg.strip_prefix("--virtual-time=").unwrap_or("");
                cli.virtual_time = Some(parse_virtual_time_spec(spec)?);
            }
            "--trace-device" => {
                i += 1;
                let s =
                    args.get(i).ok_or("--trace-device requires argument")?;
                if s.is_empty() {
                    return Err("--trace-device requires a device name".into());
                }
                cli.trace_devices.push(s.clone());
            }
            arg if arg.starts_with("--trace-device=") => {
                let name = arg.strip_prefix("--trace-device=").unwrap_or("");
                if name.is_empty() {
                    return Err("--trace-device requires a device name".into());
                }
                cli.trace_devices.push(name.to_string());
            }
            "--trace-funcs" => {
                cli.trace_funcs = true;
            }
            "--trace-log" => {
                i += 1;
                let s = args.get(i).ok_or("--trace-log requires argument")?;
                cli.trace_log = Some(PathBuf::from(s));
            }
            arg if arg.starts_with("--trace-log=") => {
                let p = arg.strip_prefix("--trace-log=").unwrap_or("");
                if p.is_empty() {
                    return Err("--trace-log requires a path".into());
                }
                cli.trace_log = Some(PathBuf::from(p));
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

/// Install a SIGSEGV/SIGBUS handler that prints the last TB PC
/// and host register state before exiting.
fn install_crash_handler() {
    machina_os::signal::install_crash_handler(&LAST_TB_PC);
}

fn open_hw_root(
    extra_roots: &[PathBuf],
    isolated: bool,
) -> Result<HwRoot, String> {
    HwRoot::from_standard_search(extra_roots, isolated)
        .map_err(|e| e.to_string())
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
        let project_root = HwRoot::open(dir).map_err(|e| e.to_string())?;
        let target_canon =
            std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let boards = project_root.list_boards().map_err(|e| e.to_string())?;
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
        // Put the project directory first so it overrides any built-in board
        // of the same name (e.g. a directory created by `--export-board`).
        let mut root = project_root;
        for d in base_root.dirs().map_err(|e| e.to_string())? {
            root.add_root(d).map_err(|e| e.to_string())?;
        }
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
    for idx in 0..cli.drives.len() {
        drives.insert(idx as u32);
    }
    let mut netdevs = std::collections::BTreeSet::new();
    if netdev_present {
        netdevs.insert(0);
    }
    let fixups = CliFixups {
        smp: cli.cpu_count_explicit.then_some(cli.cpu_count),
        memory_size: cli.ram_mib_explicit.then_some(cli.ram_mib * 1024 * 1024),
        cpu_model: cli.cpu_model.clone(),
        drives,
        netdevs,
    };
    let stimulus_queue =
        (cli.virtual_time.is_some() || cli.monitor.is_some() || cli.nographic)
            .then(|| Arc::new(StimulusQueue::new()));
    let mut opts = MachineOptions {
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
        virtual_time: cli.virtual_time,
        symbol_table: None,
        stimulus_queue,
        custom_serials: std::collections::BTreeMap::new(),
    };
    if cli.trace_funcs || cli.monitor.is_some() || cli.nographic {
        opts.symbol_table = load_elf_symbols_from_options(&opts);
    }
    Ok(opts)
}

fn build_stdio_monitor_cb(
    monitor_svc: Arc<
        std::sync::Mutex<machina_monitor::service::MonitorService>,
    >,
) -> machina_hw_core::chardev::ByteCb {
    let line_buf = Arc::new(std::sync::Mutex::new(String::new()));
    Arc::new(std::sync::Mutex::new(move |byte: u8| {
        use std::io::Write;
        let ch = byte as char;
        let mut buf = line_buf.lock().expect("monitor line buffer lock");
        if ch == '\r' || ch == '\n' {
            let line = buf.clone();
            buf.clear();
            if let Some(output) =
                machina_monitor::hmp::handle_line(&line, &monitor_svc)
            {
                let mut out = std::io::stderr().lock();
                let _ = write!(out, "\r{}", output);
                let _ = write!(out, "{}", machina_monitor::hmp::PROMPT);
                let _ = out.flush();
            }
        } else if byte == 0x7f || byte == 0x08 {
            buf.pop();
            eprint!("\x08 \x08");
        } else {
            buf.push(ch);
            eprint!("{}", ch);
        }
    }))
}

fn find_htif_tohost(
    cli: &CliArgs,
    options: &MachineOptions,
    machine: &machina_platform::Machine,
) -> Option<u64> {
    if !machine.has_riscv_cpus() {
        return None;
    }
    let kernel_path = cli.kernel.as_ref()?;
    let data = std::fs::read(kernel_path).ok()?;
    let addr = machina_hw_core::loader::elf_find_symbol(&data, "tohost")?;
    let bias = if machina_hw_core::loader::elf_is_dyn(&data) {
        let ram_base = machine
            .primary_ram_window()
            .map_or(0x8000_0000, |(base, _)| base);
        let has_fw =
            !matches!(options.bios, BiosMode::Builtin | BiosMode::None);
        if has_fw {
            ram_base + machina_hw_riscv::boot::KERNEL_OFFSET
        } else {
            ram_base
        }
    } else {
        0
    };
    Some(addr + bias)
}

fn run_platform_cli(
    cli: &CliArgs,
    netdev: Option<machina_core::machine::NetdevOpts>,
) -> i32 {
    if cli.monitor.as_deref() == Some("stdio")
        && (cli.nographic || cli.serials.iter().any(|s| s == "stdio"))
    {
        eprintln!(
            "machina: -monitor stdio cannot share stdin with -nographic or \
             -serial stdio"
        );
        return 1;
    }

    let root = match open_hw_root(&cli.board_roots, cli.isolated) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("machina: {e}");
            return 1;
        }
    };

    let path = Path::new(&cli.machine);
    let target = if cli.machine.ends_with(".dts") {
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
            Err(_) if path.is_dir() => match resolve_dir_target(path, root) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("machina: {e}");
                    return 1;
                }
            },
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

    if cli.inspect_dts {
        let report = match &target {
            PlatformTarget::Dts { path, .. } => {
                let inc_root =
                    open_hw_root(&cli.board_roots, cli.isolated).ok();
                inspect_dts(path, inc_root.as_ref(), &options)
            }
            PlatformTarget::Dtb(path) => inspect_dtb(path, &options),
            PlatformTarget::Catalog { root, target, .. } => {
                inspect_board(root, target, &options)
            }
        };
        return match report {
            Ok(inspection) => {
                print_dt_inspection(&inspection, cli.json_output);
                0
            }
            Err(e) => {
                eprintln!("machina: {e}");
                1
            }
        };
    }

    if cli.dump_dts {
        let rendered = match &target {
            PlatformTarget::Dts { path, .. } => {
                let inc_root =
                    open_hw_root(&cli.board_roots, cli.isolated).ok();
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

    // Issue #50: surface a clear error when riscv64-ref is launched with no
    // -kernel and no firmware that might supply its own payload.
    if cli.machine == "riscv64-ref"
        && cli.kernel.is_none()
        && cli.platform_loaders.is_empty()
        && !matches!(options.bios, BiosMode::File(_))
    {
        eprintln!(
            "machina: no kernel specified.\n\
             Please use -kernel <path/to/kernel.elf> to provide a guest \
             payload.\nWithout -kernel, machina would sit inside SBI \
             firmware with nothing to run."
        );
        return 1;
    }

    #[cfg(unix)]
    if cli.difftest && matches!(options.bios, BiosMode::Builtin) {
        eprintln!("machina: --difftest is incompatible with -bios builtin");
        return 1;
    }

    // Reject unsupported debug/monitor flags before boot-protocol image
    // loading so `-M loongarch64-ref -S` / `-monitor` reports the feature
    // error even when `-kernel` is omitted.
    if cli.machine == "loongarch64-ref" {
        if cli.start_paused || cli.gdb.is_some() {
            eprintln!("machina: loongarch64-ref does not support -S or -gdb");
            return 1;
        }
        if cli.monitor.is_some() {
            eprintln!("machina: loongarch64-ref does not support -monitor");
            return 1;
        }
    }

    let monitor_state = Arc::new(machina_core::monitor::MonitorState::new());
    let monitor_svc = Arc::new(std::sync::Mutex::new(
        machina_monitor::service::MonitorService::new(Arc::clone(
            &monitor_state,
        )),
    ));

    let quit_stop_slot: Arc<
        std::sync::Mutex<Option<Arc<machina_system::StopSignal>>>,
    > = Arc::new(std::sync::Mutex::new(None));
    let mut backends = RuntimeBackends::new();
    if cli.monitor.is_some() || cli.nographic {
        let ms_quit = Arc::clone(&monitor_state);
        let stop_slot = Arc::clone(&quit_stop_slot);
        backends.stdio_quit_cb = Some(Arc::new(move || {
            ms_quit.request_quit();
            if let Some(ref sig) = *stop_slot.lock().expect("quit stop lock") {
                sig.stop();
            }
        }));
        backends.stdio_monitor_cb =
            Some(build_stdio_monitor_cb(Arc::clone(&monitor_svc)));
    }
    for drive_path in &cli.drives {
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
    let has_netdev_arg = netdev.is_some();
    if let Some(nd) = netdev {
        backends.netdevs.push(nd);
    }

    let inc_root = open_hw_root(&cli.board_roots, cli.isolated).ok();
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
    *quit_stop_slot.lock().expect("quit stop lock") =
        Some(Arc::clone(machine.stop_signal()));

    if has_netdev_arg && !machine.has_enabled_property("machina,netdev") {
        eprintln!(
            "machina: {} has no enabled network device for -netdev",
            machine.board()
        );
        return 1;
    }

    if !machine.has_riscv_cpus() {
        if cli.start_paused || cli.gdb.is_some() {
            eprintln!(
                "machina: {} does not support -S or -gdb",
                machine.board()
            );
            return 1;
        }
        if cli.monitor.is_some() {
            eprintln!("machina: {} does not support -monitor", machine.board());
            return 1;
        }
    }

    let ram_size = machine.total_ram_size();
    let ram_mib = ram_size / (1024 * 1024);
    {
        let mut svc = monitor_svc.lock().expect("monitor mutex poisoned");
        svc.set_ram_size(ram_size);
        svc.set_fault_injector(machine.fault_injector());
        if let Some(sq) = machine.stimulus_queue() {
            svc.set_stimulus_queue(sq);
        }
        if let Some(vc) = machine.virtual_clock() {
            svc.set_virtual_clock(vc);
        }
        svc.set_uart_injector(machine.uart_injector());
        svc.set_gpio_injector(machine.gpio_injector());
    }

    let htif_tohost = find_htif_tohost(cli, &options, machine);
    eprintln!("machina: {}, {} MiB RAM", machine.board(), ram_mib);
    if let Some(addr) = htif_tohost {
        eprintln!("machina: HTIF tohost at {:#x}", addr);
    }

    #[cfg(unix)]
    if cli.difftest {
        if !machine.has_riscv_cpus()
            || machine.boot_protocol_id().ok()
                != Some(machina_platform::BootProtocolId::RiscvFwDynamic)
        {
            eprintln!(
                "machina: --difftest is only supported on RISC-V \
                 riscv-fw-dynamic machines"
            );
            return 1;
        }
        difftest::run_difftest(machine, &options, inc_root.as_ref(), ram_mib);
        return 0;
    }

    if let Some(ref mon) = cli.monitor {
        let svc = Arc::clone(&monitor_svc);
        if let Some(addr) = mon.strip_prefix("tcp:") {
            let listener = match std::net::TcpListener::bind(addr) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("machina: monitor tcp: {}", e);
                    return 1;
                }
            };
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

    if let Some(ref gdb_dev) = cli.gdb {
        if let Some(addr) = gdb_dev.strip_prefix("tcp:") {
            let gs = gdb_state.as_ref().expect("gdb_state present").clone();
            let addr = addr.to_string();
            std::thread::spawn(move || {
                let listener = std::net::TcpListener::bind(&addr)
                    .unwrap_or_else(|e| {
                        eprintln!("machina: gdb bind: {}", e);
                        process::exit(1);
                    });
                eprintln!(
                    "machina: gdbstub waiting on {} \
                     (hint: source scripts/gdb/machina-gdb.py)",
                    addr
                );
                let (stream, _) = listener.accept().expect("gdb accept");
                eprintln!("machina: gdb client connected");
                gs.set_connected(true);
                if let Err(e) = machina_system::gdb::serve(stream, &gs) {
                    eprintln!("machina: gdb error: {}", e);
                }
                gs.set_connected(false);
            });
            eprintln!("machina: gdb on {}", gdb_dev);
        }
    }

    if cli.start_paused && cli.gdb.is_none() {
        monitor_state.request_start_paused();
    }

    let hooks = RunHooks {
        htif_tohost,
        monitor_state: (machine.has_riscv_cpus()
            && (cli.monitor.is_some() || cli.nographic || cli.start_paused))
            .then_some(Arc::clone(&monitor_state)),
        gdb_state,
    };

    let screenshot_sink = cli.screenshot.as_ref().map(|_| {
        let sink = machina_ui::HeadlessDisplaySink::new();
        attach_display_sink(
            machine,
            Arc::clone(&sink) as Arc<dyn machina_hw_core::display::DisplaySink>,
        );
        sink
    });

    let code = if cli.display_native && !cli.nographic {
        run_machine_with_native_display(machine, &options, &hooks)
    } else {
        run_machine_headless_loop(machine, &options, &hooks)
    };

    if let (Some(path), Some(sink)) = (&cli.screenshot, &screenshot_sink) {
        let ppm = sink.export_ppm();
        if let Err(e) = std::fs::write(path, &ppm) {
            eprintln!("machina: --screenshot {}: {e}", path.display());
        } else {
            let surf = sink.latest_surface();
            eprintln!(
                "machina: saved screenshot {} ({}x{}, {} updates)",
                path.display(),
                surf.width(),
                surf.height(),
                sink.update_count()
            );
        }
    }

    code
}

fn attach_display_sink(
    machine: &machina_platform::Machine,
    sink: Arc<dyn machina_hw_core::display::DisplaySink>,
) -> bool {
    use machina_hw_display::dt::{BochsVgaDt, VirtioGpuPciDt};

    let mut attached = false;
    for inst in machine.instances() {
        let any: &dyn std::any::Any = &*inst.device;
        if let Some(vga) = any.downcast_ref::<BochsVgaDt>() {
            vga.device().add_sink(Arc::clone(&sink));
            attached = true;
        }
        if let Some(gpu) = any.downcast_ref::<VirtioGpuPciDt>() {
            gpu.display().add_sink(Arc::clone(&sink));
            attached = true;
        }
    }
    attached
}

#[cfg(feature = "native-window")]
fn run_machine_with_native_display(
    machine: &mut machina_platform::Machine,
    options: &MachineOptions,
    hooks: &RunHooks,
) -> i32 {
    use machina_hw_core::display::DisplaySink;
    use machina_hw_display::dt::{BochsVgaDt, VirtioGpuPciDt};
    use machina_hw_virtio::dt::VirtioPciInputDt;
    use machina_ui::{run_native_window, NativeWindowSink};

    let sink = NativeWindowSink::new(1024, 768);
    let mut attached = false;
    let mut input_dev = None;
    for inst in machine.instances() {
        let any: &dyn std::any::Any = &*inst.device;
        if let Some(vga) = any.downcast_ref::<BochsVgaDt>() {
            vga.device()
                .add_sink(Arc::clone(&sink) as Arc<dyn DisplaySink>);
            attached = true;
        }
        if let Some(gpu) = any.downcast_ref::<VirtioGpuPciDt>() {
            gpu.display()
                .add_sink(Arc::clone(&sink) as Arc<dyn DisplaySink>);
            attached = true;
        }
        if input_dev.is_none() {
            if let Some(inp) = any.downcast_ref::<VirtioPciInputDt>() {
                input_dev = Some(Arc::clone(inp.input()));
            }
        }
    }
    if !attached {
        eprintln!(
            "machina: --display native requested, but board has no display \
             device; running headless"
        );
        return run_machine_headless_loop(machine, options, hooks);
    }
    let title = format!("Machina — {}", machine.board());
    let stop_sig = Arc::clone(machine.stop_signal());
    let exit_code = Arc::new(std::sync::atomic::AtomicI32::new(0));
    let exit_code_bg = Arc::clone(&exit_code);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let code = run_machine_headless_loop(machine, options, hooks);
            exit_code_bg.store(code, std::sync::atomic::Ordering::Release);
        });
        let _ = run_native_window(&title, sink, input_dev);
        stop_sig.stop();
    });
    exit_code.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(not(feature = "native-window"))]
fn run_machine_with_native_display(
    _machine: &mut machina_platform::Machine,
    _options: &MachineOptions,
    _hooks: &RunHooks,
) -> i32 {
    eprintln!(
        "machina: --display native requires rebuilding with \
         `cargo build -p machina-emu --features native-window`"
    );
    1
}

fn run_machine_headless_loop(
    machine: &mut machina_platform::Machine,
    options: &MachineOptions,
    hooks: &RunHooks,
) -> i32 {
    loop {
        match machine.run_with_hooks(hooks) {
            Ok(res) => match res.power {
                Some(PowerRequest::Reset) => {
                    eprintln!("machina: reset, rebooting...");
                    if let Err(e) = machine.reset_and_reload(options) {
                        eprintln!("machina: reset failed: {e}");
                        return 1;
                    }
                    continue;
                }
                Some(PowerRequest::Shutdown) => {
                    eprintln!("machina: shutdown (pass)");
                    return 0;
                }
                Some(PowerRequest::Fail(code)) => {
                    eprintln!("machina: fail (code {:#x})", code);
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

fn print_dt_inspection(inspection: &DtInspection, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(inspection)
                .expect("serialize devicetree inspection")
        );
        return;
    }

    println!("Bound devices ({}):", inspection.bound.len());
    for node in &inspection.bound {
        let compat = node.compatible.join(", ");
        if node.reg.is_empty() {
            println!(
                "  {:<36} [{}] {}",
                node.path, compat, node.driver_description
            );
        } else {
            let regs: Vec<String> = node
                .reg
                .iter()
                .map(|r| format!("0x{:x}+0x{:x}", r.addr, r.size))
                .collect();
            println!(
                "  {:<36} [{}] {} ({})",
                node.path,
                compat,
                node.driver_description,
                regs.join(", ")
            );
        }
    }

    let missing: Vec<_> = inspection.missing_devices().collect();
    println!("\nMissing devices ({}):", missing.len());
    if missing.is_empty() {
        println!("  (none)");
    } else {
        for node in missing {
            let compat = node.compatible.join(", ");
            let regs: Vec<String> = node
                .reg
                .iter()
                .map(|r| format!("0x{:x}+0x{:x}", r.addr, r.size))
                .collect();
            let reg_str = if regs.is_empty() {
                String::from("no reg")
            } else {
                regs.join(", ")
            };
            println!("  {:<36} [{}] ({})", node.path, compat, reg_str);
        }
    }

    let other_unbound: Vec<_> = inspection
        .unbound
        .iter()
        .filter(|n| n.kind != UnboundKind::MissingDevice)
        .collect();
    if !other_unbound.is_empty() {
        println!("\nTransparent / root nodes ({}):", other_unbound.len());
        for node in other_unbound {
            let kind = match node.kind {
                UnboundKind::Root => "root",
                UnboundKind::TransparentBus => "bus",
                UnboundKind::MissingDevice => "missing",
            };
            println!(
                "  {:<36} [{}] ({kind})",
                node.path,
                node.compatible.join(", ")
            );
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
        let entries = list_compatibles();
        if cli.json_output {
            println!(
                "{}",
                serde_json::to_string_pretty(&entries)
                    .expect("serialize compatible entries")
            );
        } else {
            for entry in entries {
                println!("{:<36} {}", entry.compatible, entry.description);
            }
        }
        machina_hw_core::chardev::restore_terminal();
        process::exit(0);
    }

    if cli.catalog_version {
        println!("{}", machina_platform::catalog_version_stamp());
        machina_hw_core::chardev::restore_terminal();
        process::exit(0);
    }

    if cli.list_roots {
        match open_hw_root(&cli.board_roots, cli.isolated)
            .and_then(|r| r.list_roots().map_err(|e| e.to_string()))
        {
            Ok(roots) => {
                for (origin, dir) in roots {
                    println!("{:<10} {}", origin.label(), dir.display());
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

    if let Some((ref name, ref dest)) = cli.export_board {
        match open_hw_root(&cli.board_roots, cli.isolated)
            .and_then(|r| r.export_board(name, dest).map_err(|e| e.to_string()))
        {
            Ok(()) => {
                println!("exported {name} to {}", dest.display());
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

    if cli.list_boards || cli.machine == "?" {
        match open_hw_root(&cli.board_roots, cli.isolated)
            .and_then(|r| r.list_boards_resolved().map_err(|e| e.to_string()))
        {
            Ok(boards) => {
                eprintln!("Available machines:");
                for (b, origin, overridden) in boards {
                    let desc = if b.file.board.full_name.is_empty() {
                        b.dir.display().to_string()
                    } else {
                        b.file.board.full_name.clone()
                    };
                    let tag = if overridden {
                        format!("[{}, overridden]", origin.label())
                    } else {
                        format!("[{}]", origin.label())
                    };
                    eprintln!("  {:<16} {:<16} {desc}", b.file.board.name, tag);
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

    if let Some(ref trace_path) = cli.trace {
        if let Err(e) =
            machina_util::trace::init_trace(trace_path.to_str().unwrap_or(""))
        {
            eprintln!("machina: --trace: {}", e);
            machina_hw_core::chardev::restore_terminal();
            process::exit(1);
        }
    }

    if let Some(ref log_path) = cli.trace_log {
        if let Err(e) = machina_util::trace::init_shared_trace(log_path) {
            eprintln!("machina: --trace-log: {e}");
            machina_hw_core::chardev::restore_terminal();
            process::exit(1);
        }
        if !machina_util::trace::ring_buffer_enabled() {
            machina_util::trace::enable_ring_buffer(DEFAULT_TRACE_RING_CAP);
        }
    }

    if !cli.trace_devices.is_empty() {
        if !machina_util::trace::ring_buffer_enabled() {
            machina_util::trace::enable_ring_buffer(DEFAULT_TRACE_RING_CAP);
        }
        for dev in &cli.trace_devices {
            machina_util::trace::enable_device_trace(dev);
        }
    }

    if cli.trace_funcs {
        if !machina_util::trace::ring_buffer_enabled() {
            machina_util::trace::enable_ring_buffer(DEFAULT_TRACE_RING_CAP);
        }
        machina_util::trace::set_func_trace(true);
    }

    let code = run_platform_cli(&cli, netdev);
    machina_hw_core::chardev::restore_terminal();
    process::exit(code);
}
