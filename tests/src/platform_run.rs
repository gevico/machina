//! End-to-end tests for dynamically assembling and running machines directly
//! from standalone `.dts`/`.dtb` files, bound `--board-root` project folders,
//! and heterogeneous RISC-V + LoongArch devicetrees.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use machina_core::address::GPA;
use machina_dt::DtsInput;
use machina_hw_core::dt::PowerRequest;
use machina_platform::{
    build_machine_from_dtb, build_machine_from_dts, dump_dts_from_dtb,
    dump_dts_from_dts, BiosMode, HwRoot, LoaderError, LoaderSpec, Machine,
    MachineOptions, MachineRunResult, PlatformError, RuntimeBackends,
    SerialSpec,
};

use crate::target_bin::{ensure_machina_built, machina_bin};

/// Runs `machine.run()` with a hard watchdog timeout so buggy guest loops
/// fail cleanly instead of hanging CI.
fn run_with_timeout(
    machine: &mut Machine,
    timeout: Duration,
) -> MachineRunResult {
    let stop = Arc::clone(machine.stop_signal());
    let done = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let timed_out_bg = Arc::clone(&timed_out);
    let watcher = std::thread::spawn(move || {
        let start = Instant::now();
        while !done_bg.load(Ordering::Acquire) {
            if start.elapsed() >= timeout {
                timed_out_bg.store(true, Ordering::Release);
                stop.stop();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let res = machine.run().expect("run machine");
    done.store(true, Ordering::Release);
    watcher.join().expect("watchdog join");
    assert!(
        !timed_out.load(Ordering::Acquire),
        "machine execution exceeded timeout of {timeout:?}"
    );
    res
}

/// Runs the `machina` CLI binary with a hard timeout, killing the child if
/// it fails to exit in time.
fn run_cli_with_timeout(args: &[&str], timeout: Duration) -> Output {
    let mut child = Command::new(machina_bin())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn machina");
    let start = Instant::now();
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return child.wait_with_output().expect("collect output");
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            panic!("machina {args:?} timed out after {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Minimal valid ELF64 executable with a single PT_LOAD segment at `vaddr`.
fn make_elf64(e_machine: u16, vaddr: u64, payload: &[u8]) -> Vec<u8> {
    let header_len: usize = 64 + 56;
    let mut buf = vec![0u8; header_len + payload.len()];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    buf[18..20].copy_from_slice(&e_machine.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[24..32].copy_from_slice(&vaddr.to_le_bytes()); // e_entry
    buf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    buf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    buf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    buf[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

    // Single PT_LOAD program header at offset 64.
    let ph = &mut buf[64..120];
    ph[0..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    ph[4..8].copy_from_slice(&7u32.to_le_bytes()); // PF_R|W|X
    ph[8..16].copy_from_slice(&(header_len as u64).to_le_bytes()); // p_offset
    ph[16..24].copy_from_slice(&vaddr.to_le_bytes()); // p_vaddr
    ph[24..32].copy_from_slice(&vaddr.to_le_bytes()); // p_paddr
    ph[32..40].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    ph[40..48].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    ph[48..56].copy_from_slice(&4096u64.to_le_bytes());

    buf[header_len..].copy_from_slice(payload);
    buf
}

fn rv_lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn rv_addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn rv_sb(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xfff;
    ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | ((imm & 0x1f) << 7) | 0x23
}

fn rv_sw(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xfff;
    ((imm >> 5) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (2 << 12)
        | ((imm & 0x1f) << 7)
        | 0x23
}

fn rv_lw(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20)
        | (rs1 << 15)
        | (2 << 12)
        | (rd << 7)
        | 0x03
}

fn rv_bne(rs1: u32, rs2: u32, imm13: i32) -> u32 {
    let imm = imm13 as u32;
    let b12 = (imm >> 12) & 1;
    let b11 = (imm >> 11) & 1;
    let b10_5 = (imm >> 5) & 0x3f;
    let b4_1 = (imm >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (1 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn rv_jal(rd: u32, imm21: i32) -> u32 {
    let imm = imm21 as u32;
    let b20 = (imm >> 20) & 1;
    let b10_1 = (imm >> 1) & 0x3ff;
    let b11 = (imm >> 11) & 1;
    let b19_12 = (imm >> 12) & 0xff;
    (b20 << 31)
        | (b10_1 << 21)
        | (b11 << 20)
        | (b19_12 << 12)
        | (rd << 7)
        | 0x6f
}

fn insns_to_bytes(insns: &[u32]) -> Vec<u8> {
    insns.iter().flat_map(|i| i.to_le_bytes()).collect()
}

/// RISC-V machine code writing `msg` to `uart_addr` (page-aligned) and
/// `0x5555` (PASS) to `finisher_addr` (page-aligned).
fn rv_uart_and_pass(uart_addr: u32, finisher_addr: u32, msg: &[u8]) -> Vec<u8> {
    let mut insns = Vec::new();
    insns.push(rv_lui(1, uart_addr >> 12));
    for &b in msg {
        insns.push(rv_addi(2, 0, i32::from(b)));
        insns.push(rv_sb(2, 1, 0));
    }
    insns.push(rv_lui(3, finisher_addr >> 12));
    // 0x5555 = (0x5 << 12) + 0x555
    insns.push(rv_lui(4, 0x5));
    insns.push(rv_addi(4, 4, 0x555));
    insns.push(rv_sw(4, 3, 0));
    insns.push(rv_jal(0, 0));
    insns_to_bytes(&insns)
}

fn la_lu12i_w(rd: u32, si20: i32) -> u32 {
    (0b0001010u32 << 25) | (((si20 as u32) & 0xf_ffff) << 5) | rd
}

fn la_ori(rd: u32, rj: u32, ui12: u32) -> u32 {
    (0b0000001110u32 << 22) | ((ui12 & 0xfff) << 10) | (rj << 5) | rd
}

fn la_st_b(rd: u32, rj: u32, si12: i32) -> u32 {
    (0b0010100100u32 << 22) | (((si12 as u32) & 0xfff) << 10) | (rj << 5) | rd
}

fn la_st_w(rd: u32, rj: u32, si12: i32) -> u32 {
    (0b0010100110u32 << 22) | (((si12 as u32) & 0xfff) << 10) | (rj << 5) | rd
}

fn la_b(imm26: i32) -> u32 {
    let u = imm26 as u32;
    (0b010100u32 << 26) | ((u & 0xffff) << 10) | ((u >> 16) & 0x3ff)
}

/// LoongArch64 machine code loading a 32-bit unsigned constant into `rd`.
fn la_load_u32(insns: &mut Vec<u32>, rd: u32, val: u32) {
    let hi = ((val >> 12) & 0xf_ffff) as i32;
    let lo = val & 0xfff;
    insns.push(la_lu12i_w(rd, hi));
    if lo != 0 {
        insns.push(la_ori(rd, rd, lo));
    }
}

const CUSTOM_RV_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,custom-rv64";

    aliases {
        serial0 = &uart0;
    };

    chosen {
        stdout-path = "serial0";
        machina,boot-protocol = "elf";
    };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;

        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "riscv";
            reg = <0>;
            riscv,isa = "rv64imafdc";
            mmu-type = "riscv,sv39";
            cpu0_intc: interrupt-controller {
                #interrupt-cells = <1>;
                interrupt-controller;
                compatible = "riscv,cpu-intc";
            };
        };
    };

    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x01000000>;
        machina,resizable;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        uart0: serial@20000000 {
            compatible = "ns16550a";
            reg = <0x0 0x20000000 0x0 0x100>;
        };

        test0: test@20010000 {
            compatible = "sifive,test0";
            reg = <0x0 0x20010000 0x0 0x1000>;
        };
    };
};
"#;

const CUSTOM_LA_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,custom-la64";

    aliases {
        serial0 = &uart0;
    };

    chosen {
        stdout-path = "serial0";
        machina,boot-protocol = "elf";
    };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;

        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "loongarch,la464";
            reg = <0>;
        };
    };

    memory@200000 {
        device_type = "memory";
        reg = <0x0 0x00200000 0x0 0x01000000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        uart0: serial@1fe001e0 {
            compatible = "ns16550a";
            reg = <0x0 0x1fe001e0 0x0 0x10>;
        };

        finisher: test@1fe00200 {
            compatible = "machina,loongarch-test-finisher";
            reg = <0x0 0x1fe00200 0x0 0x100>;
        };
    };
};
"#;

const HETERO_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,hetero-rv-la";

    aliases {
        serial0 = &uart0;
        serial1 = &uart1;
    };

    chosen {
        stdout-path = "serial0";
        machina,boot-protocol = "elf";
    };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;

        cpu-map {
            cluster0 {
                core0 {
                    cpu = <&rv_cpu0>;
                };
            };
            cluster1 {
                core0 {
                    cpu = <&la_cpu1>;
                };
            };
        };

        rv_cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "riscv";
            reg = <0>;
            riscv,isa = "rv64imafdc";
            cpu0_intc: interrupt-controller {
                #interrupt-cells = <1>;
                interrupt-controller;
                compatible = "riscv,cpu-intc";
            };
        };

        la_cpu1: cpu@1 {
            device_type = "cpu";
            compatible = "loongarch,la464";
            reg = <1>;
        };
    };

    memory@10000000 {
        device_type = "memory";
        reg = <0x0 0x10000000 0x0 0x02000000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        sram0: sram@30000000 {
            compatible = "mmio-sram";
            reg = <0x0 0x30000000 0x0 0x10000>;
        };

        uart0: serial@20000000 {
            compatible = "ns16550a";
            reg = <0x0 0x20000000 0x0 0x100>;
        };

        uart1: serial@20001000 {
            compatible = "ns16550a";
            reg = <0x0 0x20001000 0x0 0x100>;
        };

        test0: test@20010000 {
            compatible = "sifive,test0";
            reg = <0x0 0x20010000 0x0 0x1000>;
        };
    };
};
"#;

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, bytes).expect("write fixture file");
    p
}

#[test]
fn custom_dts_riscv_runs_uart_and_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dts = write_file(dir.path(), "custom_rv.dts", CUSTOM_RV_DTS.as_bytes());
    let code = rv_uart_and_pass(0x2000_0000, 0x2001_0000, b"HI DTS!\n");
    let elf = make_elf64(243, 0x8000_0000, &code);
    let kernel = write_file(dir.path(), "prog.elf", &elf);
    let serial_out = dir.path().join("uart0.log");

    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel);
    opts.serials = vec![SerialSpec::File(serial_out.clone())];

    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dts(&dts, None, &opts, &backends)
        .expect("build custom RISC-V DTS machine");
    let res = machine.run().expect("run custom RISC-V DTS machine");
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    drop(machine);

    let output = fs::read_to_string(&serial_out).expect("read uart log");
    assert_eq!(output, "HI DTS!\n");
}

#[test]
fn custom_dtb_runs_directly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dts = write_file(dir.path(), "custom_rv.dts", CUSTOM_RV_DTS.as_bytes());
    let dtb_bytes = machina_dt::compile(&DtsInput {
        file: &dts,
        fragments: &[],
        include_dirs: &[dir.path()],
        defines: &[],
    })
    .expect("compile dts to dtb");
    let dtb = write_file(dir.path(), "custom_rv.dtb", &dtb_bytes);

    let code = rv_uart_and_pass(0x2000_0000, 0x2001_0000, b"FROM DTB!\n");
    let elf = make_elf64(243, 0x8000_0000, &code);
    let kernel = write_file(dir.path(), "prog.elf", &elf);
    let serial_out = dir.path().join("uart0.log");

    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel);
    opts.serials = vec![SerialSpec::File(serial_out.clone())];

    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dtb(&dtb, &opts, &backends)
        .expect("build custom DTB machine");
    let res = machine.run().expect("run custom DTB machine");
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    drop(machine);

    let output = fs::read_to_string(&serial_out).expect("read uart log");
    assert_eq!(output, "FROM DTB!\n");
}

#[test]
fn custom_dts_loongarch_runs_uart_and_finisher() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dts = write_file(dir.path(), "custom_la.dts", CUSTOM_LA_DTS.as_bytes());

    let mut insns = Vec::new();
    la_load_u32(&mut insns, 4, 0x1fe0_01e0);
    for &b in b"LA64 DTS!\n" {
        insns.push(la_ori(5, 0, u32::from(b)));
        insns.push(la_st_b(5, 4, 0));
    }
    la_load_u32(&mut insns, 6, 0x1fe0_0200);
    la_load_u32(&mut insns, 7, 0x5555);
    insns.push(la_st_w(7, 6, 0));
    insns.push(la_b(0));
    let raw = write_file(dir.path(), "la64.bin", &insns_to_bytes(&insns));
    let serial_out = dir.path().join("uart0.log");

    let mut opts = MachineOptions::default();
    opts.serials = vec![SerialSpec::File(serial_out.clone())];
    opts.loaders = vec![LoaderSpec {
        file: raw,
        addr: Some(0x0020_0000),
        cpu_num: Some(0),
        force_raw: true,
    }];

    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dts(&dts, None, &opts, &backends)
        .expect("build custom LoongArch DTS machine");
    let res = machine.run().expect("run custom LoongArch DTS machine");
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    drop(machine);

    let output = fs::read_to_string(&serial_out).expect("read uart log");
    assert_eq!(output, "LA64 DTS!\n");
}

#[test]
fn heterogeneous_dts_riscv_and_loongarch_share_sram() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dts = write_file(dir.path(), "hetero.dts", HETERO_DTS.as_bytes());

    // LoongArch cpu1: writes "LA" to uart1 (0x2000_1000), then stores
    // 0x1234_5000 into shared SRAM (0x3000_0000) and loops.
    let mut la_insns = Vec::new();
    la_load_u32(&mut la_insns, 4, 0x2000_1000);
    for &b in b"LA" {
        la_insns.push(la_ori(5, 0, u32::from(b)));
        la_insns.push(la_st_b(5, 4, 0));
    }
    la_load_u32(&mut la_insns, 6, 0x3000_0000);
    la_load_u32(&mut la_insns, 7, 0x1234_5000);
    la_insns.push(la_st_w(7, 6, 0));
    la_insns.push(la_b(0));
    let la_elf = make_elf64(258, 0x1010_0000, &insns_to_bytes(&la_insns));
    let la_path = write_file(dir.path(), "la_cpu1.elf", &la_elf);

    // RISC-V cpu0: polls shared SRAM (0x3000_0000) until 0x1234_5000 appears,
    // writes "RV" to uart0 (0x2000_0000), and shuts down via sifive,test0.
    let mut rv_insns = Vec::new();
    rv_insns.push(rv_lui(5, 0x30000)); // x5 = 0x3000_0000 (shared SRAM)
    rv_insns.push(rv_lui(6, 0x12345)); // x6 = 0x1234_5000 (expected magic)
                                       // poll loop:
    rv_insns.push(rv_lw(7, 5, 0)); // x7 = *(u32*)0x3000_0000
    rv_insns.push(rv_bne(7, 6, -4)); // loop until x7 == x6
    rv_insns.push(rv_lui(1, 0x20000)); // x1 = 0x2000_0000 (uart0)
    for &b in b"RV" {
        rv_insns.push(rv_addi(2, 0, i32::from(b)));
        rv_insns.push(rv_sb(2, 1, 0));
    }
    rv_insns.push(rv_lui(3, 0x20010)); // x3 = 0x2001_0000 (sifive,test0)
    rv_insns.push(rv_lui(4, 0x5));
    rv_insns.push(rv_addi(4, 4, 0x555));
    rv_insns.push(rv_sw(4, 3, 0));
    rv_insns.push(rv_jal(0, 0));
    let rv_elf = make_elf64(243, 0x1000_0000, &insns_to_bytes(&rv_insns));
    let rv_path = write_file(dir.path(), "rv_cpu0.elf", &rv_elf);

    let uart0_log = dir.path().join("uart0.log");
    let uart1_log = dir.path().join("uart1.log");

    let mut opts = MachineOptions::default();
    opts.fixups.smp = Some(2);
    opts.serials = vec![
        SerialSpec::File(uart0_log.clone()),
        SerialSpec::File(uart1_log.clone()),
    ];
    opts.loaders = vec![
        LoaderSpec {
            file: rv_path,
            addr: None,
            cpu_num: Some(0),
            force_raw: false,
        },
        LoaderSpec {
            file: la_path,
            addr: None,
            cpu_num: Some(1),
            force_raw: false,
        },
    ];

    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dts(&dts, None, &opts, &backends)
        .expect("build heterogeneous DTS machine");
    assert_eq!(machine.cpus().len(), 2);
    let res = run_with_timeout(&mut machine, Duration::from_secs(10));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    drop(machine);

    assert_eq!(fs::read_to_string(&uart0_log).expect("uart0"), "RV");
    assert_eq!(fs::read_to_string(&uart1_log).expect("uart1"), "LA");
}

