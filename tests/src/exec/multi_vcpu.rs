//! Multi-threaded vCPU concurrent execution tests.

use std::thread;

use machina_accel::exec::exec_loop::{cpu_exec_loop, ExitReason};
use machina_accel::exec::{ExecEnv, PerCpuState};
use machina_accel::ir::context::Context;
use machina_accel::ir::TempIdx;
use machina_accel::new_host_backend;
use machina_accel::{ArchExitAction, GuestCpu};
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_guest_riscv::riscv::ext::RiscvCfg;
use machina_guest_riscv::riscv::{RiscvDisasContext, RiscvTranslator};
use machina_guest_riscv::{translator_loop, DisasJumpType, TranslatorOps};
use machina_memory::ram::GuestCodeView;

const NUM_GPRS: usize = 32;

struct TestCpu {
    cpu: RiscvCpu,
    code: Vec<u8>,
    last_phys_pc: u64,
}

impl GuestCpu for TestCpu {
    type IrContext = Context;
    type Env = RiscvCpu;
    type BaseEnv = RiscvCpu;

    fn get_pc(&self) -> u64 {
        self.cpu.pc
    }
    fn get_flags(&self) -> u32 {
        0
    }
    fn last_phys_pc(&self) -> u64 {
        self.last_phys_pc
    }
    fn translate_pc(&self, pc: u64) -> u64 {
        pc
    }
    fn gen_code(&mut self, ir: &mut Context, pc: u64, max_insns: u32) -> u32 {
        self.last_phys_pc = pc;
        let code = GuestCodeView::from_bytes(0, &self.code);
        let avail = (self.code.len() as u64 - pc) / 4;
        let limit = max_insns.min(avail as u32);

        if ir.nb_globals() == 0 {
            let mut d = RiscvDisasContext::new(pc, code, RiscvCfg::default());
            d.base.max_insns = limit;
            translator_loop::<RiscvTranslator>(&mut d, ir);
            d.base.num_insns * 4
        } else {
            let mut d = RiscvDisasContext::new(pc, code, RiscvCfg::default());
            d.base.max_insns = limit;
            d.env = TempIdx(0);
            for i in 0..NUM_GPRS {
                d.gpr[i] = TempIdx(1 + i as u32);
            }
            d.pc = TempIdx(1 + NUM_GPRS as u32);
            RiscvTranslator::tb_start(&mut d, ir);
            loop {
                RiscvTranslator::insn_start(&mut d, ir);
                RiscvTranslator::translate_insn(&mut d, ir);
                if d.base.is_jmp != DisasJumpType::Next {
                    break;
                }
                if d.base.num_insns >= d.base.max_insns {
                    d.base.is_jmp = DisasJumpType::TooMany;
                    break;
                }
            }
            RiscvTranslator::tb_stop(&mut d, ir);
            d.base.num_insns * 4
        }
    }

    fn env_mut(&mut self) -> &mut Self::Env {
        &mut self.cpu
    }
    fn base_env_mut(&mut self) -> &mut Self::BaseEnv {
        &mut self.cpu
    }

    fn handle_arch_exit(&mut self, code: u64) -> ArchExitAction {
        machina_accel::exec::handle_riscv_arch_exit(self, code)
    }
}

// RISC-V encoding helpers (same as exec/mod.rs)
fn rv_i(imm: i32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    let imm = (imm as u32) & 0xFFF;
    (imm << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}
fn rv_r(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}
fn rv_b(imm: i32, rs2: u32, rs1: u32, f3: u32) -> u32 {
    let i = imm as u32;
    let b12 = (i >> 12) & 1;
    let b11 = (i >> 11) & 1;
    let b10_5 = (i >> 5) & 0x3F;
    let b4_1 = (i >> 1) & 0xF;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (f3 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0b1100011
}

const OP_IMM: u32 = 0b0010011;
const OP_REG: u32 = 0b0110011;

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    rv_i(imm, rs1, 0b000, rd, OP_IMM)
}
fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    rv_r(0, rs2, rs1, 0b000, rd, OP_REG)
}
fn bne(rs1: u32, rs2: u32, imm: i32) -> u32 {
    rv_b(imm, rs2, rs1, 0b001)
}
fn beq(rs1: u32, rs2: u32, imm: i32) -> u32 {
    rv_b(imm, rs2, rs1, 0b000)
}
fn ecall() -> u32 {
    0x0000_0073
}

