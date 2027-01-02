//! Centralized regression tests for tracing, symbols, fault injection,
//! stimulus scheduling, and monitor commands.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use machina_core::address::GPA;
use machina_core::monitor::MonitorState;
use machina_core::stimulus::{
    StimulusAction, StimulusQueue, STIMULUS_EVENT_TAG,
};
use machina_core::vtime::{
    VirtualClock, VirtualTimeConfig, DEFAULT_VTIME_FREQ_HZ,
};
use machina_hw_char::uart::Uart16550;
use machina_hw_core::dt::PowerRequest;
use machina_hw_gpio::sifive_gpio::{SiFiveGpio, SiFiveGpioMmio};
use machina_memory::address_space::AddressSpace;
use machina_memory::fault_inject::{
    FaultAction, FaultDirection, FaultInjector, FaultRule,
};
use machina_memory::region::{MemoryRegion, MmioOps};
use machina_monitor::hmp;
use machina_monitor::mmp;
use machina_monitor::service::MonitorService;
use machina_platform::{
    build_machine_from_dts, Machine, MachineOptions, MachineRunResult,
    RuntimeBackends, SerialSpec,
};
use machina_util::symbols::SymbolTable;
use machina_util::trace;
use serde_json::json;

/// Global lock serializing tests that touch shared trace state across crates.
pub(crate) static TRACE_TEST_LOCK: Mutex<()> = Mutex::new(());

/// RAII guard acquiring `TRACE_TEST_LOCK` and resetting trace globals on entry
/// and drop so parallel tests never interfere.
pub(crate) struct TraceTestGuard {
    _lock: MutexGuard<'static, ()>,
}

impl TraceTestGuard {
    pub(crate) fn new(ring_cap: usize) -> Self {
        let lock = TRACE_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        trace::clear_device_trace();
        trace::set_func_trace(false);
        trace::disable_shared_trace();
        trace::clear_events();
        trace::enable_ring_buffer(ring_cap);
        Self { _lock: lock }
    }
}

impl Drop for TraceTestGuard {
    fn drop(&mut self) {
        trace::clear_device_trace();
        trace::set_func_trace(false);
        trace::disable_shared_trace();
        trace::clear_events();
        trace::enable_ring_buffer(0);
    }
}

/// Real register array MMIO device backed by a 16 word array for AddressSpace
/// tracing and fault injection tests.
struct RegArrayMmio {
    words: Mutex<[u64; 16]>,
}

impl RegArrayMmio {
    fn new(init: u64) -> Arc<Self> {
        Arc::new(Self {
            words: Mutex::new([init; 16]),
        })
    }

    fn slot(&self, idx: usize) -> u64 {
        self.words.lock().unwrap()[idx]
    }
}

impl MmioOps for RegArrayMmio {
    fn read(&self, offset: u64, _size: u32) -> u64 {
        let idx = ((offset / 4) as usize) % 16;
        self.words.lock().unwrap()[idx]
    }

    fn write(&self, offset: u64, _size: u32, val: u64) {
        let idx = ((offset / 4) as usize) % 16;
        self.words.lock().unwrap()[idx] = val;
    }
}

fn work_tempdir() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-tmp");
    fs::create_dir_all(&base).expect("create test work directory");
    tempfile::tempdir_in(&base).expect("create temp directory")
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, bytes).expect("write fixture file");
    p
}

