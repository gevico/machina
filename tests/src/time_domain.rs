//! Regression tests for Machina discrete event virtual time: picosecond
//! timebase, unified EventQueue, TimeDomain coordination, DeviceClock tree
//! rescaling, and optional real time pacing.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use machina_core::event_queue::EventQueue;
use machina_core::time_domain::TimeDomainCoordinator;
use machina_core::vtime::{
    QuantumScheduler, VirtualClock, VirtualTimeConfig, DEFAULT_VTIME_FREQ_HZ,
    PS_PER_NS, PS_PER_SEC,
};
use machina_hw_core::clock::{ClockChange, ClockSource, DeviceClock};
use machina_hw_core::dt::PowerRequest;
use machina_hw_core::irq::{InterruptSource, IrqSink};
use machina_hw_timer::{policy, Ptimer};
use machina_hw_watchdog::dt::K230WdtDt;
use machina_hw_watchdog::k230::{
    K230Wdt, K230WdtMmio, CR, CR_RMOD, CR_WDT_EN, EOI, STAT, STAT_INT, TORR,
};
use machina_memory::region::MmioOps;
use machina_platform::{
    build_machine_from_dts, MachineOptions, MultiMachineSession,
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
    buf[4] = 2;
    buf[5] = 1;
    buf[6] = 1;
    buf[16..18].copy_from_slice(&2u16.to_le_bytes());
    buf[18..20].copy_from_slice(&243u16.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[24..32].copy_from_slice(&entry.to_le_bytes());
    buf[32..40].copy_from_slice(&64u64.to_le_bytes());
    buf[52..54].copy_from_slice(&64u16.to_le_bytes());
    buf[54..56].copy_from_slice(&56u16.to_le_bytes());
    buf[56..58].copy_from_slice(&1u16.to_le_bytes());

    let ph = &mut buf[64..120];
    ph[0..4].copy_from_slice(&1u32.to_le_bytes());
    ph[4..8].copy_from_slice(&7u32.to_le_bytes());
    ph[8..16].copy_from_slice(&(header_len as u64).to_le_bytes());
    ph[16..24].copy_from_slice(&entry.to_le_bytes());
    ph[24..32].copy_from_slice(&entry.to_le_bytes());
    ph[32..40].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    ph[40..48].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    ph[48..56].copy_from_slice(&4096u64.to_le_bytes());

    buf[header_len..].copy_from_slice(payload);
    buf
}

fn insns_to_bytes(insns: &[u32]) -> Vec<u8> {
    insns.iter().flat_map(|i| i.to_le_bytes()).collect()
}

fn rv_lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn rv_addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn rv_andi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20)
        | (rs1 << 15)
        | (7 << 12)
        | (rd << 7)
        | 0x13
}

fn rv_lbu(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20)
        | (rs1 << 15)
        | (4 << 12)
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

fn rv_beq(rs1: u32, rs2: u32, imm13: i32) -> u32 {
    let imm = imm13 as u32;
    let b12 = (imm >> 12) & 1;
    let b11 = (imm >> 11) & 1;
    let b10_5 = (imm >> 5) & 0x3f;
    let b4_1 = (imm >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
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

const PEER_RV_DTS: &str = r#"/dts-v1/;

/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,td-peer-rv64";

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

/// Emits a RISC V guest that transmits `tx_first`, polls UART0 to verify
/// `expect_rx`, optionally transmits `tx_after`, and shuts down via test0.
fn build_uart_peer_elf(
    tx_first: &[u8],
    expect_rx: &[u8],
    tx_after: &[u8],
) -> Vec<u8> {
    let mut insns = Vec::new();
    insns.push(rv_lui(1, 0x20000));
    insns.push(rv_lui(3, 0x20010));

    for &b in tx_first {
        insns.push(rv_addi(2, 0, i32::from(b)));
        insns.push(rv_sb(2, 1, 0));
    }

    let mut fail_patches = Vec::new();
    for &expected in expect_rx {
        insns.push(rv_lbu(5, 1, 5));
        insns.push(rv_andi(5, 5, 1));
        insns.push(rv_beq(5, 0, -8));
        insns.push(rv_lbu(6, 1, 0));
        insns.push(rv_addi(7, 0, i32::from(expected)));
        fail_patches.push(insns.len());
        insns.push(0);
    }

    for &b in tx_after {
        insns.push(rv_addi(2, 0, i32::from(b)));
        insns.push(rv_sb(2, 1, 0));
    }

    // PASS: 0x5555.
    insns.push(rv_lui(4, 0x5));
    insns.push(rv_addi(4, 4, 0x555));
    insns.push(rv_sw(4, 3, 0));
    insns.push(rv_jal(0, 0));

    // FAIL: 0x3333.
    let fail_idx = insns.len();
    insns.push(rv_lui(4, 0x3));
    insns.push(rv_addi(4, 4, 0x333));
    insns.push(rv_sw(4, 3, 0));
    insns.push(rv_jal(0, 0));

    for patch_idx in fail_patches {
        let off = ((fail_idx as isize - patch_idx as isize) * 4) as i32;
        insns[patch_idx] = rv_bne(6, 7, off);
    }

    make_elf64_riscv(0x8000_0000, &insns_to_bytes(&insns))
}

#[test]
fn picosecond_timebase_multi_frequency_and_heterogeneous_cores() {
    assert_eq!(PS_PER_SEC, 1_000_000_000_000);
    assert_eq!(PS_PER_NS, 1_000);

    let freqs: [u64; 4] = [1_000_000_000, 10_000_000, 32_768, 1_843_200];

    // Exact multi frequency round trips with zero drift across integer and
    // fractional picosecond periods.
    for &freq in &freqs {
        let samples = [1u64, 7, 19, freq - 1, freq, freq * 10];
        for &ticks in &samples {
            let exact_ps = VirtualClock::ps_for_ticks(ticks, freq);
            let clk = VirtualClock::new(VirtualTimeConfig::default());
            clk.advance_ps(exact_ps);
            assert_eq!(
                clk.ticks_at_hz(freq),
                ticks,
                "ps_for_ticks({ticks}, {freq}) must reach exact tick count"
            );
            if exact_ps > 0 {
                let prev = VirtualClock::new(VirtualTimeConfig::default());
                prev.advance_ps(exact_ps - 1);
                assert_eq!(
                    prev.ticks_at_hz(freq),
                    ticks - 1,
                    "one picosecond before {ticks} ticks at {freq} Hz must \
                     remain at previous tick"
                );
            }
        }
        assert_eq!(VirtualClock::ps_for_ticks(freq, freq), PS_PER_SEC);
        assert_eq!(
            VirtualClock::ps_for_ticks(freq * 60, freq),
            60 * PS_PER_SEC
        );
    }

    // Overflow safe multi year horizon conversions across all four frequencies.
    let ten_years_secs: u64 = 10 * 365 * 86_400;
    let long_clk = VirtualClock::new(VirtualTimeConfig::default());
    long_clk.advance_ps(u128::from(ten_years_secs) * PS_PER_SEC);
    assert_eq!(long_clk.now_ns(), ten_years_secs * 1_000_000_000);
    for &freq in &freqs {
        assert_eq!(long_clk.ticks_at_hz(freq), ten_years_secs * freq);
    }
    assert_eq!(long_clk.ticks_at_hz(0), 0);
    assert_eq!(VirtualClock::ps_for_ticks(100, 0), 0);

    // Heterogeneous core instruction advancement keeps independent fractional
    // remainders per frequency with zero drift.
    let hetero = VirtualClock::new(VirtualTimeConfig {
        freq_hz: DEFAULT_VTIME_FREQ_HZ,
        cpu_freq_hz: 1_000_000_000,
        quantum_insns: 64,
        real_time_pacing: false,
    });

    // 300 MHz core: 10^12 / 300_000_000 = 3333.333... ps per instruction.
    // Three single instruction steps must total exactly 10_000 ps.
    assert_eq!(hetero.advance_by_insns_at_hz(1, 300_000_000), 3_333);
    assert_eq!(hetero.advance_by_insns_at_hz(1, 300_000_000), 6_666);
    assert_eq!(hetero.advance_by_insns_at_hz(1, 300_000_000), 10_000);

    // Interleave 1 GHz default core, 32_768 Hz core, and 1_843_200 Hz core.
    for _ in 0..32 {
        hetero.advance_by_insns_at_hz(1_024, 32_768);
    }
    for _ in 0..1_843 {
        hetero.advance_by_insns_at_hz(1_000, 1_843_200);
    }
    hetero.advance_by_insns_at_hz(200, 1_843_200);
    hetero.advance_by_insns(5_000);

    let expected_ps = 10_000 + PS_PER_SEC + PS_PER_SEC + 5_000_000;
    assert_eq!(hetero.now_ps(), expected_ps);
    assert_eq!(hetero.insns(), 3 + 32_768 + 1_843_200 + 5_000);
    assert_eq!(hetero.ticks_at_hz(10_000_000), 20_000_050);

    // Estimate instructions until next event across core frequencies.
    let target = expected_ps + PS_PER_SEC;
    hetero
        .event_queue()
        .schedule_ps(target, Some("est"), Arc::new(|_| {}));
    assert_eq!(
        hetero.insns_until_next_event(1_000_000_000),
        Some(1_000_000_000)
    );
    assert_eq!(hetero.insns_until_next_event(10_000_000), Some(10_000_000));
    assert_eq!(hetero.insns_until_next_event(0), None);
}

#[test]
fn event_queue_order_cancel_rescale_reentrancy_and_wfi_warp() {
    let eq = Arc::new(EventQueue::new());
    let log = Arc::new(Mutex::new(Vec::<(&'static str, u128)>::new()));

    let push_cb =
        |label: &'static str, log: &Arc<Mutex<Vec<(&'static str, u128)>>>| {
            let log = Arc::clone(log);
            Arc::new(move |now_ps: u128| {
                log.lock().unwrap().push((label, now_ps));
            })
        };

    // Deterministic (at_ps, seq) ordering including equal timestamp ties.
    let _e_late = eq.schedule_ps(300, Some("ord"), push_cb("t300", &log));
    let _e_tie1 = eq.schedule_ps(100, Some("ord"), push_cb("t100_1", &log));
    let _e_tie2 = eq.schedule_ps(100, Some("ord"), push_cb("t100_2", &log));
    let _e_tie3 = eq.schedule_ps(100, Some("ord"), push_cb("t100_3", &log));
    let _e_mid = eq.schedule_ps(200, Some("ord"), push_cb("t200", &log));
    assert_eq!(eq.pending_len(), 5);
    assert_eq!(eq.next_event_ps(), Some(100));

    assert_eq!(eq.dispatch_due(200), 4);
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            ("t100_1", 200),
            ("t100_2", 200),
            ("t100_3", 200),
            ("t200", 200),
        ]
    );
    assert_eq!(eq.pending_len(), 1);
    assert_eq!(eq.next_event_ps(), Some(300));
    eq.clear();
    log.lock().unwrap().clear();

    // Cancel by EventId and cancel_by_tag.
    let id_a = eq.schedule_ps(500, Some("alpha"), push_cb("a1", &log));
    let _id_a2 = eq.schedule_ps(600, Some("alpha"), push_cb("a2", &log));
    let _id_a3 = eq.schedule_ps(700, Some("alpha"), push_cb("a3", &log));
    let _id_b = eq.schedule_ps(800, Some("beta"), push_cb("b1", &log));
    let _id_untagged = eq.schedule_ps(900, None, push_cb("u1", &log));

    assert!(eq.cancel(id_a));
    assert!(!eq.cancel(id_a));
    assert_eq!(eq.cancel_by_tag("alpha"), 2);
    assert_eq!(eq.cancel_by_tag("alpha"), 0);
    assert_eq!(eq.pending_len(), 2);
    assert_eq!(eq.next_event_ps(), Some(800));
    assert_eq!(eq.dispatch_due(1_000), 2);
    assert_eq!(*log.lock().unwrap(), vec![("b1", 1_000), ("u1", 1_000)]);
    log.lock().unwrap().clear();

    // Proportional rescale_tag across speedup and slowdown without altering
    // other tags.
    let now = PS_PER_SEC;
    eq.schedule_ps(now + 4 * PS_PER_SEC, Some("clk"), push_cb("c1", &log));
    eq.schedule_ps(now + 8 * PS_PER_SEC, Some("clk"), push_cb("c2", &log));
    eq.schedule_ps(now + 6 * PS_PER_SEC, Some("keep"), push_cb("k1", &log));

    // Zero frequency arguments are safely ignored.
    assert_eq!(eq.rescale_tag("clk", now, 0, 65_536), 0);
    assert_eq!(eq.rescale_tag("clk", now, 32_768, 0), 0);

    // Double frequency: remaining 4s and 8s halve to 2s (t=3s) and 4s (t=5s).
    assert_eq!(eq.rescale_tag("clk", now, 32_768, 65_536), 2);
    assert_eq!(eq.next_event_ps(), Some(3 * PS_PER_SEC));
    assert_eq!(eq.dispatch_due(3 * PS_PER_SEC), 1);
    assert_eq!(*log.lock().unwrap(), vec![("c1", 3 * PS_PER_SEC)]);

    // Halve frequency at t=3s: remaining 2s on c2 doubles to 4s (t=7s), tying
    // untouched "keep" at t=7s while preserving deterministic seq order
    // (c2 seq < k1 seq).
    assert_eq!(eq.rescale_tag("clk", 3 * PS_PER_SEC, 65_536, 32_768), 1);
    assert_eq!(eq.next_event_ps(), Some(7 * PS_PER_SEC));
    assert_eq!(eq.dispatch_due(7 * PS_PER_SEC), 2);
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            ("c1", 3 * PS_PER_SEC),
            ("c2", 7 * PS_PER_SEC),
            ("k1", 7 * PS_PER_SEC),
        ]
    );
    log.lock().unwrap().clear();

    // Lock free callback reentrancy: a callback inside dispatch_due schedules
    // an immediate follow up, a future follow up, and cancels another event.
    let doomed_id =
        eq.schedule_ps(1_500, Some("doomed"), push_cb("doomed", &log));
    let eq_cb = Arc::clone(&eq);
    let log_cb = Arc::clone(&log);
    eq.schedule_ps(
        1_000,
        Some("parent"),
        Arc::new(move |t| {
            log_cb.lock().unwrap().push(("parent", t));
            assert!(eq_cb.cancel(doomed_id));
            let log_imm = Arc::clone(&log_cb);
            eq_cb.schedule_ps(
                t,
                Some("child-now"),
                Arc::new(move |t2| {
                    log_imm.lock().unwrap().push(("child_now", t2));
                }),
            );
            let log_fut = Arc::clone(&log_cb);
            eq_cb.schedule_ps(
                t + 500,
                Some("child-later"),
                Arc::new(move |t3| {
                    log_fut.lock().unwrap().push(("child_later", t3));
                }),
            );
        }),
    );

    assert_eq!(eq.dispatch_due(1_000), 2);
    assert_eq!(
        *log.lock().unwrap(),
        vec![("parent", 1_000), ("child_now", 1_000)]
    );
    assert_eq!(eq.next_event_ps(), Some(1_500));
    assert_eq!(eq.dispatch_due(1_500), 1);
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            ("parent", 1_000),
            ("child_now", 1_000),
            ("child_later", 1_500),
        ]
    );

    // WFI warp jumps straight to the next EventQueue event with zero sleep.
    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let sched = Arc::new(QuantumScheduler::new(Arc::clone(&clock), 1));
    let woken_flag = Arc::new(AtomicBool::new(false));
    let target_ps = 60 * PS_PER_SEC;
    let followup_ps = 90 * PS_PER_SEC;

    let clock_cb = Arc::clone(&clock);
    let woken_cb = Arc::clone(&woken_flag);
    clock.event_queue().schedule_ps(
        target_ps,
        Some("wfi-ev"),
        Arc::new(move |_| {
            woken_cb.store(true, Ordering::Release);
            clock_cb.event_queue().schedule_ps(
                followup_ps,
                Some("wfi-followup"),
                Arc::new(|_| {}),
            );
        }),
    );

    let started = Instant::now();
    let woken = sched.enter_wfi(0, || woken_flag.load(Ordering::Acquire));
    assert!(woken);
    assert!(woken_flag.load(Ordering::Acquire));
    assert_eq!(clock.now_ps(), target_ps);
    assert_eq!(clock.next_event_ps(), Some(followup_ps));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "WFI warp to EventQueue event must not sleep"
    );
}

