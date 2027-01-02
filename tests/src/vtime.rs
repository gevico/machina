//! Centralized regression tests for deterministic virtual time execution.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use machina_core::vtime::{
    QuantumScheduler, VirtualClock, VirtualTimeConfig, DEFAULT_VTIME_FREQ_HZ,
};
use machina_core::wfi::WfiWaker;
use machina_hw_core::dt::PowerRequest;
use machina_hw_core::irq::{IrqLine, IrqSink};
use machina_hw_intc::aclint::Aclint;
use machina_platform::{
    build_machine_from_dts, Machine, MachineOptions, MachineRunResult,
    RuntimeBackends, SerialSpec,
};

struct TestIrqSink {
    level: AtomicBool,
}

impl TestIrqSink {
    fn new() -> Self {
        Self {
            level: AtomicBool::new(false),
        }
    }

    fn level(&self) -> bool {
        self.level.load(Ordering::Acquire)
    }
}

impl IrqSink for TestIrqSink {
    fn set_irq(&self, _irq: u32, level: bool) {
        self.level.store(level, Ordering::Release);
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

fn make_elf64_riscv(entry: u64, payload: &[u8]) -> Vec<u8> {
    let header_len: usize = 64 + 56;
    let mut buf = vec![0u8; header_len + payload.len()];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    buf[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[24..32].copy_from_slice(&entry.to_le_bytes());
    buf[32..40].copy_from_slice(&64u64.to_le_bytes());
    buf[52..54].copy_from_slice(&64u16.to_le_bytes());
    buf[54..56].copy_from_slice(&56u16.to_le_bytes());
    buf[56..58].copy_from_slice(&1u16.to_le_bytes());

    let ph = &mut buf[64..120];
    ph[0..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    ph[4..8].copy_from_slice(&7u32.to_le_bytes()); // PF_R|W|X
    ph[8..16].copy_from_slice(&(header_len as u64).to_le_bytes());
    ph[16..24].copy_from_slice(&entry.to_le_bytes());
    ph[24..32].copy_from_slice(&entry.to_le_bytes());
    ph[32..40].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    ph[40..48].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    ph[48..56].copy_from_slice(&4096u64.to_le_bytes());

    buf[header_len..].copy_from_slice(payload);
    buf
}

fn rv_lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn rv_auipc(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x17
}

fn rv_addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn rv_add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}

fn rv_ld(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20)
        | (rs1 << 15)
        | (3 << 12)
        | (rd << 7)
        | 0x03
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

fn rv_sd(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xfff;
    ((imm >> 5) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (3 << 12)
        | ((imm & 0x1f) << 7)
        | 0x23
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

fn rv_csrrw(rd: u32, csr: u32, rs1: u32) -> u32 {
    ((csr & 0xfff) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73
}

fn rv_csrrs(rd: u32, csr: u32, rs1: u32) -> u32 {
    ((csr & 0xfff) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x73
}

const RV_WFI: u32 = 0x1050_0073;
const RV_MRET: u32 = 0x3020_0073;

const VTIME_RV_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,vtime-rv64";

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
        timebase-frequency = <10000000>;

        cpu0: cpu@0 {
            device_type = "cpu";
            compatible = "riscv";
            reg = <0>;
            riscv,isa = "rv64imafdc_zicsr";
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

        clint@2000000 {
            compatible = "riscv,clint0";
            interrupts-extended = <&cpu0_intc 7 &cpu0_intc 3>;
            reg = <0x0 0x02000000 0x0 0x10000>;
        };

        uart0: serial@10000000 {
            compatible = "ns16550a";
            reg = <0x0 0x10000000 0x0 0x100>;
        };

        test0: test@100000 {
            compatible = "sifive,test0";
            reg = <0x0 0x00100000 0x0 0x1000>;
        };
    };
};
"#;

fn run_machine_with_timeout(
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
    let res = machine.run().expect("run virtual time machine");
    done.store(true, Ordering::Release);
    watcher.join().expect("join watchdog");
    assert!(
        !timed_out.load(Ordering::Acquire),
        "machine exceeded timeout of {timeout:?}"
    );
    res
}

/// Builds a RISC V M mode guest that arms ACLINT mtimecmp for +50_000_000
/// ticks (5 virtual seconds), parks in WFI until the timer interrupt prints
/// 'T', repeats twice, prints 'D', and shuts down via sifive,test0.
fn build_timer_wfi_guest() -> Vec<u8> {
    // x5 = trap handler at 0x8000_0100 via auipc + addi (avoids RV64 sign ext).
    // x8 = 0x0200_4000 (mtimecmp0), x9 = 0x0200_C000 (mtime at -8(x9)).
    // x18 = 0x1000_0000 (uart0), x19 = 50_000_000 = 0x02FA_F080.
    // x20 = trap counter (0), x21 = target traps (2).
    let mut main_insns = vec![
        rv_auipc(5, 0),
        rv_addi(5, 5, 0x100),
        rv_csrrw(0, 0x305, 5), // mtvec = 0x8000_0100
        rv_lui(8, 0x02004),
        rv_lui(9, 0x0200c),
        rv_lui(18, 0x10000),
        rv_lui(19, 0x02faf),
        rv_addi(19, 19, 0x080),
        rv_addi(20, 0, 0),
        rv_addi(21, 0, 2),
        // Enable mie.MTIE (bit 7) and mstatus.MIE (bit 3).
        rv_addi(5, 0, 0x80),
        rv_csrrs(0, 0x304, 5),
        rv_addi(5, 0, 0x08),
        rv_csrrs(0, 0x300, 5),
    ];

    // Timer WFI loop.
    let loop_start = main_insns.len();
    main_insns.push(rv_ld(5, 9, -8)); // x5 = mtime
    main_insns.push(rv_add(5, 5, 19)); // x5 = mtime + 50_000_000
    main_insns.push(rv_sd(5, 8, 0)); // mtimecmp0 = x5
    main_insns.push(rv_addi(6, 20, 1)); // x6 = expected trap count
    let wfi_pc = main_insns.len();
    main_insns.push(RV_WFI);
    let back_to_wfi =
        ((wfi_pc as isize - main_insns.len() as isize) * 4) as i32;
    main_insns.push(rv_bne(20, 6, back_to_wfi));
    let back_to_loop =
        ((loop_start as isize - main_insns.len() as isize) * 4) as i32;
    main_insns.push(rv_bne(20, 21, back_to_loop));

    // Print 'D' and shut down with 0x5555 via sifive,test0 at 0x0010_0000.
    main_insns.push(rv_addi(5, 0, i32::from(b'D')));
    main_insns.push(rv_sb(5, 18, 0));
    main_insns.push(rv_lui(7, 0x00100));
    main_insns.push(rv_lui(5, 0x5));
    main_insns.push(rv_addi(5, 5, 0x555));
    main_insns.push(rv_sw(5, 7, 0));
    main_insns.push(rv_jal(0, 0));

    let trap_insns = [
        rv_addi(5, 0, -1), // u64::MAX
        rv_sd(5, 8, 0),    // mtimecmp0 = u64::MAX (clears MTI)
        rv_addi(5, 0, i32::from(b'T')),
        rv_sb(5, 18, 0), // write 'T' to UART
        rv_addi(20, 20, 1),
        RV_MRET,
    ];

    let mut image = vec![0u8; 0x100 + trap_insns.len() * 4];
    for (idx, insn) in main_insns.iter().enumerate() {
        image[idx * 4..idx * 4 + 4].copy_from_slice(&insn.to_le_bytes());
    }
    for (idx, insn) in trap_insns.iter().enumerate() {
        let off = 0x100 + idx * 4;
        image[off..off + 4].copy_from_slice(&insn.to_le_bytes());
    }
    make_elf64_riscv(0x8000_0000, &image)
}

#[test]
fn virtual_clock_monotonic_advancement_events_and_warp() {
    let cfg = VirtualTimeConfig {
        freq_hz: DEFAULT_VTIME_FREQ_HZ,
        cpu_freq_hz: DEFAULT_VTIME_FREQ_HZ * 4,
        quantum_insns: 128,
        real_time_pacing: false,
    };
    let clock = VirtualClock::new(cfg);
    let eq = clock.event_queue();
    let fired_ps = Arc::new(AtomicU64::new(0));
    let fired_calls = Arc::new(AtomicUsize::new(0));

    // Fractional instruction accumulation: 4 insns per 10 MHz tick.
    clock.advance_by_insns(3);
    assert_eq!(clock.ticks(), 0);
    assert_eq!(clock.insns(), 3);
    clock.advance_by_insns(5);
    assert_eq!(clock.ticks(), 2);
    assert_eq!(clock.insns(), 8);

    // Direct picosecond advance.
    let ps_for_10 = VirtualClock::ps_for_ticks(10, DEFAULT_VTIME_FREQ_HZ);
    let ps_for_2 = VirtualClock::ps_for_ticks(2, DEFAULT_VTIME_FREQ_HZ);
    assert_eq!(clock.advance_ps(ps_for_10 - ps_for_2), ps_for_10);
    assert_eq!(clock.ticks(), 10);

    // EventQueue ordering chooses the earliest timestamp.
    assert_eq!(clock.next_event_ps(), None);
    assert_eq!(clock.warp_to_next_event(), None);
    let t50 = VirtualClock::ps_for_ticks(50, DEFAULT_VTIME_FREQ_HZ);
    let t75 = VirtualClock::ps_for_ticks(75, DEFAULT_VTIME_FREQ_HZ);
    let t100 = VirtualClock::ps_for_ticks(100, DEFAULT_VTIME_FREQ_HZ);
    let make_cb = || {
        let fp = Arc::clone(&fired_ps);
        let fc = Arc::clone(&fired_calls);
        Arc::new(move |now_ps: u128| {
            fp.store(now_ps as u64, Ordering::Release);
            fc.fetch_add(1, Ordering::AcqRel);
        })
    };
    let _e100 = eq.schedule_ps(t100, Some("test"), make_cb());
    let _e50 = eq.schedule_ps(t50, Some("test"), make_cb());
    let e75 = eq.schedule_ps(t75, Some("test"), make_cb());
    assert_eq!(clock.next_event_ps(), Some(t50));

    // Warp jumps straight to t50 and dispatches the callback.
    assert_eq!(clock.warp_to_next_event(), Some(t50));
    assert_eq!(clock.ticks(), 50);
    assert_eq!(fired_ps.load(Ordering::Acquire), t50 as u64);
    assert_eq!(fired_calls.load(Ordering::Acquire), 1);
    assert_eq!(clock.next_event_ps(), Some(t75));

    // Cancelling the earliest event exposes t100.
    assert!(eq.cancel(e75));
    assert_eq!(clock.next_event_ps(), Some(t100));

    // Advancing past t100 dispatches it automatically.
    clock.advance_ps(t100 - t50);
    assert_eq!(clock.ticks(), 100);
    assert_eq!(fired_ps.load(Ordering::Acquire), t100 as u64);
    assert_eq!(fired_calls.load(Ordering::Acquire), 2);
    assert_eq!(clock.next_event_ps(), None);

    // Due or past events are dispatched at current time without blocking
    // later events.
    let t150 = VirtualClock::ps_for_ticks(150, DEFAULT_VTIME_FREQ_HZ);
    let _ = eq.schedule_ps(t100, Some("test"), make_cb());
    let _ = eq.schedule_ps(t150, Some("test"), make_cb());
    assert_eq!(clock.warp_to_next_event(), Some(t100));
    assert_eq!(fired_calls.load(Ordering::Acquire), 3);
    assert_eq!(clock.next_event_ps(), Some(t150));
    assert_eq!(clock.warp_to_next_event(), Some(t150));
    assert_eq!(fired_calls.load(Ordering::Acquire), 4);
    assert_eq!(clock.warp_to_next_event(), None);

    // Reset zeroes picoseconds, insns, and clears pending events.
    let t15 = VirtualClock::ps_for_ticks(15, DEFAULT_VTIME_FREQ_HZ);
    let _ = eq.schedule_ps(t150 + t15, Some("test"), make_cb());
    clock.reset();
    assert_eq!(clock.now_ps(), 0);
    assert_eq!(clock.ticks(), 0);
    assert_eq!(clock.insns(), 0);
    assert_eq!(clock.next_event_ps(), None);
    let _ = eq.schedule_ps(t15, Some("test"), make_cb());
    assert_eq!(clock.warp_to_next_event(), Some(t15));
    assert_eq!(fired_calls.load(Ordering::Acquire), 5);
}

#[test]
fn quantum_scheduler_lockstep_and_instant_wfi_warp() {
    let cfg = VirtualTimeConfig {
        freq_hz: DEFAULT_VTIME_FREQ_HZ,
        cpu_freq_hz: DEFAULT_VTIME_FREQ_HZ,
        quantum_insns: 16,
        real_time_pacing: false,
    };
    let clock = Arc::new(VirtualClock::new(cfg));
    let sched = Arc::new(QuantumScheduler::new(Arc::clone(&clock), 3));

    // Lockstep check: 3 vCPUs execute 8 quanta each and never drift apart.
    let progress = Arc::new([
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ]);
    let max_skew = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for vcpu in 0..3usize {
            let clk = Arc::clone(&clock);
            let sch = Arc::clone(&sched);
            let prog = Arc::clone(&progress);
            let skew = Arc::clone(&max_skew);
            scope.spawn(move || {
                for step in 1..=8usize {
                    clk.advance_by_insns(16);
                    prog[vcpu].store(step, Ordering::Release);
                    assert!(sch.arrive_quantum(vcpu));
                    // After the barrier every vCPU finished `step`.
                    let min_p = prog
                        .iter()
                        .map(|p| p.load(Ordering::Acquire))
                        .min()
                        .unwrap();
                    let max_p = prog
                        .iter()
                        .map(|p| p.load(Ordering::Acquire))
                        .max()
                        .unwrap();
                    skew.fetch_max(max_p - min_p, Ordering::AcqRel);
                }
            });
        }
    });
    assert_eq!(clock.insns(), 3 * 8 * 16);
    assert_eq!(clock.ticks(), 3 * 8 * 16);
    assert!(
        max_skew.load(Ordering::Acquire) <= 1,
        "vCPUs drifted by more than one quantum"
    );

    // WFI warp across all 3 vCPUs: schedule an event 100 virtual seconds ahead
    // and confirm all 3 wake immediately without host sleep.
    let far_deadline_ticks = clock.ticks() + 1_000_000_000;
    let far_deadline_ps =
        VirtualClock::ps_for_ticks(far_deadline_ticks, DEFAULT_VTIME_FREQ_HZ);
    clock.event_queue().schedule_ps(
        far_deadline_ps,
        Some("wfi-test"),
        Arc::new(|_| {}),
    );
    let started = Instant::now();
    std::thread::scope(|scope| {
        for vcpu in 0..3usize {
            let sch = Arc::clone(&sched);
            let clk = Arc::clone(&clock);
            scope.spawn(move || {
                let woken =
                    sch.enter_wfi(vcpu, || clk.ticks() >= far_deadline_ticks);
                assert!(woken, "vCPU {vcpu} should wake from WFI warp");
            });
        }
    });
    let elapsed = started.elapsed();
    assert_eq!(clock.ticks(), far_deadline_ticks);
    assert!(
        elapsed < Duration::from_millis(500),
        "virtual WFI warp took too long: {elapsed:?}"
    );

    // Exiting vCPU 2 allows vCPUs 0 and 1 to finish barriers cleanly.
    sched.mark_exited(2);
    std::thread::scope(|scope| {
        for vcpu in 0..2usize {
            let sch = Arc::clone(&sched);
            scope.spawn(move || {
                assert!(sch.arrive_quantum(vcpu));
            });
        }
    });

    // Reset and stop unblocks a parked WFI waiter.
    sched.reset();
    let sch_stop = Arc::clone(&sched);
    let waiter = std::thread::spawn(move || sch_stop.enter_wfi(0, || false));
    std::thread::sleep(Duration::from_millis(10));
    sched.stop();
    assert!(!waiter.join().unwrap());
}

#[test]
fn aclint_virtual_clock_zero_drift_and_deterministic_mti_wfi() {
    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let aclint = Arc::new(Aclint::new(1));
    let sink = Arc::new(TestIrqSink::new());
    let waker = Arc::new(WfiWaker::new());
    let exits = Arc::new(AtomicUsize::new(0));
    let exits_cb = Arc::clone(&exits);

    aclint
        .connect_mti(0, IrqLine::new(Arc::clone(&sink) as Arc<dyn IrqSink>, 7));
    aclint.connect_hart_wfi_waker(0, Arc::clone(&waker));
    aclint.connect_exit_request(
        0,
        Arc::new(move || {
            exits_cb.fetch_add(1, Ordering::AcqRel);
        }),
    );
    aclint.attach_virtual_clock(Arc::clone(&clock));

    // Wall clock sleep produces zero mtime drift.
    assert_eq!(aclint.read(0xbff8, 8), 0);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(aclint.read(0xbff8, 8), 0);

    // Program mtimecmp[0] = 5000 and verify picosecond deadlines on clock and
    // WfiWaker.
    let ps_5000 = VirtualClock::ps_for_ticks(5000, DEFAULT_VTIME_FREQ_HZ);
    let ps_4999 = VirtualClock::ps_for_ticks(4999, DEFAULT_VTIME_FREQ_HZ);
    let ps_9000 = VirtualClock::ps_for_ticks(9000, DEFAULT_VTIME_FREQ_HZ);
    aclint.write(0x4000, 8, 5000);
    assert_eq!(clock.next_event_ps(), Some(ps_5000));
    assert_eq!(waker.nearest_virtual_deadline_ps(), Some(ps_5000));
    assert!(!sink.level());

    // Advance below deadline: MTI remains deasserted.
    clock.advance_ps(ps_4999);
    assert_eq!(aclint.read(0xbff8, 8), 4999);
    assert!(!sink.level());
    assert_eq!(exits.load(Ordering::Acquire), 0);

    // Park a thread in WfiWaker::wait and warp virtual clock to 5000.
    let waker_bg = Arc::clone(&waker);
    let waiter = std::thread::spawn(move || waker_bg.wait());
    std::thread::sleep(Duration::from_millis(10));

    assert_eq!(clock.warp_to_next_event(), Some(ps_5000));
    assert!(
        waiter.join().unwrap(),
        "WFI waiter must wake on virtual MTI"
    );
    assert_eq!(aclint.read(0xbff8, 8), 5000);
    assert!(
        sink.level(),
        "MTI must assert when virtual mtime >= mtimecmp"
    );
    assert!(exits.load(Ordering::Acquire) >= 1);

    // Raising mtimecmp clears MTI and installs a new virtual event.
    aclint.write(0x4000, 8, 9000);
    assert!(!sink.level());
    assert_eq!(clock.next_event_ps(), Some(ps_9000));
    assert_eq!(waker.nearest_virtual_deadline_ps(), Some(ps_9000));
}

#[test]
fn full_system_riscv_virtual_time_is_deterministic_across_runs() {
    let dir = work_tempdir();
    let dts = write_file(dir.path(), "vtime_rv.dts", VTIME_RV_DTS.as_bytes());
    let elf = build_timer_wfi_guest();
    let kernel = write_file(dir.path(), "timer_wfi.elf", &elf);

    let vt_cfg = VirtualTimeConfig {
        freq_hz: DEFAULT_VTIME_FREQ_HZ,
        cpu_freq_hz: DEFAULT_VTIME_FREQ_HZ,
        quantum_insns: 64,
        real_time_pacing: false,
    };

    let run_once = |tag: &str| -> (u64, u64, String, Duration) {
        let log_path = dir.path().join(format!("uart_{tag}.log"));
        let opts = MachineOptions {
            kernel: Some(kernel.clone()),
            serials: vec![SerialSpec::File(log_path.clone())],
            virtual_time: Some(vt_cfg),
            ..MachineOptions::default()
        };

        let backends = RuntimeBackends::new();
        let mut machine = build_machine_from_dts(&dts, None, &opts, &backends)
            .expect("build virtual time machine");
        let vclock = machine.virtual_clock().expect("virtual clock attached");

        let started = Instant::now();
        let res =
            run_machine_with_timeout(&mut machine, Duration::from_secs(10));
        let elapsed = started.elapsed();
        assert_eq!(res.power, Some(PowerRequest::Shutdown));

        let ticks = vclock.ticks();
        let insns = vclock.insns();
        drop(machine);
        let output = fs::read_to_string(&log_path).expect("read serial log");
        (ticks, insns, output, elapsed)
    };

    let (ticks1, insns1, out1, elapsed1) = run_once("run1");
    let (ticks2, insns2, out2, elapsed2) = run_once("run2");

    assert_eq!(out1, "TTD");
    assert_eq!(out2, "TTD");
    assert_eq!(
        insns1, insns2,
        "retired instruction counts must match across virtual time runs"
    );
    assert_eq!(
        ticks1, ticks2,
        "virtual tick counts must match across virtual time runs"
    );
    assert!(
        ticks1 >= 100_000_000,
        "two 5s virtual timers must advance >= 100_000_000 ticks, got {ticks1}"
    );
    assert!(insns1 > 0, "guest must retire instructions");
    assert!(
        elapsed1 < Duration::from_secs(3) && elapsed2 < Duration::from_secs(3),
        "virtual WFI warp must avoid wall clock sleep: \
         {elapsed1:?}, {elapsed2:?}"
    );
}

#[test]
fn wfi_waker_and_late_event_unblock_quantum_scheduler() {
    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let sched = Arc::new(QuantumScheduler::new(Arc::clone(&clock), 1));
    let waker = Arc::new(WfiWaker::new());

    let weak_s = Arc::downgrade(&sched);
    waker.set_wake_hook(Some(Arc::new(move || {
        if let Some(s) = weak_s.upgrade() {
            s.wake_all();
        }
    })));

    // 1. WfiWaker::wake unblocks enter_wfi with no scheduled event.
    let s1 = Arc::clone(&sched);
    let t1 = std::thread::spawn(move || s1.enter_wfi(0, || false));
    std::thread::sleep(Duration::from_millis(10));
    waker.wake();
    assert!(t1.join().unwrap(), "WfiWaker::wake must wake enter_wfi");

    // 2. Late EventQueue::schedule_ps unblocks enter_wfi and warps.
    let ps_777 = VirtualClock::ps_for_ticks(777, DEFAULT_VTIME_FREQ_HZ);
    let s2 = Arc::clone(&sched);
    let c2 = Arc::clone(&clock);
    let t2 = std::thread::spawn(move || s2.enter_wfi(0, || c2.ticks() >= 777));
    std::thread::sleep(Duration::from_millis(10));
    clock
        .event_queue()
        .schedule_ps(ps_777, Some("late"), Arc::new(|_| {}));
    assert!(t2.join().unwrap(), "late event must wake enter_wfi");
    assert_eq!(clock.ticks(), 777);

    // 3. Past/zero event scheduled after WFI also wakes without deadlock.
    let s3 = Arc::clone(&sched);
    let t3 = std::thread::spawn(move || s3.enter_wfi(0, || false));
    std::thread::sleep(Duration::from_millis(10));
    clock
        .event_queue()
        .schedule_ps(0, Some("past"), Arc::new(|_| {}));
    assert!(t3.join().unwrap(), "past event must wake enter_wfi");
    assert_eq!(clock.ticks(), 777);

    waker.set_wake_hook(None);
}

#[test]
fn quantum_scheduler_scoped_mark_running_and_pause_do_not_deadlock() {
    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig {
        freq_hz: DEFAULT_VTIME_FREQ_HZ,
        cpu_freq_hz: DEFAULT_VTIME_FREQ_HZ,
        quantum_insns: 32,
        real_time_pacing: false,
    }));
    let sched = Arc::new(QuantumScheduler::new(Arc::clone(&clock), 3));

    // Exit vCPU 2, then call mark_running(0) and mark_running(1): vCPU 2 must
    // remain Exited so vCPUs 0 and 1 can pass arrive_quantum cleanly.
    sched.mark_exited(2);
    sched.mark_exited(0);
    sched.mark_exited(1);
    sched.mark_running(0);
    sched.mark_running(1);
    std::thread::scope(|scope| {
        let s0 = Arc::clone(&sched);
        let s1 = Arc::clone(&sched);
        let h0 = scope.spawn(move || s0.arrive_quantum_with_insns(0, 32));
        let h1 = scope.spawn(move || s1.arrive_quantum_with_insns(1, 32));
        assert!(h0.join().unwrap());
        assert!(h1.join().unwrap());
    });
    assert_eq!(clock.insns(), 64);
    assert_eq!(clock.ticks(), 64);

    // Pause vCPU 0: sibling vCPU 1 must pass arrive_quantum without deadlock.
    sched.enter_pause(0);
    assert!(sched.arrive_quantum_with_insns(1, 16));
    assert_eq!(clock.insns(), 80);
    sched.leave_pause(0);
}

#[test]
fn aclint_virtual_clock_wrapping_mtime_isolated_events_and_cleanup() {
    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let aclint_a = Arc::new(Aclint::new(1));
    let aclint_b = Arc::new(Aclint::new(1));
    let sink_a = Arc::new(TestIrqSink::new());
    let sink_b = Arc::new(TestIrqSink::new());
    aclint_a.connect_mti(
        0,
        IrqLine::new(Arc::clone(&sink_a) as Arc<dyn IrqSink>, 7),
    );
    aclint_b.connect_mti(
        0,
        IrqLine::new(Arc::clone(&sink_b) as Arc<dyn IrqSink>, 7),
    );

    // Reattaching replaces cleanly without leaving duplicate pending events.
    aclint_a.attach_virtual_clock(Arc::clone(&clock));
    aclint_a.attach_virtual_clock(Arc::clone(&clock));
    aclint_b.attach_virtual_clock(Arc::clone(&clock));
    assert_eq!(clock.event_queue().pending_len(), 0);

    // Two ACLINTs sharing one VirtualClock schedule independent events.
    let ps_500 = VirtualClock::ps_for_ticks(500, DEFAULT_VTIME_FREQ_HZ);
    let ps_900 = VirtualClock::ps_for_ticks(900, DEFAULT_VTIME_FREQ_HZ);
    let ps_1050 = VirtualClock::ps_for_ticks(1050, DEFAULT_VTIME_FREQ_HZ);
    aclint_a.write(0x4000, 8, 500);
    aclint_b.write(0x4000, 8, 900);
    assert_eq!(clock.event_queue().pending_len(), 2);
    assert_eq!(clock.next_event_ps(), Some(ps_500));
    assert_eq!(clock.warp_to_next_event(), Some(ps_500));
    assert!(sink_a.level());
    assert!(!sink_b.level());
    assert_eq!(clock.next_event_ps(), Some(ps_900));
    assert_eq!(clock.warp_to_next_event(), Some(ps_900));
    assert!(sink_b.level());

    // Writing mtime below vc.ticks() (900) wraps cleanly and fires mtimecmp.
    aclint_a.write(0x4000, 8, u64::MAX);
    assert!(!sink_a.level());
    aclint_a.write(0xbff8, 8, 100);
    assert_eq!(aclint_a.read(0xbff8, 8), 100);
    aclint_a.write(0x4000, 8, 250);
    assert!(!sink_a.level());
    assert_eq!(clock.next_event_ps(), Some(ps_1050));
    assert_eq!(clock.warp_to_next_event(), Some(ps_1050));
    assert_eq!(aclint_a.read(0xbff8, 8), 250);
    assert!(sink_a.level());

    // Detaching cancels all pending events cleanly.
    aclint_a.write(0x4000, 8, 5000);
    assert_eq!(clock.event_queue().pending_len(), 1);
    aclint_a.detach_virtual_clock();
    aclint_b.detach_virtual_clock();
    assert_eq!(clock.event_queue().pending_len(), 0);
}

#[test]
fn multiple_stimulus_queues_share_event_queue_cleanly() {
    use machina_core::stimulus::{StimulusAction, StimulusQueue};

    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let q_a = StimulusQueue::new();
    let q_b = StimulusQueue::new();
    q_a.attach_virtual_clock(Arc::clone(&clock));
    q_b.attach_virtual_clock(Arc::clone(&clock));

    let ps_100 = VirtualClock::ps_for_ticks(100, DEFAULT_VTIME_FREQ_HZ);
    let ps_200 = VirtualClock::ps_for_ticks(200, DEFAULT_VTIME_FREQ_HZ);
    q_a.schedule_at_tick(
        200,
        DEFAULT_VTIME_FREQ_HZ,
        StimulusAction::UartRx {
            serial: 0,
            bytes: b"A".to_vec(),
        },
    );
    q_b.schedule_at_tick(
        500,
        DEFAULT_VTIME_FREQ_HZ,
        StimulusAction::UartRx {
            serial: 0,
            bytes: b"B".to_vec(),
        },
    );
    assert_eq!(clock.next_event_ps(), Some(ps_200));

    // Clearing queue B must not remove queue A's scheduled event.
    q_b.clear();
    assert_eq!(clock.next_event_ps(), Some(ps_200));

    // Rescheduling queue B at 100 and draining at 100 keeps queue A at 200.
    q_b.schedule_at_tick(
        100,
        DEFAULT_VTIME_FREQ_HZ,
        StimulusAction::UartRx {
            serial: 0,
            bytes: b"B".to_vec(),
        },
    );
    assert_eq!(clock.warp_to_next_event(), Some(ps_100));
    assert_eq!(q_b.drain_due(clock.now_ps()).len(), 1);
    assert_eq!(clock.next_event_ps(), Some(ps_200));
    assert_eq!(clock.warp_to_next_event(), Some(ps_200));
    assert_eq!(q_a.drain_due(clock.now_ps()).len(), 1);
    assert_eq!(clock.next_event_ps(), None);
}