#[test]
fn loader_rejects_isa_mismatch_before_writing_memory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dts = write_file(dir.path(), "custom_rv.dts", CUSTOM_RV_DTS.as_bytes());
    let la_elf = make_elf64(258, 0x8000_0000, &[0x11, 0x22, 0x33, 0x44]);
    let bad = write_file(dir.path(), "wrong_isa.elf", &la_elf);

    let mut opts = MachineOptions::default();
    opts.loaders = vec![LoaderSpec {
        file: bad,
        addr: None,
        cpu_num: Some(0),
        force_raw: false,
    }];

    let backends = RuntimeBackends::new();
    let err = build_machine_from_dts(&dts, None, &opts, &backends).unwrap_err();
    assert!(
        matches!(
            err,
            PlatformError::Loader {
                source: LoaderError::IsaMismatch {
                    expected: 243,
                    found: 258,
                    ..
                }
            }
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn board_root_auto_discovers_flat_dts_projects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proj = dir.path().join("my_demo");
    fs::create_dir_all(&proj).expect("mkdir");
    fs::write(proj.join("my_demo.dts"), CUSTOM_RV_DTS).expect("write dts");
    fs::write(dir.path().join("standalone_la.dts"), CUSTOM_LA_DTS)
        .expect("write standalone dts");

    let mut root = HwRoot::embedded();
    root.add_root(dir.path()).expect("add project root");
    let boards = root.list_boards().expect("list boards");
    let names: Vec<&str> =
        boards.iter().map(|b| b.file.board.name.as_str()).collect();
    assert!(names.contains(&"my_demo"), "boards={names:?}");
    assert!(names.contains(&"standalone_la"), "boards={names:?}");
    assert!(names.contains(&"riscv64-ref"), "boards={names:?}");

    let target = root.resolve_target("my_demo").expect("resolve my_demo");
    assert_eq!(target.board.file.board.name, "my_demo");
}

#[test]
fn board_root_recursively_discovers_nested_projects_and_path_lists() {
    ensure_machina_built();
    let ws1 = tempfile::tempdir().expect("ws1");
    let ws2 = tempfile::tempdir().expect("ws2");

    // Nested `board.yml` project inside ws1/samples/riscv/nested_yml_board
    let yml_dir = ws1.path().join("samples/riscv/nested_yml_board");
    fs::create_dir_all(&yml_dir).expect("mkdir yml_dir");
    fs::write(
        yml_dir.join("board.yml"),
        "board:\n  name: nested_yml_board\n  full_name: Nested YAML Board\n  \
         vendor: acme\n  socs:\n    - name: acme_rv64\n",
    )
    .expect("write board.yml");
    fs::write(yml_dir.join("nested_yml_board.dts"), CUSTOM_RV_DTS)
        .expect("write nested_yml_board.dts");
    // Extra DTS under overlays/ or target/ or .hidden/ must be skipped.
    fs::create_dir_all(yml_dir.join("overlays")).expect("mkdir overlays");
    fs::write(yml_dir.join("overlays/ignored.dts"), CUSTOM_RV_DTS)
        .expect("write overlay dts");
    fs::create_dir_all(ws1.path().join("target/debug")).expect("mkdir target");
    fs::write(
        ws1.path().join("target/debug/skip_target.dts"),
        CUSTOM_RV_DTS,
    )
    .expect("write target dts");
    fs::create_dir_all(ws1.path().join(".hidden")).expect("mkdir hidden");
    fs::write(ws1.path().join(".hidden/skip_hidden.dts"), CUSTOM_RV_DTS)
        .expect("write hidden dts");

    // Deeply nested `<name>/<name>.dts` project inside ws2/teams/ai/deep_demo
    let deep_dir = ws2.path().join("teams/ai/deep_demo");
    fs::create_dir_all(&deep_dir).expect("mkdir deep_dir");
    fs::write(deep_dir.join("deep_demo.dts"), CUSTOM_RV_DTS)
        .expect("write deep_demo.dts");
    // Loose DTS inside a nested container folder ws2/misc/loose_la.dts
    let misc_dir = ws2.path().join("misc");
    fs::create_dir_all(&misc_dir).expect("mkdir misc_dir");
    fs::write(misc_dir.join("loose_la.dts"), CUSTOM_LA_DTS)
        .expect("write loose_la.dts");

    let joined = std::env::join_paths([ws1.path(), ws2.path()])
        .expect("join_paths")
        .into_string()
        .expect("utf8 path list");

    // 1. `-B ws1:ws2 -M ?` lists all recursively discovered boards and skips
    //    hidden/target/overlay files.
    let list_out = run_cli_with_timeout(
        &["-B", &joined, "-M", "?"],
        Duration::from_secs(10),
    );
    assert!(
        list_out.status.success(),
        "list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_stderr = String::from_utf8_lossy(&list_out.stderr);
    assert!(list_stderr.contains("nested_yml_board"), "{list_stderr}");
    assert!(list_stderr.contains("deep_demo"), "{list_stderr}");
    assert!(list_stderr.contains("loose_la"), "{list_stderr}");
    assert!(!list_stderr.contains("ignored"), "{list_stderr}");
    assert!(!list_stderr.contains("skip_target"), "{list_stderr}");
    assert!(!list_stderr.contains("skip_hidden"), "{list_stderr}");

    // 2. Launch a deeply nested board from the second path in `-B ws1:ws2`
    //    strictly by board name `-M deep_demo`.
    let code = rv_uart_and_pass(0x2000_0000, 0x2001_0000, b"DEEP OK!\n");
    let elf = make_elf64(243, 0x8000_0000, &code);
    let kernel = write_file(ws1.path(), "prog.elf", &elf);
    let serial_out = ws1.path().join("deep_uart.log");
    let serial_arg = format!("file:{}", serial_out.display());

    let run_out = run_cli_with_timeout(
        &[
            "-B",
            &joined,
            "-M",
            "deep_demo",
            "-kernel",
            kernel.to_str().unwrap(),
            "-serial",
            &serial_arg,
            "-nographic",
        ],
        Duration::from_secs(15),
    );
    assert!(
        run_out.status.success(),
        "deep_demo run failed: stderr={}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(&serial_out).expect("read serial"),
        "DEEP OK!\n"
    );

    // 3. Launch the nested `board.yml` project by name `-M nested_yml_board`.
    let dump_out = run_cli_with_timeout(
        &["-B", &joined, "-M", "nested_yml_board", "--dump-dts"],
        Duration::from_secs(10),
    );
    assert!(
        dump_out.status.success(),
        "nested_yml_board dump failed: {}",
        String::from_utf8_lossy(&dump_out.stderr)
    );
    let dts = String::from_utf8_lossy(&dump_out.stdout);
    assert!(dts.contains("acme,custom-rv64"), "{dts}");
}

#[test]
fn cli_runs_dts_file_and_board_root_project_and_lists_compatibles() {
    ensure_machina_built();

    // 1. `--list-compatibles`
    let compat_out =
        run_cli_with_timeout(&["--list-compatibles"], Duration::from_secs(10));
    assert!(compat_out.status.success());
    let compat_stdout = String::from_utf8_lossy(&compat_out.stdout);
    assert!(compat_stdout.contains("ns16550a"), "{compat_stdout}");
    assert!(compat_stdout.contains("sifive,test0"), "{compat_stdout}");
    assert!(compat_stdout.contains("loongarch,la464"), "{compat_stdout}");

    // 2. Direct `-M <path.dts>` execution via CLI
    let dir = tempfile::tempdir().expect("tempdir");
    let proj = dir.path().join("my_demo");
    fs::create_dir_all(&proj).expect("mkdir");
    let dts = write_file(&proj, "my_demo.dts", CUSTOM_RV_DTS.as_bytes());
    let code = rv_uart_and_pass(0x2000_0000, 0x2001_0000, b"CLI DTS OK!\n");
    let elf = make_elf64(243, 0x8000_0000, &code);
    let kernel = write_file(dir.path(), "prog.elf", &elf);
    let serial_out = dir.path().join("cli_uart.log");
    let serial_arg = format!("file:{}", serial_out.display());

    let run_out = run_cli_with_timeout(
        &[
            "-M",
            dts.to_str().unwrap(),
            "-kernel",
            kernel.to_str().unwrap(),
            "-serial",
            &serial_arg,
            "-nographic",
        ],
        Duration::from_secs(15),
    );
    assert!(
        run_out.status.success(),
        "cli failed: stderr={}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(&serial_out).expect("read serial"),
        "CLI DTS OK!\n"
    );

    // 3. `--board-root <dir> -M ?` lists the auto-discovered project
    let list_out = run_cli_with_timeout(
        &["--board-root", dir.path().to_str().unwrap(), "-M", "?"],
        Duration::from_secs(10),
    );
    assert!(list_out.status.success());
    let list_stderr = String::from_utf8_lossy(&list_out.stderr);
    assert!(list_stderr.contains("my_demo"), "{list_stderr}");

    // 4. `--board-root <dir> -M my_demo` launches by project name
    let serial_out2 = dir.path().join("cli_uart2.log");
    let serial_arg2 = format!("file:{}", serial_out2.display());
    let root_run = run_cli_with_timeout(
        &[
            "--board-root",
            dir.path().to_str().unwrap(),
            "-M",
            "my_demo",
            "-kernel",
            kernel.to_str().unwrap(),
            "-serial",
            &serial_arg2,
            "-nographic",
        ],
        Duration::from_secs(15),
    );
    assert!(
        root_run.status.success(),
        "root run failed: stderr={}",
        String::from_utf8_lossy(&root_run.stderr)
    );
    assert_eq!(
        fs::read_to_string(&serial_out2).expect("read serial2"),
        "CLI DTS OK!\n"
    );

    // 5. `-M <project_dir> --dump-dts` and `--board-root -M my_demo --dump-dts`
    // both auto-apply `app.overlay`.
    fs::write(
        proj.join("app.overlay"),
        "/ { model = \"Applied App Overlay\"; };\n",
    )
    .expect("write app.overlay");
    let dump_out = run_cli_with_timeout(
        &["-M", proj.to_str().unwrap(), "--dump-dts"],
        Duration::from_secs(10),
    );
    assert!(
        dump_out.status.success(),
        "dump-dts failed: stderr={}",
        String::from_utf8_lossy(&dump_out.stderr)
    );
    let dump_stdout = String::from_utf8_lossy(&dump_out.stdout);
    assert!(dump_stdout.contains("Applied App Overlay"), "{dump_stdout}");

    let dump_by_name = run_cli_with_timeout(
        &[
            "--board-root",
            dir.path().to_str().unwrap(),
            "-M",
            "my_demo",
            "--dump-dts",
        ],
        Duration::from_secs(10),
    );
    assert!(dump_by_name.status.success());
    let dump_by_name_stdout = String::from_utf8_lossy(&dump_by_name.stdout);
    assert!(
        dump_by_name_stdout.contains("Applied App Overlay"),
        "{dump_by_name_stdout}"
    );
}

#[test]
fn loongarch_executes_from_secondary_ram_range() {
    const MULTI_RANGE_LA_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,multi-range-la64";

    aliases { serial0 = &uart0; };
    chosen { stdout-path = "serial0"; machina,boot-protocol = "elf"; };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "loongarch,la464";
            reg = <0>;
        };
    };

    /* Small low RAM + larger high RAM (so high RAM is largest_ram). */
    memory@0 {
        device_type = "memory";
        reg = <0x0 0x00200000 0x0 0x00100000>,
              <0x0 0x02000000 0x0 0x02000000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        uart0: serial@1fe001e0 {
            compatible = "ns16550a";
            reg = <0x0 0x1fe001e0 0x0 0x10>;
        };

        finisher: test@1fe00200 {
            compatible = "machina,loongarch-test-finisher";
            reg = <0x0 0x1fe00200 0x0 0x100>;
        };
    };
};
"#;

    let dir = tempfile::tempdir().expect("tempdir");
    let dts =
        write_file(dir.path(), "multi_la.dts", MULTI_RANGE_LA_DTS.as_bytes());

    let mut insns = Vec::new();
    la_load_u32(&mut insns, 4, 0x1fe0_01e0);
    for &b in b"LOW-RANGE\n" {
        insns.push(la_ori(5, 0, u32::from(b)));
        insns.push(la_st_b(5, 4, 0));
    }
    la_load_u32(&mut insns, 6, 0x1fe0_0200);
    la_load_u32(&mut insns, 7, 0x5555);
    insns.push(la_st_w(7, 6, 0));
    insns.push(la_b(0));
    // Place payload in the smaller 0x0020_0000 range, not the larger 0x0200_0000 range.
    let raw = write_file(dir.path(), "low.bin", &insns_to_bytes(&insns));
    let serial_out = dir.path().join("uart0.log");

    let mut opts = MachineOptions::default();
    opts.serials = vec![SerialSpec::File(serial_out.clone())];
    opts.loaders = vec![LoaderSpec {
        file: raw,
        addr: Some(0x0020_0000),
        cpu_num: Some(0),
        force_raw: true,
    }];

    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dts(&dts, None, &opts, &backends)
        .expect("build multi-range LoongArch machine");
    let res = run_with_timeout(&mut machine, Duration::from_secs(10));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    drop(machine);

    assert_eq!(
        fs::read_to_string(&serial_out).expect("uart0"),
        "LOW-RANGE\n"
    );
}