#[test]
fn time_domain_coordinator_lead_bound_parallel_threads_and_clean_exit() {
    let coord = TimeDomainCoordinator::new();
    let cfg = VirtualTimeConfig::default();
    let dom_a = coord.add_domain("dom_a", cfg, 1);
    let dom_b = coord.add_domain("dom_b", cfg, 1);

    let latency_ps: u128 = 100_000_000; // 100 us
    let step_ps: u128 = 25_000_000; // 25 us
    coord.add_link(dom_a.id, dom_b.id, latency_ps);

    // Phase 1: Decoupling within link_latency_ps. Domain A freely advances
    // four steps up to 100 us while Domain B stays at 0, then blocks on the
    // fifth step (125 us) until Domain B advances.
    for step in 1..=4u128 {
        let now = dom_a.clock.advance_ps(step_ps);
        assert_eq!(now, step * step_ps);
        assert!(coord.sync_domain(dom_a.id, now));
    }
    assert_eq!(coord.domain_time_ps(dom_a.id), latency_ps);
    assert_eq!(coord.domain_time_ps(dom_b.id), 0);

    let coord_wait = Arc::clone(&coord);
    let dom_a_wait = Arc::clone(&dom_a);
    let unblocked = Arc::new(AtomicBool::new(false));
    let unblocked_bg = Arc::clone(&unblocked);
    let blocked_handle = std::thread::spawn(move || {
        let now = dom_a_wait.clock.advance_ps(step_ps);
        let ok = coord_wait.sync_domain(dom_a_wait.id, now);
        unblocked_bg.store(true, Ordering::Release);
        ok
    });
    std::thread::sleep(Duration::from_millis(15));
    assert!(
        !unblocked.load(Ordering::Acquire),
        "dom_a must block beyond dom_b + link_latency_ps"
    );

    // Advancing dom_b by one step (25 us) raises dom_a's bound to 125 us.
    let b_now = dom_b.clock.advance_ps(step_ps);
    assert!(coord.sync_domain(dom_b.id, b_now));
    assert!(blocked_handle.join().unwrap());
    assert!(unblocked.load(Ordering::Acquire));

    // Bring dom_b level with dom_a at 125 us before parallel stepping.
    for _ in 0..4 {
        let now = dom_b.clock.advance_ps(step_ps);
        assert!(coord.sync_domain(dom_b.id, now));
    }
    assert_eq!(coord.domain_time_ps(dom_a.id), 5 * step_ps);
    assert_eq!(coord.domain_time_ps(dom_b.id), 5 * step_ps);

    // Phase 2: Parallel execution on separate threads verifying the lead
    // bound |t_A - t_B| <= link_latency_ps at every synchronization step.
    let start_barrier = Arc::new(Barrier::new(2));
    let end_barrier = Arc::new(Barrier::new(2));
    let steps = 40u128;
    let max_skew_ps = Arc::new(Mutex::new(0u128));

    std::thread::scope(|scope| {
        let pairs = [
            (Arc::clone(&dom_a), dom_b.id),
            (Arc::clone(&dom_b), dom_a.id),
        ];
        for (dom, other_id) in pairs {
            let c = Arc::clone(&coord);
            let sb = Arc::clone(&start_barrier);
            let eb = Arc::clone(&end_barrier);
            let skew = Arc::clone(&max_skew_ps);
            scope.spawn(move || {
                sb.wait();
                for _ in 0..steps {
                    let t_self = dom.clock.advance_ps(step_ps);
                    assert!(c.sync_domain(dom.id, t_self));
                    let t_other = c.domain_time_ps(other_id);
                    let diff = t_self.abs_diff(t_other);
                    assert!(
                        diff <= latency_ps,
                        "lead bound violated: |{t_self} - {t_other}| = {diff} \
                         > {latency_ps}"
                    );
                    let mut guard = skew.lock().unwrap();
                    if diff > *guard {
                        *guard = diff;
                    }
                }
                eb.wait();
            });
        }
    });

    let expected_end = (5 + steps) * step_ps;
    assert_eq!(coord.domain_time_ps(dom_a.id), expected_end);
    assert_eq!(coord.domain_time_ps(dom_b.id), expected_end);
    assert!(*max_skew_ps.lock().unwrap() <= latency_ps);

    // Phase 3: Cross domain WFI warp advances the globally earliest event
    // without deadlock.
    let ev_b_ps = expected_end + 50_000_000;
    let ev_a_ps = expected_end + 90_000_000;
    let b_fired = Arc::new(AtomicBool::new(false));
    let b_fired_cb = Arc::clone(&b_fired);
    dom_b.clock.event_queue().schedule_ps(
        ev_b_ps,
        Some("wfi-b"),
        Arc::new(move |_| {
            b_fired_cb.store(true, Ordering::Release);
        }),
    );
    dom_a.clock.event_queue().schedule_ps(
        ev_a_ps,
        Some("wfi-a"),
        Arc::new(|_| {}),
    );
    coord.enter_vcpu_wfi(dom_a.id, 0);
    coord.enter_vcpu_wfi(dom_b.id, 0);
    assert!(
        b_fired.load(Ordering::Acquire),
        "global WFI warp must fire earliest domain event"
    );
    assert_eq!(coord.domain_time_ps(dom_b.id), ev_b_ps);
    coord.leave_vcpu_wfi(dom_a.id, 0);
    coord.leave_vcpu_wfi(dom_b.id, 0);

    // Phase 4: Clean exit unblocking. Block dom_a far ahead of dom_b, then
    // exit dom_b and verify dom_a unblocks immediately.
    let far_ps = dom_a.clock.advance_ps(10 * latency_ps);
    let coord_exit = Arc::clone(&coord);
    let dom_a_id = dom_a.id;
    let exit_waiter =
        std::thread::spawn(move || coord_exit.sync_domain(dom_a_id, far_ps));
    std::thread::sleep(Duration::from_millis(15));
    coord.mark_domain_exited(dom_b.id);
    assert!(
        exit_waiter.join().unwrap(),
        "exiting neighbor domain must unblock sync_domain"
    );
    assert_eq!(coord.domain_time_ps(dom_a.id), far_ps);

    // Phase 5: Coordinator stop returns false cleanly.
    coord.stop();
    assert!(!coord.sync_domain(dom_a.id, far_ps + step_ps));
}