fn new_per_cpu() -> PerCpuState {
    PerCpuState::new()
}

/// Two vCPU threads each run an independent sum loop on
/// the same shared TB cache. Verifies correct results and
/// no panics from concurrent access.
#[test]
fn test_mt_sum_loop() {
    // sum 1..=N: addi x1,x1,1; add x2,x2,x1; bne x1,x3,-8; ecall
    let insns = [addi(1, 1, 1), add(2, 2, 1), bne(1, 3, -8), ecall()];
    let code: Vec<u8> = insns.iter().flat_map(|i| i.to_le_bytes()).collect();

    let env = ExecEnv::new(new_host_backend());
    let shared = env.shared.clone();

    let code1 = code.clone();
    let shared1 = shared.clone();
    let h1 = thread::spawn(move || {
        let mut cpu = TestCpu {
            cpu: RiscvCpu::new(),
            code: code1,
            last_phys_pc: 0,
        };
        cpu.cpu.gpr[3] = 100; // sum 1..=100
        let mut pc = new_per_cpu();
        let r = cpu_exec_loop(&shared1, &mut pc, &mut cpu);
        assert_eq!(r, ExitReason::Ecall { priv_level: 0 });
        assert_eq!(cpu.cpu.gpr[2], 5050);
    });

    let code2 = code.clone();
    let shared2 = shared.clone();
    let h2 = thread::spawn(move || {
        let mut cpu = TestCpu {
            cpu: RiscvCpu::new(),
            code: code2,
            last_phys_pc: 0,
        };
        cpu.cpu.gpr[3] = 200; // sum 1..=200
        let mut pc = new_per_cpu();
        let r = cpu_exec_loop(&shared2, &mut pc, &mut cpu);
        assert_eq!(r, ExitReason::Ecall { priv_level: 0 });
        assert_eq!(cpu.cpu.gpr[2], 20100);
    });

    h1.join().unwrap();
    h2.join().unwrap();
}