/// Builds a valid ELF64 RISC V executable with `.text`, `.shstrtab`,
/// `.strtab`, and `.symtab` sections.
///
/// Each symbol entry is `(name, st_value, st_size, st_info, st_shndx)`.
fn build_elf64_with_symtab(
    entry: u64,
    code: &[u8],
    symbols: &[(&str, u64, u64, u8, u16)],
) -> Vec<u8> {
    let align8 = |v: usize| (v + 7) & !7;
    let text_off: usize = 128;
    let text_end = text_off + code.len();

    let shstrtab: &[u8] = b"\0.text\0.shstrtab\0.strtab\0.symtab\0";
    let shstrtab_off = text_end;
    let shstrtab_end = shstrtab_off + shstrtab.len();

    let mut strtab = vec![0u8];
    let mut name_offsets = Vec::with_capacity(symbols.len());
    for &(name, _, _, _, _) in symbols {
        name_offsets.push(strtab.len() as u32);
        strtab.extend_from_slice(name.as_bytes());
        strtab.push(0);
    }
    let strtab_off = shstrtab_end;
    let strtab_end = strtab_off + strtab.len();

    let symtab_off = align8(strtab_end);
    let sym_count = 1 + symbols.len();
    let symtab_size = sym_count * 24;
    let symtab_end = symtab_off + symtab_size;

    let shoff = align8(symtab_end);
    let total_len = shoff + 5 * 64;
    let mut buf = vec![0u8; total_len];

    // ELF64 header.
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    buf[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[24..32].copy_from_slice(&entry.to_le_bytes());
    buf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    buf[40..48].copy_from_slice(&(shoff as u64).to_le_bytes()); // e_shoff
    buf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    buf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    buf[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
    buf[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
    buf[60..62].copy_from_slice(&5u16.to_le_bytes()); // e_shnum
    buf[62..64].copy_from_slice(&2u16.to_le_bytes()); // e_shstrndx

    // Single PT_LOAD program header at offset 64.
    let ph = &mut buf[64..120];
    ph[0..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    ph[4..8].copy_from_slice(&7u32.to_le_bytes()); // PF_R|W|X
    ph[8..16].copy_from_slice(&(text_off as u64).to_le_bytes());
    ph[16..24].copy_from_slice(&entry.to_le_bytes());
    ph[24..32].copy_from_slice(&entry.to_le_bytes());
    ph[32..40].copy_from_slice(&(code.len() as u64).to_le_bytes());
    ph[40..48].copy_from_slice(&(code.len() as u64).to_le_bytes());
    ph[48..56].copy_from_slice(&4096u64.to_le_bytes());

    // Section payloads.
    buf[text_off..text_end].copy_from_slice(code);
    buf[shstrtab_off..shstrtab_end].copy_from_slice(shstrtab);
    buf[strtab_off..strtab_end].copy_from_slice(&strtab);

    // .symtab entries (entry 0 is STN_UNDEF).
    for (idx, &(_, value, size, info, shndx)) in symbols.iter().enumerate() {
        let off = symtab_off + (idx + 1) * 24;
        buf[off..off + 4].copy_from_slice(&name_offsets[idx].to_le_bytes());
        buf[off + 4] = info;
        buf[off + 5] = 0;
        buf[off + 6..off + 8].copy_from_slice(&shndx.to_le_bytes());
        buf[off + 8..off + 16].copy_from_slice(&value.to_le_bytes());
        buf[off + 16..off + 24].copy_from_slice(&size.to_le_bytes());
    }

    let write_sh = |buf: &mut [u8],
                    index: usize,
                    name: u32,
                    sh_type: u32,
                    flags: u64,
                    addr: u64,
                    offset: usize,
                    size: usize,
                    link: u32,
                    info: u32,
                    align: u64,
                    entsize: u64| {
        let base = shoff + index * 64;
        buf[base..base + 4].copy_from_slice(&name.to_le_bytes());
        buf[base + 4..base + 8].copy_from_slice(&sh_type.to_le_bytes());
        buf[base + 8..base + 16].copy_from_slice(&flags.to_le_bytes());
        buf[base + 16..base + 24].copy_from_slice(&addr.to_le_bytes());
        buf[base + 24..base + 32]
            .copy_from_slice(&(offset as u64).to_le_bytes());
        buf[base + 32..base + 40].copy_from_slice(&(size as u64).to_le_bytes());
        buf[base + 40..base + 44].copy_from_slice(&link.to_le_bytes());
        buf[base + 44..base + 48].copy_from_slice(&info.to_le_bytes());
        buf[base + 48..base + 56].copy_from_slice(&align.to_le_bytes());
        buf[base + 56..base + 64].copy_from_slice(&entsize.to_le_bytes());
    };

    // [1] .text
    write_sh(
        &mut buf,
        1,
        1,
        1, // SHT_PROGBITS
        6, // SHF_ALLOC | SHF_EXECINSTR
        entry,
        text_off,
        code.len(),
        0,
        0,
        4,
        0,
    );
    // [2] .shstrtab
    write_sh(
        &mut buf,
        2,
        7,
        3, // SHT_STRTAB
        0,
        0,
        shstrtab_off,
        shstrtab.len(),
        0,
        0,
        1,
        0,
    );
    // [3] .strtab
    write_sh(
        &mut buf,
        3,
        17,
        3, // SHT_STRTAB
        0,
        0,
        strtab_off,
        strtab.len(),
        0,
        0,
        1,
        0,
    );
    // [4] .symtab
    write_sh(
        &mut buf,
        4,
        25,
        2, // SHT_SYMTAB
        0,
        0,
        symtab_off,
        symtab_size,
        3, // sh_link = .strtab
        1, // sh_info = first non local symbol index
        8,
        24,
    );

    buf
}

fn rv_lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn rv_addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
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

fn rv_jalr(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x67
}

const FUNC_TRACE_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,func-trace-rv64";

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
    watcher.join().expect("join watchdog");
    assert!(
        !timed_out.load(Ordering::Acquire),
        "machine run exceeded {timeout:?}"
    );
    res
}

#[test]
fn symbol_table_parses_elf64_and_rejects_malformed() {
    let code = [0x13u8, 0x00, 0x00, 0x00].repeat(16);
    // STT_FUNC | STB_GLOBAL = 0x12; STT_OBJECT | STB_GLOBAL = 0x11.
    let elf = build_elf64_with_symtab(
        0x8000_0000,
        &code,
        &[
            ("boot_entry", 0x8000_0000, 0x20, 0x12, 1),
            ("helper_add", 0x8000_0020, 0x18, 0x12, 1),
            ("global_data", 0x8000_0038, 0x08, 0x11, 1),
            ("extern_undef", 0x8000_0040, 0x10, 0x12, 0),
        ],
    );

    let mut table =
        SymbolTable::from_elf_bytes(&elf).expect("parse valid ELF64");
    assert_eq!(table.len(), 2);
    assert!(!table.is_empty());

    assert_eq!(table.lookup_exact(0x8000_0000), Some("boot_entry"));
    assert_eq!(table.lookup_exact(0x8000_0020), Some("helper_add"));
    assert_eq!(table.lookup_exact(0x8000_0004), None);
    assert_eq!(table.lookup_exact(0x8000_0038), None);
    assert_eq!(table.lookup_exact(0x8000_0040), None);

    assert_eq!(
        table.lookup_containing(0x8000_0000),
        Some(("boot_entry", 0))
    );
    assert_eq!(
        table.lookup_containing(0x8000_000c),
        Some(("boot_entry", 0x0c))
    );
    assert_eq!(
        table.lookup_containing(0x8000_0028),
        Some(("helper_add", 0x08))
    );
    assert_eq!(table.lookup_containing(0x8000_0038), None);
    assert_eq!(table.lookup_containing(0x7fff_fffc), None);

    table.merge(SymbolTable::from_entries(vec![(
        0x8000_1000,
        0x10,
        "merged_fn".to_string(),
    )]));
    assert_eq!(table.len(), 3);
    assert_eq!(table.lookup_exact(0x8000_1000), Some("merged_fn"));

    // Malformed ELF bytes must fail cleanly.
    assert!(SymbolTable::from_elf_bytes(b"not an elf binary").is_err());
    assert!(SymbolTable::from_elf_bytes(b"\x7fELF\x02\x01").is_err());
}

#[test]
fn address_space_per_device_mmio_tracing() {
    let _guard = TraceTestGuard::new(64);
    let mut root = MemoryRegion::container("root", 0x1000_0000);
    let alpha = RegArrayMmio::new(0x1111_2222);
    let beta = RegArrayMmio::new(0x3333_4444);
    root.add_subregion(
        MemoryRegion::io("dev_alpha", 0x100, alpha),
        GPA::new(0x1000_0000 - 0x10000),
    );
    root.add_subregion(
        MemoryRegion::io("dev_beta", 0x100, beta),
        GPA::new(0x1000_0000 - 0x20000),
    );
    let aspace = AddressSpace::new(root);
    let alpha_base = 0x1000_0000 - 0x10000;
    let beta_base = 0x1000_0000 - 0x20000;

    // Trace only dev_alpha.
    trace::enable_device_trace("dev_alpha");
    assert!(trace::device_trace_enabled());
    assert!(trace::is_device_traced("dev_alpha"));
    assert!(!trace::is_device_traced("dev_beta"));
    assert_eq!(trace::list_traced_devices(), vec!["dev_alpha"]);

    aspace.write(GPA::new(alpha_base + 0x04), 4, 0xabcd_ef01);
    let got = aspace.read(GPA::new(alpha_base + 0x04), 4);
    assert_eq!(got, 0xabcd_ef01);
    aspace.write(GPA::new(beta_base + 0x08), 4, 0x5555_6666);
    let _ = aspace.read(GPA::new(beta_base + 0x08), 4);

    let events: Vec<String> = trace::recent_events(64)
        .into_iter()
        .filter(|e| e.contains("dev=dev_alpha") || e.contains("dev=dev_beta"))
        .collect();
    assert_eq!(events.len(), 2, "events={events:?}");
    assert!(events[0].contains("DEV_MMIO W dev=dev_alpha"));
    assert!(events[0].contains("off=0x4 size=4 val=0x00000000abcdef01"));
    assert!(events[1].contains("DEV_MMIO R dev=dev_alpha"));
    assert!(events[1].contains("off=0x4 size=4 val=0x00000000abcdef01"));

    // Wildcard "*" traces both devices.
    trace::clear_events();
    trace::enable_device_trace("*");
    let _ = aspace.read(GPA::new(alpha_base), 4);
    let _ = aspace.read(GPA::new(beta_base), 4);
    let all_events: Vec<String> = trace::recent_events(64)
        .into_iter()
        .filter(|e| e.contains("dev=dev_alpha") || e.contains("dev=dev_beta"))
        .collect();
    assert_eq!(all_events.len(), 2, "all_events={all_events:?}");
    assert!(all_events[0].contains("dev=dev_alpha"));
    assert!(all_events[1].contains("dev=dev_beta"));

    // Disabling "*" leaves dev_alpha enabled; clear removes everything.
    trace::disable_device_trace("*");
    assert!(trace::is_device_traced("dev_alpha"));
    assert!(!trace::is_device_traced("dev_beta"));
    trace::clear_device_trace();
    assert!(!trace::device_trace_enabled());
    assert!(trace::list_traced_devices().is_empty());
}

#[test]
fn address_space_fault_injector_rules() {
    let _guard = TraceTestGuard::new(64);
    let mut root = MemoryRegion::container("root", 0x1000_0000);
    let backing = RegArrayMmio::new(0x0000_1234);
    root.add_subregion(
        MemoryRegion::io(
            "sensor0",
            0x100,
            Arc::clone(&backing) as Arc<dyn MmioOps>,
        ),
        GPA::new(0x0100_0000),
    );
    let aspace = AddressSpace::new(root);
    let inj = aspace.fault_injector();

    // ForceRead on offset 0x00 only; offset 0x04 remains unaffected.
    let id_force = inj.add_rule(FaultRule {
        id: 0,
        device: "sensor0".to_string(),
        offset: Some(0x00),
        offset_end: None,
        direction: FaultDirection::Read,
        action: FaultAction::ForceRead(0xdead_beef),
        skip_hits: 0,
        max_triggers: None,
    });
    assert_eq!(aspace.read(GPA::new(0x0100_0000), 4), 0xdead_beef);
    assert_eq!(aspace.read(GPA::new(0x0100_0004), 4), 0x0000_1234);
    assert!(inj.remove_rule(id_force));
    assert_eq!(aspace.read(GPA::new(0x0100_0000), 4), 0x0000_1234);

    // XorRead with skip_hits=1 and max_triggers=2.
    let _ = inj.add_rule(FaultRule {
        id: 0,
        device: "sensor*".to_string(),
        offset: Some(0x04),
        offset_end: Some(0x08),
        direction: FaultDirection::Read,
        action: FaultAction::XorRead(0x00ff),
        skip_hits: 1,
        max_triggers: Some(2),
    });
    // Hit 0 skipped.
    assert_eq!(aspace.read(GPA::new(0x0100_0004), 4), 0x0000_1234);
    // Hit 1 and 2 triggered.
    assert_eq!(aspace.read(GPA::new(0x0100_0004), 4), 0x0000_1234 ^ 0x00ff);
    assert_eq!(aspace.read(GPA::new(0x0100_0008), 4), 0x0000_1234 ^ 0x00ff);
    // Hit 3 exhausted.
    assert_eq!(aspace.read(GPA::new(0x0100_0004), 4), 0x0000_1234);

    // DropWrite prevents backing store mutation and emits diagnostic.
    inj.clear();
    let _ = inj.add_rule(FaultRule {
        id: 0,
        device: "sensor0".to_string(),
        offset: Some(0x0c),
        offset_end: None,
        direction: FaultDirection::Write,
        action: FaultAction::DropWrite,
        skip_hits: 0,
        max_triggers: Some(1),
    });
    trace::clear_events();
    aspace.write(GPA::new(0x0100_000c), 4, 0x9999_8888);
    assert_eq!(backing.slot(3), 0x0000_1234);
    let diag: Vec<String> = trace::recent_events(64)
        .into_iter()
        .filter(|l| l.contains("dev=sensor0"))
        .collect();
    assert!(
        diag.iter().any(|l| l.contains("fault_drop_write")),
        "diag={diag:?}"
    );
    // Next write succeeds because max_triggers=1 was exhausted.
    aspace.write(GPA::new(0x0100_000c), 4, 0x9999_8888);
    assert_eq!(backing.slot(3), 0x9999_8888);

    // XorWrite flips bits before reaching the device.
    inj.clear();
    let _ = inj.add_rule(FaultRule {
        id: 0,
        device: "sensor0".to_string(),
        offset: Some(0x10),
        offset_end: None,
        direction: FaultDirection::Write,
        action: FaultAction::XorWrite(0x0f0f),
        skip_hits: 0,
        max_triggers: None,
    });
    aspace.write(GPA::new(0x0100_0010), 4, 0x1010);
    assert_eq!(backing.slot(4), 0x1010 ^ 0x0f0f);

    inj.clear();
    assert!(!inj.is_active());
    assert!(inj.list_rules().is_empty());
}

#[test]
fn stimulus_queue_ordering_drain_and_virtual_clock_events() {
    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let queue = StimulusQueue::new();
    queue.attach_virtual_clock(Arc::clone(&clock));

    let ps_100 = VirtualClock::ps_for_ticks(100, DEFAULT_VTIME_FREQ_HZ);
    let ps_300 = VirtualClock::ps_for_ticks(300, DEFAULT_VTIME_FREQ_HZ);
    let ps_500 = VirtualClock::ps_for_ticks(500, DEFAULT_VTIME_FREQ_HZ);

    let id_late = queue.schedule_at_tick(
        300,
        DEFAULT_VTIME_FREQ_HZ,
        StimulusAction::Message {
            target: "bus0".to_string(),
            payload: vec![3],
        },
    );
    let id_first = queue.schedule_at_tick(
        100,
        DEFAULT_VTIME_FREQ_HZ,
        StimulusAction::UartRx {
            serial: 0,
            bytes: b"A".to_vec(),
        },
    );
    let id_second = queue.schedule_at_tick(
        100,
        DEFAULT_VTIME_FREQ_HZ,
        StimulusAction::GpioPin {
            device: "gpio0".to_string(),
            pin: 2,
            level: true,
        },
    );
    assert_eq!(queue.pending_len(), 3);
    assert_eq!(queue.next_ps(), Some(ps_100));
    assert_eq!(clock.next_event_ps(), Some(ps_100));

    // Warp virtual clock to the earliest stimulus event.
    assert_eq!(clock.warp_to_next_event(), Some(ps_100));
    let due = queue.drain_due(clock.now_ps());
    assert_eq!(due.len(), 2);
    assert_eq!(due[0].id, id_first);
    assert_eq!(due[1].id, id_second);

    // Remaining event at tick 300 is still queued on VirtualClock.
    assert_eq!(queue.pending_len(), 1);
    assert_eq!(queue.next_ps(), Some(ps_300));
    assert_eq!(clock.next_event_ps(), Some(ps_300));

    assert_eq!(clock.warp_to_next_event(), Some(ps_300));
    let due2 = queue.drain_due(clock.now_ps());
    assert_eq!(due2.len(), 1);
    assert_eq!(due2[0].id, id_late);
    assert_eq!(queue.pending_len(), 0);
    assert_eq!(clock.next_event_ps(), None);

    // Clear removes pending events and cancels entries on EventQueue.
    let _ = queue.schedule_at_tick(
        500,
        DEFAULT_VTIME_FREQ_HZ,
        StimulusAction::UartRx {
            serial: 0,
            bytes: b"Z".to_vec(),
        },
    );
    assert_eq!(clock.next_event_ps(), Some(ps_500));
    queue.clear();
    assert_eq!(queue.pending_len(), 0);
    assert_eq!(clock.next_event_ps(), None);
    assert_eq!(clock.event_queue().cancel_by_tag(STIMULUS_EVENT_TAG), 0);
}

#[test]
fn monitor_hmp_and_mmp_observability_fault_and_stimulus_commands() {
    let _guard = TraceTestGuard::new(128);

    // Real backing hardware: AddressSpace, Uart16550, SiFiveGpio, VirtualClock,
    // and StimulusQueue.
    let mut root = MemoryRegion::container("root", 0x1000_0000);
    let reg_dev = RegArrayMmio::new(0x1234_5678);
    root.add_subregion(
        MemoryRegion::io(
            "timer0",
            0x100,
            Arc::clone(&reg_dev) as Arc<dyn MmioOps>,
        ),
        GPA::new(0x0200_0000),
    );
    let aspace = AddressSpace::new(root);
    let fault_inj: Arc<FaultInjector> = aspace.fault_injector();

    let uart = Arc::new(Uart16550::new_named("uart0"));
    let gpio = Arc::new(SiFiveGpio::new_named("gpio0"));
    let gpio_mmio = SiFiveGpioMmio(Arc::clone(&gpio));
    gpio_mmio.write(0x004, 4, 1 << 3); // INPUT_EN pin 3

    let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig {
        cpu_freq_hz: DEFAULT_VTIME_FREQ_HZ,
        ..VirtualTimeConfig::default()
    }));
    vclock.advance_by_insns(42);
    let stim = Arc::new(StimulusQueue::new());
    stim.attach_virtual_clock(Arc::clone(&vclock));

    let state = Arc::new(MonitorState::new());
    let mut service = MonitorService::new(state);
    service.set_fault_injector(Arc::clone(&fault_inj));
    service.set_stimulus_queue(Arc::clone(&stim));
    service.set_virtual_clock(Arc::clone(&vclock));
    let uart_for_cb = Arc::clone(&uart);
    service.set_uart_injector(Arc::new(move |idx, bytes| {
        if idx != 0 {
            return Err(format!("unknown serial{idx}"));
        }
        for &b in bytes {
            uart_for_cb.receive(b);
        }
        Ok(())
    }));
    let gpio_for_cb = Arc::clone(&gpio);
    service.set_gpio_injector(Arc::new(move |dev, pin, level| {
        if dev != "gpio0" {
            return Err(format!("unknown gpio {dev}"));
        }
        gpio_for_cb.set_input(pin as usize, level);
        Ok(())
    }));
    let svc = Arc::new(Mutex::new(service));

    // HMP: trace-device, trace-funcs, trace-log, info vtime.
    let out = hmp::handle_line("info vtime", &svc).unwrap();
    assert!(out.contains("ticks=42 insns=42"), "{out}");

    let out = hmp::handle_line("trace-device add timer0", &svc).unwrap();
    assert!(out.contains("added 'timer0'"), "{out}");
    let out = hmp::handle_line("trace-device list", &svc).unwrap();
    assert!(out.contains("timer0"), "{out}");

    let _ = aspace.read(GPA::new(0x0200_0000), 4);
    let out = hmp::handle_line("trace-log 32", &svc).unwrap();
    assert!(out.contains("DEV_MMIO R dev=timer0"), "{out}");

    let out = hmp::handle_line("trace-funcs on", &svc).unwrap();
    assert!(out.contains("trace-funcs: on"), "{out}");
    assert!(trace::func_trace_enabled());
    let out = hmp::handle_line("trace-funcs off", &svc).unwrap();
    assert!(out.contains("trace-funcs: off"), "{out}");
    assert!(!trace::func_trace_enabled());

    // HMP: inject-fault mutates real AddressSpace MMIO reads.
    let out =
        hmp::handle_line("inject-fault timer0 0x0 read force:0xcafe", &svc)
            .unwrap();
    assert!(out.contains("added rule #1"), "{out}");
    assert_eq!(aspace.read(GPA::new(0x0200_0000), 4), 0xcafe);
    let out = hmp::handle_line("inject-fault list", &svc).unwrap();
    assert!(out.contains("dev=timer0"), "{out}");
    let out = hmp::handle_line("inject-fault remove 1", &svc).unwrap();
    assert!(out.contains("removed rule #1"), "{out}");
    assert_eq!(aspace.read(GPA::new(0x0200_0000), 4), 0x1234_5678);

    // HMP: inject-uart, inject-uart-at, inject-gpio, inject-gpio-at.
    let out = hmp::handle_line("inject-uart 0 hi\\n", &svc).unwrap();
    assert!(out.contains("sent 3 bytes"), "{out}");
    assert_eq!(uart.read(0), b'h');
    assert_eq!(uart.read(0), b'i');
    assert_eq!(uart.read(0), b'\n');

    let out = hmp::handle_line("inject-uart-at 500 0 ok", &svc).unwrap();
    assert!(out.contains("at tick 500"), "{out}");
    assert_eq!(stim.pending_len(), 1);

    let out = hmp::handle_line("inject-gpio gpio0 3 1", &svc).unwrap();
    assert!(out.contains("pin 3 = 1"), "{out}");
    assert_eq!(gpio_mmio.read(0x000, 4), 1 << 3);

    let out = hmp::handle_line("inject-gpio-at 700 gpio0 3 0", &svc).unwrap();
    assert!(out.contains("at tick 700"), "{out}");
    assert_eq!(stim.pending_len(), 2);

    // MMP: JSON protocol equivalents.
    let resp = mmp::dispatch_with_args("query-vtime", &json!({}), &svc);
    assert_eq!(resp["return"]["enabled"], true);
    assert_eq!(resp["return"]["ticks"], 42);

    let resp = mmp::dispatch_with_args(
        "trace-device",
        &json!({"action": "clear"}),
        &svc,
    );
    assert!(resp["return"].is_object());
    let resp = mmp::dispatch_with_args(
        "trace-device",
        &json!({"action": "all"}),
        &svc,
    );
    assert!(resp["return"].is_object());
    let resp = mmp::dispatch_with_args(
        "trace-device",
        &json!({"action": "list"}),
        &svc,
    );
    assert_eq!(resp["return"]["devices"], json!(["*"]));

    let resp =
        mmp::dispatch_with_args("trace-funcs", &json!({"enabled": true}), &svc);
    assert_eq!(resp["return"]["enabled"], true);
    let resp =
        mmp::dispatch_with_args("trace-funcs", &json!({"action": "off"}), &svc);
    assert_eq!(resp["return"]["enabled"], false);

    let resp = mmp::dispatch_with_args("trace-log", &json!({"limit": 4}), &svc);
    assert!(resp["return"]["events"].is_array());

    let resp = mmp::dispatch_with_args(
        "inject-fault",
        &json!({
            "device": "timer0",
            "offset": "0x0",
            "direction": "read",
            "action": "xor:0xff"
        }),
        &svc,
    );
    let rule_id = resp["return"]["id"].as_u64().expect("rule id");
    assert_eq!(aspace.read(GPA::new(0x0200_0000), 4), 0x1234_5678 ^ 0xff);
    let resp =
        mmp::dispatch_with_args("inject-fault", &json!({"op": "list"}), &svc);
    assert_eq!(resp["return"]["rules"].as_array().unwrap().len(), 1);
    let resp = mmp::dispatch_with_args(
        "inject-fault",
        &json!({"op": "remove", "id": rule_id}),
        &svc,
    );
    assert_eq!(resp["return"]["removed"], true);
    let resp =
        mmp::dispatch_with_args("inject-fault", &json!({"op": "clear"}), &svc);
    assert!(resp["return"].is_object());

    let resp = mmp::dispatch_with_args(
        "inject-uart",
        &json!({"serial": 0, "text": "Z"}),
        &svc,
    );
    assert!(resp["return"].is_object());
    assert_eq!(uart.read(0), b'Z');

    let resp = mmp::dispatch_with_args(
        "inject-gpio",
        &json!({"device": "gpio0", "pin": 3, "level": 0}),
        &svc,
    );
    assert!(resp["return"].is_object());
    assert_eq!(gpio_mmio.read(0x000, 4), 0);

    let resp = mmp::dispatch_with_args(
        "inject-uart-at",
        &json!({"tick": 900, "serial": 0, "text": "Q"}),
        &svc,
    );
    assert!(resp["return"]["id"].is_u64());
    let resp = mmp::dispatch_with_args(
        "inject-gpio-at",
        &json!({"tick": 950, "device": "gpio0", "pin": 3, "level": true}),
        &svc,
    );
    assert!(resp["return"]["id"].is_u64());
    assert_eq!(stim.pending_len(), 4);

    // MMP inject-fault rejects negative/float offsets and reversed ranges.
    let err_neg = mmp::dispatch_with_args(
        "inject-fault",
        &json!({
            "device": "timer0",
            "offset": -4,
            "direction": "read",
            "action": "force:0x1"
        }),
        &svc,
    );
    assert_eq!(err_neg["error"]["class"], "GenericError");

    let err_float = mmp::dispatch_with_args(
        "inject-fault",
        &json!({
            "device": "timer0",
            "offset": 1.5,
            "direction": "read",
            "action": "force:0x1"
        }),
        &svc,
    );
    assert_eq!(err_float["error"]["class"], "GenericError");

    let err_end_lt = mmp::dispatch_with_args(
        "inject-fault",
        &json!({
            "device": "timer0",
            "offset": 16,
            "offset_end": 8,
            "direction": "read",
            "action": "force:0x1"
        }),
        &svc,
    );
    assert_eq!(err_end_lt["error"]["class"], "GenericError");

    let err_end_neg = mmp::dispatch_with_args(
        "inject-fault",
        &json!({
            "device": "timer0",
            "offset": 0,
            "offset_end": -1,
            "direction": "read",
            "action": "force:0x1"
        }),
        &svc,
    );
    assert_eq!(err_end_neg["error"]["class"], "GenericError");
    assert!(fault_inj.list_rules().is_empty());
}

#[test]
fn elf_function_tracing_during_full_system_cpu_execution() {
    let _guard = TraceTestGuard::new(8192);
    let dir = work_tempdir();
    let dts = write_file(dir.path(), "func_rv.dts", FUNC_TRACE_DTS.as_bytes());

    // main_fn at 0x8000_0000 calls leaf_fn at 0x8000_0020 and shuts down.
    let main_insns = [
        rv_jal(1, 0x20),      // 0x00: jal ra, leaf_fn (+0x20)
        rv_lui(3, 0x20010),   // 0x04: x3 = 0x2001_0000 (sifive,test0)
        rv_lui(4, 0x5),       // 0x08
        rv_addi(4, 4, 0x555), // 0x0c: x4 = 0x5555
        rv_sw(4, 3, 0),       // 0x10: shutdown
        rv_jal(0, 0),         // 0x14: halt loop
    ];
    let leaf_insns = [
        rv_addi(10, 10, 1), // 0x20: a0 += 1
        rv_jalr(0, 1, 0),   // 0x24: ret
    ];

    let mut code = vec![0u8; 0x28];
    for (idx, insn) in main_insns.iter().enumerate() {
        code[idx * 4..idx * 4 + 4].copy_from_slice(&insn.to_le_bytes());
    }
    for (idx, insn) in leaf_insns.iter().enumerate() {
        let off = 0x20 + idx * 4;
        code[off..off + 4].copy_from_slice(&insn.to_le_bytes());
    }

    let elf = build_elf64_with_symtab(
        0x8000_0000,
        &code,
        &[
            ("main_fn", 0x8000_0000, 0x18, 0x12, 1),
            ("leaf_fn", 0x8000_0020, 0x08, 0x12, 1),
        ],
    );
    let kernel = write_file(dir.path(), "func_trace.elf", &elf);
    let symtab = Arc::new(
        SymbolTable::from_elf_bytes(&elf).expect("parse guest ELF symbols"),
    );

    let run_guest = |enable_trace: bool| -> Vec<String> {
        trace::clear_events();
        trace::set_func_trace(enable_trace);

        let opts = MachineOptions {
            kernel: Some(kernel.clone()),
            serials: vec![SerialSpec::Null],
            symbol_table: Some(Arc::clone(&symtab)),
            ..MachineOptions::default()
        };

        let backends = RuntimeBackends::new();
        let mut machine = build_machine_from_dts(&dts, None, &opts, &backends)
            .expect("build machine");
        let res = run_with_timeout(&mut machine, Duration::from_secs(10));
        assert_eq!(res.power, Some(PowerRequest::Shutdown));
        trace::recent_events(8192)
            .into_iter()
            .filter(|line| line.starts_with("FUNC "))
            .collect()
    };

    let traced = run_guest(true);
    assert!(
        traced.iter().any(|l| l.contains("sym=main_fn")),
        "expected main_fn in FUNC trace: {traced:?}"
    );
    assert!(
        traced.iter().any(|l| l.contains("sym=leaf_fn")),
        "expected leaf_fn in FUNC trace: {traced:?}"
    );

    let untraced = run_guest(false);
    assert!(
        untraced.is_empty(),
        "expected zero FUNC trace entries when disabled, got {untraced:?}"
    );
}

#[test]
fn monitor_timed_injections_require_active_virtual_clock() {
    let state = Arc::new(MonitorState::new());
    let mut service = MonitorService::new(state);
    let stim = Arc::new(StimulusQueue::new());
    service.set_stimulus_queue(Arc::clone(&stim));
    let svc = Arc::new(Mutex::new(service));

    let hmp_uart = hmp::handle_line("inject-uart-at 500 0 hi", &svc).unwrap();
    assert!(hmp_uart.contains("virtual clock not active"), "{hmp_uart}");

    let hmp_gpio =
        hmp::handle_line("inject-gpio-at 700 gpio0 1 1", &svc).unwrap();
    assert!(hmp_gpio.contains("virtual clock not active"), "{hmp_gpio}");

    let mmp_uart = mmp::dispatch_with_args(
        "inject-uart-at",
        &json!({"tick": 500, "serial": 0, "text": "hi"}),
        &svc,
    );
    assert_eq!(mmp_uart["error"]["class"], "GenericError");

    let mmp_gpio = mmp::dispatch_with_args(
        "inject-gpio-at",
        &json!({"tick": 700, "device": "gpio0", "pin": 1, "level": true}),
        &svc,
    );
    assert_eq!(mmp_gpio["error"]["class"], "GenericError");
    assert_eq!(stim.pending_len(), 0);
}