#[test]
fn multi_machine_session_timed_uart_roundtrip_is_deterministic() {
    let dir = work_tempdir();
    let dts = write_file(dir.path(), "td_peer.dts", PEER_RV_DTS.as_bytes());
    let elf_a = build_uart_peer_elf(b"PING", b"PONG", b"");
    let elf_b = build_uart_peer_elf(b"", b"PING", b"PONG");
    let kernel_a = write_file(dir.path(), "td_node_a.elf", &elf_a);
    let kernel_b = write_file(dir.path(), "td_node_b.elf", &elf_b);

    let latency_ps: u128 = 50_000_000; // 50 us per hop
    let vt_cfg = VirtualTimeConfig {
        quantum_insns: 64,
        ..VirtualTimeConfig::default()
    };

    let run_once = || -> (u128, u128, u64, u64) {
        let opts_a = MachineOptions {
            kernel: Some(kernel_a.clone()),
            serials: vec![SerialSpec::Null],
            ..MachineOptions::default()
        };
        let opts_b = MachineOptions {
            kernel: Some(kernel_b.clone()),
            serials: vec![SerialSpec::Null],
            ..MachineOptions::default()
        };
        let backends = RuntimeBackends::new();
        let machine_a = build_machine_from_dts(&dts, None, &opts_a, &backends)
            .expect("build machine A");
        let machine_b = build_machine_from_dts(&dts, None, &opts_b, &backends)
            .expect("build machine B");

        let mut session = MultiMachineSession::new().with_virtual_time(vt_cfg);
        session.add_machine("node_a", machine_a).expect("add A");
        session.add_machine("node_b", machine_b).expect("add B");
        let link = session
            .connect_uart_link_with_latency(
                "node_a", 0, "node_b", 0, latency_ps,
            )
            .expect("connect timed virtual UART link");

        let stop_handle = session.stop_handle();
        let done = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let done_bg = Arc::clone(&done);
        let timed_out_bg = Arc::clone(&timed_out);
        let watcher = std::thread::spawn(move || {
            let start = Instant::now();
            while !done_bg.load(Ordering::Acquire) {
                if start.elapsed() >= Duration::from_secs(10) {
                    timed_out_bg.store(true, Ordering::Release);
                    stop_handle.stop_all();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let results = session.run_all().expect("run coordinated session");
        done.store(true, Ordering::Release);
        watcher.join().expect("join session watchdog");
        assert!(
            !timed_out.load(Ordering::Acquire),
            "coordinated UART round trip timed out"
        );

        assert_eq!(results["node_a"].power, Some(PowerRequest::Shutdown));
        assert_eq!(results["node_b"].power, Some(PowerRequest::Shutdown));
        assert_eq!(link.bytes_a_to_b(), 4);
        assert_eq!(link.bytes_b_to_a(), 4);
        assert!(session.coordinator().is_some());

        let clk_a = session.machine_clock("node_a").expect("node_a clock");
        let clk_b = session.machine_clock("node_b").expect("node_b clock");
        assert!(clk_a.now_ps() >= 2 * latency_ps);
        assert!(clk_b.now_ps() >= latency_ps);
        (clk_a.now_ps(), clk_b.now_ps(), clk_a.insns(), clk_b.insns())
    };

    let run1 = run_once();
    let run2 = run_once();
    assert_eq!(
        run1, run2,
        "repeated coordinated virtual time UART round trips must be identical"
    );
}

#[test]
fn device_clock_tree_listeners_dt_registry_and_dynamic_rescaling() {
    // 1. Parent child propagation and deadlock free listener notifications.
    let root = Arc::new(Mutex::new(DeviceClock::new(100_000_000)));
    let child = Arc::new(Mutex::new(DeviceClock::new(50_000_000)));
    let grandchild = Arc::new(Mutex::new(DeviceClock::new(30_000_000)));
    {
        let mut c = child.lock().unwrap();
        c.divider = 2;
        c.add_child(&grandchild);
    }
    {
        let mut g = grandchild.lock().unwrap();
        g.multiplier = 3;
        g.divider = 5;
    }
    root.lock().unwrap().add_child(&child);

    let root_log = Arc::new(Mutex::new(Vec::<ClockChange>::new()));
    let child_log = Arc::new(Mutex::new(Vec::<ClockChange>::new()));
    let grand_log = Arc::new(Mutex::new(Vec::<ClockChange>::new()));

    // Listeners reenter clock mutexes to verify locks are released first.
    let root_ref = Arc::clone(&root);
    let root_log_cb = Arc::clone(&root_log);
    let root_lid = root.lock().unwrap().add_listener(Arc::new(move |chg| {
        let g = root_ref.lock().unwrap();
        assert_eq!(g.freq_hz(), chg.new_freq_hz);
        assert_eq!(g.enabled(), chg.new_enabled);
        root_log_cb.lock().unwrap().push(chg);
    }));

    let child_ref = Arc::clone(&child);
    let root_peer = Arc::clone(&root);
    let child_log_cb = Arc::clone(&child_log);
    child.lock().unwrap().add_listener(Arc::new(move |chg| {
        let _parent_hz = root_peer.lock().unwrap().freq_hz();
        let g = child_ref.lock().unwrap();
        assert_eq!(g.freq_hz(), chg.new_freq_hz);
        child_log_cb.lock().unwrap().push(chg);
    }));

    let grand_ref = Arc::clone(&grandchild);
    let grand_log_cb = Arc::clone(&grand_log);
    grandchild
        .lock()
        .unwrap()
        .add_listener(Arc::new(move |chg| {
            let g = grand_ref.lock().unwrap();
            assert_eq!(g.freq_hz(), chg.new_freq_hz);
            grand_log_cb.lock().unwrap().push(chg);
        }));

    DeviceClock::set_freq(&root, 200_000_000);
    assert_eq!(child.lock().unwrap().freq_hz(), 100_000_000);
    assert_eq!(grandchild.lock().unwrap().freq_hz(), 60_000_000);
    assert_eq!(
        *root_log.lock().unwrap(),
        vec![ClockChange {
            old_freq_hz: 100_000_000,
            new_freq_hz: 200_000_000,
            old_enabled: true,
            new_enabled: true,
        }]
    );
    assert_eq!(
        *child_log.lock().unwrap(),
        vec![ClockChange {
            old_freq_hz: 50_000_000,
            new_freq_hz: 100_000_000,
            old_enabled: true,
            new_enabled: true,
        }]
    );
    assert_eq!(
        *grand_log.lock().unwrap(),
        vec![ClockChange {
            old_freq_hz: 30_000_000,
            new_freq_hz: 60_000_000,
            old_enabled: true,
            new_enabled: true,
        }]
    );

    // Setting the same frequency emits no redundant notification.
    DeviceClock::set_freq(&root, 200_000_000);
    assert_eq!(root_log.lock().unwrap().len(), 1);

    // Extreme multiplier saturates at u64::MAX instead of wrapping silently.
    let sat_parent = Arc::new(Mutex::new(DeviceClock::new(1_000_000_000)));
    let sat_child = Arc::new(Mutex::new(DeviceClock::new(1_000_000_000)));
    {
        let mut sc = sat_child.lock().unwrap();
        sc.multiplier = u64::MAX;
        sc.divider = 1;
    }
    sat_parent.lock().unwrap().add_child(&sat_child);
    DeviceClock::set_freq(&sat_parent, 2_000_000_000);
    assert_eq!(sat_child.lock().unwrap().freq_hz(), u64::MAX);

    // Enable gating propagates through all descendants.
    DeviceClock::set_enabled(&root, false);
    assert!(!root.lock().unwrap().enabled());
    assert!(!child.lock().unwrap().enabled());
    assert!(!grandchild.lock().unwrap().enabled());
    assert_eq!(grand_log.lock().unwrap().len(), 2);

    // Removing a listener stops further notifications.
    assert!(root.lock().unwrap().remove_listener(root_lid));
    DeviceClock::set_enabled(&root, true);
    assert_eq!(root_log.lock().unwrap().len(), 2);
    assert_eq!(grand_log.lock().unwrap().len(), 3);

    // 2. Ptimer dynamic rescaling and clock gating with VirtualClock.
    let vclock_pt = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let ptimer_clk = Arc::new(Mutex::new(DeviceClock::new(1_000_000)));
    let fires = Arc::new(AtomicUsize::new(0));
    let fires_cb = Arc::clone(&fires);
    let ptimer = Ptimer::new(
        Some(Arc::new(move || {
            fires_cb.fetch_add(1, Ordering::AcqRel);
        })),
        policy::NO_IMMEDIATE_TRIGGER
            | policy::NO_IMMEDIATE_RELOAD
            | policy::NO_COUNTER_ROUND_DOWN,
    );
    ptimer.attach_device_clock(Arc::clone(&ptimer_clk));
    ptimer.attach_clock_source(
        ClockSource::from_virtual_clock(Arc::clone(&vclock_pt)),
        "ptimer-td",
    );

    // 4_000_000 ticks at 1 MHz = 4 virtual seconds.
    ptimer.begin();
    ptimer.set_limit(4_000_000, true);
    ptimer.run(false);
    ptimer.commit();
    assert_eq!(vclock_pt.next_event_ps(), Some(4 * PS_PER_SEC));

    // Advance 1s (3s remaining), halve clock to 500 kHz so remaining doubles
    // to 6s, moving expiry to 7s.
    vclock_pt.advance_ps(PS_PER_SEC);
    DeviceClock::set_freq(&ptimer_clk, 500_000);
    assert_eq!(vclock_pt.next_event_ps(), Some(7 * PS_PER_SEC));

    // Advance 1s to t=2s (5s remaining at 500 kHz), gate clock, advance 10s
    // with zero expiry, change frequency to 1 MHz while gated, then ungate at
    // t=12s so remaining 5s halves to 2.5s, expiring at 14.5s.
    vclock_pt.advance_ps(PS_PER_SEC);
    DeviceClock::set_enabled(&ptimer_clk, false);
    assert_eq!(vclock_pt.next_event_ps(), None);
    vclock_pt.advance_ps(10 * PS_PER_SEC);
    assert_eq!(fires.load(Ordering::Acquire), 0);

    DeviceClock::set_freq(&ptimer_clk, 1_000_000);
    DeviceClock::set_enabled(&ptimer_clk, true);
    let expected_pt_fire = 12 * PS_PER_SEC + (5 * PS_PER_SEC) / 2;
    assert_eq!(vclock_pt.next_event_ps(), Some(expected_pt_fire));
    assert_eq!(vclock_pt.warp_to_next_event(), Some(expected_pt_fire));
    assert_eq!(fires.load(Ordering::Acquire), 1);
    // Periodic reload arms the next 4s interval at 1 MHz.
    assert_eq!(
        vclock_pt.next_event_ps(),
        Some(expected_pt_fire + 4 * PS_PER_SEC)
    );

    // 3. K230Wdt dynamic rescaling and gating driven via a parent DeviceClock.
    let vclock_wdt = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let wdt_parent = Arc::new(Mutex::new(DeviceClock::new(65_536)));
    let wdt_clk = Arc::new(Mutex::new(DeviceClock::new(32_768)));
    wdt_clk.lock().unwrap().divider = 2;
    wdt_parent.lock().unwrap().add_child(&wdt_clk);

    let wdt = K230Wdt::new_named("k230-wdt-td");
    let sink = Arc::new(TestIrqSink::new());
    wdt.connect_irq(InterruptSource::new(
        Arc::clone(&sink) as Arc<dyn IrqSink>,
        0,
    ));
    wdt.attach_device_clock(Arc::clone(&wdt_clk));
    wdt.attach_clock_source(ClockSource::from_virtual_clock(Arc::clone(
        &vclock_wdt,
    )));

    // TOP=1 gives timeout = 2^17 = 131_072 ticks = 4s at 32_768 Hz.
    let mmio = K230WdtMmio(Arc::clone(&wdt));
    mmio.write(TORR, 4, 1);
    mmio.write(CR, 4, u64::from(CR_RMOD | CR_WDT_EN));
    assert_eq!(vclock_wdt.next_event_ps(), Some(4 * PS_PER_SEC));

    // Advance 1s and double parent clock so child becomes 65_536 Hz and
    // remaining 3s halves to 1.5s (expiry at 2.5s).
    vclock_wdt.advance_ps(PS_PER_SEC);
    DeviceClock::set_freq(&wdt_parent, 131_072);
    assert_eq!(
        vclock_wdt.next_event_ps(),
        Some(PS_PER_SEC + (3 * PS_PER_SEC) / 2)
    );

    // Gate parent clock so child gates and pending event disappears.
    DeviceClock::set_enabled(&wdt_parent, false);
    assert_eq!(vclock_wdt.next_event_ps(), None);
    vclock_wdt.advance_ps(10 * PS_PER_SEC);
    assert!(!sink.level());

    // Ungate parent clock at t=11s so remaining 1.5s resumes and fires at
    // t=12.5s.
    DeviceClock::set_enabled(&wdt_parent, true);
    let expected_wdt_fire = 11 * PS_PER_SEC + (3 * PS_PER_SEC) / 2;
    assert_eq!(vclock_wdt.next_event_ps(), Some(expected_wdt_fire));
    assert_eq!(vclock_wdt.warp_to_next_event(), Some(expected_wdt_fire));
    assert!(sink.level());
    assert_eq!(
        mmio.read(STAT, 4) & u64::from(STAT_INT),
        u64::from(STAT_INT)
    );
    mmio.write(EOI, 4, 1);
    assert!(!sink.level());

    // 4. Devicetree `fixed-clock` phandle resolution through ClockRegistry.
    let dir = work_tempdir();
    let wdt_dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,td-wdt-clk";
    chosen { machina,boot-protocol = "elf"; };
    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu0: cpu@0 {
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
    };
    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x00100000>;
    };
    sys_clk: clock-sys {
        compatible = "fixed-clock";
        #clock-cells = <0>;
        clock-frequency = <25000000>;
    };
    wdt_clk: clock-wdt {
        compatible = "fixed-clock";
        #clock-cells = <0>;
        clock-frequency = <65536>;
        clock-output-names = "wdt_ref";
    };
    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;
        wdt0: watchdog@91100000 {
            compatible = "machina,k230-wdt";
            reg = <0x0 0x91100000 0x0 0x100>;
            clocks = <&wdt_clk>;
        };
    };
};
"#;
    let dts_path = write_file(dir.path(), "td_wdt_clk.dts", wdt_dts.as_bytes());
    let elf = make_elf64_riscv(0x8000_0000, &rv_jal(0, 0).to_le_bytes());
    let kernel = write_file(dir.path(), "td_wdt_nop.elf", &elf);
    let opts = MachineOptions {
        kernel: Some(kernel),
        ..MachineOptions::default()
    };
    let backends = RuntimeBackends::new();
    let machine = build_machine_from_dts(&dts_path, None, &opts, &backends)
        .expect("build machine with DT fixed-clock nodes");

    let registry = machine.clocks();
    let listed = registry.list();
    assert_eq!(
        listed,
        vec![
            (String::from("clock-sys"), 25_000_000, true),
            (String::from("wdt_ref"), 65_536, true),
        ]
    );
    let reg_wdt_clk = registry
        .get_by_name("wdt_ref")
        .expect("wdt_ref registered in ClockRegistry");
    let wdt_dt = machine
        .device::<K230WdtDt>("wdt0")
        .expect("probed K230WdtDt");
    let resolved_clk = wdt_dt
        .device()
        .device_clock()
        .expect("K230Wdt must resolve DT clocks phandle");
    assert!(Arc::ptr_eq(&reg_wdt_clk, &resolved_clk));
    assert_eq!(resolved_clk.lock().unwrap().freq_hz(), 65_536);
}

#[test]
fn virtual_clock_real_time_pacing_disabled_enabled_and_abort() {
    // Unpaced clock warps 10 virtual seconds with negligible host time.
    let unpaced = VirtualClock::new(VirtualTimeConfig {
        real_time_pacing: false,
        ..VirtualTimeConfig::default()
    });
    let ten_secs_ps = 10 * PS_PER_SEC;
    unpaced.event_queue().schedule_ps(
        ten_secs_ps,
        Some("unpaced"),
        Arc::new(|_| {}),
    );
    let started = Instant::now();
    assert_eq!(unpaced.warp_to_next_event(), Some(ten_secs_ps));
    unpaced.pace_to_host(|| false);
    let unpaced_elapsed = started.elapsed();
    assert_eq!(unpaced.now_ps(), ten_secs_ps);
    assert!(
        unpaced_elapsed < Duration::from_secs(1),
        "unpaced 10s warp took too long: {unpaced_elapsed:?}"
    );

    // Paced clock sleeps approximately 30 ms for a 30 ms virtual interval.
    let paced = VirtualClock::new(VirtualTimeConfig {
        real_time_pacing: true,
        ..VirtualTimeConfig::default()
    });
    paced.pace_to_host(|| false);
    let thirty_ms_ps = 30 * (PS_PER_SEC / 1_000);
    let pace_start = Instant::now();
    paced.advance_ps(thirty_ms_ps);
    paced.pace_to_host(|| false);
    let pace_elapsed = pace_start.elapsed();
    assert!(
        pace_elapsed >= Duration::from_millis(20),
        "real time pacing returned too early: {pace_elapsed:?}"
    );
    assert!(
        pace_elapsed < Duration::from_secs(1),
        "real time pacing overslept excessively: {pace_elapsed:?}"
    );

    // Prompt abort when stop_check becomes true during a long virtual interval.
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let spawned = Arc::new(Barrier::new(2));
    let go = Arc::new(Barrier::new(2));
    let spawned_bg = Arc::clone(&spawned);
    let go_bg = Arc::clone(&go);
    let stopper = std::thread::spawn(move || {
        spawned_bg.wait();
        go_bg.wait();
        std::thread::sleep(Duration::from_millis(20));
        stop_bg.store(true, Ordering::Release);
    });
    paced.advance_ps(5 * PS_PER_SEC);
    spawned.wait();
    let abort_start = Instant::now();
    go.wait();
    paced.pace_to_host(|| stop.load(Ordering::Acquire));
    let abort_elapsed = abort_start.elapsed();
    assert!(
        stop.load(Ordering::Acquire),
        "pace_to_host returned before stop_check became true"
    );
    stopper.join().unwrap();
    assert!(
        abort_elapsed >= Duration::from_millis(10),
        "pacing should wait until stop_check triggers: {abort_elapsed:?}"
    );
    assert!(
        abort_elapsed < Duration::from_secs(1),
        "pacing did not abort promptly on stop_check: {abort_elapsed:?}"
    );
}

#[test]
fn time_domain_multi_vcpu_wfi_exit_and_non_irq_warp_wakeup() {
    let coord = TimeDomainCoordinator::new();
    let cfg = VirtualTimeConfig::default();
    let dom_a = coord.add_domain("dom_a", cfg, 2);
    let dom_b = coord.add_domain("dom_b", cfg, 1);
    let latency_ps: u128 = 50_000_000;
    coord.add_link(dom_a.id, dom_b.id, latency_ps);

    // Schedule a non IRQ event on dom_a.
    let ev_ps = 25_000_000u128;
    let fired = Arc::new(AtomicBool::new(false));
    let fired_cb = Arc::clone(&fired);
    dom_a.clock.event_queue().schedule_ps(
        ev_ps,
        Some("non-irq-warp"),
        Arc::new(move |_| {
            fired_cb.store(true, Ordering::Release);
        }),
    );

    // Entering WFI on only vCPU 0 of dom_a while vCPU 1 is still running must
    // not trigger a domain warp even when dom_b is in WFI.
    let wake_seq = dom_a.scheduler.enter_pause_seq(0);
    coord.enter_vcpu_wfi(dom_a.id, 0);
    coord.enter_vcpu_wfi(dom_b.id, 0);
    assert!(
        !fired.load(Ordering::Acquire),
        "dom_a must not warp while vCPU 1 is still running"
    );

    // Spawn vCPU 0 waiting in QuantumScheduler::wait_paused_since with a
    // predicate that stays false (simulating a warped event with no CPU IRQ).
    let sched_a = Arc::clone(&dom_a.scheduler);
    let waiter = std::thread::spawn(move || {
        sched_a.wait_paused_since(0, wake_seq, || false)
    });

    // Exiting vCPU 1 makes all remaining vCPUs in dom_a parked in WFI,
    // triggering the global warp and waking vCPU 0 via sched.wake_all().
    coord.exit_vcpu(dom_a.id, 1);
    assert!(
        waiter.join().unwrap(),
        "coordinator warp must wake vCPU blocked in wait_paused_since"
    );
    assert!(fired.load(Ordering::Acquire));
    assert_eq!(coord.domain_time_ps(dom_a.id), ev_ps);

    coord.leave_vcpu_wfi(dom_a.id, 0);
    dom_a.scheduler.leave_pause(0);
    coord.leave_vcpu_wfi(dom_b.id, 0);

    // wait_for_horizon publishes current_ps without advancing domain_time_ps
    // to min_target_ps before instructions actually retire.
    assert_eq!(coord.safe_horizon_ps(dom_a.id), Some(latency_ps));
    let dom_a_clk = Arc::clone(&dom_a.clock);
    let now_a = dom_a_clk.advance_ps(latency_ps - ev_ps);
    assert_eq!(now_a, latency_ps);
    let coord_h = Arc::clone(&coord);
    let dom_a_id = dom_a.id;
    let blocked = std::thread::spawn(move || {
        coord_h.wait_for_horizon(
            dom_a_id,
            latency_ps,
            latency_ps + 1_000,
            latency_ps + 64_000,
        )
    });
    std::thread::sleep(Duration::from_millis(15));
    assert_eq!(coord.domain_time_ps(dom_a.id), latency_ps);

    let now_b = dom_b.clock.advance_ps(10_000);
    assert!(coord.sync_domain(dom_b.id, now_b));
    assert!(blocked.join().unwrap());
    assert_eq!(coord.domain_time_ps(dom_a.id), latency_ps);
}

#[test]
fn aclint_detach_virtual_clock_restores_host_wfi_deadline() {
    use machina_core::wfi::WfiWaker;
    use machina_hw_intc::aclint::Aclint;

    let aclint = Arc::new(Aclint::new(1));
    let waker = Arc::new(WfiWaker::new());
    aclint.connect_hart_wfi_waker(0, Arc::clone(&waker));

    let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    aclint.attach_virtual_clock(Arc::clone(&vclock));
    assert!(waker.virtual_clock().is_some());

    // Detaching virtual clock must clear WfiWaker's virtual clock so host
    // clock deadlines work again without hanging.
    aclint.detach_virtual_clock();
    assert!(waker.virtual_clock().is_none());

    // Arm a 5 ms host timer (50_000 ticks at 10 MHz) and confirm WFI wakes.
    let now = aclint.read_mtime();
    aclint.set_mtimecmp(0, now + 50_000);

    let waker_bg = Arc::clone(&waker);
    let finished = Arc::new(AtomicBool::new(false));
    let finished_bg = Arc::clone(&finished);
    let waiter = std::thread::spawn(move || {
        let ok = waker_bg.wait_until(|| false);
        finished_bg.store(true, Ordering::Release);
        ok
    });

    let start = Instant::now();
    while !finished.load(Ordering::Acquire) {
        if start.elapsed() > Duration::from_secs(2) {
            waker.stop();
            panic!("host clock WFI hung after Aclint::detach_virtual_clock");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(waiter.join().unwrap());
    aclint.cancel_timers();
}

#[test]
fn virtual_can_and_eth_timed_delivery_uses_sender_and_recipient_clocks() {
    use std::collections::BTreeMap;

    use machina_hw_core::interconnect::{
        CanFrame, TimedDeliverFn, VirtualCanBus, VirtualEthernetHub,
    };

    let clk_a = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let clk_b = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let clk_c = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));

    // Place the three domains at distinct virtual times: B ahead, C behind.
    clk_a.advance_ps(10_000_000); // 10 us
    clk_b.advance_ps(40_000_000); // 40 us
    clk_c.advance_ps(5_000_000); // 5 us

    let mut clocks: BTreeMap<String, Arc<VirtualClock>> = BTreeMap::new();
    clocks.insert(String::from("ecu_a"), Arc::clone(&clk_a));
    clocks.insert(String::from("ecu_b"), Arc::clone(&clk_b));
    clocks.insert(String::from("ecu_c"), Arc::clone(&clk_c));

    let make_sched = |clocks: BTreeMap<String, Arc<VirtualClock>>,
                      tag: &'static str|
     -> TimedDeliverFn {
        Arc::new(move |src, dst, latency_ps, deliver| {
            let src_clk = &clocks[src];
            let dst_clk = &clocks[dst];
            let at_ps = src_clk.now_ps().saturating_add(latency_ps);
            dst_clk.event_queue().schedule_ps(
                at_ps,
                Some(tag),
                Arc::new(move |_| deliver()),
            );
        })
    };

    let latency_ps: u128 = 50_000_000; // 50 us
    let expected_at_ps = 60_000_000u128; // sender (10 us) + 50 us

    // CAN broadcast from ecu_a delivers to ecu_b and ecu_c on their own clocks
    // at sender_now + latency_ps (60 us), not max_now + latency_ps (90 us).
    let bus = VirtualCanBus::new();
    bus.set_timed_delivery(
        latency_ps,
        Some(make_sched(clocks.clone(), "can-test")),
    );
    let ep_a = bus.attach("ecu_a");
    let ep_b = bus.attach("ecu_b");
    let ep_c = bus.attach("ecu_c");

    let frame = CanFrame::new(0x222, false, &[0xde, 0xad]);
    ep_a.send(frame);
    assert_eq!(bus.frames_sent(), 1);
    assert_eq!(ep_b.pending(), 0);
    assert_eq!(ep_c.pending(), 0);
    assert_eq!(clk_b.next_event_ps(), Some(expected_at_ps));
    assert_eq!(clk_c.next_event_ps(), Some(expected_at_ps));

    clk_b.advance_ps(expected_at_ps - clk_b.now_ps());
    assert_eq!(ep_b.recv(), Some(frame));
    assert_eq!(ep_c.pending(), 0);

    clk_c.advance_ps(expected_at_ps - clk_c.now_ps());
    assert_eq!(ep_c.recv(), Some(frame));

    // Ethernet hub broadcast schedules each recipient independently on its own
    // domain clock at sender_now + latency_ps.
    clk_a.advance_ps(20_000_000); // sender now at 30 us -> arrival at 80 us
    let expected_eth_ps = 80_000_000u128;
    let hub = VirtualEthernetHub::new();
    hub.set_timed_delivery(latency_ps, Some(make_sched(clocks, "eth-test")));
    let p_a = hub.add_port("ecu_a");
    let p_b = hub.add_port("ecu_b");
    let p_c = hub.add_port("ecu_c");

    let mut eth_frame = vec![0xff; 6];
    eth_frame.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
    eth_frame.extend_from_slice(&[0x08, 0x00, 0x42, 0x43]);
    p_a.send_frame(&eth_frame);
    assert_eq!(p_b.pending(), 0);
    assert_eq!(p_c.pending(), 0);
    assert_eq!(clk_b.next_event_ps(), Some(expected_eth_ps));
    assert_eq!(clk_c.next_event_ps(), Some(expected_eth_ps));

    clk_b.advance_ps(expected_eth_ps - clk_b.now_ps() - 1);
    assert_eq!(p_b.pending(), 0);
    clk_b.advance_ps(1);
    assert_eq!(p_b.recv_frame(), Some(eth_frame.clone()));
    assert_eq!(p_c.pending(), 0);

    clk_c.advance_ps(expected_eth_ps - clk_c.now_ps());
    assert_eq!(p_c.recv_frame(), Some(eth_frame));
}

#[test]
fn event_queue_dispatch_due_serializes_concurrent_dispatchers() {
    let eq = Arc::new(EventQueue::new());
    let log = Arc::new(Mutex::new(Vec::<u32>::new()));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Barrier::new(2));

    let eq_cb1 = Arc::clone(&eq);
    let log_cb1 = Arc::clone(&log);
    let in_flight_cb1 = Arc::clone(&in_flight);
    let entered_cb1 = Arc::clone(&entered);
    eq.schedule_ps(
        100,
        Some("e1"),
        Arc::new(move |now_ps| {
            assert_eq!(in_flight_cb1.fetch_add(1, Ordering::SeqCst), 0);
            entered_cb1.wait();
            std::thread::sleep(Duration::from_millis(15));
            log_cb1.lock().unwrap().push(1);
            // Reentrant scheduling and nested dispatch on owning thread.
            let log_nested = Arc::clone(&log_cb1);
            eq_cb1.schedule_ps(
                150,
                Some("e1-nested"),
                Arc::new(move |_| {
                    log_nested.lock().unwrap().push(2);
                }),
            );
            eq_cb1.dispatch_due(150);
            assert_eq!(now_ps, 200);
            assert_eq!(in_flight_cb1.fetch_sub(1, Ordering::SeqCst), 1);
        }),
    );

    let log_cb2 = Arc::clone(&log);
    let in_flight_cb2 = Arc::clone(&in_flight);
    eq.schedule_ps(
        200,
        Some("e2"),
        Arc::new(move |_| {
            assert_eq!(in_flight_cb2.fetch_add(1, Ordering::SeqCst), 0);
            log_cb2.lock().unwrap().push(3);
            assert_eq!(in_flight_cb2.fetch_sub(1, Ordering::SeqCst), 1);
        }),
    );

    let eq_t2 = Arc::clone(&eq);
    let entered_t2 = Arc::clone(&entered);
    let t2 = std::thread::spawn(move || {
        entered_t2.wait();
        eq_t2.dispatch_due(200)
    });

    let d1 = eq.dispatch_due(200);
    let d2 = t2.join().unwrap();
    assert_eq!(d1 + d2, 2);
    assert_eq!(*log.lock().unwrap(), vec![1, 2, 3]);
}