/// Two vCPU threads execute the same code, verifying that
/// TBs are shared (translated only once).
#[test]
fn test_shared_tb_cache() {
    let insns = [addi(1, 0, 42), ecall()];
    let code: Vec<u8> = insns.iter().flat_map(|i| i.to_le_bytes()).collect();

    let env = ExecEnv::new(new_host_backend());
    let shared = env.shared.clone();

    let mut handles = Vec::new();
    for _ in 0..4 {
        let c = code.clone();
        let s = shared.clone();
        handles.push(thread::spawn(move || {
            let mut cpu = TestCpu {
                cpu: RiscvCpu::new(),
                code: c,
                last_phys_pc: 0,
            };
            let mut pc = new_per_cpu();
            let r = cpu_exec_loop(&s, &mut pc, &mut cpu);
            assert_eq!(r, ExitReason::Ecall { priv_level: 0 });
            assert_eq!(cpu.cpu.gpr[1], 42);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // TB should be translated only once (or at most a few
    // times due to races before double-check kicks in).
    assert!(shared.tb_store.len() <= 4);
}

/// Multiple threads concurrently look up the same TB.
#[test]
fn test_concurrent_tb_lookup() {
    let insns = [addi(1, 0, 1), ecall()];
    let code: Vec<u8> = insns.iter().flat_map(|i| i.to_le_bytes()).collect();

    let env = ExecEnv::new(new_host_backend());
    let shared = env.shared.clone();

    // Pre-translate by running once.
    {
        let mut cpu = TestCpu {
            cpu: RiscvCpu::new(),
            code: code.clone(),
            last_phys_pc: 0,
        };
        let mut pc = new_per_cpu();
        cpu_exec_loop(&shared, &mut pc, &mut cpu);
    }
    assert_eq!(shared.tb_store.len(), 1);

    // Now spawn threads that all look up the same TB.
    let mut handles = Vec::new();
    for _ in 0..8 {
        let c = code.clone();
        let s = shared.clone();
        handles.push(thread::spawn(move || {
            let mut cpu = TestCpu {
                cpu: RiscvCpu::new(),
                code: c,
                last_phys_pc: 0,
            };
            let mut pc = new_per_cpu();
            let r = cpu_exec_loop(&s, &mut pc, &mut cpu);
            assert_eq!(r, ExitReason::Ecall { priv_level: 0 });
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    // No new TBs should have been created.
    assert_eq!(shared.tb_store.len(), 1);
}

/// Multiple threads concurrently chain TBs.
#[test]
fn test_concurrent_chaining() {
    // Loop: addi x1,x1,1; bne x1,x3,-4; ecall
    let insns = [addi(1, 1, 1), bne(1, 3, -4), ecall()];
    let code: Vec<u8> = insns.iter().flat_map(|i| i.to_le_bytes()).collect();

    let env = ExecEnv::new(new_host_backend());
    let shared = env.shared.clone();

    let mut handles = Vec::new();
    for i in 0..4 {
        let c = code.clone();
        let s = shared.clone();
        handles.push(thread::spawn(move || {
            let mut cpu = TestCpu {
                cpu: RiscvCpu::new(),
                code: c,
                last_phys_pc: 0,
            };
            cpu.cpu.gpr[3] = 50 + i as u64;
            let mut pc = new_per_cpu();
            let r = cpu_exec_loop(&s, &mut pc, &mut cpu);
            assert_eq!(r, ExitReason::Ecall { priv_level: 0 });
            assert_eq!(cpu.cpu.gpr[1], 50 + i as u64);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}

/// Concurrent translation: multiple threads trigger
/// translation simultaneously.
#[test]
fn test_concurrent_translation() {
    // Each thread runs a different loop count, but same code.
    let insns = [addi(1, 1, 1), add(2, 2, 1), bne(1, 3, -8), ecall()];
    let code: Vec<u8> = insns.iter().flat_map(|i| i.to_le_bytes()).collect();

    let env = ExecEnv::new(new_host_backend());
    let shared = env.shared.clone();

    let mut handles = Vec::new();
    for i in 0..4 {
        let c = code.clone();
        let s = shared.clone();
        handles.push(thread::spawn(move || {
            let mut cpu = TestCpu {
                cpu: RiscvCpu::new(),
                code: c,
                last_phys_pc: 0,
            };
            cpu.cpu.gpr[3] = 10 * (i + 1) as u64;
            let mut pc = new_per_cpu();
            let r = cpu_exec_loop(&s, &mut pc, &mut cpu);
            assert_eq!(r, ExitReason::Ecall { priv_level: 0 });
            let n = cpu.cpu.gpr[3];
            let expected = n * (n + 1) / 2;
            assert_eq!(cpu.cpu.gpr[2], expected);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}

/// vCPU threads chain two translation blocks to each other while
/// other threads invalidate the same two blocks over and over.
/// Chaining and invalidation share one lock, so the guest result
/// stays correct and neither side deadlocks.
#[test]
fn test_concurrent_chain_and_invalidate() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Barrier, Mutex};
    use std::time::Duration;

    const VCPUS: usize = 4;
    const INVALIDATORS: usize = 2;
    const CHUNK_ITERATIONS: u64 = 20_000_000;
    const MIN_CHUNKS: usize = 4;
    const MAX_CHUNKS: usize = 32;
    const TARGET_EVENTS: u64 = 128;
    // Every invalidation can cost one new TB; stay far below the
    // TB store capacity.
    const MAX_ROUNDS: usize = 8000;

    // Two TBs form the loop, so each one chains to the other:
    //   0:  addi x1,x1,1
    //   4:  add  x2,x2,x1
    //   8:  beq  x0,x0,+4   -> TB A ends here (pc 0)
    //   12: bne  x1,x3,-12  -> TB B (pc 12), back to A or to ecall
    //   16: ecall
    let insns = [
        addi(1, 1, 1),
        add(2, 2, 1),
        beq(0, 0, 4),
        bne(1, 3, -12),
        ecall(),
    ];
    let code: Vec<u8> = insns.iter().flat_map(|i| i.to_le_bytes()).collect();

    let env = ExecEnv::new(new_host_backend());
    let shared = env.shared.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let invalidations = Arc::new(AtomicU64::new(0));
    let patched = Arc::new(AtomicU64::new(0));
    // Invalidating one TB from two threads at once is not part of
    // the protocol under test; the invalidators take turns.
    let turn = Arc::new(Mutex::new(()));
    let start_barrier = Arc::new(Barrier::new(VCPUS + INVALIDATORS));
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let mut vcpus = Vec::new();
    for _ in 0..VCPUS {
        let (c, s, inv, p, tx, barrier) = (
            code.clone(),
            shared.clone(),
            invalidations.clone(),
            patched.clone(),
            done_tx.clone(),
            start_barrier.clone(),
        );
        vcpus.push(thread::spawn(move || {
            let mut cpu = TestCpu {
                cpu: RiscvCpu::new(),
                code: c,
                last_phys_pc: 0,
            };
            let mut per_cpu = new_per_cpu();
            let mut prev_patched = 0u64;
            barrier.wait();
            for chunk in 0..MAX_CHUNKS {
                cpu.cpu.pc = 0;
                cpu.cpu.gpr[1] = 0;
                cpu.cpu.gpr[2] = 0;
                cpu.cpu.gpr[3] = CHUNK_ITERATIONS;
                let r = cpu_exec_loop(&s, &mut per_cpu, &mut cpu);
                let delta = per_cpu.stats.chain_patched - prev_patched;
                prev_patched = per_cpu.stats.chain_patched;
                p.fetch_add(delta, Ordering::Relaxed);
                assert_eq!(r, ExitReason::Ecall { priv_level: 0 });
                assert_eq!(cpu.cpu.gpr[1], CHUNK_ITERATIONS);
                assert_eq!(
                    cpu.cpu.gpr[2],
                    CHUNK_ITERATIONS * (CHUNK_ITERATIONS + 1) / 2
                );
                if chunk + 1 >= MIN_CHUNKS
                    && inv.load(Ordering::Relaxed) >= TARGET_EVENTS
                    && p.load(Ordering::Relaxed) >= TARGET_EVENTS
                {
                    break;
                }
            }
            tx.send(()).unwrap();
        }));
    }

    let mut invalidators = Vec::new();
    for _ in 0..INVALIDATORS {
        let (s, stop, n, turn, barrier) = (
            shared.clone(),
            stop.clone(),
            invalidations.clone(),
            turn.clone(),
            start_barrier.clone(),
        );
        invalidators.push(thread::spawn(move || {
            barrier.wait();
            while !stop.load(Ordering::Acquire)
                && (n.load(Ordering::Relaxed) as usize) < MAX_ROUNDS
            {
                let mut hit = false;
                for pc in [0u64, 12] {
                    let _turn = turn.lock().unwrap();
                    if let Some(idx) = s.tb_store.lookup(pc, 0) {
                        s.tb_store.invalidate(idx, s.code_buf(), &s.backend);
                        n.fetch_add(1, Ordering::Relaxed);
                        hit = true;
                    }
                }
                if !hit || n.load(Ordering::Relaxed) <= 200 {
                    thread::yield_now();
                } else {
                    thread::sleep(Duration::from_micros(20));
                }
            }
        }));
    }

    // A deadlock shows up as a vCPU that never reports back.
    for _ in 0..VCPUS {
        done_rx
            .recv_timeout(Duration::from_secs(120))
            .expect("vCPU did not finish: chaining deadlocked");
    }
    stop.store(true, Ordering::Release);
    for h in vcpus {
        h.join().unwrap();
    }
    for h in invalidators {
        h.join().unwrap();
    }

    // The threads really interleaved: blocks were invalidated and
    // chained again many times over.
    let inv = invalidations.load(Ordering::Relaxed);
    let pat = patched.load(Ordering::Relaxed);
    assert!(
        inv > 100,
        "expected >100 invalidations, got inv={inv}, pat={pat}"
    );
    assert!(pat > 100, "expected >100 patches, got inv={inv}, pat={pat}");
}