#[test]
fn builtin_sbi_boots_supervisor_and_reports_cold_reboot() {
    const RV_SBI_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,rv-sbi";

    aliases { serial0 = &uart0; };
    chosen {
        stdout-path = "serial0";
        machina,boot-protocol = "riscv-fw-dynamic";
        machina,boot-rom = <&mrom0>;
    };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        timebase-frequency = <10000000>;
        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "riscv";
            reg = <0>;
            riscv,isa = "rv64imafdc";
            mmu-type = "riscv,sv39";
            cpu0_intc: interrupt-controller {
                #interrupt-cells = <1>;
                interrupt-controller;
                compatible = "riscv,cpu-intc";
            };
        };
    };

    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x01000000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        mrom0: rom@1000 {
            compatible = "machina,rom";
            reg = <0x0 0x1000 0x0 0x1000>;
        };

        clint0: clint@2000000 {
            compatible = "riscv,clint0";
            reg = <0x0 0x2000000 0x0 0x10000>;
            interrupts-extended = <&cpu0_intc 3 &cpu0_intc 7>;
        };

        uart0: serial@10000000 {
            compatible = "ns16550a";
            reg = <0x0 0x10000000 0x0 0x100>;
        };
    };
};
"#;

    let dir = tempfile::tempdir().expect("tempdir");
    let dts = write_file(dir.path(), "rv_sbi.dts", RV_SBI_DTS.as_bytes());
    // Supervisor payload invoking SBI SRST cold reboot:
    // a7 = 0x53525354 ("SRST"), a6 = 0, a0 = 1 (cold reboot), a1 = 0, ecall.
    let mut insns = Vec::new();
    // 0x53525354 = (0x53525 << 12) + 0x354
    insns.push(rv_lui(17, 0x53525));
    insns.push(rv_addi(17, 17, 0x354));
    insns.push(rv_addi(16, 0, 0));
    insns.push(rv_addi(10, 0, 1));
    insns.push(rv_addi(11, 0, 0));
    insns.push(0x0000_0073); // ecall
    insns.push(rv_jal(0, 0));
    let elf = make_elf64(243, 0x8020_0000, &insns_to_bytes(&insns));
    let kernel = write_file(dir.path(), "sbi_reboot.elf", &elf);

    let mut opts = MachineOptions::default();
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(kernel);
    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dts(&dts, None, &opts, &backends)
        .expect("build builtin SBI machine");
    let res = run_with_timeout(&mut machine, Duration::from_secs(10));
    assert_eq!(res.power, Some(PowerRequest::Reset));
}

#[test]
fn loader_rejects_empty_raw_and_segmentless_elf() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dts = write_file(dir.path(), "custom_rv.dts", CUSTOM_RV_DTS.as_bytes());
    let empty_raw = write_file(dir.path(), "empty.bin", &[]);
    let mut opts = MachineOptions::default();
    opts.loaders = vec![LoaderSpec {
        file: empty_raw,
        addr: Some(0x8000_0000),
        cpu_num: Some(0),
        force_raw: true,
    }];
    let backends = RuntimeBackends::new();
    let err = build_machine_from_dts(&dts, None, &opts, &backends).unwrap_err();
    assert!(
        matches!(
            err,
            PlatformError::Loader {
                source: LoaderError::InvalidElf { .. }
            }
        ),
        "unexpected error: {err:?}"
    );

    // ELF64 header with e_phnum = 0 (no PT_LOAD segments).
    let mut segless = vec![0u8; 64];
    segless[0..4].copy_from_slice(b"\x7fELF");
    segless[4] = 2;
    segless[5] = 1;
    segless[6] = 1;
    segless[16..18].copy_from_slice(&2u16.to_le_bytes());
    segless[18..20].copy_from_slice(&243u16.to_le_bytes());
    segless[20..24].copy_from_slice(&1u32.to_le_bytes());
    segless[24..32].copy_from_slice(&0x8000_0000u64.to_le_bytes());
    segless[52..54].copy_from_slice(&64u16.to_le_bytes());
    let segless_path = write_file(dir.path(), "segless.elf", &segless);
    opts.loaders = vec![LoaderSpec {
        file: segless_path,
        addr: None,
        cpu_num: Some(0),
        force_raw: false,
    }];
    let err = build_machine_from_dts(&dts, None, &opts, &backends).unwrap_err();
    assert!(
        matches!(
            err,
            PlatformError::Loader {
                source: LoaderError::InvalidElf { .. }
            }
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn intra_root_duplicate_board_names_and_unsupported_snippets_fail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proj = dir.path().join("dup_board");
    fs::create_dir_all(&proj).expect("mkdir");
    fs::write(proj.join("dup_board.dts"), CUSTOM_RV_DTS).expect("write nested");
    fs::write(dir.path().join("dup_board.dts"), CUSTOM_RV_DTS)
        .expect("write flat");

    let root = HwRoot::open(dir.path()).expect("open root");
    assert!(matches!(
        root.list_boards(),
        Err(PlatformError::DuplicateName { .. })
    ));
    assert!(matches!(
        root.board("dup_board"),
        Err(PlatformError::DuplicateName { .. })
    ));

    // Snippets without catalog root or on a prebuilt DTB must be rejected.
    let dts = proj.join("dup_board.dts");
    let dtb_bytes = machina_dt::compile(&DtsInput {
        file: &dts,
        fragments: &[],
        include_dirs: &[proj.as_path()],
        defines: &[],
    })
    .expect("compile dtb");
    let dtb = write_file(dir.path(), "test.dtb", &dtb_bytes);

    let mut opts = MachineOptions::default();
    opts.snippets = vec![String::from("some-snippet")];
    assert!(matches!(
        dump_dts_from_dts(&dts, None, &opts),
        Err(PlatformError::SnippetUnsupported { .. })
    ));
    assert!(matches!(
        dump_dts_from_dtb(&dtb, &opts),
        Err(PlatformError::SnippetUnsupported { .. })
    ));
}

#[test]
fn cpu_reset_ctrl_releases_powered_off_loongarch_cluster() {
    const RESET_CTRL_HETERO_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,hetero-reset-ctrl";

    aliases {
        serial0 = &uart0;
        serial1 = &uart1;
    };

    chosen {
        stdout-path = "serial0";
        machina,boot-protocol = "elf";
    };

    cpus {
        #address-cells = <1>;
        #size-cells = <0>;

        cpu-map {
            cluster0 {
                core0 { cpu = <&rv_cpu0>; };
            };
            cluster1 {
                core0 { cpu = <&la_cpu1>; };
            };
        };

        rv_cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "riscv";
            reg = <0>;
            riscv,isa = "rv64imafdc";
            cpu0_intc: interrupt-controller {
                #interrupt-cells = <1>;
                interrupt-controller;
                compatible = "riscv,cpu-intc";
            };
        };

        la_cpu1: cpu@1 {
            device_type = "cpu";
            compatible = "loongarch,la464";
            reg = <1>;
            machina,start-powered-off;
        };
    };

    memory@10000000 {
        device_type = "memory";
        reg = <0x0 0x10000000 0x0 0x02000000>;
    };

    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;

        sram0: sram@30000000 {
            compatible = "mmio-sram";
            reg = <0x0 0x30000000 0x0 0x10000>;
        };

        uart0: serial@20000000 {
            compatible = "ns16550a";
            reg = <0x0 0x20000000 0x0 0x100>;
        };

        uart1: serial@20001000 {
            compatible = "ns16550a";
            reg = <0x0 0x20001000 0x0 0x100>;
        };

        reset_ctrl: cpu-reset@20020000 {
            compatible = "machina,cpu-reset-ctrl";
            reg = <0x0 0x20020000 0x0 0x100>;
            cpus = <&la_cpu1>;
        };

        test0: test@20010000 {
            compatible = "sifive,test0";
            reg = <0x0 0x20010000 0x0 0x1000>;
        };
    };
};
"#;

    let dir = tempfile::tempdir().expect("tempdir");
    let dts = write_file(
        dir.path(),
        "reset_ctrl_hetero.dts",
        RESET_CTRL_HETERO_DTS.as_bytes(),
    );

    // LoongArch cpu1 (starts powered OFF, loaded at 0x1010_0000):
    // prints "WAKE-LA" to uart1 (0x2000_1000), writes 0x5678_0000 into
    // shared SRAM (0x3000_0000), then loops.
    let mut la_insns = Vec::new();
    la_load_u32(&mut la_insns, 4, 0x2000_1000);
    for &b in b"WAKE-LA" {
        la_insns.push(la_ori(5, 0, u32::from(b)));
        la_insns.push(la_st_b(5, 4, 0));
    }
    la_load_u32(&mut la_insns, 6, 0x3000_0000);
    la_load_u32(&mut la_insns, 7, 0x5678_0000);
    la_insns.push(la_st_w(7, 6, 0));
    la_insns.push(la_b(0));
    let la_elf = make_elf64(258, 0x1010_0000, &insns_to_bytes(&la_insns));
    let la_path = write_file(dir.path(), "la_cpu1.elf", &la_elf);

    // RISC-V cpu0 (loaded at 0x1000_0000):
    // 1. Writes CPU_SEL=0, ENTRY_LO=0x1010_0000, ENTRY_HI=0, CTRL=1 to
    //    reset_ctrl (0x2002_0000) to release LoongArch cpu1.
    // 2. Polls SRAM 0x3000_0000 until 0x5678_0000 appears.
    // 3. Prints "WAKE-RV" to uart0 (0x2000_0000) and shuts down via test0.
    let mut rv_insns = Vec::new();
    rv_insns.push(rv_lui(8, 0x20020)); // x8 = 0x2002_0000 (reset_ctrl)
    rv_insns.push(rv_sw(0, 8, 0)); // CPU_SEL = 0 (&la_cpu1)
    rv_insns.push(rv_lui(9, 0x10100)); // x9 = 0x1010_0000
    rv_insns.push(rv_sw(9, 8, 4)); // ENTRY_LO = 0x1010_0000
    rv_insns.push(rv_sw(0, 8, 8)); // ENTRY_HI = 0
    rv_insns.push(rv_addi(10, 0, 1));
    rv_insns.push(rv_sw(10, 8, 12)); // CTRL = 1 (power_on)

    rv_insns.push(rv_lui(5, 0x30000)); // x5 = 0x3000_0000 (SRAM)
    rv_insns.push(rv_lui(6, 0x56780)); // x6 = 0x5678_0000
    rv_insns.push(rv_lw(7, 5, 0)); // loop: lw x7, 0(x5)
    rv_insns.push(rv_bne(7, 6, -4)); // bne x7, x6, loop

    rv_insns.push(rv_lui(1, 0x20000)); // uart0
    for &b in b"WAKE-RV" {
        rv_insns.push(rv_addi(2, 0, i32::from(b)));
        rv_insns.push(rv_sb(2, 1, 0));
    }
    rv_insns.push(rv_lui(3, 0x20010)); // test0
    rv_insns.push(rv_lui(4, 0x5));
    rv_insns.push(rv_addi(4, 4, 0x555));
    rv_insns.push(rv_sw(4, 3, 0));
    rv_insns.push(rv_jal(0, 0));
    let rv_elf = make_elf64(243, 0x1000_0000, &insns_to_bytes(&rv_insns));
    let rv_path = write_file(dir.path(), "rv_cpu0.elf", &rv_elf);

    let uart0_log = dir.path().join("uart0.log");
    let uart1_log = dir.path().join("uart1.log");

    let mut opts = MachineOptions::default();
    opts.fixups.smp = Some(2);
    opts.serials = vec![
        SerialSpec::File(uart0_log.clone()),
        SerialSpec::File(uart1_log.clone()),
    ];
    opts.loaders = vec![
        LoaderSpec {
            file: rv_path,
            addr: None,
            cpu_num: Some(0),
            force_raw: false,
        },
        LoaderSpec {
            file: la_path,
            addr: None,
            cpu_num: Some(1),
            force_raw: false,
        },
    ];

    let backends = RuntimeBackends::new();
    let mut machine = build_machine_from_dts(&dts, None, &opts, &backends)
        .expect("build reset-ctrl hetero machine");
    // cpu1 must start powered off because of `machina,start-powered-off`.
    assert_eq!(machine.boot().cpus[0].power, machina_platform::CpuPower::On);
    assert_eq!(
        machine.boot().cpus[1].power,
        machina_platform::CpuPower::Off
    );
    let res = run_with_timeout(&mut machine, Duration::from_secs(10));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    drop(machine);

    assert_eq!(fs::read_to_string(&uart0_log).expect("uart0"), "WAKE-RV");
    assert_eq!(fs::read_to_string(&uart1_log).expect("uart1"), "WAKE-LA");
}

#[test]
fn project_overlays_board_wins_over_app_and_local_dts_includes_work() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proj = dir.path().join("sample_app");
    fs::create_dir_all(proj.join("boards")).expect("mkdir boards");
    fs::create_dir_all(proj.join("dts/include")).expect("mkdir dts/include");
    fs::write(
        proj.join("dts/include/app_consts.h"),
        "#define APP_RAM_SIZE 0x01000000\n",
    )
    .expect("write header");
    fs::write(
        proj.join("sample_app.dts"),
        r#"/dts-v1/;
#include <app_consts.h>
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    model = "Base";
    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "riscv";
            reg = <0>;
            cpu0_intc: interrupt-controller {
                #interrupt-cells = <1>;
                interrupt-controller;
                compatible = "riscv,cpu-intc";
            };
        };
    };
    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 APP_RAM_SIZE>;
    };
};
"#,
    )
    .expect("write dts");
    fs::write(
        proj.join("app.overlay"),
        "/ { model = \"From App Overlay\"; app-only = <1>; };\n",
    )
    .expect("write app.overlay");

    // 1. Without a matching `boards/<board>.overlay`, falls back to app.overlay.
    let fallback = machina_platform::discover_project_overlays(
        &proj,
        "sample_app",
        None,
        None,
    );
    assert_eq!(fallback.len(), 1);
    assert!(fallback[0].ends_with("app.overlay"));

    // 2. When `boards/<board>.overlay` exists, it replaces `app.overlay`
    // rather than stacking on top of it.
    fs::write(
        proj.join("boards/sample_app.overlay"),
        "/ { model = \"From Board Overlay\"; };\n",
    )
    .expect("write board overlay");
    let discovered = machina_platform::discover_project_overlays(
        &proj,
        "sample_app",
        None,
        None,
    );
    assert_eq!(discovered.len(), 1);
    assert!(discovered[0].ends_with("sample_app.overlay"));

    let mut opts = MachineOptions::default();
    opts.overlays = discovered;
    let rendered = dump_dts_from_dts(&proj.join("sample_app.dts"), None, &opts)
        .expect("dump dts with local include + board overlay");
    assert!(rendered.contains("From Board Overlay"), "{rendered}");
    assert!(!rendered.contains("app-only"), "{rendered}");
    assert!(rendered.contains("0x1000000"), "{rendered}");

    // 3. Explicit CLI `-dt-overlay` overrides the auto-discovered overlay.
    let cli_overlay = write_file(
        dir.path(),
        "cli.overlay",
        b"/ { model = \"From CLI Overlay\"; };\n",
    );
    ensure_machina_built();
    let dump_out = run_cli_with_timeout(
        &[
            "-M",
            proj.to_str().unwrap(),
            "-dt-overlay",
            cli_overlay.to_str().unwrap(),
            "--dump-dts",
        ],
        Duration::from_secs(10),
    );
    assert!(dump_out.status.success());
    let stdout = String::from_utf8_lossy(&dump_out.stdout);
    assert!(stdout.contains("From CLI Overlay"), "{stdout}");
    assert!(!stdout.contains("app-only"), "{stdout}");
}