#[test]
fn ptimer_virtual_stop_and_resume_preserves_elapsed_ticks() {
    let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let fires = Arc::new(AtomicUsize::new(0));
    let fires_cb = Arc::clone(&fires);
    let ptimer = Ptimer::new(
        Some(Arc::new(move || {
            fires_cb.fetch_add(1, Ordering::AcqRel);
        })),
        policy::NO_IMMEDIATE_TRIGGER
            | policy::NO_IMMEDIATE_RELOAD
            | policy::NO_COUNTER_ROUND_DOWN,
    );
    ptimer.attach_clock_source(
        ClockSource::from_virtual_clock(Arc::clone(&vclock)),
        "ptimer-stop-test",
    );
    ptimer.set_freq(1_000_000); // 1 tick = 1 us = 1_000_000 ps.
    ptimer.set_limit(100, true);
    ptimer.run(true);

    // Advance 40 ticks, then stop directly: 60 ticks must remain.
    vclock.advance_ps(40 * 1_000_000);
    ptimer.stop();
    assert_eq!(ptimer.get_count(), 60);
    assert_eq!(vclock.next_event_ps(), None);

    // Advance while stopped; remaining count must stay 60.
    vclock.advance_ps(50 * 1_000_000);
    assert_eq!(ptimer.get_count(), 60);
    assert_eq!(fires.load(Ordering::Acquire), 0);

    // Resume and advance 25 ticks, then stop inside a transaction: 35 remain.
    ptimer.run(true);
    vclock.advance_ps(25 * 1_000_000);
    ptimer.begin();
    ptimer.stop();
    ptimer.commit();
    assert_eq!(ptimer.get_count(), 35);
    assert_eq!(vclock.next_event_ps(), None);

    // Resume again; must fire after the remaining 35 ticks (not 100).
    let resume_ps = vclock.now_ps();
    ptimer.run(true);
    assert_eq!(vclock.next_event_ps(), Some(resume_ps + 35 * 1_000_000));
    assert_eq!(
        vclock.warp_to_next_event(),
        Some(resume_ps + 35 * 1_000_000)
    );
    assert_eq!(fires.load(Ordering::Acquire), 1);
}

