//! End-to-end tests for dynamically assembling and running machines directly
//! from standalone `.dts`/`.dtb` files, bound `--board-root` project folders,
//! and heterogeneous RISC-V + LoongArch devicetrees.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use machina_dt::DtsInput;
use machina_hw_core::dt::PowerRequest;
use machina_platform::{
    build_machine_from_dtb, build_machine_from_dts, HwRoot, LoaderError,
    LoaderSpec, MachineOptions, PlatformError, RuntimeBackends, SerialSpec,
};

use crate::target_bin::{ensure_machina_built, machina_bin};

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
    let res = machine.run().expect("run heterogeneous DTS machine");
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
fn cli_runs_dts_file_and_board_root_project_and_lists_compatibles() {
    ensure_machina_built();

    // 1. `--list-compatibles`
    let compat_out = Command::new(machina_bin())
        .arg("--list-compatibles")
        .output()
        .expect("run --list-compatibles");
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

    let run_out = Command::new(machina_bin())
        .args([
            "-M",
            dts.to_str().unwrap(),
            "-kernel",
            kernel.to_str().unwrap(),
            "-serial",
            &format!("file:{}", serial_out.display()),
            "-nographic",
        ])
        .output()
        .expect("run machina -M custom.dts");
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
    let list_out = Command::new(machina_bin())
        .args(["--board-root", dir.path().to_str().unwrap(), "-M", "?"])
        .output()
        .expect("run -M ?");
    assert!(list_out.status.success());
    let list_stderr = String::from_utf8_lossy(&list_out.stderr);
    assert!(list_stderr.contains("my_demo"), "{list_stderr}");

    // 4. `--board-root <dir> -M my_demo` launches by project name
    let serial_out2 = dir.path().join("cli_uart2.log");
    let root_run = Command::new(machina_bin())
        .args([
            "--board-root",
            dir.path().to_str().unwrap(),
            "-M",
            "my_demo",
            "-kernel",
            kernel.to_str().unwrap(),
            "-serial",
            &format!("file:{}", serial_out2.display()),
            "-nographic",
        ])
        .output()
        .expect("run machina --board-root -M my_demo");
    assert!(
        root_run.status.success(),
        "root run failed: stderr={}",
        String::from_utf8_lossy(&root_run.stderr)
    );
    assert_eq!(
        fs::read_to_string(&serial_out2).expect("read serial2"),
        "CLI DTS OK!\n"
    );

    // 5. `-M <project_dir> --dump-dts` auto-applies `app.overlay`
    fs::write(
        proj.join("app.overlay"),
        "/ { model = \"Applied App Overlay\"; };\n",
    )
    .expect("write app.overlay");
    let dump_out = Command::new(machina_bin())
        .args(["-M", proj.to_str().unwrap(), "--dump-dts"])
        .output()
        .expect("run --dump-dts");
    assert!(
        dump_out.status.success(),
        "dump-dts failed: stderr={}",
        String::from_utf8_lossy(&dump_out.stderr)
    );
    let dump_stdout = String::from_utf8_lossy(&dump_out.stdout);
    assert!(dump_stdout.contains("Applied App Overlay"), "{dump_stdout}");
}