#[test]
fn cpu_reset_ctrl_enforces_32bit_mmio_bounds_and_reset() {
    use machina_hw_core::dt::{CpuResetSlot, CpuResetTarget};
    use machina_hw_misc::{CpuResetCtrl, CpuResetCtrlMmio};
    use machina_memory::region::MmioOps;
    use std::sync::Mutex;

    struct DummyTarget {
        on: AtomicBool,
        last_entry: Mutex<Option<u64>>,
    }
    impl CpuResetTarget for DummyTarget {
        fn power_on(&self, entry_pc: u64) {
            *self.last_entry.lock().unwrap() = Some(entry_pc);
            self.on.store(true, Ordering::SeqCst);
        }
        fn power_off(&self) {
            self.on.store(false, Ordering::SeqCst);
        }
        fn is_powered_on(&self) -> bool {
            self.on.load(Ordering::SeqCst)
        }
    }

    let target = Arc::new(DummyTarget {
        on: AtomicBool::new(false),
        last_entry: Mutex::new(None),
    });
    let slot0 = Arc::new(CpuResetSlot::new());
    slot0.attach(Arc::clone(&target) as Arc<dyn CpuResetTarget>);
    // Slot 1 represents a disabled CPU (`None`).
    let ctrl = CpuResetCtrl::new_named("rst", vec![Some(slot0), None]);
    let mmio = CpuResetCtrlMmio(Arc::clone(&ctrl));

    // Sub-word and unaligned writes must be ignored.
    mmio.write(0x04, 4, 0x1234_5678);
    mmio.write(0x08, 4, 0x0000_0001);
    mmio.write(0x0c, 1, 1);
    mmio.write(0x0d, 4, 1);
    assert!(!target.is_powered_on());
    assert_eq!(mmio.read(0x04, 1), 0);

    // Aligned 32-bit write powers on with full 64-bit entry PC.
    mmio.write(0x0c, 4, 1);
    assert!(target.is_powered_on());
    assert_eq!(
        *target.last_entry.lock().unwrap(),
        Some(0x0000_0001_1234_5678)
    );
    assert_eq!(mmio.read(0x0c, 4), 1);

    // Power off via CTRL=0.
    mmio.write(0x0c, 4, 0);
    assert!(!target.is_powered_on());
    assert_eq!(mmio.read(0x0c, 4), 0);

    // Disabled slot (index 1) and out-of-range slot (index 9) are safe no-ops.
    mmio.write(0x00, 4, 1);
    mmio.write(0x0c, 4, 1);
    assert_eq!(mmio.read(0x0c, 4), 0);
    mmio.write(0x00, 4, 9);
    mmio.write(0x04, 4, 0xdead_beef);
    assert_eq!(mmio.read(0x04, 4), 0);

    // Reset clears CPU_SEL and entry registers.
    ctrl.reset_runtime();
    assert_eq!(mmio.read(0x00, 4), 0);
    assert_eq!(mmio.read(0x04, 4), 0);
    assert_eq!(mmio.read(0x08, 4), 0);
}

fn rv_csrr(rd: u32, csr: u32) -> u32 {
    (csr << 20) | (0b010 << 12) | (rd << 7) | 0x73
}

fn rv_csrw(csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (0b001 << 12) | 0x73
}

fn rv_slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3f) << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x13
}

fn rv_add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}