#[test]
fn ptimer_periodic_virtual_rearm_preserves_phase_on_overshoot() {
    let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let fires = Arc::new(AtomicUsize::new(0));
    let fires_cb = Arc::clone(&fires);
    let ptimer = Ptimer::new(
        Some(Arc::new(move || {
            fires_cb.fetch_add(1, Ordering::AcqRel);
        })),
        policy::NO_IMMEDIATE_TRIGGER
            | policy::NO_IMMEDIATE_RELOAD
            | policy::NO_COUNTER_ROUND_DOWN,
    );
    ptimer.attach_clock_source(
        ClockSource::from_virtual_clock(Arc::clone(&vclock)),
        "ptimer-phase-test",
    );
    ptimer.set_freq(1_000_000); // 1 tick = 1 us = 1_000_000 ps.
    ptimer.set_limit(100, true); // 100 us period.
    ptimer.run(false);

    // Overshoot directly to 250 us: must fire for 100 us and 200 us, keep
    // phase aligned at 300 us, and report 50 remaining ticks.
    vclock.advance_ps(250 * 1_000_000);
    assert_eq!(fires.load(Ordering::Acquire), 2);
    assert_eq!(vclock.next_event_ps(), Some(300 * 1_000_000));
    assert_eq!(ptimer.get_count(), 50);
}

#[test]
fn stimulus_queue_preserves_interleaved_event_queue_order() {
    use machina_core::stimulus::{StimulusAction, StimulusQueue};

    let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let sq = Arc::new(StimulusQueue::new());
    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    let log_stim = Arc::clone(&log);
    sq.set_on_due(Some(Arc::new(move |ev, _| match ev.action {
        StimulusAction::GpioPin { level: true, .. } => {
            log_stim.lock().unwrap().push("gpio_high");
        }
        StimulusAction::GpioPin { level: false, .. } => {
            log_stim.lock().unwrap().push("gpio_low");
        }
        _ => {}
    })));
    sq.attach_virtual_clock(Arc::clone(&vclock));

    // Schedule GPIO high, then a timer callback, then GPIO low at the exact
    // same virtual timestamp.
    let ts = 1_000_000u128;
    sq.schedule_ps(
        ts,
        StimulusAction::GpioPin {
            device: "gpio0".to_string(),
            pin: 0,
            level: true,
        },
    );
    let log_timer = Arc::clone(&log);
    vclock.event_queue().schedule_ps(
        ts,
        Some("mid-timer"),
        Arc::new(move |_| {
            log_timer.lock().unwrap().push("timer");
        }),
    );
    sq.schedule_ps(
        ts,
        StimulusAction::GpioPin {
            device: "gpio0".to_string(),
            pin: 0,
            level: false,
        },
    );

    vclock.advance_ps(ts);
    assert_eq!(*log.lock().unwrap(), vec!["gpio_high", "timer", "gpio_low"]);
    assert_eq!(sq.pending_len(), 0);
}

#[test]
fn ptimer_rescale_only_affects_owning_timer_with_shared_tag() {
    let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let clk_a = Arc::new(Mutex::new(DeviceClock::new(1_000_000)));
    let clk_b = Arc::new(Mutex::new(DeviceClock::new(1_000_000)));
    let fires_a = Arc::new(AtomicUsize::new(0));
    let fires_b = Arc::new(AtomicUsize::new(0));

    let fa = Arc::clone(&fires_a);
    let timer_a = Ptimer::new(
        Some(Arc::new(move || {
            fa.fetch_add(1, Ordering::AcqRel);
        })),
        policy::NO_IMMEDIATE_TRIGGER
            | policy::NO_IMMEDIATE_RELOAD
            | policy::NO_COUNTER_ROUND_DOWN,
    );
    let fb = Arc::clone(&fires_b);
    let timer_b = Ptimer::new(
        Some(Arc::new(move || {
            fb.fetch_add(1, Ordering::AcqRel);
        })),
        policy::NO_IMMEDIATE_TRIGGER
            | policy::NO_IMMEDIATE_RELOAD
            | policy::NO_COUNTER_ROUND_DOWN,
    );

    timer_a.attach_device_clock(Arc::clone(&clk_a));
    timer_b.attach_device_clock(Arc::clone(&clk_b));
    // Both timers intentionally share the same tag on one VirtualClock.
    timer_a.attach_clock_source(
        ClockSource::from_virtual_clock(Arc::clone(&vclock)),
        "shared-wdt",
    );
    timer_b.attach_clock_source(
        ClockSource::from_virtual_clock(Arc::clone(&vclock)),
        "shared-wdt",
    );

    timer_a.set_limit(1_000_000, true);
    timer_b.set_limit(1_000_000, true);
    timer_a.run(true);
    timer_b.run(true);

    // Double clk_a to 2 MHz: timer_a moves to 0.5s while timer_b stays at 1.0s.
    DeviceClock::set_freq(&clk_a, 2_000_000);
    assert_eq!(vclock.warp_to_next_event(), Some(PS_PER_SEC / 2));
    assert_eq!(fires_a.load(Ordering::Acquire), 1);
    assert_eq!(fires_b.load(Ordering::Acquire), 0);

    assert_eq!(vclock.warp_to_next_event(), Some(PS_PER_SEC));
    assert_eq!(fires_b.load(Ordering::Acquire), 1);
}

#[test]
fn grouped_machines_shutdown_does_not_halt_surviving_peer_in_shared_domain() {
    let dir = work_tempdir();
    let dts = write_file(dir.path(), "grouped_rv.dts", PEER_RV_DTS.as_bytes());

    // Fast machine shuts down immediately via sifive,test0.
    let fast_insns = [
        rv_lui(3, 0x20010),
        rv_lui(4, 0x5),
        rv_addi(4, 4, 0x555),
        rv_sw(4, 3, 0),
        rv_jal(0, 0),
    ];
    let fast_elf = make_elf64_riscv(0x8000_0000, &insns_to_bytes(&fast_insns));
    let fast_path = write_file(dir.path(), "fast.elf", &fast_elf);

    // Slow machine spins for 4000 iterations before shutting down.
    let slow_insns = [
        rv_lui(1, 1), // x1 = 4096
        rv_addi(1, 1, -1),
        rv_bne(1, 0, -4),
        rv_lui(3, 0x20010),
        rv_lui(4, 0x5),
        rv_addi(4, 4, 0x555),
        rv_sw(4, 3, 0),
        rv_jal(0, 0),
    ];
    let slow_elf = make_elf64_riscv(0x8000_0000, &insns_to_bytes(&slow_insns));
    let slow_path = write_file(dir.path(), "slow.elf", &slow_elf);

    let backends = RuntimeBackends::new();
    let m_fast = build_machine_from_dts(
        &dts,
        None,
        &MachineOptions {
            kernel: Some(fast_path),
            serials: vec![SerialSpec::Null],
            ..MachineOptions::default()
        },
        &backends,
    )
    .expect("build fast machine");
    let m_slow = build_machine_from_dts(
        &dts,
        None,
        &MachineOptions {
            kernel: Some(slow_path),
            serials: vec![SerialSpec::Null],
            ..MachineOptions::default()
        },
        &backends,
    )
    .expect("build slow machine");

    let mut session = MultiMachineSession::new();
    session.add_machine("fast", m_fast).expect("add fast");
    session.add_machine("slow", m_slow).expect("add slow");
    session.set_virtual_time(VirtualTimeConfig {
        quantum_insns: 64,
        ..VirtualTimeConfig::default()
    });
    session
        .group_machines_in_domain("shared", &["fast", "slow"])
        .expect("group machines");

    let results = session.run_all().expect("run grouped session");
    assert_eq!(results["fast"].power, Some(PowerRequest::Shutdown));
    assert_eq!(results["slow"].power, Some(PowerRequest::Shutdown));
}

#[test]
fn quantum_scheduler_serializes_vcpu_turns_and_clock_commits() {
    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig {
        quantum_insns: 10,
        ..VirtualTimeConfig::default()
    }));
    let sched = Arc::new(QuantumScheduler::new(Arc::clone(&clock), 2));
    let order = Arc::new(Mutex::new(Vec::<(usize, u128)>::new()));
    let rounds = 6usize;

    std::thread::scope(|scope| {
        for vcpu in 0..2usize {
            let clk = Arc::clone(&clock);
            let sc = Arc::clone(&sched);
            let log = Arc::clone(&order);
            scope.spawn(move || {
                for _ in 0..rounds {
                    assert!(sc.acquire_turn(vcpu, || false));
                    if vcpu == 0 {
                        // Delay vCPU 0 to confirm vCPU 1 cannot overtake it.
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    let now_ps = clk.advance_by_insns(10);
                    log.lock().unwrap().push((vcpu, now_ps));
                    sc.yield_turn(vcpu);
                }
                sc.mark_exited(vcpu);
            });
        }
    });

    let recorded = order.lock().unwrap().clone();
    assert_eq!(recorded.len(), rounds * 2);
    for (step, &(vcpu, now_ps)) in recorded.iter().enumerate() {
        assert_eq!(vcpu, step % 2, "turn order diverged at step {step}");
        assert_eq!(
            now_ps,
            ((step as u128) + 1) * 10_000,
            "shared clock commit timestamp diverged at step {step}"
        );
    }
}

#[test]
fn time_domain_idle_wfi_advance_respects_inbound_causal_bound() {
    // 1. Two domain case: Domain A at 1_000 ps waiting for horizon 2_000 ps
    // with desired 64_000 ps, linked to idle WFI Domain B at 0 ps with
    // latency 1_000 ps. B must not advance past A.time_ps + latency = 2_000.
    let coord = TimeDomainCoordinator::new();
    let cfg = VirtualTimeConfig::default();
    let dom_a = coord.add_domain("dom_a", cfg, 1);
    let dom_b = coord.add_domain("dom_b", cfg, 1);
    let latency_ps: u128 = 1_000;
    coord.add_link(dom_a.id, dom_b.id, latency_ps);

    dom_a.clock.advance_ps(1_000);
    assert!(coord.sync_domain(dom_a.id, 1_000));
    coord.enter_vcpu_wfi(dom_b.id, 0);

    assert!(coord.wait_for_horizon(dom_a.id, 1_000, 2_000, 64_000));
    assert_eq!(
        dom_b.clock.now_ps(),
        2_000,
        "idle WFI neighbor must not advance past sender_time + link_latency"
    );
    assert_eq!(coord.domain_time_ps(dom_b.id), 2_000);

    // An inbound message sent by A at 1_000 ps arrives at 2_000 ps, which is
    // not in B's past and dispatches immediately at B's current virtual time.
    let delivered = Arc::new(AtomicBool::new(false));
    let delivered_cb = Arc::clone(&delivered);
    let arrival_ps = 1_000 + latency_ps;
    assert!(arrival_ps >= dom_b.clock.now_ps());
    dom_b.clock.event_queue().schedule_ps(
        arrival_ps,
        Some("inbound-from-a"),
        Arc::new(move |_| {
            delivered_cb.store(true, Ordering::Release);
        }),
    );
    assert_eq!(dom_b.clock.dispatch_due_events(), 1);
    assert!(delivered.load(Ordering::Acquire));
    coord.leave_vcpu_wfi(dom_b.id, 0);

    // 2. Three domain chain A -- B(WFI) -- C(0, waiting): B is additionally
    // constrained by C at 0 ps + latency 1_000 ps = 1_000 ps, so B advances
    // only to 1_000 ps (still unblocking A at 2_000 ps without overshooting C).
    let coord3 = TimeDomainCoordinator::new();
    let d_a = coord3.add_domain("a", cfg, 1);
    let d_b = coord3.add_domain("b", cfg, 1);
    let d_c = coord3.add_domain("c", cfg, 1);
    coord3.add_link(d_a.id, d_b.id, latency_ps);
    coord3.add_link(d_b.id, d_c.id, latency_ps);

    d_a.clock.advance_ps(1_000);
    assert!(coord3.sync_domain(d_a.id, 1_000));
    coord3.enter_vcpu_wfi(d_b.id, 0);

    let coord3_c = Arc::clone(&coord3);
    let d_c_id = d_c.id;
    let c_waiter = std::thread::spawn(move || {
        coord3_c.wait_for_horizon(d_c_id, 0, 1_500, 64_000)
    });
    std::thread::sleep(Duration::from_millis(10));

    assert!(coord3.wait_for_horizon(d_a.id, 1_000, 2_000, 64_000));
    assert_eq!(
        d_b.clock.now_ps(),
        1_000,
        "B must respect C's inbound bound (0 + 1_000 = 1_000)"
    );
    assert_eq!(coord3.domain_time_ps(d_b.id), 1_000);

    // Advancing C lets c_waiter finish cleanly.
    coord3.mark_domain_exited(d_a.id);
    coord3.leave_vcpu_wfi(d_b.id, 0);
    coord3.mark_domain_exited(d_b.id);
    assert!(c_waiter.join().unwrap());
}

#[test]
fn quantum_scheduler_wfi_handoff_wakes_turn_waiter() {
    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let sched = Arc::new(QuantumScheduler::new(Arc::clone(&clock), 2));
    let v1_acquired = Arc::new(AtomicBool::new(false));
    let v0_wake = Arc::new(AtomicBool::new(false));

    // vCPU 0 holds the initial turn while vCPU 1 blocks in acquire_turn.
    assert!(sched.acquire_turn(0, || false));

    let sched_v1 = Arc::clone(&sched);
    let clock_v1 = Arc::clone(&clock);
    let v1_acq = Arc::clone(&v1_acquired);
    let v0_wk = Arc::clone(&v0_wake);
    let t1 = std::thread::spawn(move || {
        assert!(sched_v1.acquire_turn(1, || false));
        v1_acq.store(true, Ordering::Release);
        clock_v1.advance_by_insns(5);
        v0_wk.store(true, Ordering::Release);
        sched_v1.wake_all();
        sched_v1.mark_exited(1);
    });

    std::thread::sleep(Duration::from_millis(15));
    assert!(
        !v1_acquired.load(Ordering::Acquire),
        "vCPU 1 must wait while vCPU 0 holds the turn"
    );

    // vCPU 0 enters WFI directly without yielding first; this must hand off
    // the turn and wake vCPU 1 without deadlocking.
    let woken = sched.enter_wfi(0, || v0_wake.load(Ordering::Acquire));
    assert!(woken);
    t1.join().unwrap();
    assert!(v1_acquired.load(Ordering::Acquire));
    assert_eq!(clock.insns(), 5);
    sched.mark_exited(0);
}

#[test]
fn ptimer_tick_drive_and_schedule_honor_device_clock_gating() {
    use machina_hw_timer::{drive_ptimer, schedule_ptimer};

    // 1. Direct tick() / step() and drive_ptimer() honor clock gating without
    // decrementing counter or accumulating residual ticks while gated.
    let clk = Arc::new(Mutex::new(DeviceClock::new(1_000_000))); // 1 us period
    let fires = Arc::new(AtomicUsize::new(0));
    let fires_cb = Arc::clone(&fires);
    let ptimer = Ptimer::new(
        Some(Arc::new(move || {
            fires_cb.fetch_add(1, Ordering::AcqRel);
        })),
        policy::NO_IMMEDIATE_TRIGGER
            | policy::NO_IMMEDIATE_RELOAD
            | policy::NO_COUNTER_ROUND_DOWN,
    );
    ptimer.attach_device_clock(Arc::clone(&clk));
    ptimer.set_limit(4, true);
    ptimer.run(true);

    // Gate off the device clock: tick(), step(), and drive_ptimer() must be
    // complete no ops.
    DeviceClock::set_enabled(&clk, false);
    assert!(ptimer.is_clock_gated());
    assert!(!ptimer.tick());
    assert_eq!(ptimer.step(10), 0);
    let local_clk = ClockSource::new();
    assert_eq!(drive_ptimer(&ptimer, &local_clk, 10_500), 0);
    assert_eq!(ptimer.get_count(), 4);
    assert_eq!(fires.load(Ordering::Acquire), 0);

    // Ungate and confirm full 4 ticks remain with no leaked residual.
    DeviceClock::set_enabled(&clk, true);
    assert!(!ptimer.is_clock_gated());
    assert_eq!(drive_ptimer(&ptimer, &local_clk, 3_500), 0);
    assert_eq!(ptimer.get_count(), 1);
    assert_eq!(fires.load(Ordering::Acquire), 0);
    assert_eq!(drive_ptimer(&ptimer, &local_clk, 500), 1);
    assert_eq!(fires.load(Ordering::Acquire), 1);

    // 2. schedule_ptimer() pauses countdown while gated and resumes cleanly
    // once the device clock is reenabled.
    let sched_fires = Arc::new(AtomicUsize::new(0));
    let sched_fires_cb = Arc::clone(&sched_fires);
    let sched_ptimer = Ptimer::new(
        Some(Arc::new(move || {
            sched_fires_cb.fetch_add(1, Ordering::AcqRel);
        })),
        policy::NO_IMMEDIATE_TRIGGER
            | policy::NO_IMMEDIATE_RELOAD
            | policy::NO_COUNTER_ROUND_DOWN,
    );
    let sched_clk = Arc::new(Mutex::new(DeviceClock::new(1_000_000)));
    sched_ptimer.attach_device_clock(Arc::clone(&sched_clk));
    sched_ptimer.set_limit(3, true);
    sched_ptimer.run(true);

    let timer_clock = ClockSource::new();
    let _handle =
        schedule_ptimer(Arc::clone(&sched_ptimer), timer_clock.clone());

    DeviceClock::set_enabled(&sched_clk, false);
    for _ in 0..5 {
        timer_clock.advance_ns(1_000);
    }
    assert_eq!(sched_ptimer.get_count(), 3);
    assert_eq!(sched_fires.load(Ordering::Acquire), 0);

    DeviceClock::set_enabled(&sched_clk, true);
    timer_clock.advance_ns(1_000);
    timer_clock.advance_ns(1_000);
    assert_eq!(sched_ptimer.get_count(), 1);
    assert_eq!(sched_fires.load(Ordering::Acquire), 0);
    timer_clock.advance_ns(1_000);
    assert_eq!(sched_fires.load(Ordering::Acquire), 1);
}

#[test]
fn ptimer_detach_and_rebind_virtual_clock_preserves_elapsed_ticks() {
    let clk_a = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let clk_b = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let fires = Arc::new(AtomicUsize::new(0));
    let fires_cb = Arc::clone(&fires);
    let ptimer = Ptimer::new(
        Some(Arc::new(move || {
            fires_cb.fetch_add(1, Ordering::AcqRel);
        })),
        policy::NO_IMMEDIATE_TRIGGER
            | policy::NO_IMMEDIATE_RELOAD
            | policy::NO_COUNTER_ROUND_DOWN,
    );
    ptimer.attach_clock_source(
        ClockSource::from_virtual_clock(Arc::clone(&clk_a)),
        "ptimer-rebind",
    );
    ptimer.set_freq(1_000_000); // 1 tick = 1 us = 1_000_000 ps.
    ptimer.set_limit(100, true);
    ptimer.run(true);

    // Advance 40 ticks on clk_a, then detach: remaining count must stay 60.
    clk_a.advance_ps(40 * 1_000_000);
    assert_eq!(ptimer.get_count(), 60);
    ptimer.detach_clock_source();
    assert_eq!(ptimer.get_count(), 60);
    assert_eq!(clk_a.next_event_ps(), None);

    // Advance clk_b to 10 us and rebind: expiry must be scheduled for the
    // remaining 60 us (at t = 70 us), not a full 100 us.
    clk_b.advance_ps(10 * 1_000_000);
    ptimer.attach_clock_source(
        ClockSource::from_virtual_clock(Arc::clone(&clk_b)),
        "ptimer-rebind-b",
    );
    assert_eq!(clk_b.next_event_ps(), Some(70 * 1_000_000));
    assert_eq!(clk_b.warp_to_next_event(), Some(70 * 1_000_000));
    assert_eq!(fires.load(Ordering::Acquire), 1);
}