fn rv_amoadd_w_aqrl(rd: u32, rs2: u32, rs1: u32) -> u32 {
    (1 << 26)
        | (1 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (0b010 << 12)
        | (rd << 7)
        | 0x2f
}

fn rv_beq(rs1: u32, rs2: u32, imm13: i32) -> u32 {
    let imm = imm13 as u32;
    let b12 = (imm >> 12) & 1;
    let b10_5 = (imm >> 5) & 0x3f;
    let b4_1 = (imm >> 1) & 0xf;
    let b11 = (imm >> 11) & 1;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

#[test]
fn riscv64_ref_smp4_ipi_atomic_sync_and_wfi_wakeup() {
    // Shared sync memory at 0x8010_0000:
    //   +0x00..+0x0c: per-hart slots (hart i writes 0x100 + i)
    //   +0x20: atomic arrival counter incremented via `amoadd.w.aqrl`
    // All 4 harts execute the same bare-metal program:
    //   - Harts 1..3 enable mie.MSIE, execute WFI, wait for hart 0 to raise
    //     ACLINT MSIP[hart], clear MSIP[hart], write their slot, increment
    //     the atomic counter, and halt in WFI.
    //   - Hart 0 writes its slot, increments the atomic counter, wakes harts
    //     1..3 via ACLINT MSIP[1..3], polls until counter == 4, verifies all
    //     4 slots, prints "SMP4-OK\n" to UART0 (0x1000_0000), and shuts down
    //     via sifive,test0 (0x0010_0000).
    let mut insns = Vec::new();
    let emit = |v: &mut Vec<u32>, inst: u32| -> usize {
        let idx = v.len();
        v.push(inst);
        idx
    };

    // x10 = mhartid; x11 = 0x0000_0000_8010_0000 (sync base, avoiding RV64
    // LUI sign-extension of bit 31 via `lui 0x40080` + `slli 1`);
    // x12 = 0x0200_0000 (CLINT).
    emit(&mut insns, rv_csrr(10, 0xf14));
    emit(&mut insns, rv_lui(11, 0x40080));
    emit(&mut insns, rv_slli(11, 11, 1));
    emit(&mut insns, rv_lui(12, 0x02000));
    // if mhartid == 0 jump to hart0 path (patched below)
    let br_hart0 = emit(&mut insns, 0);

    // --- Secondary harts (1..3) ---
    // mie = 1 << 3 (MSIE); mstatus.MIE remains 0 so WFI wakes cleanly inline.
    // Signal readiness in *(sync + 0x24) right before entering WFI so hart 0
    // waits until every secondary hart is ready before raising MSIP.
    emit(&mut insns, rv_addi(13, 0, 8));
    emit(&mut insns, rv_csrw(0x304, 13));
    emit(&mut insns, rv_addi(19, 0, 1));
    emit(&mut insns, rv_addi(24, 11, 0x24));
    emit(&mut insns, rv_amoadd_w_aqrl(0, 19, 24));
    emit(&mut insns, 0x1050_0073); // wfi
                                   // Verify mip.MSIP (bit 3) is pending upon waking from WFI.
    emit(&mut insns, rv_csrr(23, 0x344)); // csrr x23, mip
    emit(
        &mut insns,
        (8u32 << 20) | (23 << 15) | (7 << 12) | (23 << 7) | 0x13,
    ); // andi x23, x23, 8
    let sec_mip_fail = emit(&mut insns, 0);
    // Clear own MSIP: *(clint + mhartid * 4) = 0
    emit(&mut insns, rv_slli(14, 10, 2));
    emit(&mut insns, rv_add(15, 12, 14));
    emit(&mut insns, rv_sw(0, 15, 0));
    // Write slot[mhartid] = 0x100 + mhartid
    emit(&mut insns, rv_add(16, 11, 14));
    emit(&mut insns, rv_addi(17, 10, 0x100));
    emit(&mut insns, rv_sw(17, 16, 0));
    // Atomic increment *(sync + 0x20) += 1
    emit(&mut insns, rv_addi(18, 11, 0x20));
    emit(&mut insns, rv_amoadd_w_aqrl(0, 19, 18));
    // Park in WFI until shutdown
    emit(&mut insns, rv_csrw(0x304, 0));
    let sec_park = emit(&mut insns, 0x1050_0073); // wfi
    emit(&mut insns, rv_jal(0, -4));
    let _ = sec_park;

    // --- Hart 0 ---
    let hart0_idx = insns.len();
    insns[br_hart0] = rv_beq(10, 0, ((hart0_idx - br_hart0) * 4) as i32);
    // Write slot[0] = 0x100
    emit(&mut insns, rv_addi(17, 0, 0x100));
    emit(&mut insns, rv_sw(17, 11, 0));
    // Atomic increment *(sync + 0x20) += 1
    emit(&mut insns, rv_addi(18, 11, 0x20));
    emit(&mut insns, rv_addi(19, 0, 1));
    emit(&mut insns, rv_amoadd_w_aqrl(0, 19, 18));
    // Wait until all 3 secondary harts signal ready in *(sync + 0x24) == 3,
    // then delay briefly so secondary harts block inside WFI before MSIP.
    emit(&mut insns, rv_addi(24, 11, 0x24));
    emit(&mut insns, rv_addi(25, 0, 3));
    let ready_poll = emit(&mut insns, rv_lw(21, 24, 0));
    let ready_back = -(((insns.len() - ready_poll) * 4) as i32);
    emit(&mut insns, rv_bne(21, 25, ready_back));
    emit(&mut insns, 0x0230_000f); // fence r, rw
    emit(&mut insns, rv_addi(26, 0, 200));
    let delay_idx = emit(&mut insns, rv_addi(26, 26, -1));
    let delay_back = -(((insns.len() - delay_idx) * 4) as i32);
    emit(&mut insns, rv_bne(26, 0, delay_back));
    // Wake harts 1, 2, 3 via ACLINT MSIP[1..3]
    emit(&mut insns, rv_sw(19, 12, 4));
    emit(&mut insns, rv_sw(19, 12, 8));
    emit(&mut insns, rv_sw(19, 12, 12));
    // Poll *(sync + 0x20) until == 4, then acquire-order slot reads
    emit(&mut insns, rv_addi(20, 0, 4));
    let poll_idx = emit(&mut insns, rv_lw(21, 18, 0));
    let poll_back = -(((insns.len() - poll_idx) * 4) as i32);
    emit(&mut insns, rv_bne(21, 20, poll_back));
    emit(&mut insns, 0x0230_000f); // fence r, rw
                                   // Verify all 4 slots contain 0x100 + i; if any fails, write FAIL (0x3333).
    let mut fail_branches = Vec::new();
    for i in 0..4i32 {
        emit(&mut insns, rv_lw(21, 11, i * 4));
        emit(&mut insns, rv_addi(22, 0, 0x100 + i));
        fail_branches.push(emit(&mut insns, 0));
    }
    // Print "SMP4-OK\n" to UART0 (0x1000_0000)
    emit(&mut insns, rv_lui(1, 0x10000));
    for &b in b"SMP4-OK\n" {
        emit(&mut insns, rv_addi(2, 0, i32::from(b)));
        emit(&mut insns, rv_sb(2, 1, 0));
    }
    // Shutdown PASS (0x5555) via sifive,test0 (0x0010_0000)
    emit(&mut insns, rv_lui(3, 0x00100));
    emit(&mut insns, rv_lui(4, 0x5));
    emit(&mut insns, rv_addi(4, 4, 0x555));
    emit(&mut insns, rv_sw(4, 3, 0));
    emit(&mut insns, rv_jal(0, 0));

    // Failure exit path (0x3333)
    let fail_idx = insns.len();
    insns[sec_mip_fail] = rv_beq(23, 0, ((fail_idx - sec_mip_fail) * 4) as i32);
    for idx in fail_branches {
        insns[idx] = rv_bne(21, 22, ((fail_idx - idx) * 4) as i32);
    }
    emit(&mut insns, rv_lui(3, 0x00100));
    emit(&mut insns, rv_lui(4, 0x3));
    emit(&mut insns, rv_addi(4, 4, 0x333));
    emit(&mut insns, rv_sw(4, 3, 0));
    emit(&mut insns, rv_jal(0, 0));

    let dir = tempfile::tempdir().expect("tempdir");
    let elf = make_elf64(243, 0x8000_0000, &insns_to_bytes(&insns));
    let elf_path = write_file(dir.path(), "smp4.elf", &elf);
    let uart_log = dir.path().join("smp4_uart.log");

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let mut opts = MachineOptions::default();
    opts.bios = BiosMode::None;
    opts.fixups.smp = Some(4);
    opts.serials = vec![SerialSpec::File(uart_log.clone())];
    opts.loaders = (0..4)
        .map(|cpu_num| LoaderSpec {
            file: elf_path.clone(),
            addr: None,
            cpu_num: Some(cpu_num),
            force_raw: false,
        })
        .collect();

    let backends = RuntimeBackends::new();
    let mut machine =
        machina_platform::build_machine(&root, &target, &opts, &backends)
            .expect("build riscv64-ref -smp 4");
    assert_eq!(machine.cpus().len(), 4);
    let res = run_with_timeout(&mut machine, Duration::from_secs(15));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    drop(machine);

    assert_eq!(fs::read_to_string(&uart_log).expect("uart"), "SMP4-OK\n");
}

#[test]
fn hetero_demo_builtin_board_runs_via_api_and_cli() {
    let dir = tempfile::tempdir().expect("tempdir");

    // LoongArch cpu1 (starts powered OFF, loaded at 0x1010_0000):
    // prints "HETERO-LA\n" to uart1 (0x2000_1000), writes 0x2468_0000 into
    // shared SRAM (0x3000_0000), then loops.
    let mut la_insns = Vec::new();
    la_load_u32(&mut la_insns, 4, 0x2000_1000);
    for &b in b"HETERO-LA\n" {
        la_insns.push(la_ori(5, 0, u32::from(b)));
        la_insns.push(la_st_b(5, 4, 0));
    }
    la_load_u32(&mut la_insns, 6, 0x3000_0000);
    la_load_u32(&mut la_insns, 7, 0x2468_0000);
    la_insns.push(la_st_w(7, 6, 0));
    la_insns.push(la_b(0));
    let la_elf = make_elf64(258, 0x1010_0000, &insns_to_bytes(&la_insns));
    let la_path = write_file(dir.path(), "la_cpu1.elf", &la_elf);

    // RISC-V cpu0 (loaded at 0x1000_0000):
    // wakes LoongArch cpu1 via reset_ctrl (0x2002_0000), waits for
    // 0x2468_0000 in shared SRAM (0x3000_0000), prints "HETERO-RV\n" to
    // uart0 (0x2000_0000), and shuts down via test0 (0x2001_0000).
    let mut rv_insns = Vec::new();
    rv_insns.push(rv_lui(8, 0x20020));
    rv_insns.push(rv_sw(0, 8, 0)); // CPU_SEL = 0
    rv_insns.push(rv_lui(9, 0x10100));
    rv_insns.push(rv_sw(9, 8, 4)); // ENTRY_LO = 0x1010_0000
    rv_insns.push(rv_sw(0, 8, 8)); // ENTRY_HI = 0
    rv_insns.push(rv_addi(10, 0, 1));
    rv_insns.push(rv_sw(10, 8, 12)); // CTRL = 1

    rv_insns.push(rv_lui(5, 0x30000));
    rv_insns.push(rv_lui(6, 0x24680));
    rv_insns.push(rv_lw(7, 5, 0));
    rv_insns.push(rv_bne(7, 6, -4));

    rv_insns.push(rv_lui(1, 0x20000));
    for &b in b"HETERO-RV\n" {
        rv_insns.push(rv_addi(2, 0, i32::from(b)));
        rv_insns.push(rv_sb(2, 1, 0));
    }
    rv_insns.push(rv_lui(3, 0x20010));
    rv_insns.push(rv_lui(4, 0x5));
    rv_insns.push(rv_addi(4, 4, 0x555));
    rv_insns.push(rv_sw(4, 3, 0));
    rv_insns.push(rv_jal(0, 0));
    let rv_elf = make_elf64(243, 0x1000_0000, &insns_to_bytes(&rv_insns));
    let rv_path = write_file(dir.path(), "rv_cpu0.elf", &rv_elf);

    // 1. Library API against embedded `hetero-demo` board.
    let uart0_api = dir.path().join("api_uart0.log");
    let uart1_api = dir.path().join("api_uart1.log");
    let root = HwRoot::embedded();
    let target = root.resolve_target("hetero-demo").expect("hetero-demo");
    let mut opts = MachineOptions::default();
    opts.fixups.smp = Some(2);
    opts.serials = vec![
        SerialSpec::File(uart0_api.clone()),
        SerialSpec::File(uart1_api.clone()),
    ];
    opts.loaders = vec![
        LoaderSpec {
            file: rv_path.clone(),
            addr: None,
            cpu_num: Some(0),
            force_raw: false,
        },
        LoaderSpec {
            file: la_path.clone(),
            addr: None,
            cpu_num: Some(1),
            force_raw: false,
        },
    ];
    let backends = RuntimeBackends::new();
    let mut machine =
        machina_platform::build_machine(&root, &target, &opts, &backends)
            .expect("build hetero-demo");
    assert_eq!(machine.boot().cpus[0].power, machina_platform::CpuPower::On);
    assert_eq!(
        machine.boot().cpus[1].power,
        machina_platform::CpuPower::Off
    );
    let res = run_with_timeout(&mut machine, Duration::from_secs(10));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    drop(machine);
    assert_eq!(fs::read_to_string(&uart0_api).unwrap(), "HETERO-RV\n");
    assert_eq!(fs::read_to_string(&uart1_api).unwrap(), "HETERO-LA\n");

    // 2. CLI end-to-end `-M hetero-demo -smp 2 -device loader,... -serial ...`
    ensure_machina_built();
    let uart0_cli = dir.path().join("cli_uart0.log");
    let uart1_cli = dir.path().join("cli_uart1.log");
    let ldr0 = format!("loader,file={},cpu-num=0", rv_path.display());
    let ldr1 = format!("loader,file={},cpu-num=1", la_path.display());
    let ser0 = format!("file:{}", uart0_cli.display());
    let ser1 = format!("file:{}", uart1_cli.display());
    let out = run_cli_with_timeout(
        &[
            "-M",
            "hetero-demo",
            "-smp",
            "2",
            "-device",
            &ldr0,
            "-device",
            &ldr1,
            "-serial",
            &ser0,
            "-serial",
            &ser1,
            "-nographic",
        ],
        Duration::from_secs(15),
    );
    assert!(
        out.status.success(),
        "hetero-demo CLI failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&uart0_cli).unwrap(), "HETERO-RV\n");
    assert_eq!(fs::read_to_string(&uart1_cli).unwrap(), "HETERO-LA\n");

    // 3. Default `-smp 1` disables cpu1 (LoongArch) and still runs cpu0 cleanly
    //    even if cpu0 pokes reset_ctrl targeting the disabled cpu1.
    let mut rv_smp1 = Vec::new();
    rv_smp1.push(rv_lui(8, 0x20020));
    rv_smp1.push(rv_sw(0, 8, 0)); // CPU_SEL = 0 (unwired when cpu1 disabled)
    rv_smp1.push(rv_lui(9, 0x10100));
    rv_smp1.push(rv_sw(9, 8, 4));
    rv_smp1.push(rv_addi(10, 0, 1));
    rv_smp1.push(rv_sw(10, 8, 12)); // CTRL = 1 (ignored safely)
    rv_smp1.push(rv_lui(1, 0x20000));
    for &b in b"SMP1\n" {
        rv_smp1.push(rv_addi(2, 0, i32::from(b)));
        rv_smp1.push(rv_sb(2, 1, 0));
    }
    rv_smp1.push(rv_lui(3, 0x20010));
    rv_smp1.push(rv_lui(4, 0x5));
    rv_smp1.push(rv_addi(4, 4, 0x555));
    rv_smp1.push(rv_sw(4, 3, 0));
    rv_smp1.push(rv_jal(0, 0));
    let rv_smp1_elf = make_elf64(243, 0x1000_0000, &insns_to_bytes(&rv_smp1));
    let rv_smp1_path = write_file(dir.path(), "rv_smp1.elf", &rv_smp1_elf);
    let uart0_smp1 = dir.path().join("smp1_uart0.log");
    let mut opts_smp1 = MachineOptions::default();
    opts_smp1.serials = vec![SerialSpec::File(uart0_smp1.clone())];
    opts_smp1.loaders = vec![LoaderSpec {
        file: rv_smp1_path.clone(),
        addr: None,
        cpu_num: Some(0),
        force_raw: false,
    }];
    let mut m_smp1 =
        machina_platform::build_machine(&root, &target, &opts_smp1, &backends)
            .expect("build hetero-demo default -smp 1");
    assert_eq!(m_smp1.cpus().len(), 1);
    let res_smp1 = run_with_timeout(&mut m_smp1, Duration::from_secs(10));
    assert_eq!(res_smp1.power, Some(PowerRequest::Shutdown));
    drop(m_smp1);
    assert_eq!(fs::read_to_string(&uart0_smp1).unwrap(), "SMP1\n");

    // 4. Boundary checks: `-smp 3` rejected; `-m 256M` fits before UART0
    //    (0x2000_0000), while `-m 257M` overlaps UART0 and fails.
    let mut opts_smp3 = MachineOptions::default();
    opts_smp3.fixups.smp = Some(3);
    assert!(matches!(
        machina_platform::build_machine(&root, &target, &opts_smp3, &backends),
        Err(PlatformError::SmpTooLarge { .. })
    ));

    let mut opts_m256 = MachineOptions::default();
    opts_m256.fixups.memory_size = Some(256 * 1024 * 1024);
    opts_m256.loaders = vec![LoaderSpec {
        file: rv_smp1_path.clone(),
        addr: None,
        cpu_num: Some(0),
        force_raw: false,
    }];
    machina_platform::build_machine(&root, &target, &opts_m256, &backends)
        .expect("hetero-demo -m 256M should succeed");

    let mut opts_m257 = MachineOptions::default();
    opts_m257.fixups.memory_size = Some(257 * 1024 * 1024);
    opts_m257.loaders = vec![LoaderSpec {
        file: rv_smp1_path,
        addr: None,
        cpu_num: Some(0),
        force_raw: false,
    }];
    assert!(matches!(
        machina_platform::build_machine(&root, &target, &opts_m257, &backends),
        Err(PlatformError::MemoryOverlap { .. })
    ));
}

#[test]
fn k230_smp2_enables_little_and_big_clusters_with_big_powered_off() {
    let dir = tempfile::tempdir().expect("tempdir");

    // Little core (cpu0, S-mode via builtin SBI at 0x0000_0000):
    // 1. Calls SBI HSM HART_START(hart=1, start=0x0010_0000, opaque=0).
    // 2. Polls DDR 0x0020_0000 for 0x4242_0000 written by big core (cpu1).
    // 3. Calls SBI SRST system_reset(SHUTDOWN=0, reason=0).
    let mut c0 = Vec::new();
    c0.push(rv_lui(17, 0x485)); // a7 = 0x48534D (EID_HSM)
    c0.push(rv_addi(17, 17, 0x34D));
    c0.push(rv_addi(16, 0, 0)); // a6 = 0 (HART_START)
    c0.push(rv_addi(10, 0, 1)); // a0 = hart 1
    c0.push(rv_lui(11, 0x100)); // a1 = 0x0010_0000
    c0.push(rv_lui(12, 0x12345)); // a2 = opaque 0x1234_5000
    c0.push(0x0000_0073); // ecall

    // Second HART_START while hart 1 is already started must return
    // SBI_ERR_ALREADY_AVAILABLE (-6); store return code at 0x0020_000c.
    c0.push(rv_addi(10, 0, 1));
    c0.push(rv_lui(11, 0x100));
    c0.push(rv_lui(12, 0x99999));
    c0.push(0x0000_0073); // ecall
    c0.push(rv_lui(5, 0x200));
    c0.push(rv_sw(10, 5, 12));
    // Poll 0x0020_0000 for 0x4242_0000
    c0.push(rv_lui(6, 0x42420));
    c0.push(rv_lw(7, 5, 0));
    c0.push(rv_bne(7, 6, -4));
    c0.push(0x0230_000f); // fence r, rw

    // SBI SRST shutdown: a7 = 0x5352_5354, a6 = 0, a0 = 0, a1 = 0
    c0.push(rv_lui(17, 0x53525));
    c0.push(rv_addi(17, 17, 0x354));
    c0.push(rv_addi(16, 0, 0));
    c0.push(rv_addi(10, 0, 0));
    c0.push(rv_addi(11, 0, 0));
    c0.push(0x0000_0073); // ecall
    c0.push(rv_jal(0, 0));
    let c0_elf = make_elf64(243, 0x0000_0000, &insns_to_bytes(&c0));
    let kernel = write_file(dir.path(), "k230_cpu0.elf", &c0_elf);

    // Big core (cpu1, loaded at 0x0010_0000, starts powered OFF until HSM):
    // saves entry a0 (hartid) and a1 (opaque) at 0x0020_0004/0x0020_0008,
    // prints "K230-BIG\n" via SBI legacy console putchar, then writes
    // 0x4242_0000 to DDR 0x0020_0000.
    let mut c1 = Vec::new();
    c1.push(rv_lui(5, 0x200));
    c1.push(rv_sw(10, 5, 4));
    c1.push(rv_sw(11, 5, 8));
    c1.push(rv_addi(17, 0, 1)); // a7 = 1 (LEGACY_CONSOLE_PUTCHAR)
    for &b in b"K230-BIG\n" {
        c1.push(rv_addi(10, 0, i32::from(b)));
        c1.push(0x0000_0073); // ecall
    }
    c1.push(0x0310_000f); // fence rw, w
    c1.push(rv_lui(5, 0x200));
    c1.push(rv_lui(6, 0x42420));
    c1.push(rv_sw(6, 5, 0));
    c1.push(rv_jal(0, 0));
    let c1_elf = make_elf64(243, 0x0010_0000, &insns_to_bytes(&c1));
    let c1_path = write_file(dir.path(), "k230_cpu1.elf", &c1_elf);

    let uart_log = dir.path().join("k230_uart0.log");
    let root = HwRoot::embedded();
    let target = root.resolve_target("k230").expect("k230");
    let mut opts = MachineOptions::default();
    opts.fixups.smp = Some(2);
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(kernel.clone());
    opts.serials = vec![SerialSpec::File(uart_log.clone())];
    opts.loaders = vec![LoaderSpec {
        file: c1_path,
        addr: None,
        cpu_num: Some(1),
        force_raw: false,
    }];
    let backends = RuntimeBackends::new();
    let mut machine =
        machina_platform::build_machine(&root, &target, &opts, &backends)
            .expect("build k230 -smp 2");
    assert_eq!(machine.cpus().len(), 2);
    assert_eq!(machine.boot().cpus[0].power, machina_platform::CpuPower::On);
    assert_eq!(
        machine.boot().cpus[1].power,
        machina_platform::CpuPower::Off
    );
    assert_eq!(machine.boot().cpus[1].entry, 0x0010_0000);
    assert!(machine
        .tree()
        .get_bool(machine.cpus()[1].node, "machina,start-powered-off"));

    let res = run_with_timeout(&mut machine, Duration::from_secs(15));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    // Verify cpu1 received a0=1 (hartid), a1=0x1234_5000 (opaque), and the
    // duplicate HART_START returned SBI_ERR_ALREADY_AVAILABLE (-6).
    let space = machine.address_space();
    assert_eq!(space.read_u32(GPA::new(0x0020_0004)), 1);
    assert_eq!(space.read_u32(GPA::new(0x0020_0008)), 0x1234_5000);
    assert_eq!(space.read_u32(GPA::new(0x0020_000c)) as i32, -6);
    drop(machine);
    assert_eq!(fs::read_to_string(&uart_log).unwrap(), "K230-BIG\n");

    // Selecting cpu1 (which carries machina,start-powered-off) as boot CPU
    // must be rejected cleanly instead of starting all harts powered off.
    let bad_overlay = write_file(
        dir.path(),
        "boot_cpu1.overlay",
        b"/ {\n    chosen {\n        machina,boot-cpu = <&cpu1>;\n    };\n};\n",
    );
    let mut bad_opts = MachineOptions::default();
    bad_opts.fixups.smp = Some(2);
    bad_opts.bios = BiosMode::Builtin;
    bad_opts.kernel = Some(kernel);
    bad_opts.overlays.push(bad_overlay);
    assert!(matches!(
        machina_platform::build_machine(&root, &target, &bad_opts, &backends),
        Err(PlatformError::BootInvalidOptions { .. })
    ));
}

#[test]
fn reboot_rearms_wfi_waker_for_subsequent_wfi() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Program:
    //   1. Call SBI set_timer(now + 10_000) via EID_TIME (0x5449_4D45)
    //      using rdtime (csrr t0, 0xc01) + addi.
    //   2. Enable STIE (bit 5) in sie (0x104) while sstatus.SIE=0.
    //   3. Execute WFI — must block until timer fires, then resume!
    //   4. Call SBI SRST shutdown (pass).
    let mut insns = Vec::new();
    insns.push(rv_csrr(10, 0xc01)); // a0 = time
    insns.push(rv_lui(11, 0x10)); // 65536 ticks (~6.5 ms at 10 MHz)
    insns.push(rv_add(10, 10, 11));
    insns.push(rv_lui(17, 0x54495)); // a7 = 0x54494D45 (EID_TIME)
    insns.push(rv_addi(17, 17, -700)); // 0x54495000 - 0x2bc = 0x54494d44
    insns.push(rv_addi(17, 17, 1)); // 0x54494d45
    insns.push(rv_addi(16, 0, 0)); // FID_SET_TIMER
    insns.push(0x0000_0073); // ecall
    insns.push(rv_addi(12, 0, 1 << 5)); // STIE
    insns.push(rv_csrw(0x104, 12)); // csrw sie, t0
    insns.push(0x1050_0073); // wfi
                             // SBI SRST shutdown (0)
    insns.push(rv_lui(17, 0x53525));
    insns.push(rv_addi(17, 17, 0x354));
    insns.push(rv_addi(16, 0, 0));
    insns.push(rv_addi(10, 0, 0));
    insns.push(rv_addi(11, 0, 0));
    insns.push(0x0000_0073); // ecall
    insns.push(rv_jal(0, 0));

    let elf = make_elf64(243, 0x8000_0000, &insns_to_bytes(&insns));
    let kernel = write_file(dir.path(), "wfi_reboot.elf", &elf);

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let mut opts = MachineOptions::default();
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(kernel);

    let mut machine = machina_platform::build_machine(
        &root,
        &target,
        &opts,
        &RuntimeBackends::new(),
    )
    .expect("build machine");

    // First run completes and stops WfiWaker.
    let r1 = run_with_timeout(&mut machine, Duration::from_secs(10));
    assert_eq!(r1.power, Some(PowerRequest::Shutdown));

    // Reboot: reset_and_reload MUST re-arm WfiWaker so the second run's WFI
    // waits for the timer and reaches SBI Shutdown instead of Halted!
    machine.reset_and_reload(&opts).expect("reset_and_reload");
    let r2 = run_with_timeout(&mut machine, Duration::from_secs(10));
    assert_eq!(r2.power, Some(PowerRequest::Shutdown));
}

#[test]
fn gdb_revokes_memory_access_and_unblocks_pause_on_stop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut insns = Vec::new();
    insns.push(rv_lui(1, 0x00100)); // sifive,test0
    insns.push(rv_lui(2, 0x5));
    insns.push(rv_addi(2, 2, 0x555));
    insns.push(rv_sw(2, 1, 0));
    insns.push(rv_jal(0, 0));
    let elf = make_elf64(243, 0x8000_0000, &insns_to_bytes(&insns));
    let kernel = write_file(dir.path(), "gdb_revoke.elf", &elf);

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let mut opts = MachineOptions::default();
    opts.bios = BiosMode::None;
    opts.kernel = Some(kernel);

    let mut machine = machina_platform::build_machine(
        &root,
        &target,
        &opts,
        &RuntimeBackends::new(),
    )
    .expect("build machine");
    let gdb = Arc::new(machina_system::gdb::GdbState::new());
    gdb.request_resume();
    let mon = Arc::new(machina_core::monitor::MonitorState::new());
    let hooks = machina_platform::RunHooks {
        htif_tohost: Some(0x8000_0003), // unaligned: safely ignored
        monitor_state: Some(Arc::clone(&mon)),
        gdb_state: Some(Arc::clone(&gdb)),
    };
    let res = machine.run_with_hooks(&hooks).expect("run with hooks");
    assert_eq!(res.power, Some(PowerRequest::Shutdown));

    // After run_with_hooks returns, GDB memory access MUST be revoked so no
    // dangling pointer into Machine RAM/AddressSpace remains.
    drop(machine);
    assert_eq!(gdb.read_memory(0x8000_0000, 4), vec![0, 0, 0, 0]);
    assert!(!gdb.write_memory(0x8000_0000, &[1, 2, 3, 4]));
}

#[test]
fn k230_drive_inserts_sd1_card_and_wires_dma_spaces() {
    use machina_hw_riscv::dt::K230PufsDt;
    use machina_hw_sd::dt::SdhciDt;
    use machina_hw_storage::FileBackend;
    use sha2::Digest;

    let dir = tempfile::tempdir().expect("tempdir");
    let kernel = write_file(dir.path(), "dummy.bin", &[0x6f, 0, 0, 0]);
    let root = HwRoot::embedded();
    let target = root.resolve_target("k230").expect("k230");
    let mut opts = MachineOptions::default();
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(kernel);
    opts.fixups.drives.insert(0);

    let mut disk_bytes = vec![0u8; 64 * 512];
    disk_bytes[0..4].copy_from_slice(b"K230");
    let disk_path = write_file(dir.path(), "k230_sd.img", &disk_bytes);
    let mut backends = RuntimeBackends::new();
    backends.drives.push(Arc::new(
        FileBackend::open(&disk_path, false).expect("drive"),
    ));

    let machine =
        machina_platform::build_machine(&root, &target, &opts, &backends)
            .expect("build k230 with drive");

    // sd1 must have an inserted SD card from `-drive`.
    let sd1 = machine.device::<SdhciDt>("/soc/mmc@91581000").expect("sd1");
    assert!(
        sd1.bus().get_inserted(),
        "k230 sd1 must receive -drive card"
    );

    // Verify PUFS DMA reads real guest RAM through its wired DMA space.
    let pufs = machine
        .device::<K230PufsDt>("/soc/pufs@91210000")
        .expect("pufs");
    let space = machine.address_space();
    let msg = b"abc";
    for (i, &b) in msg.iter().enumerate() {
        space.write(GPA::new(0x0010_0000 + i as u64), 1, u64::from(b));
    }
    // Trigger SHA-256 over "abc" via PUFS DMA (base 0x9121_0000):
    // DMA_DSC_CFG_0(0x34)=src, DMA_DSC_CFG_2(0x3c)=len,
    // DMA_DSC_CFG_4(0x44)=HEAD|TAIL, HMAC_CFG(0x818)=0x03 (SHA-256),
    // HMAC_PLEN(0x820)=0, DMA_START(0x20)=1, CRYPTO_DGST_OUT(0x1c0).
    let _ = pufs;
    space.write(GPA::new(0x9121_0034), 4, 0x0010_0000);
    space.write(GPA::new(0x9121_003c), 4, 3);
    space.write(GPA::new(0x9121_0044), 4, 0xc000_0000);
    space.write(GPA::new(0x9121_0818), 4, 0x03);
    space.write(GPA::new(0x9121_0820), 4, 0);
    space.write(GPA::new(0x9121_0020), 4, 1);
    let d0 = space.read(GPA::new(0x9121_01c0), 4) as u32;
    // SHA-256("abc") starts with 0xba7816bf (little-endian word 0xbf1678ba
    // or big-endian 0xba7816bf depending on PUFS endianness); verify full
    // 32-byte digest against Sha256::digest(b"abc").
    let mut digest = [0u8; 32];
    for (i, chunk) in digest.chunks_exact_mut(4).enumerate() {
        let word = space.read(GPA::new(0x9121_01c0 + (i as u64) * 4), 4) as u32;
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    assert_ne!(d0, 0);
    let expected_sha = sha2::Sha256::digest(msg);
    assert_eq!(
        digest.as_slice(),
        expected_sha.as_slice(),
        "PUFS DMA must compute exact SHA-256(\"abc\") from guest RAM"
    );
}

#[test]
fn loongarch_virtio_blk_dma_works_in_low_ram_range() {
    use machina_hw_storage::FileBackend;

    let dir = tempfile::tempdir().expect("tempdir");
    let kernel =
        write_file(dir.path(), "dummy_la.bin", &[0x00, 0x00, 0x40, 0x03]);
    let root = HwRoot::embedded();
    let target = root
        .resolve_target("loongarch64-ref")
        .expect("loongarch64-ref");
    let mut opts = MachineOptions::default();
    opts.kernel = Some(kernel);
    opts.fixups.drives.insert(0);

    let mut disk = vec![0u8; 4096];
    disk[0..8].copy_from_slice(b"LOONGDMA");
    let disk_path = write_file(dir.path(), "la_disk.img", &disk);
    let mut backends = RuntimeBackends::new();
    backends.drives.push(Arc::new(
        FileBackend::open(&disk_path, false).expect("drive"),
    ));

    let machine =
        machina_platform::build_machine(&root, &target, &opts, &backends)
            .expect("build loongarch64-ref with drive");
    let space = machine.address_space();

    // Place VirtIO rings and buffers in LoongArch's LOW RAM window
    // (0x0020_0000..0x0100_0000), well below the largest RAM range at
    // 0x0201_0000.
    let vbase = 0x1000_8000u64;
    let desc_pa = 0x0030_0000u64;
    let avail_pa = 0x0030_1000u64;
    let used_pa = 0x0030_2000u64;
    let hdr_pa = 0x0030_3000u64;
    let data_pa = 0x0030_4000u64;
    let status_pa = 0x0030_5000u64;

    // VirtIO-blk read request header: type=0 (IN), sector=0.
    assert!(space.write_bytes(GPA::new(hdr_pa), &[0u8; 16]));
    assert!(space.write_bytes(GPA::new(status_pa), &[0xffu8]));

    // Build 3-descriptor chain: header (RO), data (WO, 512B), status (WO, 1B).
    let write_desc = |idx: u64, addr: u64, len: u32, flags: u16, next: u16| {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        assert!(space.write_bytes(GPA::new(desc_pa + idx * 16), &raw));
    };
    write_desc(0, hdr_pa, 16, 1, 1); // NEXT
    write_desc(1, data_pa, 512, 1 | 2, 2); // NEXT | WRITE
    write_desc(2, status_pa, 1, 2, 0); // WRITE

    // avail ring: flags=0, idx=1, ring[0]=0.
    assert!(space.write_bytes(GPA::new(avail_pa + 2), &1u16.to_le_bytes()));
    assert!(space.write_bytes(GPA::new(avail_pa + 4), &0u16.to_le_bytes()));
    assert!(space.write_bytes(GPA::new(used_pa + 2), &0u16.to_le_bytes()));

    // Configure VirtIO MMIO queue 0 and notify.
    assert_eq!(space.read_u32(GPA::new(vbase)), 0x7472_6976);
    space.write_u32(GPA::new(vbase + 0x070), 0x7); // ACK | DRIVER | DRIVER_OK
    space.write_u32(GPA::new(vbase + 0x030), 0); // QUEUE_SEL
    space.write_u32(GPA::new(vbase + 0x038), 16); // QUEUE_NUM
    space.write_u32(GPA::new(vbase + 0x080), desc_pa as u32);
    space.write_u32(GPA::new(vbase + 0x084), 0);
    space.write_u32(GPA::new(vbase + 0x090), avail_pa as u32);
    space.write_u32(GPA::new(vbase + 0x094), 0);
    space.write_u32(GPA::new(vbase + 0x0a0), used_pa as u32);
    space.write_u32(GPA::new(vbase + 0x0a4), 0);
    space.write_u32(GPA::new(vbase + 0x044), 1); // QUEUE_READY
    space.write_u32(GPA::new(vbase + 0x050), 0); // QUEUE_NOTIFY

    let mut status = [0xffu8; 1];
    assert!(space.read_bytes(GPA::new(status_pa), &mut status));
    assert_eq!(status[0], 0, "virtio-blk status must be OK");
    let mut readback = [0u8; 8];
    assert!(space.read_bytes(GPA::new(data_pa), &mut readback));
    assert_eq!(&readback, b"LOONGDMA");
}

#[test]
fn start_paused_freezes_before_first_tb_and_monitor_quit_exits_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Guest writes sentinel 0xdead_beef to RAM 0x8001_0000 on its very first
    // instruction, then shuts down. When paused via `-S` (`request_start_paused`)
    // and then quit without resuming, RAM 0x8001_0000 MUST remain 0!
    let mut insns = Vec::new();
    insns.push(rv_lui(1, 0x80010));
    insns.push(rv_lui(2, 0xdeadc));
    insns.push(rv_addi(2, 2, -273)); // 0xdead_beef
    insns.push(rv_sw(2, 1, 0));
    insns.push(rv_lui(3, 0x00100));
    insns.push(rv_lui(4, 0x5));
    insns.push(rv_addi(4, 4, 0x555));
    insns.push(rv_sw(4, 3, 0));
    insns.push(rv_jal(0, 0));
    let elf = make_elf64(243, 0x8000_0000, &insns_to_bytes(&insns));
    let kernel = write_file(dir.path(), "pause_first_tb.elf", &elf);

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let mut opts = MachineOptions::default();
    opts.bios = BiosMode::None;
    opts.kernel = Some(kernel);
    let mut machine = machina_platform::build_machine(
        &root,
        &target,
        &opts,
        &RuntimeBackends::new(),
    )
    .expect("build machine");

    let mon = Arc::new(machina_core::monitor::MonitorState::new());
    mon.request_start_paused();
    let mon_quit = Arc::clone(&mon);
    let quit_thread = std::thread::spawn(move || {
        // Wait until vCPU parks at the pause barrier, then quit.
        let deadline = Instant::now() + Duration::from_secs(5);
        while mon_quit.vm_state() != machina_core::monitor::VmState::Paused {
            assert!(Instant::now() < deadline, "vCPU never paused under -S");
            std::thread::sleep(Duration::from_millis(5));
        }
        mon_quit.request_quit();
    });

    let hooks = machina_platform::RunHooks {
        htif_tohost: None,
        monitor_state: Some(Arc::clone(&mon)),
        gdb_state: None,
    };
    let res = machine.run_with_hooks(&hooks).expect("run paused");
    quit_thread.join().unwrap();
    assert_eq!(res.power, None);
    // Sentinel MUST NOT have been written before pause!
    assert_eq!(
        machine.address_space().read_u32(GPA::new(0x8001_0000)),
        0,
        "-S must freeze CPU before executing the first TB"
    );
}

#[test]
fn exported_builtin_board_runs_directly_via_cli() {
    ensure_machina_built();
    let dir = tempfile::tempdir().expect("tempdir");
    let exported = dir.path().join("my-riscv64");
    let out = Command::new(machina_bin())
        .args(["--export-board", "riscv64-ref"])
        .arg(&exported)
        .output()
        .expect("export-board");
    assert!(
        out.status.success(),
        "export-board failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dump = Command::new(machina_bin())
        .arg("-M")
        .arg(&exported)
        .arg("--dump-dts")
        .output()
        .expect("dump-dts on exported board");
    assert!(
        dump.status.success(),
        "exported board failed -M <dir> --dump-dts: {}",
        String::from_utf8_lossy(&dump.stderr)
    );
    let dts = String::from_utf8_lossy(&dump.stdout);
    assert!(
        dts.contains("riscv,clint0"),
        "missing clint in exported DTS"
    );
}

#[test]
fn sbi_hsm_restart_clears_sv39_mmu_mode() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Hart 0 starts hart 1 at 0x8010_0000 (entry 1):
    //   Entry 1 sets up a minimal Sv39 gigapage identity map at 0x8020_0000
    //   covering 0x8000_0000..0xc000_0000, writes satp = (8 << 60) | PPN,
    //   executes sfence.vma, writes phase1 marker (0x1111_0000) to
    //   0x8030_0000, then calls SBI HSM HART_STOP (a7=0x48534D, a6=1).
    // Hart 0 polls until phase1 marker appears AND hart 1 status == STOPPED,
    //   then restarts hart 1 at 0x8010_1000 (entry 2) with opaque=0xabcd_0000.
    //   Entry 2 verifies csrr(satp) == 0, writes (a1 | 1) to 0x8030_0004,
    //   and halts. Hart 0 verifies marker 2 and shuts down via SBI SRST.
    // Helper: load an unsigned 32-bit page-aligned address (bit 31 may be 1,
    // e.g. 0x8010_0000) into `rd` without RV64 LUI sign-extension.
    let push_addr32 = |buf: &mut Vec<u32>, rd: u32, hi20: u32| {
        buf.push(rv_lui(rd, hi20));
        buf.push(rv_slli(rd, rd, 32));
        // srli rd, rd, 32
        buf.push((32u32 << 20) | (rd << 15) | (5 << 12) | (rd << 7) | 0x13);
    };

    let mut h0 = Vec::new();
    // HART_START(1, 0x8010_0000, 0x5555_0000)
    h0.push(rv_lui(17, 0x485));
    h0.push(rv_addi(17, 17, 0x34D));
    h0.push(rv_addi(16, 0, 0));
    h0.push(rv_addi(10, 0, 1));
    push_addr32(&mut h0, 11, 0x80100);
    h0.push(rv_lui(12, 0x55550));
    h0.push(0x0000_0073); // ecall

    // Poll 0x8030_0000 == 0x1111_0000
    push_addr32(&mut h0, 5, 0x80300);
    h0.push(rv_lui(6, 0x11110));
    h0.push(rv_lw(7, 5, 0));
    h0.push(rv_bne(7, 6, -4));

    // Poll HART_GET_STATUS(1) until a1 == 1 (STOPPED)
    let poll_stop = h0.len();
    h0.push(rv_lui(17, 0x485));
    h0.push(rv_addi(17, 17, 0x34D));
    h0.push(rv_addi(16, 0, 2)); // FID_HART_GET_STATUS
    h0.push(rv_addi(10, 0, 1));
    h0.push(0x0000_0073);
    h0.push(rv_addi(7, 0, 1)); // HSM_STATE_STOPPED
    let back = -(((h0.len() - poll_stop) * 4) as i32);
    h0.push(rv_bne(11, 7, back));

    // Restart hart 1 at 0x8010_1000 with opaque = 0x4321_0000
    h0.push(rv_lui(17, 0x485));
    h0.push(rv_addi(17, 17, 0x34D));
    h0.push(rv_addi(16, 0, 0));
    h0.push(rv_addi(10, 0, 1));
    push_addr32(&mut h0, 11, 0x80101);
    h0.push(rv_lui(12, 0x43210));
    h0.push(0x0000_0073);

    // Poll 0x8030_0004 == 0x4321_0001
    h0.push(rv_lui(6, 0x43210));
    h0.push(rv_addi(6, 6, 1));
    h0.push(rv_lw(7, 5, 4));
    h0.push(rv_bne(7, 6, -4));

    // SBI SRST shutdown
    h0.push(rv_lui(17, 0x53525));
    h0.push(rv_addi(17, 17, 0x354));
    h0.push(rv_addi(16, 0, 0));
    h0.push(rv_addi(10, 0, 0));
    h0.push(rv_addi(11, 0, 0));
    h0.push(0x0000_0073);
    h0.push(rv_jal(0, 0));

    // Entry 1 (0x8010_0000): enable Sv39 identity gigapage at root 0x8020_0000
    // VPN2 for 0x8000_0000 = 2 => PTE at 0x8020_0010.
    // PTE = (0x80000 << 10) | 0xCF (V|R|W|X|A|D) = 0x2000_00cf.
    let mut h1_a = Vec::new();
    push_addr32(&mut h1_a, 5, 0x80200);
    h1_a.push(rv_lui(6, 0x20000));
    h1_a.push(rv_addi(6, 6, 0xcf));
    h1_a.push(rv_sw(6, 5, 16)); // low 32 bits of PTE[2]
    h1_a.push(rv_sw(0, 5, 20)); // high 32 bits = 0

    // satp = (8 << 60) | 0x80200
    h1_a.push(rv_addi(7, 0, 8));
    h1_a.push(rv_slli(7, 7, 60));
    h1_a.push(rv_lui(8, 0x80));
    h1_a.push(rv_addi(8, 8, 0x200));
    h1_a.push(rv_add(7, 7, 8));
    h1_a.push(rv_csrw(0x180, 7)); // csrw satp, t2
    h1_a.push(0x1200_0073); // sfence.vma

    // Write phase1 marker through Sv39 translation
    push_addr32(&mut h1_a, 5, 0x80300);
    h1_a.push(rv_lui(6, 0x11110));
    h1_a.push(rv_sw(6, 5, 0));

    // Call SBI HSM HART_STOP (a7=0x48534D, a6=1)
    h1_a.push(rv_lui(17, 0x485));
    h1_a.push(rv_addi(17, 17, 0x34D));
    h1_a.push(rv_addi(16, 0, 1));
    h1_a.push(0x0000_0073);
    h1_a.push(rv_jal(0, 0));

    // Entry 2 (0x8010_1000): must run in bare mode with satp == 0 and
    // a1 == 0x4321_0000.
    let mut h1_b = Vec::new();
    h1_b.push(rv_csrr(6, 0x180)); // csrr t1, satp
    h1_b.push(rv_bne(6, 0, 0)); // hang if satp != 0
    push_addr32(&mut h1_b, 5, 0x80300);
    h1_b.push(rv_addi(7, 11, 1)); // a1 + 1 = 0x4321_0001
    h1_b.push(rv_sw(7, 5, 4));
    h1_b.push(rv_jal(0, 0));

    let k_path = write_file(
        dir.path(),
        "hsm_sv39_h0.elf",
        &make_elf64(243, 0x8000_0000, &insns_to_bytes(&h0)),
    );
    let e1_path =
        write_file(dir.path(), "hsm_sv39_e1.bin", &insns_to_bytes(&h1_a));
    let e2_path =
        write_file(dir.path(), "hsm_sv39_e2.bin", &insns_to_bytes(&h1_b));

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let mut opts = MachineOptions::default();
    opts.fixups.smp = Some(2);
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(k_path);
    opts.loaders = vec![
        LoaderSpec {
            file: e1_path,
            addr: Some(0x8010_0000),
            cpu_num: None,
            force_raw: true,
        },
        LoaderSpec {
            file: e2_path,
            addr: Some(0x8010_1000),
            cpu_num: None,
            force_raw: true,
        },
    ];
    let mut machine = machina_platform::build_machine(
        &root,
        &target,
        &opts,
        &RuntimeBackends::new(),
    )
    .expect("build riscv64-ref smp2");
    let res = run_with_timeout(&mut machine, Duration::from_secs(15));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    assert_eq!(
        machine.address_space().read_u32(GPA::new(0x8030_0004)),
        0x4321_0001
    );
}

#[test]
fn builtin_sbi_send_ipi_delivers_supervisor_software_interrupt() {
    let dir = tempfile::tempdir().expect("tempdir");

    let push_addr32 = |out: &mut Vec<u32>, rd: u32, hi20: u32| {
        out.push(rv_lui(rd, hi20));
        out.push(rv_slli(rd, rd, 32));
        out.push((32u32 << 20) | (rd << 15) | (5 << 12) | (rd << 7) | 0x13);
    };
    let rv_csrsi = |csr: u32, zimm: u32| -> u32 {
        (csr << 20) | (zimm << 15) | (6 << 12) | 0x73
    };
    let rv_csrci = |csr: u32, zimm: u32| -> u32 {
        (csr << 20) | (zimm << 15) | (7 << 12) | 0x73
    };
    let rv_sret: u32 = 0x1020_0073;
    let rv_wfi: u32 = 0x1050_0073;

    // Hart 0 (S-mode, 0x8000_0000):
    // 1. Start hart 1 at 0x8010_0000 via SBI HSM HART_START.
    // 2. Wait for hart 1 ready flag at 0x8030_0000 == 1.
    // 3. Call SBI IPI SEND_IPI(mask=0b10, base=0) to raise SSI on hart 1.
    // 4. Wait for hart 1 trap handler to record scause low bits at 0x8030_0004.
    // 5. Shutdown via SBI SRST.
    let mut h0 = Vec::new();
    h0.push(rv_lui(17, 0x485));
    h0.push(rv_addi(17, 17, 0x34D)); // EID_HSM
    h0.push(rv_addi(16, 0, 0)); // HART_START
    h0.push(rv_addi(10, 0, 1));
    push_addr32(&mut h0, 11, 0x80100);
    h0.push(rv_addi(12, 0, 0));
    h0.push(0x0000_0073); // ecall

    push_addr32(&mut h0, 5, 0x80300);
    h0.push(rv_addi(6, 0, 1));
    h0.push(rv_lw(7, 5, 0));
    h0.push(rv_bne(7, 6, -4));
    h0.push(0x0230_000f); // fence r, rw

    // SBI IPI SEND_IPI: a7 = 0x735049, a6 = 0, a0 = 0b10, a1 = 0
    h0.push(rv_lui(17, 0x735));
    h0.push(rv_addi(17, 17, 0x049));
    h0.push(rv_addi(16, 0, 0));
    h0.push(rv_addi(10, 0, 0b10));
    h0.push(rv_addi(11, 0, 0));
    h0.push(0x0000_0073); // ecall
    h0.push(rv_sw(10, 5, 12)); // store SBI return status

    // Wait for hart 1 SSI handler to complete (0x8030_0004 != 0).
    h0.push(rv_lw(7, 5, 4));
    h0.push(rv_beq(7, 0, -4));
    h0.push(0x0230_000f); // fence r, rw

    // SBI SRST shutdown
    h0.push(rv_lui(17, 0x53525));
    h0.push(rv_addi(17, 17, 0x354));
    h0.push(rv_addi(16, 0, 0));
    h0.push(rv_addi(10, 0, 0));
    h0.push(rv_addi(11, 0, 0));
    h0.push(0x0000_0073);
    h0.push(rv_jal(0, 0));

    // Hart 1 main (0x8010_0000): install stvec, enable SSIE + sstatus.SIE,
    // publish ready=1, wait in WFI until SSI trap sets 0x8030_0004.
    let mut h1 = Vec::new();
    push_addr32(&mut h1, 5, 0x80101);
    h1.push(rv_csrw(0x105, 5)); // csrw stvec, t0
    h1.push(rv_csrsi(0x104, 2)); // csrsi sie, SSIE (bit 1)
    h1.push(rv_csrsi(0x100, 2)); // csrsi sstatus, SIE (bit 1)
    push_addr32(&mut h1, 5, 0x80300);
    h1.push(rv_addi(6, 0, 1));
    h1.push(rv_sw(6, 5, 0)); // ready = 1
    h1.push(0x0330_000f); // fence rw, rw
                          // Loop WFI while waiting for IPI and eventual shutdown.
    h1.push(rv_wfi);
    h1.push(rv_jal(0, -4));

    // Hart 1 S-mode trap handler (0x8010_1000):
    // Verify scause == (1 << 63) | 1, acknowledge via csrci sip, 2,
    // increment count at 0x8030_0008, store 1 at 0x8030_0004, sret.
    let mut trap = Vec::new();
    trap.push(rv_csrr(28, 0x142)); // csrr t3, scause
    trap.push(rv_csrci(0x144, 2)); // csrci sip, SSIP (bit 1)
    push_addr32(&mut trap, 29, 0x80300);
    trap.push(rv_lw(30, 29, 8));
    trap.push(rv_addi(30, 30, 1));
    trap.push(rv_sw(30, 29, 8));
    // Expected scause: (1 << 63) | 1
    trap.push(rv_addi(31, 0, 1));
    trap.push(rv_slli(31, 31, 63));
    trap.push(rv_addi(31, 31, 1));
    // Store 1 if scause matched, 0xbad otherwise.
    trap.push(rv_bne(28, 31, 12));
    trap.push(rv_addi(30, 0, 1));
    trap.push(rv_jal(0, 8));
    trap.push(rv_addi(30, 0, 0xbad));
    trap.push(rv_sw(30, 29, 4));
    trap.push(0x0330_000f); // fence rw, rw
    trap.push(rv_sret);

    let k_path = write_file(
        dir.path(),
        "sbi_ipi_h0.elf",
        &make_elf64(243, 0x8000_0000, &insns_to_bytes(&h0)),
    );
    let h1_path =
        write_file(dir.path(), "sbi_ipi_h1.bin", &insns_to_bytes(&h1));
    let trap_path =
        write_file(dir.path(), "sbi_ipi_trap.bin", &insns_to_bytes(&trap));

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let mut opts = MachineOptions::default();
    opts.fixups.smp = Some(2);
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(k_path);
    opts.loaders = vec![
        LoaderSpec {
            file: h1_path,
            addr: Some(0x8010_0000),
            cpu_num: None,
            force_raw: true,
        },
        LoaderSpec {
            file: trap_path,
            addr: Some(0x8010_1000),
            cpu_num: None,
            force_raw: true,
        },
    ];
    let mut machine = machina_platform::build_machine(
        &root,
        &target,
        &opts,
        &RuntimeBackends::new(),
    )
    .expect("build riscv64-ref smp2 builtin");
    let res = run_with_timeout(&mut machine, Duration::from_secs(15));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    assert_eq!(machine.address_space().read_u32(GPA::new(0x8030_000c)), 0);
    assert_eq!(
        machine.address_space().read_u32(GPA::new(0x8030_0004)),
        1,
        "hart 1 must receive Supervisor Software Interrupt (cause 1)"
    );
    assert_eq!(
        machine.address_space().read_u32(GPA::new(0x8030_0008)),
        1,
        "clearing sip.SSIP must acknowledge the IPI without re-firing"
    );
}

#[test]
fn builtin_sbi_remote_sfence_vma_flushes_target_hart_tlb() {
    let dir = tempfile::tempdir().expect("tempdir");

    let push_addr32 = |out: &mut Vec<u32>, rd: u32, hi20: u32| {
        out.push(rv_lui(rd, hi20));
        out.push(rv_slli(rd, rd, 32));
        out.push((32u32 << 20) | (rd << 15) | (5 << 12) | (rd << 7) | 0x13);
    };

    // Sv39 shared page tables at 0x8020_0000 (L2), 0x8020_1000 (L1),
    // 0x8020_2000 (L0):
    // - L2[2] identity gigapage 0x8000_0000..0xC000_0000
    // - L2[3] -> L1 -> L0[0] maps VA 0xC000_0000 -> PA 0x8040_0000 (0x1111_0000)
    // - Hart 0 later remaps L0[0] -> PA 0x8040_1000 (0x2222_0000) and calls
    //   SBI RFENCE REMOTE_SFENCE_VMA targeting hart 1.
    // - Hart 1 NEVER runs a local sfence.vma after the remap; it must observe
    //   0x2222_0000 solely because SBI RFENCE flushed its TLB before returning.
    let mut h0 = Vec::new();
    // Populate data pages 0x8040_0000 and 0x8040_1000
    push_addr32(&mut h0, 5, 0x80400);
    h0.push(rv_lui(6, 0x11110));
    h0.push(rv_sw(6, 5, 0));
    push_addr32(&mut h0, 5, 0x80401);
    h0.push(rv_lui(6, 0x22220));
    h0.push(rv_sw(6, 5, 0));

    // L2[2] = (0x80000 << 10) | 0xCF = 0x2000_00cf
    push_addr32(&mut h0, 5, 0x80200);
    h0.push(rv_lui(6, 0x20000));
    h0.push(rv_addi(6, 6, 0xcf));
    h0.push(rv_sw(6, 5, 16));
    h0.push(rv_sw(0, 5, 20));
    // L2[3] = (0x80201 << 10) | 0x01 = 0x2008_0401
    h0.push(rv_lui(6, 0x20080));
    h0.push(rv_addi(6, 6, 0x401));
    h0.push(rv_sw(6, 5, 24));
    h0.push(rv_sw(0, 5, 28));
    // L1[0] at 0x8020_1000 = (0x80202 << 10) | 0x01 = 0x2008_0801
    push_addr32(&mut h0, 5, 0x80201);
    h0.push(rv_lui(6, 0x20081));
    h0.push(rv_addi(6, 6, -0x7ff)); // 0x2008_1000 - 0x7ff = 0x2008_0801
    h0.push(rv_sw(6, 5, 0));
    h0.push(rv_sw(0, 5, 4));
    // L0[0] at 0x8020_2000 = (0x80400 << 10) | 0xCF = 0x2010_00cf
    push_addr32(&mut h0, 5, 0x80202);
    h0.push(rv_lui(6, 0x20100));
    h0.push(rv_addi(6, 6, 0xcf));
    h0.push(rv_sw(6, 5, 0));
    h0.push(rv_sw(0, 5, 4));
    h0.push(0x0330_000f); // fence rw, rw

    // Start hart 1 at 0x8010_0000 via SBI HSM HART_START
    h0.push(rv_lui(17, 0x485));
    h0.push(rv_addi(17, 17, 0x34D));
    h0.push(rv_addi(16, 0, 0));
    h0.push(rv_addi(10, 0, 1));
    push_addr32(&mut h0, 11, 0x80100);
    h0.push(rv_addi(12, 0, 0));
    h0.push(0x0000_0073); // ecall

    // Wait for hart 1 to cache old translation (0x8030_0000 == 0x1111_0000).
    push_addr32(&mut h0, 5, 0x80300);
    h0.push(rv_lui(6, 0x11110));
    h0.push(rv_lw(7, 5, 0));
    h0.push(rv_bne(7, 6, -4));
    h0.push(0x0230_000f); // fence r, rw

    // Remap L0[0] -> PA 0x8040_1000: (0x80401 << 10) | 0xCF = 0x2010_04cf
    push_addr32(&mut h0, 8, 0x80202);
    h0.push(rv_lui(6, 0x20100));
    h0.push(rv_addi(6, 6, 0x4cf));
    h0.push(rv_sw(6, 8, 0));
    h0.push(0x0330_000f); // fence rw, rw

    // Call SBI RFENCE REMOTE_SFENCE_VMA:
    // a7 = 0x5246_4E43, a6 = 1, a0 = 0b10 (hart 1), a1 = 0,
    // a2 = 0xC000_0000, a3 = 0x1000.
    h0.push(rv_lui(17, 0x52465));
    h0.push(rv_addi(17, 17, -0x1bd)); // 0x5246_5000 - 0x1bd = 0x5246_4e43
    h0.push(rv_addi(16, 0, 1));
    h0.push(rv_addi(10, 0, 0b10));
    h0.push(rv_addi(11, 0, 0));
    push_addr32(&mut h0, 12, 0xC0000);
    h0.push(rv_lui(13, 1));
    h0.push(0x0000_0073); // ecall
    h0.push(rv_sw(10, 5, 12)); // store RFENCE return code

    // Release hart 1 to re-read VA 0xC000_0000 without any local sfence.vma.
    h0.push(rv_addi(6, 0, 1));
    h0.push(rv_sw(6, 5, 4));
    h0.push(0x0330_000f); // fence rw, rw

    // Wait for hart 1's post-RFENCE load result at 0x8030_0008 != 0.
    h0.push(rv_lw(7, 5, 8));
    h0.push(rv_beq(7, 0, -4));
    h0.push(0x0230_000f); // fence r, rw

    // SBI SRST shutdown
    h0.push(rv_lui(17, 0x53525));
    h0.push(rv_addi(17, 17, 0x354));
    h0.push(rv_addi(16, 0, 0));
    h0.push(rv_addi(10, 0, 0));
    h0.push(rv_addi(11, 0, 0));
    h0.push(0x0000_0073);
    h0.push(rv_jal(0, 0));

    // Hart 1 (0x8010_0000): enable Sv39, warm TLB on VA 0xC000_0000, signal
    // hart 0, wait for go=1, re-read VA 0xC000_0000 (NO local sfence.vma!).
    let mut h1 = Vec::new();
    h1.push(rv_addi(7, 0, 8));
    h1.push(rv_slli(7, 7, 60));
    h1.push(rv_lui(8, 0x80));
    h1.push(rv_addi(8, 8, 0x200));
    h1.push(rv_add(7, 7, 8));
    h1.push(rv_csrw(0x180, 7)); // csrw satp, t2
    h1.push(0x1200_0073); // initial sfence.vma

    push_addr32(&mut h1, 5, 0x80300);
    push_addr32(&mut h1, 9, 0xC0000);
    h1.push(rv_lw(6, 9, 0)); // warm TLB: reads 0x1111_0000
    h1.push(rv_sw(6, 5, 0));
    h1.push(0x0330_000f); // fence rw, rw

    // Spin until 0x8030_0004 == 1 (while hart 0 updates PTE and calls RFENCE).
    h1.push(rv_lw(7, 5, 4));
    h1.push(rv_beq(7, 0, -4));
    h1.push(0x0230_000f); // fence r, rw

    // Re-read VA 0xC000_0000 without any local sfence.vma.
    h1.push(rv_lw(6, 9, 0));
    h1.push(rv_sw(6, 5, 8));
    h1.push(0x0330_000f); // fence rw, rw
    h1.push(rv_jal(0, 0));

    let k_path = write_file(
        dir.path(),
        "sbi_rfence_h0.elf",
        &make_elf64(243, 0x8000_0000, &insns_to_bytes(&h0)),
    );
    let h1_path =
        write_file(dir.path(), "sbi_rfence_h1.bin", &insns_to_bytes(&h1));

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let mut opts = MachineOptions::default();
    opts.fixups.smp = Some(2);
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(k_path);
    opts.loaders = vec![LoaderSpec {
        file: h1_path,
        addr: Some(0x8010_0000),
        cpu_num: None,
        force_raw: true,
    }];
    let mut machine = machina_platform::build_machine(
        &root,
        &target,
        &opts,
        &RuntimeBackends::new(),
    )
    .expect("build riscv64-ref smp2 rfence");
    let res = run_with_timeout(&mut machine, Duration::from_secs(15));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    assert_eq!(
        machine.address_space().read_u32(GPA::new(0x8030_0000)),
        0x1111_0000
    );
    assert_eq!(machine.address_space().read_u32(GPA::new(0x8030_000c)), 0);
    assert_eq!(
        machine.address_space().read_u32(GPA::new(0x8030_0008)),
        0x2222_0000,
        "target hart must observe remapped page after SBI REMOTE_SFENCE_VMA"
    );
}

#[test]
fn riscv64_ref_builtin_sbi_rfence_flushes_remote_exec_hint() {
    let dir = tempfile::tempdir().expect("tempdir");

    let push_addr32 = |out: &mut Vec<u32>, rd: u32, hi20: u32| {
        out.push(rv_lui(rd, hi20));
        out.push((32u32 << 20) | (rd << 15) | (1 << 12) | (rd << 7) | 0x13);
        out.push((32u32 << 20) | (rd << 15) | (5 << 12) | (rd << 7) | 0x13);
    };
    let rv_jalr = |rd: u32, rs1: u32, imm: i32| -> u32 {
        (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x67
    };

    // Executable code pages:
    // - PA 0x8040_0000: `addi a0, zero, 11; jalr zero, ra, 0`
    // - PA 0x8040_1000: `addi a0, zero, 29; jalr zero, ra, 0`
    // Hart 1 calls VA 0xC000_0000 in a loop while hart 0 remaps L0[0] from
    // 0x8040_0000 to 0x8040_1000 and sends SBI REMOTE_SFENCE_VMA.
    let mut h0 = Vec::new();
    push_addr32(&mut h0, 5, 0x80400);
    h0.push(rv_lui(6, rv_addi(10, 0, 11) >> 12));
    h0.push(rv_addi(6, 6, (rv_addi(10, 0, 11) & 0xfff) as i32));
    h0.push(rv_sw(6, 5, 0));
    let ret_insn = rv_jalr(0, 1, 0);
    h0.push(rv_lui(6, ret_insn >> 12));
    h0.push(rv_addi(6, 6, (ret_insn & 0xfff) as i32));
    h0.push(rv_sw(6, 5, 4));

    push_addr32(&mut h0, 5, 0x80401);
    let insn_29 = rv_addi(10, 0, 29);
    h0.push(rv_lui(6, insn_29 >> 12));
    h0.push(rv_addi(6, 6, (insn_29 & 0xfff) as i32));
    h0.push(rv_sw(6, 5, 0));
    h0.push(rv_lui(6, ret_insn >> 12));
    h0.push(rv_addi(6, 6, (ret_insn & 0xfff) as i32));
    h0.push(rv_sw(6, 5, 4));

    // Sv39 tables at 0x8020_0000 (L2), 0x8020_1000 (L1), 0x8020_2000 (L0).
    push_addr32(&mut h0, 5, 0x80200);
    h0.push(rv_lui(6, 0x20000));
    h0.push(rv_addi(6, 6, 0xcf));
    h0.push(rv_sw(6, 5, 16));
    h0.push(rv_sw(0, 5, 20));
    h0.push(rv_lui(6, 0x20080));
    h0.push(rv_addi(6, 6, 0x401));
    h0.push(rv_sw(6, 5, 24));
    h0.push(rv_sw(0, 5, 28));
    push_addr32(&mut h0, 5, 0x80201);
    h0.push(rv_lui(6, 0x20081));
    h0.push(rv_addi(6, 6, -0x7ff));
    h0.push(rv_sw(6, 5, 0));
    h0.push(rv_sw(0, 5, 4));
    push_addr32(&mut h0, 5, 0x80202);
    h0.push(rv_lui(6, 0x20100));
    h0.push(rv_addi(6, 6, 0xcf));
    h0.push(rv_sw(6, 5, 0));
    h0.push(rv_sw(0, 5, 4));
    h0.push(0x0330_000f); // fence rw, rw

    // Start hart 1 at 0x8010_0000 via SBI HSM HART_START.
    h0.push(rv_lui(17, 0x485));
    h0.push(rv_addi(17, 17, 0x34D));
    h0.push(rv_addi(16, 0, 0));
    h0.push(rv_addi(10, 0, 1));
    push_addr32(&mut h0, 11, 0x80100);
    h0.push(rv_addi(12, 0, 0));
    h0.push(0x0000_0073);

    // Wait for hart 1 to execute old code page (0x8030_0000 == 11).
    push_addr32(&mut h0, 5, 0x80300);
    h0.push(rv_addi(6, 0, 11));
    h0.push(rv_lw(7, 5, 0));
    h0.push(rv_bne(7, 6, -4));
    h0.push(0x0230_000f);

    // Remap VA 0xC000_0000 -> PA 0x8040_1000 and issue SBI REMOTE_SFENCE_VMA.
    push_addr32(&mut h0, 8, 0x80202);
    h0.push(rv_lui(6, 0x20100));
    h0.push(rv_addi(6, 6, 0x4cf));
    h0.push(rv_sw(6, 8, 0));
    h0.push(0x0330_000f);

    h0.push(rv_lui(17, 0x52465));
    h0.push(rv_addi(17, 17, -0x1bd));
    h0.push(rv_addi(16, 0, 1));
    h0.push(rv_addi(10, 0, 0b10));
    h0.push(rv_addi(11, 0, 0));
    push_addr32(&mut h0, 12, 0xC0000);
    h0.push(rv_lui(13, 1));
    h0.push(0x0000_0073);
    h0.push(rv_sw(10, 5, 12));

    // Signal hart 1 to record post-RFENCE execution result.
    h0.push(rv_addi(6, 0, 1));
    h0.push(rv_sw(6, 5, 4));
    h0.push(0x0330_000f);

    // Wait for hart 1 post-RFENCE result at 0x8030_0008 != 0.
    h0.push(rv_lw(7, 5, 8));
    h0.push(rv_beq(7, 0, -4));

    // Shutdown via SBI SRST.
    h0.push(rv_lui(17, 0x53525));
    h0.push(rv_addi(17, 17, 0x354));
    h0.push(rv_addi(16, 0, 0));
    h0.push(rv_addi(10, 0, 0));
    h0.push(rv_addi(11, 0, 0));
    h0.push(0x0000_0073);
    h0.push(rv_jal(0, 0));

    // Hart 1: enable Sv39, repeatedly call VA 0xC000_0000 until signaled,
    // then call VA 0xC000_0000 once more and store the result without any
    // local sfence.vma.
    let mut h1 = Vec::new();
    h1.push(rv_addi(7, 0, 8));
    h1.push((60u32 << 20) | (7 << 15) | (1 << 12) | (7 << 7) | 0x13);
    h1.push(rv_lui(8, 0x80));
    h1.push(rv_addi(8, 8, 0x200));
    h1.push(rv_add(7, 7, 8));
    h1.push(rv_csrw(0x180, 7));
    h1.push(0x1200_0073);

    push_addr32(&mut h1, 5, 0x80300);
    push_addr32(&mut h1, 9, 0xC0000);
    h1.push(rv_jalr(1, 9, 0));
    h1.push(rv_sw(10, 5, 0));
    h1.push(0x0330_000f);

    // Keep executing VA 0xC000_0000 while waiting for 0x8030_0004 != 0 so
    // the remote SFENCE arrives mid-loop with active hints and jump caches.
    h1.push(rv_jalr(1, 9, 0));
    h1.push(rv_lw(7, 5, 4));
    h1.push(rv_beq(7, 0, -8));
    h1.push(0x0230_000f);

    // Final call after hart 0 confirmed SBI REMOTE_SFENCE_VMA returned.
    h1.push(rv_jalr(1, 9, 0));
    h1.push(rv_sw(10, 5, 8));
    h1.push(0x0330_000f);
    h1.push(rv_jal(0, 0));

    let k_path = write_file(
        dir.path(),
        "sbi_rfence_exec_h0.elf",
        &make_elf64(243, 0x8000_0000, &insns_to_bytes(&h0)),
    );
    let h1_path =
        write_file(dir.path(), "sbi_rfence_exec_h1.bin", &insns_to_bytes(&h1));

    let root = HwRoot::embedded();
    let target = root.resolve_target("riscv64-ref").expect("riscv64-ref");
    let mut opts = MachineOptions::default();
    opts.fixups.smp = Some(2);
    opts.bios = BiosMode::Builtin;
    opts.kernel = Some(k_path);
    opts.loaders = vec![LoaderSpec {
        file: h1_path,
        addr: Some(0x8010_0000),
        cpu_num: None,
        force_raw: true,
    }];
    let mut machine = machina_platform::build_machine(
        &root,
        &target,
        &opts,
        &RuntimeBackends::new(),
    )
    .expect("build riscv64-ref smp2 rfence exec");
    let res = run_with_timeout(&mut machine, Duration::from_secs(15));
    assert_eq!(res.power, Some(PowerRequest::Shutdown));
    assert_eq!(machine.address_space().read_u32(GPA::new(0x8030_0000)), 11);
    assert_eq!(machine.address_space().read_u32(GPA::new(0x8030_000c)), 0);
    assert_eq!(
        machine.address_space().read_u32(GPA::new(0x8030_0008)),
        29,
        "target hart must execute remapped code after SBI REMOTE_SFENCE_VMA"
    );
}