#[cfg(unix)]
#[test]
fn hub_net_backend_timed_delivery_completes_rx_synchronously_in_event() {
    use machina_core::address::GPA;
    use machina_hw_core::interconnect::{TimedDeliverFn, VirtualEthernetHub};
    use machina_hw_core::irq::IrqLine;
    use machina_hw_core::net::{HubNetBackend, NetBackend};
    use machina_hw_virtio::mmio::VirtioMmio;
    use machina_hw_virtio::net::{VirtioNet, VIRTIO_NET_HDR_SIZE_BASE};
    use machina_hw_virtio::queue::VirtQueue;
    use machina_hw_virtio::VirtioDevice;
    use machina_memory::address_space::AddressSpace;
    use machina_memory::region::MemoryRegion;

    let clk_a = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let clk_b = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let latency_ps: u128 = 50_000_000; // 50 us

    let hub = VirtualEthernetHub::new();
    let clk_a_sched = Arc::clone(&clk_a);
    let clk_b_sched = Arc::clone(&clk_b);
    let sched: TimedDeliverFn = Arc::new(move |src, dst, lat_ps, deliver| {
        let src_clk = if src == "vm0" {
            &clk_a_sched
        } else {
            &clk_b_sched
        };
        let dst_clk = if dst == "vm0" {
            &clk_a_sched
        } else {
            &clk_b_sched
        };
        let at_ps = src_clk.now_ps().saturating_add(lat_ps);
        dst_clk.event_queue().schedule_ps(
            at_ps,
            Some("eth-sync-test"),
            Arc::new(move |_| deliver()),
        );
    });
    hub.set_timed_delivery(latency_ps, Some(sched));

    let backend_a =
        Arc::new(HubNetBackend::new(hub.add_port("vm0")).expect("hub net a"));
    let backend_b =
        Arc::new(HubNetBackend::new(hub.add_port("vm1")).expect("hub net b"));

    const RAM_BASE: u64 = 0x8000_0000;
    let make_ram = || {
        let mut root = MemoryRegion::container("dma", u64::MAX);
        let (ram, _) = MemoryRegion::ram("ram", 2 * 1024 * 1024);
        root.add_subregion(ram, GPA::new(RAM_BASE));
        Arc::new(AddressSpace::new(root))
    };
    let space_a = make_ram();
    let space_b = make_ram();

    let mac_a = [0x52, 0x54, 0x00, 0x00, 0x00, 0x11];
    let mac_b = [0x52, 0x54, 0x00, 0x00, 0x00, 0x12];
    let mut net_a =
        VirtioNet::new(Arc::clone(&backend_a) as Arc<dyn NetBackend>, mac_a);
    let net_b =
        VirtioNet::new(Arc::clone(&backend_b) as Arc<dyn NetBackend>, mac_b);
    let sink_b = Arc::new(TestIrqSink::new());
    let mmio_b = VirtioMmio::new(
        Box::new(net_b),
        IrqLine::new(Arc::clone(&sink_b) as Arc<dyn IrqSink>, 1),
        Arc::clone(&space_b),
    );

    // Prepare node B RX virtqueue 0.
    let rx_desc = 0x10000u64;
    let rx_avail = 0x11000u64;
    let rx_used = 0x12000u64;
    let rx_buf = 0x13000u64;
    let mut desc = [0u8; 16];
    desc[0..8].copy_from_slice(&(RAM_BASE + rx_buf).to_le_bytes());
    desc[8..12].copy_from_slice(&2048u32.to_le_bytes());
    desc[12..14].copy_from_slice(&2u16.to_le_bytes()); // VRING_DESC_F_WRITE
    assert!(space_b.write_bytes(GPA::new(RAM_BASE + rx_desc), &desc));
    let mut avail = [0u8; 6];
    avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    assert!(space_b.write_bytes(GPA::new(RAM_BASE + rx_avail), &avail));
    assert!(space_b.write_bytes(GPA::new(RAM_BASE + rx_used), &[0u8; 4]));

    mmio_b.write(0x030, 4, 0);
    mmio_b.write(0x038, 4, 16);
    mmio_b.write(0x080, 4, (RAM_BASE + rx_desc) & 0xffff_ffff);
    mmio_b.write(0x084, 4, (RAM_BASE + rx_desc) >> 32);
    mmio_b.write(0x090, 4, (RAM_BASE + rx_avail) & 0xffff_ffff);
    mmio_b.write(0x094, 4, (RAM_BASE + rx_avail) >> 32);
    mmio_b.write(0x0a0, 4, (RAM_BASE + rx_used) & 0xffff_ffff);
    mmio_b.write(0x0a4, 4, (RAM_BASE + rx_used) >> 32);
    mmio_b.write(0x044, 4, 1);
    mmio_b.write(0x070, 4, 0x0f); // DRIVER_OK

    // Build Ethernet frame and transmit from node A at t = 0.
    let mut wire_frame = Vec::new();
    wire_frame.extend_from_slice(&mac_b);
    wire_frame.extend_from_slice(&mac_a);
    wire_frame.extend_from_slice(&0x0800u16.to_be_bytes());
    wire_frame.extend_from_slice(b"SYNC_ETH_PAYLOAD");
    let hdr = VIRTIO_NET_HDR_SIZE_BASE;
    let mut tx_packet = vec![0u8; hdr + wire_frame.len()];
    tx_packet[hdr..].copy_from_slice(&wire_frame);

    let tx_desc = 0x1000u64;
    let tx_avail = 0x2000u64;
    let tx_used = 0x3000u64;
    let tx_data = 0x4000u64;
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_data), &tx_packet));
    let mut tdesc = [0u8; 16];
    tdesc[0..8].copy_from_slice(&(RAM_BASE + tx_data).to_le_bytes());
    tdesc[8..12].copy_from_slice(&(tx_packet.len() as u32).to_le_bytes());
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_desc), &tdesc));
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_avail), &avail));
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_used), &[0u8; 4]));

    let mut tx_q = VirtQueue::new();
    tx_q.num = 16;
    tx_q.ready = true;
    tx_q.desc_addr = RAM_BASE + tx_desc;
    tx_q.avail_addr = RAM_BASE + tx_avail;
    tx_q.used_addr = RAM_BASE + tx_used;
    assert_eq!(net_a.handle_queue_space(1, &mut tx_q, &space_a), 1);

    // Schedule a follow up timer event at the exact same arrival timestamp to
    // verify RX IRQ and virtqueue write are visible before subsequent events.
    let saw_rx_before_timer = Arc::new(AtomicBool::new(false));
    let saw_rx_cb = Arc::clone(&saw_rx_before_timer);
    let sink_b_cb = Arc::clone(&sink_b);
    let space_b_cb = Arc::clone(&space_b);
    clk_b.event_queue().schedule_ps(
        latency_ps,
        Some("after-rx-timer"),
        Arc::new(move |_| {
            let mut raw = [0u8; 2];
            assert!(space_b_cb
                .read_bytes(GPA::new(RAM_BASE + rx_used + 2), &mut raw));
            let used_idx = u16::from_le_bytes(raw);
            if used_idx == 1 && sink_b_cb.level() {
                saw_rx_cb.store(true, Ordering::Release);
            }
        }),
    );

    // Before arrival timestamp: neither RX ring nor IRQ has updated.
    clk_b.advance_ps(latency_ps - 1);
    let mut raw = [0u8; 2];
    assert!(space_b.read_bytes(GPA::new(RAM_BASE + rx_used + 2), &mut raw));
    assert_eq!(u16::from_le_bytes(raw), 0);
    assert!(!sink_b.level());

    // Advancing 1 ps dispatches the timed Ethernet event synchronously without
    // any sleep or async polling, before the subsequent timer callback.
    clk_b.advance_ps(1);
    assert!(saw_rx_before_timer.load(Ordering::Acquire));
    assert!(sink_b.level());
    let mut received = vec![0u8; hdr + wire_frame.len()];
    assert!(space_b.read_bytes(GPA::new(RAM_BASE + rx_buf), &mut received));
    assert_eq!(&received[hdr..], wire_frame.as_slice());

    drop(mmio_b);
    drop(net_a);
}

#[test]
fn quantum_scheduler_wake_all_publishes_wfi_readiness_before_turn_handoff() {
    let clock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let sched = Arc::new(QuantumScheduler::new(Arc::clone(&clock), 2));
    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let v0_wake = Arc::new(AtomicBool::new(false));
    let v0_in_wfi = Arc::new(AtomicBool::new(false));

    let sched_v0 = Arc::clone(&sched);
    let log_v0 = Arc::clone(&log);
    let v0_wk = Arc::clone(&v0_wake);
    let v0_parked = Arc::clone(&v0_in_wfi);
    let t0 = std::thread::spawn(move || {
        assert!(sched_v0.acquire_turn(0, || false));
        log_v0.lock().unwrap().push("v0_enter_wfi");
        v0_parked.store(true, Ordering::Release);
        assert!(sched_v0.enter_wfi(0, || v0_wk.load(Ordering::Acquire)));
        // Artificially delay vCPU 0's host wakeup before acquiring its turn;
        // vCPU 1 must still have handed the turn to vCPU 0 deterministically.
        std::thread::sleep(Duration::from_millis(20));
        assert!(sched_v0.acquire_turn(0, || false));
        log_v0.lock().unwrap().push("v0_after_wake");
        sched_v0.yield_turn(0);
        sched_v0.mark_exited(0);
    });

    // Wait for vCPU 0 to park in WFI and hand the turn to vCPU 1.
    while !v0_in_wfi.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    assert!(sched.acquire_turn(1, || false));
    log.lock().unwrap().push("v1_wake_and_yield");
    v0_wake.store(true, Ordering::Release);
    sched.wake_all();
    // Yield and immediately request the next turn without waiting for vCPU 0's
    // host thread to run; vCPU 1 must block until vCPU 0 completes its turn.
    sched.yield_turn(1);
    assert!(sched.acquire_turn(1, || false));
    log.lock().unwrap().push("v1_second_turn");
    sched.mark_exited(1);

    t0.join().unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "v0_enter_wfi",
            "v1_wake_and_yield",
            "v0_after_wake",
            "v1_second_turn",
        ]
    );
}

#[test]
fn k230_wdt_preserves_virtual_phase_on_overshoot() {
    use machina_hw_watchdog::k230::CCVR;

    let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let wdt = K230Wdt::new_named("k230-wdt-phase");
    let sink = Arc::new(TestIrqSink::new());
    wdt.connect_irq(InterruptSource::new(
        Arc::clone(&sink) as Arc<dyn IrqSink>,
        0,
    ));
    wdt.attach_clock_source(ClockSource::from_virtual_clock(Arc::clone(
        &vclock,
    )));

    // TOP = 1 -> 2^17 = 131_072 ticks at 32_768 Hz = 4 virtual seconds.
    let mmio = K230WdtMmio(Arc::clone(&wdt));
    mmio.write(TORR, 4, 1);
    mmio.write(CR, 4, u64::from(CR_RMOD | CR_WDT_EN));
    assert_eq!(vclock.next_event_ps(), Some(4 * PS_PER_SEC));

    // Advance directly to 10 s: 4 s and 8 s expiries fire, next expiry stays
    // aligned at 12 s (not 14 s), and CCVR reports 2 s remaining (65_536).
    vclock.advance_ps(10 * PS_PER_SEC);
    assert!(sink.level());
    assert_eq!(
        mmio.read(STAT, 4) & u64::from(STAT_INT),
        u64::from(STAT_INT)
    );
    assert_eq!(vclock.next_event_ps(), Some(12 * PS_PER_SEC));
    assert_eq!(mmio.read(CCVR, 4), 65_536);

    // Clearing interrupt and advancing 2 s fires the phase aligned 12 s expiry.
    mmio.write(EOI, 4, 1);
    assert!(!sink.level());
    vclock.advance_ps(2 * PS_PER_SEC);
    assert!(sink.level());
    assert_eq!(vclock.next_event_ps(), Some(16 * PS_PER_SEC));
}

#[cfg(unix)]
#[test]
fn hub_net_backend_zero_latency_virtual_delivery_is_synchronous() {
    use machina_core::address::GPA;
    use machina_hw_core::interconnect::{TimedDeliverFn, VirtualEthernetHub};
    use machina_hw_core::irq::IrqLine;
    use machina_hw_core::net::{HubNetBackend, NetBackend};
    use machina_hw_virtio::mmio::VirtioMmio;
    use machina_hw_virtio::net::{VirtioNet, VIRTIO_NET_HDR_SIZE_BASE};
    use machina_hw_virtio::queue::VirtQueue;
    use machina_hw_virtio::VirtioDevice;
    use machina_memory::address_space::AddressSpace;
    use machina_memory::region::MemoryRegion;

    // Shared domain zero latency Ethernet hub configured with a virtual time
    // scheduler at latency_ps == 0.
    let shared_clk = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    let hub = VirtualEthernetHub::new();
    let clk_sched = Arc::clone(&shared_clk);
    let sched: TimedDeliverFn = Arc::new(move |_src, _dst, lat_ps, deliver| {
        let at_ps = clk_sched.now_ps().saturating_add(lat_ps);
        clk_sched.event_queue().schedule_ps(
            at_ps,
            Some("eth-zero-lat"),
            Arc::new(move |_| deliver()),
        );
    });
    hub.set_timed_delivery(0, Some(sched));
    assert!(hub.is_timed_delivery());

    let backend_a =
        Arc::new(HubNetBackend::new(hub.add_port("vm0")).expect("hub net a"));
    let backend_b =
        Arc::new(HubNetBackend::new(hub.add_port("vm1")).expect("hub net b"));

    const RAM_BASE: u64 = 0x8000_0000;
    let make_ram = || {
        let mut root = MemoryRegion::container("dma", u64::MAX);
        let (ram, _) = MemoryRegion::ram("ram", 2 * 1024 * 1024);
        root.add_subregion(ram, GPA::new(RAM_BASE));
        Arc::new(AddressSpace::new(root))
    };
    let space_a = make_ram();
    let space_b = make_ram();

    let mac_a = [0x52, 0x54, 0x00, 0x00, 0x00, 0x21];
    let mac_b = [0x52, 0x54, 0x00, 0x00, 0x00, 0x22];
    let mut net_a =
        VirtioNet::new(Arc::clone(&backend_a) as Arc<dyn NetBackend>, mac_a);
    let net_b =
        VirtioNet::new(Arc::clone(&backend_b) as Arc<dyn NetBackend>, mac_b);
    let sink_b = Arc::new(TestIrqSink::new());
    let mmio_b = VirtioMmio::new(
        Box::new(net_b),
        IrqLine::new(Arc::clone(&sink_b) as Arc<dyn IrqSink>, 1),
        Arc::clone(&space_b),
    );

    let rx_desc = 0x10000u64;
    let rx_avail = 0x11000u64;
    let rx_used = 0x12000u64;
    let rx_buf = 0x13000u64;
    let mut desc = [0u8; 16];
    desc[0..8].copy_from_slice(&(RAM_BASE + rx_buf).to_le_bytes());
    desc[8..12].copy_from_slice(&2048u32.to_le_bytes());
    desc[12..14].copy_from_slice(&2u16.to_le_bytes());
    assert!(space_b.write_bytes(GPA::new(RAM_BASE + rx_desc), &desc));
    let mut avail = [0u8; 6];
    avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    assert!(space_b.write_bytes(GPA::new(RAM_BASE + rx_avail), &avail));
    assert!(space_b.write_bytes(GPA::new(RAM_BASE + rx_used), &[0u8; 4]));

    mmio_b.write(0x030, 4, 0);
    mmio_b.write(0x038, 4, 16);
    mmio_b.write(0x080, 4, (RAM_BASE + rx_desc) & 0xffff_ffff);
    mmio_b.write(0x084, 4, (RAM_BASE + rx_desc) >> 32);
    mmio_b.write(0x090, 4, (RAM_BASE + rx_avail) & 0xffff_ffff);
    mmio_b.write(0x094, 4, (RAM_BASE + rx_avail) >> 32);
    mmio_b.write(0x0a0, 4, (RAM_BASE + rx_used) & 0xffff_ffff);
    mmio_b.write(0x0a4, 4, (RAM_BASE + rx_used) >> 32);
    mmio_b.write(0x044, 4, 1);
    mmio_b.write(0x070, 4, 0x0f); // DRIVER_OK

    let mut wire_frame = Vec::new();
    wire_frame.extend_from_slice(&mac_b);
    wire_frame.extend_from_slice(&mac_a);
    wire_frame.extend_from_slice(&0x0800u16.to_be_bytes());
    wire_frame.extend_from_slice(b"ZERO_LAT_SYNC");
    let hdr = VIRTIO_NET_HDR_SIZE_BASE;
    let mut tx_packet = vec![0u8; hdr + wire_frame.len()];
    tx_packet[hdr..].copy_from_slice(&wire_frame);

    let tx_desc = 0x1000u64;
    let tx_avail = 0x2000u64;
    let tx_used = 0x3000u64;
    let tx_data = 0x4000u64;
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_data), &tx_packet));
    let mut tdesc = [0u8; 16];
    tdesc[0..8].copy_from_slice(&(RAM_BASE + tx_data).to_le_bytes());
    tdesc[8..12].copy_from_slice(&(tx_packet.len() as u32).to_le_bytes());
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_desc), &tdesc));
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_avail), &avail));
    assert!(space_a.write_bytes(GPA::new(RAM_BASE + tx_used), &[0u8; 4]));

    let mut tx_q = VirtQueue::new();
    tx_q.num = 16;
    tx_q.ready = true;
    tx_q.desc_addr = RAM_BASE + tx_desc;
    tx_q.avail_addr = RAM_BASE + tx_avail;
    tx_q.used_addr = RAM_BASE + tx_used;
    assert_eq!(net_a.handle_queue_space(1, &mut tx_q, &space_a), 1);

    // Zero latency event is queued at current time 0 ps and completes RX ring
    // and IRQ synchronously when dispatched without any host worker sleep.
    assert_eq!(shared_clk.next_event_ps(), Some(0));
    assert_eq!(shared_clk.dispatch_due_events(), 1);
    let mut raw = [0u8; 2];
    assert!(space_b.read_bytes(GPA::new(RAM_BASE + rx_used + 2), &mut raw));
    assert_eq!(u16::from_le_bytes(raw), 1);
    assert!(sink_b.level());
    let mut received = vec![0u8; hdr + wire_frame.len()];
    assert!(space_b.read_bytes(GPA::new(RAM_BASE + rx_buf), &mut received));
    assert_eq!(&received[hdr..], wire_frame.as_slice());

    drop(mmio_b);
    drop(net_a);
}

#[test]
fn clock_registry_binds_probed_peripherals_without_device_vclock_plumbing() {
    let dir = work_tempdir();
    let dts = r#"/dts-v1/;
/ {
    #address-cells = <2>;
    #size-cells = <2>;
    compatible = "acme,unified-clk-board";
    chosen { machina,boot-protocol = "elf"; };
    cpus {
        #address-cells = <1>;
        #size-cells = <0>;
        cpu0: cpu@0 {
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
    };
    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x80000000 0x0 0x00100000>;
    };
    wdt_clk: clock-wdt {
        compatible = "fixed-clock";
        #clock-cells = <0>;
        clock-frequency = <32768>;
        clock-output-names = "wdt_ref";
    };
    soc {
        #address-cells = <2>;
        #size-cells = <2>;
        compatible = "simple-bus";
        ranges;
        wdt0: watchdog@91100000 {
            compatible = "machina,k230-wdt";
            reg = <0x0 0x91100000 0x0 0x100>;
            clocks = <&wdt_clk>;
        };
        wdt1: watchdog@91101000 {
            compatible = "machina,k230-wdt";
            reg = <0x0 0x91101000 0x0 0x100>;
        };
    };
};
"#;
    let dts_path = write_file(dir.path(), "unified_clk.dts", dts.as_bytes());
    let elf = make_elf64_riscv(0x8000_0000, &rv_jal(0, 0).to_le_bytes());
    let kernel = write_file(dir.path(), "unified_nop.elf", &elf);
    let backends = RuntimeBackends::new();
    let machine = build_machine_from_dts(
        &dts_path,
        None,
        &MachineOptions {
            kernel: Some(kernel),
            ..MachineOptions::default()
        },
        &backends,
    )
    .expect("build machine with unified ClockRegistry");

    let wdt0_dt = machine.device::<K230WdtDt>("wdt0").expect("wdt0");
    let wdt1_dt = machine.device::<K230WdtDt>("wdt1").expect("wdt1");
    let mmio0 = K230WdtMmio(Arc::clone(wdt0_dt.device()));
    let mmio1 = K230WdtMmio(Arc::clone(wdt1_dt.device()));

    // Arm both watchdogs (one using a DT fixed-clock, one using its default
    // clock) before binding virtual time.
    mmio0.write(TORR, 4, 1); // 4 s at 32_768 Hz
    mmio0.write(CR, 4, u64::from(CR_RMOD | CR_WDT_EN));
    mmio1.write(TORR, 4, 0); // 2 s at 32_768 Hz
    mmio1.write(CR, 4, u64::from(CR_RMOD | CR_WDT_EN));

    // Binding the registry's virtual clock automatically schedules both
    // watchdogs with zero per device virtual clock calls.
    let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
    machine
        .clocks()
        .bind_virtual_clock(Some(Arc::clone(&vclock)));
    assert_eq!(vclock.next_event_ps(), Some(2 * PS_PER_SEC));

    assert_eq!(vclock.warp_to_next_event(), Some(2 * PS_PER_SEC));
    assert_eq!(
        mmio1.read(STAT, 4) & u64::from(STAT_INT),
        u64::from(STAT_INT)
    );
    assert_eq!(mmio0.read(STAT, 4) & u64::from(STAT_INT), 0);

    assert_eq!(vclock.warp_to_next_event(), Some(4 * PS_PER_SEC));
    assert_eq!(
        mmio0.read(STAT, 4) & u64::from(STAT_INT),
        u64::from(STAT_INT)
    );

    // Unbinding cancels pending events cleanly on the virtual clock.
    machine.clocks().bind_virtual_clock(None);
    assert_eq!(vclock.next_event_ps(), None);
}

#[test]
fn loongarch_idle_timer_advances_virtual_time_in_event_order() {
    use machina_accel::ir::tb::EXCP_LOONGARCH_WFI;
    use machina_accel::{ArchExitAction, GuestCpu};
    use machina_guest_loongarch::loongarch::cpu::{
        LoongArchCpu, LoongArchCpuInterruptState,
    };
    use machina_guest_loongarch::loongarch::csr::{
        CSR_CRMD, CSR_ECFG, CSR_EENTRY, CSR_TCFG, CSR_TVAL,
    };
    use machina_memory::ram::RamBlock;
    use machina_system::loongarch_cpu::LoongArchFullSystemCpu;

    let ram = Arc::new(RamBlock::new(4096));
    let mut raw_cpu = LoongArchCpu::new();
    raw_cpu.csr_write(CSR_CRMD, 0x04); // IE = 1
    raw_cpu.csr_write(CSR_ECFG, 1 << 11); // LIE.TI = 1
    raw_cpu.csr_write(CSR_EENTRY, 0x1000);
    // TCFG: En = 1, InitVal[47:2] -> initial countdown = 1_000 ticks
    // (1_000_000 ps at 1 GHz).
    raw_cpu.csr_write(CSR_TCFG, 1_000 | 1);
    assert_eq!(raw_cpu.tval(), 1_000);

    let stop_flag = Arc::new(AtomicBool::new(true));
    let intr = Arc::new(LoongArchCpuInterruptState::default());
    let mut fs_cpu = LoongArchFullSystemCpu::new_with_interrupts(
        raw_cpu, ram, 0x0, None, stop_flag, intr,
    );

    let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig {
        cpu_freq_hz: 1_000_000_000,
        ..VirtualTimeConfig::default()
    }));
    let sched = Arc::new(QuantumScheduler::new(Arc::clone(&vclock), 1));
    fs_cpu.set_virtual_time(Arc::clone(&vclock), sched, 0);

    // Schedule an earlier stimulus event at 400_000 ps (before the 1_000_000 ps
    // timer expiry) and record event timestamps.
    let events = Arc::new(Mutex::new(Vec::<(&'static str, u128)>::new()));
    let ev_stim = Arc::clone(&events);
    vclock.event_queue().schedule_ps(
        400_000,
        Some("earlier-stim"),
        Arc::new(move |now_ps| {
            ev_stim.lock().unwrap().push(("stimulus", now_ps));
        }),
    );

    let action = fs_cpu.handle_arch_exit(EXCP_LOONGARCH_WFI);
    assert_eq!(action, ArchExitAction::Continue);
    // Virtual clock must have advanced to the timer expiry (1_000_000 ps),
    // dispatching the earlier stimulus at 400_000 ps first, then jumping to
    // the timer trap entry at EENTRY.
    assert_eq!(vclock.now_ps(), 1_000_000);
    assert_eq!(*events.lock().unwrap(), vec![("stimulus", 400_000)]);
    assert_eq!(fs_cpu.cpu.pc(), 0x1000);
    assert_eq!(fs_cpu.cpu.csr_read(CSR_TVAL), 0);
}

#[test]
fn grouped_machine_early_startup_failure_does_not_hang_peer() {
    use machina_platform::LoaderSpec;

    let dir = work_tempdir();
    let dts = write_file(dir.path(), "group_fail.dts", PEER_RV_DTS.as_bytes());
    let peer_insns = [
        rv_lui(3, 0x20010),
        rv_lui(4, 0x5),
        rv_addi(4, 4, 0x555),
        rv_sw(4, 3, 0),
        rv_jal(0, 0),
    ];
    let peer_elf = make_elf64_riscv(0x8000_0000, &insns_to_bytes(&peer_insns));
    let peer_path = write_file(dir.path(), "peer.elf", &peer_elf);

    let backends = RuntimeBackends::new();
    // Machine "broken" uses a data only loader (no cpu_num), so it has no
    // powered on CPU and Machine::run fails before preparing CPU managers
    // while owning slot 0 in the shared QuantumScheduler.
    let m_broken = build_machine_from_dts(
        &dts,
        None,
        &MachineOptions {
            kernel: None,
            loaders: vec![LoaderSpec {
                file: peer_path.clone(),
                addr: None,
                cpu_num: None,
                force_raw: false,
            }],
            serials: vec![SerialSpec::Null],
            ..MachineOptions::default()
        },
        &backends,
    )
    .expect("build broken machine");
    let m_peer = build_machine_from_dts(
        &dts,
        None,
        &MachineOptions {
            kernel: Some(peer_path),
            serials: vec![SerialSpec::Null],
            ..MachineOptions::default()
        },
        &backends,
    )
    .expect("build peer machine");

    let mut session =
        MultiMachineSession::new().with_virtual_time(VirtualTimeConfig {
            quantum_insns: 64,
            ..VirtualTimeConfig::default()
        });
    session.add_machine("broken", m_broken).expect("add broken");
    session.add_machine("peer", m_peer).expect("add peer");
    session
        .group_machines_in_domain("shared", &["broken", "peer"])
        .expect("group machines");

    let stop_handle = session.stop_handle();
    let done = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let timed_out_bg = Arc::clone(&timed_out);
    let watcher = std::thread::spawn(move || {
        let start = Instant::now();
        while !done_bg.load(Ordering::Acquire) {
            if start.elapsed() >= Duration::from_secs(5) {
                timed_out_bg.store(true, Ordering::Release);
                stop_handle.stop_all();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let err = session
        .run_all()
        .expect_err("session must surface early startup error");
    done.store(true, Ordering::Release);
    watcher.join().expect("join watchdog");
    assert!(
        !timed_out.load(Ordering::Acquire),
        "surviving peer hung after grouped machine startup failure: {err}"
    );
}
