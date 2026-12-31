//! Backend conformance suite.
//!
//! Every case builds a small IR sequence, runs it on the host
//! backend through the path a translated block takes
//! (`optimize` -> `liveness` -> `regalloc` -> code buffer ->
//! prologue), and compares the result in the CPU state against a
//! reference value computed in Rust.
//!
//! This suite is the acceptance test for any new backend: it
//! names no host encoding, no host register and no register count,
//! so the same cases run unchanged on every `HostBackend`.
//! `just test-x86_64` runs it on x86-64.
//!
//! Where the IR contract leaves a value undefined the suite does
//! not assert it.  The undefined parts are:
//!
//! * the high 32 bits of an `I32` result;
//! * the bits of a `Bswap` result above the swapped width when
//!   neither `OZ` nor `OS` is set;
//! * the result of a division by zero, of `INT_MIN / -1`, and of a
//!   double-width division whose quotient does not fit;
//! * the carry or borrow left behind by the last op of a chain;
//! * `Never` and `Always` conditions with run-time operands: the
//!   optimizer owns them and a backend is never asked to emit them.
//!
//! A new opcode is one line in the matching table below.  A case
//! that fails is reported with its opcode, type, inputs, expected
//! value and actual value; all failures of a table are collected
//! before the test fails.

use std::mem::{offset_of, size_of};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;

use machina_accel::code_buffer::CodeBuffer;
use machina_accel::exec::{ChainOutcome, TbStore};
use machina_accel::ir::tb::{
    decode_tb_exit, TB_EXIT_IDX0, TB_EXIT_IDX1, TB_EXIT_NOCHAIN,
};
use machina_accel::ir::{Cond, Context, MemOp, TempIdx, Type};
use machina_accel::softmmu::SoftMmuConfig;
use machina_accel::translate::{translate, translate_and_execute};
use machina_accel::{new_host_backend, HostBackend, HostCodeGen, TbEntryFn};

// ---------------------------------------------------------------
// Harness
// ---------------------------------------------------------------

/// Number of 8-byte value slots at the start of the CPU state.
const SLOTS: usize = 16;
/// First output slot; slots below it are inputs.
const OUT: usize = 8;

/// Bytes of CPU state kept before the env pointer, for negative
/// load/store offsets.
const MEM_BELOW: usize = 0x12000;
/// Bytes of CPU state kept from the env pointer onward.
const MEM_ABOVE: usize = 0x22000;

/// Operand width of an IR op.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum W {
    I32,
    I64,
}

const WIDTHS: [W; 2] = [W::I32, W::I64];

impl W {
    fn ty(self) -> Type {
        match self {
            W::I32 => Type::I32,
            W::I64 => Type::I64,
        }
    }

    fn bits(self) -> u32 {
        match self {
            W::I32 => 32,
            W::I64 => 64,
        }
    }

    fn mask(self) -> u64 {
        match self {
            W::I32 => 0xffff_ffff,
            W::I64 => u64::MAX,
        }
    }

    fn max_signed(self) -> u64 {
        self.mask() >> 1
    }

    fn min_signed(self) -> u64 {
        self.max_signed() + 1
    }

    /// Interpret the low `bits()` bits of `v` as a signed value.
    fn sx(self, v: u64) -> i64 {
        match self {
            W::I32 => v as u32 as i32 as i64,
            W::I64 => v as i64,
        }
    }
}

/// CPU state the translated block runs against: `SLOTS` value
/// slots followed by scratch memory for the load/store cases.
struct Env {
    words: Vec<u64>,
    /// Byte offset of the env pointer inside `words`.
    bias: usize,
}

impl Env {
    /// State with value slots only.
    fn small() -> Self {
        Self {
            words: vec![0; 64],
            bias: 0,
        }
    }

    /// State with a deterministic byte pattern on both sides of the
    /// env pointer.
    fn wide() -> Self {
        let n = (MEM_BELOW + MEM_ABOVE) / 8;
        let words = (0..n as u64)
            .map(|i| {
                let x = (i + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                x ^ (x >> 29)
            })
            .collect();
        Self {
            words,
            bias: MEM_BELOW,
        }
    }

    fn ptr(&mut self) -> *mut u8 {
        (self.words.as_mut_ptr() as *mut u8).wrapping_add(self.bias)
    }

    fn slot(&self, i: usize) -> u64 {
        self.words[self.bias / 8 + i]
    }

    fn set_slot(&mut self, i: usize, v: u64) {
        let at = self.bias / 8 + i;
        self.words[at] = v;
    }

    fn byte(&self, off: i64) -> u8 {
        let at = (self.bias as i64 + off) as usize;
        (self.words[at / 8] >> (8 * (at % 8))) as u8
    }

    /// Read `n` bytes at `off` as a little-endian value.
    fn read(&self, off: i64, n: u32) -> u64 {
        (0..n as i64)
            .fold(0, |acc, i| acc | (self.byte(off + i) as u64) << (8 * i))
    }
}

/// The value slots as IR globals, once per access width.  The two
/// views of a slot share its address.
struct Io {
    env: TempIdx,
    wide: [TempIdx; SLOTS],
    narrow: [TempIdx; SLOTS],
}

impl Io {
    fn at(&self, w: W, slot: usize) -> TempIdx {
        match w {
            W::I32 => self.narrow[slot],
            W::I64 => self.wide[slot],
        }
    }

    /// Operand `slot`, or a constant holding `value`.
    fn operand(
        &self,
        c: &mut Context,
        w: W,
        slot: usize,
        value: u64,
        konst: bool,
    ) -> TempIdx {
        if konst {
            c.new_const(w.ty(), value & w.mask())
        } else {
            self.at(w, slot)
        }
    }
}

fn panic_text(e: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = e.downcast_ref::<String>() {
        format!("panic: {s}")
    } else if let Some(s) = e.downcast_ref::<&str>() {
        format!("panic: {s}")
    } else {
        "panic".to_string()
    }
}

/// Build one block with `build`, run it against `env` and return
/// the first `n_out` output slots.  A panic in the backend and a
/// non-zero exit code are reported as errors.
fn exec(
    env: &mut Env,
    n_out: usize,
    build: impl FnOnce(&mut Context, &Io),
) -> Result<Vec<u64>, String> {
    let env_ptr = env.ptr();
    let ran = catch_unwind(AssertUnwindSafe(|| {
        let mut backend = new_host_backend();
        let mut buf = CodeBuffer::new(1 << 16).unwrap();
        backend.emit_prologue(&mut buf);
        backend.emit_epilogue(&mut buf);

        let mut ctx = Context::new();
        backend.init_context(&mut ctx);
        let reg = ctx.env_reg();
        let base = ctx.new_fixed(Type::I64, reg, "env");
        let mut io = Io {
            env: base,
            wide: [TempIdx(0); SLOTS],
            narrow: [TempIdx(0); SLOTS],
        };
        for (i, t) in io.wide.iter_mut().enumerate() {
            *t = ctx.new_global(Type::I64, base, (i * 8) as i64, "slot64");
        }
        for (i, t) in io.narrow.iter_mut().enumerate() {
            *t = ctx.new_global(Type::I32, base, (i * 8) as i64, "slot32");
        }

        build(&mut ctx, &io);

        // SAFETY: `env_ptr` points into `env.words`, which outlives
        // the call and is laid out as the globals registered above.
        unsafe { translate_and_execute(&mut ctx, &backend, &mut buf, env_ptr) }
    }));
    match ran {
        Err(e) => Err(panic_text(e)),
        Ok(0) => Ok((0..n_out).map(|i| env.slot(OUT + i)).collect()),
        Ok(code) => Err(format!("unexpected exit code {code:#x}")),
    }
}

/// Run `build` on a state whose first slots hold `inputs`.
fn run(
    inputs: &[u64],
    n_out: usize,
    build: impl FnOnce(&mut Context, &Io),
) -> Result<Vec<u64>, String> {
    let mut env = Env::small();
    for (i, v) in inputs.iter().enumerate() {
        env.set_slot(i, *v);
    }
    exec(&mut env, n_out, build)
}

/// Write temp `t` to output slot `k`.
fn emit_out(c: &mut Context, io: &Io, w: W, k: usize, t: TempIdx) {
    c.gen_mov(w.ty(), io.at(w, OUT + k), t);
}

fn hexs(v: &[u64]) -> String {
    let parts: Vec<String> = v.iter().map(|x| format!("{x:#x}")).collect();
    parts.join(", ")
}

/// Collects the failures of one table.
struct Report {
    runs: usize,
    fails: Vec<String>,
}

impl Report {
    fn new() -> Self {
        Self {
            runs: 0,
            fails: Vec::new(),
        }
    }

    /// Compare the outputs `got` with `want` under `mask`.
    fn check(
        &mut self,
        desc: impl FnOnce() -> String,
        got: Result<Vec<u64>, String>,
        want: &[u64],
        mask: u64,
    ) {
        self.runs += 1;
        match got {
            Err(e) => self.fails.push(format!("{}: {e}", desc())),
            Ok(g) => {
                let same = g.len() == want.len()
                    && g.iter().zip(want).all(|(a, b)| (a ^ b) & mask == 0);
                if !same {
                    self.fails.push(format!(
                        "{}: expected [{}] actual [{}]",
                        desc(),
                        hexs(want),
                        hexs(&g)
                    ));
                }
            }
        }
    }

    fn finish(self, suite: &str) {
        assert!(
            self.fails.is_empty(),
            "{suite}: {} of {} cases fail:\n{}{}",
            self.fails.len(),
            self.runs,
            self.fails
                .iter()
                .take(40)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n"),
            if self.fails.len() > 40 { "\n..." } else { "" }
        );
    }
}

// ---------------------------------------------------------------
// Operand sets
// ---------------------------------------------------------------

fn dedup_masked(w: W, raw: &[u64]) -> Vec<u64> {
    let mut v: Vec<u64> = raw.iter().map(|x| x & w.mask()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Boundary values of the width.
fn edge(w: W) -> Vec<u64> {
    dedup_masked(
        w,
        &[
            0,
            1,
            2,
            w.max_signed(),
            w.min_signed(),
            w.mask(),
            w.mask() - 1,
            0x5555_5555_5555_5555,
            0xaaaa_aaaa_aaaa_aaaa,
            0x1234_5678_9abc_def0,
        ],
    )
}

/// Boundary values plus values around the 8/16/32 bit limits.
fn wide(w: W) -> Vec<u64> {
    let mut v = edge(w);
    v.extend([
        3,
        0xff,
        0x100,
        0x7fff,
        0x8000,
        0xffff,
        0x7fff_ffff,
        0x8000_0000,
        0x1_0000_0000,
        0xffff_ffff_0000_00ff,
        0xdead_beef_0000_a1b2,
    ]);
    dedup_masked(w, &v)
}

/// `wide` plus every single set bit and every single clear bit.
fn sweep(w: W) -> Vec<u64> {
    let mut v = wide(w);
    for k in 0..w.bits() {
        v.push(1 << k);
        v.push(!(1u64 << k));
    }
    dedup_masked(w, &v)
}

/// A small set for the condition-code cross products.
fn cond_vals(w: W) -> Vec<u64> {
    dedup_masked(
        w,
        &[
            0,
            1,
            w.max_signed(),
            w.min_signed(),
            w.mask(),
            w.mask() - 1,
            0xa5a5_a5a5_a5a5_a5a5,
        ],
    )
}

fn pairs(a: &[u64], b: &[u64]) -> Vec<(u64, u64)> {
    a.iter()
        .flat_map(|x| b.iter().map(move |y| (*x, *y)))
        .collect()
}

// ---------------------------------------------------------------
// Binary ALU, shifts, counting
// ---------------------------------------------------------------

type Gen3 = fn(&mut Context, Type, TempIdx, TempIdx, TempIdx);
type Eval2 = fn(W, u64, u64) -> u64;

struct BinOp {
    name: &'static str,
    gen: Gen3,
    eval: Eval2,
}

/// One table line: opcode name, builder method, reference.
macro_rules! bin {
    ($name:literal, $gen:ident, |$w:ident, $a:ident, $b:ident| $e:expr) => {
        BinOp {
            name: $name,
            gen: |c, ty, d, x, y| {
                c.$gen(ty, d, x, y);
            },
            eval: |$w, $a, $b| $e,
        }
    };
}

const ARITH: &[BinOp] = &[
    bin!("add", gen_add, |_w, a, b| a.wrapping_add(b)),
    bin!("sub", gen_sub, |_w, a, b| a.wrapping_sub(b)),
    bin!("mul", gen_mul, |_w, a, b| a.wrapping_mul(b)),
    bin!("and", gen_and, |_w, a, b| a & b),
    bin!("or", gen_or, |_w, a, b| a | b),
    bin!("xor", gen_xor, |_w, a, b| a ^ b),
    bin!("andc", gen_andc, |_w, a, b| a & !b),
];

/// Shift and rotate counts are taken modulo the operand width.
const SHIFTS: &[BinOp] = &[
    bin!("shl", gen_shl, |w, a, b| a << (b % w.bits() as u64)),
    bin!("shr", gen_shr, |w, a, b| a >> (b % w.bits() as u64)),
    bin!("sar", gen_sar, |w, a, b| {
        (w.sx(a) >> (b % w.bits() as u64)) as u64
    }),
    bin!("rotl", gen_rotl, |w, a, b| {
        let n = (b % w.bits() as u64) as u32;
        match w {
            W::I32 => (a as u32).rotate_left(n) as u64,
            W::I64 => a.rotate_left(n),
        }
    }),
    bin!("rotr", gen_rotr, |w, a, b| {
        let n = (b % w.bits() as u64) as u32;
        match w {
            W::I32 => (a as u32).rotate_right(n) as u64,
            W::I64 => a.rotate_right(n),
        }
    }),
];

/// The second operand is the value returned for a zero input.
const COUNTS: &[BinOp] = &[
    bin!("clz", gen_clz, |w, a, b| match (w, a) {
        (_, 0) => b,
        (W::I32, _) => (a as u32).leading_zeros() as u64,
        (W::I64, _) => a.leading_zeros() as u64,
    }),
    bin!("ctz", gen_ctz, |w, a, b| match (w, a) {
        (_, 0) => b,
        (W::I32, _) => (a as u32).trailing_zeros() as u64,
        (W::I64, _) => a.trailing_zeros() as u64,
    }),
];

#[derive(Clone, Copy)]
enum Operands {
    Edge,
    Shift,
    Count,
}

fn operand_pairs(kind: Operands, w: W) -> Vec<(u64, u64)> {
    match kind {
        Operands::Edge => pairs(&edge(w), &edge(w)),
        Operands::Shift => {
            let bits = w.bits() as u64;
            let counts = [
                0,
                1,
                2,
                7,
                bits - 1,
                bits,
                bits + 1,
                2 * bits - 1,
                3 * bits + 5,
                u64::MAX,
            ];
            pairs(&wide(w), &dedup_masked(w, &counts))
        }
        Operands::Count => {
            let fallback = [0, 1, w.bits() as u64, 0x1234_5678_9abc_def0];
            pairs(&sweep(w), &dedup_masked(w, &fallback))
        }
    }
}

fn bin_table(suite: &str, ops: &[BinOp], kind: Operands) {
    let mut rep = Report::new();
    for op in ops {
        for w in WIDTHS {
            for (a, b) in operand_pairs(kind, w) {
                for konst in [false, true] {
                    let want = (op.eval)(w, a, b);
                    let got = run(&[a, b], 1, |c, io| {
                        let rhs = io.operand(c, w, 1, b, konst);
                        let t = c.new_temp(w.ty());
                        c.gen_insn_start(0x1000);
                        (op.gen)(c, w.ty(), t, io.at(w, 0), rhs);
                        emit_out(c, io, w, 0, t);
                        c.gen_exit_tb(0);
                    });
                    rep.check(
                        || {
                            format!(
                                "{} {:?} {} in=[{:#x}, {:#x}]",
                                op.name,
                                w,
                                if konst { "reg,imm" } else { "reg,reg" },
                                a,
                                b
                            )
                        },
                        got,
                        &[want],
                        w.mask(),
                    );
                }
            }
        }
    }
    rep.finish(suite);
}

#[test]
fn conformance_arith_logic() {
    bin_table("arith_logic", ARITH, Operands::Edge);
}

#[test]
fn conformance_shift_rotate() {
    bin_table("shift_rotate", SHIFTS, Operands::Shift);
}

#[test]
fn conformance_clz_ctz_fallback() {
    bin_table("clz_ctz", COUNTS, Operands::Count);
}

// ---------------------------------------------------------------
// Unary
// ---------------------------------------------------------------

type Gen2 = fn(&mut Context, Type, TempIdx, TempIdx);
type Eval1 = fn(W, u64) -> u64;

struct UnOp {
    name: &'static str,
    gen: Gen2,
    eval: Eval1,
}

macro_rules! un {
    ($name:literal, $gen:ident, |$w:ident, $a:ident| $e:expr) => {
        UnOp {
            name: $name,
            gen: |c, ty, d, x| {
                c.$gen(ty, d, x);
            },
            eval: |$w, $a| $e,
        }
    };
}

const UNARY: &[UnOp] = &[
    un!("neg", gen_neg, |_w, a| a.wrapping_neg()),
    un!("not", gen_not, |_w, a| !a),
    un!("ctpop", gen_ctpop, |_w, a| a.count_ones() as u64),
];

#[test]
fn conformance_unary() {
    let mut rep = Report::new();
    for op in UNARY {
        for w in WIDTHS {
            for a in sweep(w) {
                let got = run(&[a], 1, |c, io| {
                    let t = c.new_temp(w.ty());
                    c.gen_insn_start(0x1100);
                    (op.gen)(c, w.ty(), t, io.at(w, 0));
                    emit_out(c, io, w, 0, t);
                    c.gen_exit_tb(0);
                });
                rep.check(
                    || format!("{} {:?} in=[{:#x}]", op.name, w, a),
                    got,
                    &[(op.eval)(w, a)],
                    w.mask(),
                );
            }
        }
    }
    rep.finish("unary");
}

// ---------------------------------------------------------------
// Conditions
// ---------------------------------------------------------------

const CONDS: [Cond; 12] = [
    Cond::Eq,
    Cond::Ne,
    Cond::Lt,
    Cond::Ge,
    Cond::Le,
    Cond::Gt,
    Cond::Ltu,
    Cond::Geu,
    Cond::Leu,
    Cond::Gtu,
    Cond::TstEq,
    Cond::TstNe,
];

fn cond_holds(cond: Cond, w: W, a: u64, b: u64) -> bool {
    let (a, b) = (a & w.mask(), b & w.mask());
    let (sa, sb) = (w.sx(a), w.sx(b));
    match cond {
        Cond::Eq => a == b,
        Cond::Ne => a != b,
        Cond::Lt => sa < sb,
        Cond::Ge => sa >= sb,
        Cond::Le => sa <= sb,
        Cond::Gt => sa > sb,
        Cond::Ltu => a < b,
        Cond::Geu => a >= b,
        Cond::Leu => a <= b,
        Cond::Gtu => a > b,
        Cond::TstEq => a & b == 0,
        Cond::TstNe => a & b != 0,
        Cond::Never | Cond::Always => unreachable!("not a backend input"),
    }
}

/// Run `body` for every condition, width, operand pair and operand
/// form, and compare its output with `want`.
fn cond_table(
    suite: &str,
    want: impl Fn(Cond, W, u64, u64) -> u64,
    body: impl Fn(&mut Context, &Io, Cond, W, TempIdx, TempIdx),
) {
    let mut rep = Report::new();
    for cond in CONDS {
        for w in WIDTHS {
            for (a, b) in pairs(&cond_vals(w), &cond_vals(w)) {
                for konst in [false, true] {
                    let got = run(&[a, b, 0x1111, 0x2222], 1, |c, io| {
                        let rhs = io.operand(c, w, 1, b, konst);
                        c.gen_insn_start(0x1200);
                        body(c, io, cond, w, io.at(w, 0), rhs);
                        c.gen_exit_tb(0);
                    });
                    rep.check(
                        || {
                            format!(
                                "{suite} {cond:?} {w:?} {} in=[{a:#x}, {b:#x}]",
                                if konst { "reg,imm" } else { "reg,reg" },
                            )
                        },
                        got,
                        &[want(cond, w, a, b)],
                        w.mask(),
                    );
                }
            }
        }
    }
    rep.finish(suite);
}

#[test]
fn conformance_setcond() {
    cond_table(
        "setcond",
        |cond, w, a, b| cond_holds(cond, w, a, b) as u64,
        |c, io, cond, w, a, b| {
            let t = c.new_temp(w.ty());
            c.gen_setcond(w.ty(), t, a, b, cond);
            emit_out(c, io, w, 0, t);
        },
    );
}

#[test]
fn conformance_negsetcond() {
    cond_table(
        "negsetcond",
        |cond, w, a, b| {
            if cond_holds(cond, w, a, b) {
                w.mask()
            } else {
                0
            }
        },
        |c, io, cond, w, a, b| {
            let t = c.new_temp(w.ty());
            c.gen_negsetcond(w.ty(), t, a, b, cond);
            emit_out(c, io, w, 0, t);
        },
    );
}

#[test]
fn conformance_movcond() {
    cond_table(
        "movcond",
        |cond, w, a, b| {
            if cond_holds(cond, w, a, b) {
                0x1111
            } else {
                0x2222
            }
        },
        |c, io, cond, w, a, b| {
            let t = c.new_temp(w.ty());
            let (v1, v2) = (io.at(w, 2), io.at(w, 3));
            c.gen_movcond(w.ty(), t, a, b, v1, v2, cond);
            emit_out(c, io, w, 0, t);
        },
    );
}

#[test]
fn conformance_brcond() {
    cond_table(
        "brcond",
        |cond, w, a, b| {
            if cond_holds(cond, w, a, b) {
                1
            } else {
                2
            }
        },
        |c, io, cond, w, a, b| {
            let taken = c.new_label();
            let end = c.new_label();
            let t_taken = c.new_temp(w.ty());
            let t_not = c.new_temp(w.ty());
            let one = c.new_const(w.ty(), 1);
            let two = c.new_const(w.ty(), 2);
            c.gen_brcond(w.ty(), a, b, cond, taken);
            c.gen_mov(w.ty(), t_not, two);
            emit_out(c, io, w, 0, t_not);
            c.gen_br(end);
            c.gen_set_label(taken);
            c.gen_mov(w.ty(), t_taken, one);
            emit_out(c, io, w, 0, t_taken);
            c.gen_set_label(end);
        },
    );
}

// ---------------------------------------------------------------
// Double-width multiply and divide
// ---------------------------------------------------------------

type Gen22 = fn(&mut Context, Type, TempIdx, TempIdx, TempIdx, TempIdx);

struct MulOp {
    name: &'static str,
    gen: Gen22,
    signed: bool,
}

/// Outputs are (low, high) of the full double-width product.
const MULS: &[MulOp] = &[
    MulOp {
        name: "mulu2",
        gen: |c, ty, lo, hi, a, b| c.gen_mulu2(ty, lo, hi, a, b),
        signed: false,
    },
    MulOp {
        name: "muls2",
        gen: |c, ty, lo, hi, a, b| c.gen_muls2(ty, lo, hi, a, b),
        signed: true,
    },
];

fn mul_ref(w: W, signed: bool, a: u64, b: u64) -> [u64; 2] {
    let prod: u128 = if signed {
        (w.sx(a) as i128 * w.sx(b) as i128) as u128
    } else {
        a as u128 * b as u128
    };
    match w {
        W::I32 => [prod as u32 as u64, (prod >> 32) as u32 as u64],
        W::I64 => [prod as u64, (prod >> 64) as u64],
    }
}

#[test]
fn conformance_mul_double_width() {
    let mut rep = Report::new();
    for op in MULS {
        for w in WIDTHS {
            for (a, b) in pairs(&wide(w), &edge(w)) {
                let got = run(&[a, b], 2, |c, io| {
                    let lo = c.new_temp(w.ty());
                    let hi = c.new_temp(w.ty());
                    c.gen_insn_start(0x1300);
                    (op.gen)(c, w.ty(), lo, hi, io.at(w, 0), io.at(w, 1));
                    emit_out(c, io, w, 0, lo);
                    emit_out(c, io, w, 1, hi);
                    c.gen_exit_tb(0);
                });
                rep.check(
                    || format!("{} {:?} in=[{:#x}, {:#x}]", op.name, w, a, b),
                    got,
                    &mul_ref(w, op.signed, a, b),
                    w.mask(),
                );
            }
        }
    }
    rep.finish("mul_double_width");
}

struct DivCase {
    lo: u64,
    hi: u64,
    d: u64,
    q: u64,
    r: u64,
}

/// Quotient and remainder of the full (hi:lo) / d, or `None` where
/// the contract leaves the result undefined (division by zero, a
/// quotient that does not fit).
fn div_ref(w: W, signed: bool, lo: u64, hi: u64, d: u64) -> Option<DivCase> {
    if d == 0 {
        return None;
    }
    let bits = w.bits();
    let (q, r) = if signed {
        let n = (w.sx(hi) as i128) << bits | lo as i128;
        let d = w.sx(d) as i128;
        let q = n.checked_div(d)?;
        let half = 1i128 << (bits - 1);
        if q < -half || q >= half {
            return None;
        }
        (q as u64 & w.mask(), (n % d) as u64 & w.mask())
    } else {
        let n = (hi as u128) << bits | lo as u128;
        let q = n / d as u128;
        if q > w.mask() as u128 {
            return None;
        }
        (q as u64, (n % d as u128) as u64)
    };
    Some(DivCase { lo, hi, d, q, r })
}

fn div_cases(w: W, signed: bool) -> Vec<DivCase> {
    let mut vals = edge(w);
    vals.extend([3, 0x5555_5555_5555_5555 & w.mask()]);
    let vals = dedup_masked(w, &vals);
    let mut out = Vec::new();
    for &lo in &vals {
        for &hi in &vals {
            for &d in &vals {
                out.extend(div_ref(w, signed, lo, hi, d));
            }
        }
    }
    out
}

/// Outputs are (quotient, remainder); the dividend is the full
/// (hi:lo) pair, not a sign or zero extension of `lo`.
#[test]
fn conformance_div_double_width() {
    type GenDiv = fn(&mut Context, Type, [TempIdx; 5]);
    let ops: [(&str, bool, GenDiv); 2] = [
        ("divu2", false, |c, ty, [q, r, lo, hi, d]| {
            c.gen_divu2(ty, q, r, lo, hi, d)
        }),
        ("divs2", true, |c, ty, [q, r, lo, hi, d]| {
            c.gen_divs2(ty, q, r, lo, hi, d)
        }),
    ];
    let mut rep = Report::new();
    for (name, signed, gen) in ops {
        for w in WIDTHS {
            let mut cases = div_cases(w, signed);
            // The full-width (1:0)/3 case, spelled out.
            cases.extend(div_ref(w, signed, 0, 1, 3));
            cases.extend(div_ref(w, signed, 0, w.mask(), 3));
            for cs in cases {
                let got = run(&[cs.lo, cs.hi, cs.d], 2, |c, io| {
                    let q = c.new_temp(w.ty());
                    let r = c.new_temp(w.ty());
                    c.gen_insn_start(0x1400);
                    let args = [q, r, io.at(w, 0), io.at(w, 1), io.at(w, 2)];
                    gen(c, w.ty(), args);
                    emit_out(c, io, w, 0, q);
                    emit_out(c, io, w, 1, r);
                    c.gen_exit_tb(0);
                });
                rep.check(
                    || {
                        format!(
                            "{name} {w:?} in=[lo {:#x}, hi {:#x}, d {:#x}]",
                            cs.lo, cs.hi, cs.d
                        )
                    },
                    got,
                    &[cs.q, cs.r],
                    w.mask(),
                );
            }
        }
    }
    rep.finish("div_double_width");
}

// ---------------------------------------------------------------
// Carry and borrow chains
// ---------------------------------------------------------------

struct Chain {
    name: &'static str,
    sub: bool,
    limbs: usize,
    /// The first op takes a fixed carry-in of 1 (`addc1o`/`subb1o`).
    first_in_one: bool,
}

macro_rules! chain {
    ($name:literal, $sub:expr, $limbs:expr, $one:expr) => {
        Chain {
            name: $name,
            sub: $sub,
            limbs: $limbs,
            first_in_one: $one,
        }
    };
}

/// Chains run limb 0 first.  The ops of one chain are emitted
/// back to back; nothing that rewrites the flags sits between them.
const CHAINS: &[Chain] = &[
    chain!("addco,addci", false, 2, false),
    chain!("addco,addcio,addci", false, 3, false),
    chain!("addc1o,addci", false, 2, true),
    chain!("addc1o,addcio,addci", false, 3, true),
    chain!("subbo,subbi", true, 2, false),
    chain!("subbo,subbio,subbi", true, 3, false),
    chain!("subb1o,subbi", true, 2, true),
    chain!("subb1o,subbio,subbi", true, 3, true),
];

fn gen_chain_op(
    c: &mut Context,
    ch: &Chain,
    i: usize,
    ty: Type,
    d: TempIdx,
    a: TempIdx,
    b: TempIdx,
) {
    let last = i == ch.limbs - 1;
    match (ch.sub, i == 0, last) {
        (false, true, _) if ch.first_in_one => c.gen_addc1o(ty, d, a, b),
        (false, true, _) => c.gen_addco(ty, d, a, b),
        (false, false, true) => c.gen_addci(ty, d, a, b),
        (false, false, false) => c.gen_addcio(ty, d, a, b),
        (true, true, _) if ch.first_in_one => c.gen_subb1o(ty, d, a, b),
        (true, true, _) => c.gen_subbo(ty, d, a, b),
        (true, false, true) => c.gen_subbi(ty, d, a, b),
        (true, false, false) => c.gen_subbio(ty, d, a, b),
    };
}

fn chain_ref(ch: &Chain, w: W, ins: &[u64]) -> Vec<u64> {
    let mut carry = ch.first_in_one as i128;
    let mut out = Vec::new();
    for i in 0..ch.limbs {
        let (a, b) = (ins[2 * i] as i128, ins[2 * i + 1] as i128);
        if ch.sub {
            let d = a - b - carry;
            out.push(d as u64 & w.mask());
            carry = (d < 0) as i128;
        } else {
            let s = a + b + carry;
            out.push(s as u64 & w.mask());
            carry = (s >> w.bits()) & 1;
        }
    }
    out
}

fn limb_tuples(n: usize, vals: &[u64]) -> Vec<Vec<u64>> {
    let mut all = vec![Vec::new()];
    for _ in 0..n {
        all = all
            .into_iter()
            .flat_map(|p| {
                vals.iter().map(move |v| {
                    let mut q = p.clone();
                    q.push(*v);
                    q
                })
            })
            .collect();
    }
    all
}

#[test]
fn conformance_carry_borrow_chains() {
    let mut rep = Report::new();
    for ch in CHAINS {
        for w in WIDTHS {
            let m = w.mask();
            let vals: Vec<u64> = if ch.limbs == 2 {
                dedup_masked(w, &[0, 1, m, m - 1, w.min_signed()])
            } else {
                dedup_masked(w, &[0, 1, m])
            };
            for ins in limb_tuples(ch.limbs * 2, &vals) {
                let got = run(&ins, ch.limbs, |c, io| {
                    let ts: Vec<TempIdx> =
                        (0..ch.limbs).map(|_| c.new_temp(w.ty())).collect();
                    c.gen_insn_start(0x1500);
                    for (i, t) in ts.iter().enumerate() {
                        let (a, b) = (io.at(w, 2 * i), io.at(w, 2 * i + 1));
                        gen_chain_op(c, ch, i, w.ty(), *t, a, b);
                    }
                    for (i, t) in ts.iter().enumerate() {
                        emit_out(c, io, w, i, *t);
                    }
                    c.gen_exit_tb(0);
                });
                rep.check(
                    || format!("{} {:?} in=[{}]", ch.name, w, hexs(&ins)),
                    got,
                    &chain_ref(ch, w, &ins),
                    w.mask(),
                );
            }
        }
    }
    rep.finish("carry_borrow_chains");
}

// ---------------------------------------------------------------
// Bit fields
// ---------------------------------------------------------------

fn len_mask(len: u32) -> u64 {
    if len >= 64 {
        u64::MAX
    } else {
        (1u64 << len) - 1
    }
}

/// (offset, length) pairs valid for the width: `len >= 1` and
/// `ofs + len <= bits`.
fn fields(w: W) -> Vec<(u32, u32)> {
    let ofss = [0, 1, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 48, 63];
    let lens = [1, 2, 3, 4, 8, 15, 16, 17, 31, 32, 33, 63, 64];
    let mut v = Vec::new();
    for ofs in ofss {
        for len in lens {
            if ofs + len <= w.bits() {
                v.push((ofs, len));
            }
        }
    }
    v
}

fn extract_ref(a: u64, ofs: u32, len: u32) -> u64 {
    (a >> ofs) & len_mask(len)
}

fn sextract_ref(a: u64, ofs: u32, len: u32) -> u64 {
    let sh = 64 - len;
    (((extract_ref(a, ofs, len) << sh) as i64) >> sh) as u64
}

fn deposit_ref(base: u64, val: u64, ofs: u32, len: u32) -> u64 {
    let field = len_mask(len) << ofs;
    (base & !field) | ((val << ofs) & field)
}

type GenField = fn(&mut Context, Type, TempIdx, TempIdx, u32, u32);

#[test]
fn conformance_extract_sextract() {
    type FieldOp = (&'static str, GenField, fn(u64, u32, u32) -> u64);
    let ops: [FieldOp; 2] = [
        (
            "extract",
            |c, ty, d, s, o, l| {
                c.gen_extract(ty, d, s, o, l);
            },
            extract_ref,
        ),
        (
            "sextract",
            |c, ty, d, s, o, l| {
                c.gen_sextract(ty, d, s, o, l);
            },
            sextract_ref,
        ),
    ];
    let mut rep = Report::new();
    for (name, gen, eval) in ops {
        for w in WIDTHS {
            for (ofs, len) in fields(w) {
                for a in wide(w) {
                    let got = run(&[a], 1, |c, io| {
                        let t = c.new_temp(w.ty());
                        c.gen_insn_start(0x1600);
                        gen(c, w.ty(), t, io.at(w, 0), ofs, len);
                        emit_out(c, io, w, 0, t);
                        c.gen_exit_tb(0);
                    });
                    rep.check(
                        || {
                            format!(
                                "{name} {w:?} ofs={ofs} len={len} \
                                 in=[{a:#x}]"
                            )
                        },
                        got,
                        &[eval(a, ofs, len)],
                        w.mask(),
                    );
                }
            }
        }
    }
    rep.finish("extract_sextract");
}

/// How the destination of a deposit relates to its inputs.
#[derive(Clone, Copy, Debug)]
enum Alias {
    Distinct,
    DstIsBase,
    DstIsValue,
    SameInput,
}

#[test]
fn conformance_deposit() {
    let m64 = |w: W, x: u64| x & w.mask();
    let mut rep = Report::new();
    for w in WIDTHS {
        let vals = [
            (0, 0),
            (w.mask(), 0),
            (0, w.mask()),
            (w.mask(), w.mask()),
            (m64(w, 0x1234_5678_9abc_def0), m64(w, 0xa5a5_a5a5_a5a5_a5a5)),
            (m64(w, 0x5555_5555_5555_5555), m64(w, 0xaaaa_aaaa_aaaa_aaaa)),
        ];
        for (ofs, len) in fields(w) {
            for (base, val) in vals {
                for alias in [
                    Alias::Distinct,
                    Alias::DstIsBase,
                    Alias::DstIsValue,
                    Alias::SameInput,
                ] {
                    let val = if matches!(alias, Alias::SameInput) {
                        base
                    } else {
                        val
                    };
                    let got = run(&[base, val], 1, |c, io| {
                        let (a, b) = (io.at(w, 0), io.at(w, 1));
                        let ty = w.ty();
                        c.gen_insn_start(0x1700);
                        let t = c.new_temp(ty);
                        match alias {
                            Alias::Distinct => {
                                c.gen_deposit(ty, t, a, b, ofs, len);
                            }
                            Alias::DstIsBase => {
                                c.gen_mov(ty, t, a);
                                c.gen_deposit(ty, t, t, b, ofs, len);
                            }
                            Alias::DstIsValue => {
                                c.gen_mov(ty, t, b);
                                c.gen_deposit(ty, t, a, t, ofs, len);
                            }
                            Alias::SameInput => {
                                c.gen_deposit(ty, t, a, a, ofs, len);
                            }
                        }
                        emit_out(c, io, w, 0, t);
                        c.gen_exit_tb(0);
                    });
                    rep.check(
                        || {
                            format!(
                                "deposit {w:?} {alias:?} ofs={ofs} \
                                 len={len} in=[base {base:#x}, \
                                 val {val:#x}]"
                            )
                        },
                        got,
                        &[deposit_ref(base, val, ofs, len)],
                        w.mask(),
                    );
                }
            }
        }
    }
    rep.finish("deposit");
}

#[test]
fn conformance_extract2() {
    let mut rep = Report::new();
    for w in WIDTHS {
        let m = w.mask();
        let vals = [
            (0, m),
            (m, 0),
            (m, m),
            (0x1234_5678_9abc_def0 & m, 0xfedc_ba98_7654_3210 & m),
            (0x5555_5555_5555_5555 & m, 0xaaaa_aaaa_aaaa_aaaa & m),
        ];
        // The IR contract only passes 0 < ofs < bits to a backend.
        let ofss = [1, 2, 7, 8, 15, 16, 31, 32, 33, 63];
        for ofs in ofss.into_iter().filter(|o| *o < w.bits()) {
            for (lo, hi) in vals {
                let got = run(&[lo, hi], 1, |c, io| {
                    let t = c.new_temp(w.ty());
                    c.gen_insn_start(0x1800);
                    c.gen_extract2(w.ty(), t, io.at(w, 0), io.at(w, 1), ofs);
                    emit_out(c, io, w, 0, t);
                    c.gen_exit_tb(0);
                });
                let want = match w {
                    W::I32 => ((((hi << 32) | lo) >> ofs) as u32) as u64,
                    W::I64 => (((hi as u128) << 64 | lo as u128) >> ofs) as u64,
                };
                rep.check(
                    || {
                        format!(
                            "extract2 {w:?} ofs={ofs} \
                             in=[lo {lo:#x}, hi {hi:#x}]"
                        )
                    },
                    got,
                    &[want],
                    w.mask(),
                );
            }
        }
    }
    rep.finish("extract2");
}

// ---------------------------------------------------------------
// Byte swap
// ---------------------------------------------------------------

const BSWAP_IZ: u32 = 1;
const BSWAP_OZ: u32 = 2;
const BSWAP_OS: u32 = 4;

/// Flag combinations the contract allows (`OZ` and `OS` are
/// mutually exclusive).
const BSWAP_FLAGS: [u32; 6] = [
    0,
    BSWAP_IZ,
    BSWAP_OZ,
    BSWAP_OS,
    BSWAP_IZ | BSWAP_OZ,
    BSWAP_IZ | BSWAP_OS,
];

/// Run one bswap and return (expected, mask of defined bits).
fn bswap_ref(bytes: u32, w: W, flags: u32, a: u64) -> (u64, u64) {
    let swapped = match bytes {
        2 => (a as u16).swap_bytes() as u64,
        4 => (a as u32).swap_bytes() as u64,
        _ => a.swap_bytes(),
    };
    let low = len_mask(bytes * 8);
    if flags & BSWAP_OZ != 0 {
        (swapped, w.mask())
    } else if flags & BSWAP_OS != 0 {
        let sh = 64 - bytes * 8;
        ((((swapped << sh) as i64) >> sh) as u64, w.mask())
    } else {
        // Undefined above the swapped width.
        (swapped, low & w.mask())
    }
}

#[test]
fn conformance_bswap() {
    type GenSwap = fn(&mut Context, Type, TempIdx, TempIdx, u32);
    // (name, bytes, widths, flag combinations)
    type SwapOp = (&'static str, u32, GenSwap, &'static [W], &'static [u32]);
    let ops: [SwapOp; 3] = [
        (
            "bswap16",
            2,
            |c, ty, d, s, f| {
                c.gen_bswap16(ty, d, s, f);
            },
            &[W::I32, W::I64],
            &BSWAP_FLAGS,
        ),
        // The flags of an I32 bswap32 must be zero.
        (
            "bswap32",
            4,
            |c, ty, d, s, f| {
                c.gen_bswap32(ty, d, s, f);
            },
            &[W::I32, W::I64],
            &BSWAP_FLAGS,
        ),
        // bswap64 ignores its flags.
        (
            "bswap64",
            8,
            |c, ty, d, s, f| {
                c.gen_bswap64(ty, d, s, f);
            },
            &[W::I64],
            &[0],
        ),
    ];
    let mut rep = Report::new();
    for (name, bytes, gen, widths, flags) in ops {
        for &w in widths {
            for &fl in flags {
                if w == W::I32 && bytes == 4 && fl != 0 {
                    continue;
                }
                for a in wide(w) {
                    // IZ promises the input is zero-extended.
                    let a = if fl & BSWAP_IZ != 0 {
                        a & len_mask(bytes * 8)
                    } else {
                        a
                    };
                    let got = run(&[a], 1, |c, io| {
                        let t = c.new_temp(w.ty());
                        c.gen_insn_start(0x1900);
                        gen(c, w.ty(), t, io.at(w, 0), fl);
                        emit_out(c, io, w, 0, t);
                        c.gen_exit_tb(0);
                    });
                    let (want, mask) = bswap_ref(bytes, w, fl, a);
                    rep.check(
                        || {
                            format!(
                                "{name} {w:?} flags={fl:#x} \
                                 in=[{a:#x}]"
                            )
                        },
                        got,
                        &[want],
                        mask,
                    );
                }
            }
        }
    }
    rep.finish("bswap");
}

// ---------------------------------------------------------------
// Width conversion
// ---------------------------------------------------------------

#[test]
fn conformance_width_conversion() {
    type GenExt = fn(&mut Context, TempIdx, TempIdx);
    // (name, input width, output width, builder, reference)
    type ExtOp = (&'static str, W, W, GenExt, fn(u64) -> u64);
    let ops: [ExtOp; 4] = [
        (
            "ext_i32_i64",
            W::I32,
            W::I64,
            |c, d, s| {
                c.gen_ext_i32_i64(d, s);
            },
            |a| a as u32 as i32 as i64 as u64,
        ),
        (
            "ext_u32_i64",
            W::I32,
            W::I64,
            |c, d, s| {
                c.gen_ext_u32_i64(d, s);
            },
            |a| a as u32 as u64,
        ),
        (
            "extrl_i64_i32",
            W::I64,
            W::I32,
            |c, d, s| {
                c.gen_extrl_i64_i32(d, s);
            },
            |a| a as u32 as u64,
        ),
        (
            "extrh_i64_i32",
            W::I64,
            W::I32,
            |c, d, s| {
                c.gen_extrh_i64_i32(d, s);
            },
            |a| (a >> 32) as u32 as u64,
        ),
    ];
    let mut rep = Report::new();
    for (name, win, wout, gen, eval) in ops {
        for a in wide(win) {
            let got = run(&[a], 1, |c, io| {
                let t = c.new_temp(wout.ty());
                c.gen_insn_start(0x1a00);
                gen(c, t, io.at(win, 0));
                emit_out(c, io, wout, 0, t);
                c.gen_exit_tb(0);
            });
            rep.check(
                || format!("{name} in=[{a:#x}]"),
                got,
                &[eval(a)],
                wout.mask(),
            );
        }
    }
    rep.finish("width_conversion");
}

// ---------------------------------------------------------------
// Host loads and stores
// ---------------------------------------------------------------

type GenLd = fn(&mut Context, Type, TempIdx, TempIdx, i64);
type GenSt = fn(&mut Context, Type, TempIdx, TempIdx, i64);

/// Offsets from the env pointer: unaligned, around the scaled
/// 12-bit range of a load/store immediate, and negative.  All lie
/// beyond the value slots.
const MEM_OFFSETS: [i64; 26] = [
    0x100, 0x101, 0x103, 0x107, 0xff8, 0xfff, 0x1000, 0x1001, 0x7ff8, 0x7ff9,
    0x8000, 0x8001, 0x8008, 0xfff8, 0x10003, 0x1fff0, -1, -3, -8, -0x100,
    -0x101, -0x800, -0x7fff, -0x8001, -0xfff8, -0x10000,
];

struct LdOp {
    name: &'static str,
    gen: GenLd,
    /// Bytes read; 0 reads the full width of the type.
    bytes: u32,
    signed: bool,
    widths: &'static [W],
}

macro_rules! ld {
    ($name:literal, $gen:ident, $bytes:expr, $signed:expr, $widths:expr) => {
        LdOp {
            name: $name,
            gen: |c, ty, d, b, o| {
                c.$gen(ty, d, b, o);
            },
            bytes: $bytes,
            signed: $signed,
            widths: $widths,
        }
    };
}

const LOADS: &[LdOp] = &[
    ld!("ld8u", gen_ld8u, 1, false, &[W::I32, W::I64]),
    ld!("ld8s", gen_ld8s, 1, true, &[W::I32, W::I64]),
    ld!("ld16u", gen_ld16u, 2, false, &[W::I32, W::I64]),
    ld!("ld16s", gen_ld16s, 2, true, &[W::I32, W::I64]),
    ld!("ld32u", gen_ld32u, 4, false, &[W::I64]),
    ld!("ld32s", gen_ld32s, 4, true, &[W::I64]),
    ld!("ld", gen_ld, 0, false, &[W::I32, W::I64]),
];

#[test]
fn conformance_host_loads() {
    let mut rep = Report::new();
    for op in LOADS {
        for &w in op.widths {
            for off in MEM_OFFSETS {
                let mut env = Env::wide();
                let n = if op.bytes == 0 {
                    w.bits() / 8
                } else {
                    op.bytes
                };
                let raw = env.read(off, n);
                let want = if op.signed {
                    let sh = 64 - n * 8;
                    (((raw << sh) as i64) >> sh) as u64
                } else {
                    raw
                };
                let got = exec(&mut env, 1, |c, io| {
                    let t = c.new_temp(w.ty());
                    c.gen_insn_start(0x1b00);
                    (op.gen)(c, w.ty(), t, io.env, off);
                    emit_out(c, io, w, 0, t);
                    c.gen_exit_tb(0);
                });
                rep.check(
                    || format!("{} {:?} off={:#x}", op.name, w, off),
                    got,
                    &[want],
                    w.mask(),
                );
            }
        }
    }
    rep.finish("host_loads");
}

struct StOp {
    name: &'static str,
    gen: GenSt,
    bytes: u32,
    widths: &'static [W],
}

macro_rules! st {
    ($name:literal, $gen:ident, $bytes:expr, $widths:expr) => {
        StOp {
            name: $name,
            gen: |c, ty, s, b, o| c.$gen(ty, s, b, o),
            bytes: $bytes,
            widths: $widths,
        }
    };
}

const STORES: &[StOp] = &[
    st!("st8", gen_st8, 1, &[W::I32, W::I64]),
    st!("st16", gen_st16, 2, &[W::I32, W::I64]),
    st!("st32", gen_st32, 4, &[W::I32, W::I64]),
    st!("st", gen_st, 0, &[W::I32, W::I64]),
];

#[test]
fn conformance_host_stores() {
    let mut rep = Report::new();
    for op in STORES {
        for &w in op.widths {
            for off in MEM_OFFSETS {
                for value in [0x8877_6655_4433_2211u64, u64::MAX, 0] {
                    let value = value & w.mask();
                    let mut env = Env::wide();
                    env.set_slot(0, value);
                    let n = if op.bytes == 0 {
                        w.bits() / 8
                    } else {
                        op.bytes
                    };
                    // Bytes around the target, before the store.
                    let region: Vec<i64> = (off - 16..off + 24).collect();
                    let before: Vec<u8> =
                        region.iter().map(|o| env.byte(*o)).collect();
                    let ran = exec(&mut env, 0, |c, io| {
                        c.gen_insn_start(0x1c00);
                        (op.gen)(c, w.ty(), io.at(w, 0), io.env, off);
                        c.gen_exit_tb(0);
                    });
                    let mut want = before;
                    for i in 0..n as usize {
                        want[16 + i] = (value >> (8 * i)) as u8;
                    }
                    let after: Vec<u8> =
                        region.iter().map(|o| env.byte(*o)).collect();
                    rep.runs += 1;
                    if let Err(e) = ran {
                        rep.fails.push(format!(
                            "{} {:?} off={:#x}: {e}",
                            op.name, w, off
                        ));
                    } else if after != want {
                        let at = after
                            .iter()
                            .zip(&want)
                            .position(|(a, b)| a != b)
                            .unwrap();
                        rep.fails.push(format!(
                            "{} {:?} off={:#x} value={:#x}: byte at {:+} \
                             expected {:#x} actual {:#x}",
                            op.name,
                            w,
                            off,
                            value,
                            at as i64 - 16,
                            want[at],
                            after[at]
                        ));
                    }
                }
            }
        }
    }
    rep.finish("host_stores");
}

// ---------------------------------------------------------------
// Control flow, calls, barriers
// ---------------------------------------------------------------

#[test]
fn conformance_exit_tb_value() {
    let mut rep = Report::new();
    for val in [0u64, 1, 2, 3, 4, 0x1234, 0x7fff_ffff, 0x8000_0000] {
        let mut env = Env::small();
        let got = {
            // `exec` demands exit code 0, so read the code here.
            let code = catch_unwind(AssertUnwindSafe(|| {
                let mut backend = new_host_backend();
                let mut buf = CodeBuffer::new(1 << 16).unwrap();
                backend.emit_prologue(&mut buf);
                backend.emit_epilogue(&mut buf);
                let mut ctx = Context::new();
                backend.init_context(&mut ctx);
                let reg = ctx.env_reg();
                ctx.new_fixed(Type::I64, reg, "env");
                ctx.gen_insn_start(0x1d00);
                ctx.gen_exit_tb(val);
                // SAFETY: the block touches no CPU state.
                unsafe {
                    translate_and_execute(
                        &mut ctx,
                        &backend,
                        &mut buf,
                        env.ptr(),
                    )
                }
            }));
            code.map(|c| vec![c as u64]).map_err(panic_text)
        };
        rep.check(|| format!("exit_tb val={val:#x}"), got, &[val], u64::MAX);
    }
    rep.finish("exit_tb");
}

extern "C" fn conformance_helper(
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: u64,
) -> u64 {
    a.wrapping_mul(3)
        ^ b.rotate_left(7)
        ^ c.wrapping_add(0x1234)
        ^ d.wrapping_sub(5)
        ^ e.rotate_right(11)
        ^ f.wrapping_mul(0x0101_0101)
}

#[test]
fn conformance_call_helper() {
    let mut rep = Report::new();
    let sets: [[u64; 6]; 4] = [
        [1, 2, 3, 4, 5, 6],
        [u64::MAX; 6],
        [0; 6],
        [
            0x1234_5678_9abc_def0,
            0xfedc_ba98_7654_3210,
            0x8000_0000_0000_0000,
            0x7fff_ffff_ffff_ffff,
            0x55,
            0xaa,
        ],
    ];
    for ins in sets {
        // Two values live across the call.
        let got = run(&ins, 3, |c, io| {
            let kept = c.new_temp(Type::I64);
            let ret = c.new_temp(Type::I64);
            let sum = c.new_temp(Type::I64);
            let args: Vec<TempIdx> = (0..6).map(|i| io.at(W::I64, i)).collect();
            c.gen_insn_start(0x1e00);
            c.gen_add(Type::I64, kept, args[0], args[1]);
            c.gen_call(ret, conformance_helper as *const () as u64, &args);
            c.gen_add(Type::I64, sum, kept, ret);
            emit_out(c, io, W::I64, 0, ret);
            emit_out(c, io, W::I64, 1, kept);
            emit_out(c, io, W::I64, 2, sum);
            c.gen_exit_tb(0);
        });
        let ret =
            conformance_helper(ins[0], ins[1], ins[2], ins[3], ins[4], ins[5]);
        let kept = ins[0].wrapping_add(ins[1]);
        rep.check(
            || format!("call in=[{}]", hexs(&ins)),
            got,
            &[ret, kept, kept.wrapping_add(ret)],
            u64::MAX,
        );
    }
    rep.finish("call_helper");
}

/// Memory barriers and `InsnStart` produce no value; the ops
/// around them must still compute the right result.
#[test]
fn conformance_barrier_and_insn_start() {
    let mut rep = Report::new();
    let (a, b) = (0x1234_5678_9abc_def0u64, 0x0fed_cba9_8765_4321u64);
    // TCG_MO_ALL combined with each barrier kind.
    for bar in [0x0fu32, 0x1f, 0x2f, 0x3f] {
        for pc in [0u64, 0x8000_0000, 0x1_2345_6789_abcd] {
            let got = run(&[a, b], 2, |c, io| {
                let sum = c.new_temp(Type::I64);
                let x = c.new_temp(Type::I64);
                c.gen_insn_start(pc);
                c.gen_add(Type::I64, sum, io.at(W::I64, 0), io.at(W::I64, 1));
                c.gen_mb(bar);
                c.gen_insn_start(pc.wrapping_add(4));
                c.gen_xor(Type::I64, x, sum, io.at(W::I64, 0));
                emit_out(c, io, W::I64, 0, sum);
                emit_out(c, io, W::I64, 1, x);
                c.gen_exit_tb(0);
            });
            let sum = a.wrapping_add(b);
            rep.check(
                || format!("mb bar={bar:#x} pc={pc:#x}"),
                got,
                &[sum, sum ^ a],
                u64::MAX,
            );
        }
    }
    rep.finish("barrier_and_insn_start");
}

// ---------------------------------------------------------------
// GotoTb chaining, unlinking and GotoPtr
// ---------------------------------------------------------------

/// Register the `env` fixed temp and `Io` slot globals in `ctx`.
fn setup_io(ctx: &mut Context, backend: &impl HostCodeGen) -> Io {
    backend.init_context(ctx);
    let reg = ctx.env_reg();
    let base = ctx.new_fixed(Type::I64, reg, "env");
    let mut io = Io {
        env: base,
        wide: [TempIdx(0); SLOTS],
        narrow: [TempIdx(0); SLOTS],
    };
    for (i, t) in io.wide.iter_mut().enumerate() {
        *t = ctx.new_global(Type::I64, base, (i * 8) as i64, "slot64");
    }
    for (i, t) in io.narrow.iter_mut().enumerate() {
        *t = ctx.new_global(Type::I32, base, (i * 8) as i64, "slot32");
    }
    io
}

/// Multi-TB harness sharing one `HostBackend`, `CodeBuffer` and
/// `TbStore`, exercising `TbStore::chain` and `TbStore::invalidate`.
struct TbHarness {
    backend: HostBackend,
    buf: CodeBuffer,
    tb_store: TbStore,
}

impl TbHarness {
    fn new(neg_align_off: i32) -> Self {
        let mut backend = new_host_backend();
        backend.set_guest_base_offset(SLOTS * 8);
        backend.neg_align_off = neg_align_off;
        let mut buf = CodeBuffer::new(1 << 16).unwrap();
        backend.emit_prologue(&mut buf);
        backend.emit_epilogue(&mut buf);
        Self {
            backend,
            buf,
            tb_store: TbStore::new(),
        }
    }

    fn compile(
        &mut self,
        pc: u64,
        build: impl FnOnce(&mut Context, &Io),
    ) -> usize {
        // SAFETY: tests own `self.tb_store` exclusively.
        let tb_idx = unsafe { self.tb_store.alloc(pc, 0, 0) }
            .expect("TB store allocation failed");
        let mut ctx = Context::new();
        ctx.tb_idx = tb_idx as u32;
        let io = setup_io(&mut ctx, &self.backend);
        self.backend.clear_goto_tb_offsets();
        build(&mut ctx, &io);
        let host_offset = translate(&mut ctx, &self.backend, &mut self.buf)
            .expect("TB translation failed");
        let host_size = self.buf.offset() - host_offset;
        let offsets = self.backend.goto_tb_offsets();
        let gen = self.tb_store.global_gen();
        // SAFETY: exclusive ownership of `self.tb_store` during setup.
        unsafe {
            let tb = self.tb_store.get_mut(tb_idx);
            tb.host_offset.store(host_offset, Ordering::Release);
            tb.host_size = host_size;
            tb.gen.store(gen, Ordering::Release);
            for (slot, pair) in offsets.iter().enumerate() {
                if let Some((jmp, reset)) = pair {
                    tb.set_jmp_insn_offset(slot, *jmp as u32);
                    tb.set_jmp_reset_offset(slot, *reset as u32);
                }
            }
        }
        self.tb_store.insert(tb_idx);
        tb_idx
    }

    fn tb_host_ptr(&self, tb_idx: usize) -> u64 {
        let off = self.tb_store.host_offset(tb_idx).unwrap();
        self.buf.ptr_at(off) as usize as u64
    }

    fn exec_tb(&self, tb_idx: usize, env: &mut Env) -> (Option<usize>, usize) {
        let off = self.tb_store.host_offset(tb_idx).unwrap();
        let tb_ptr = self.buf.ptr_at(off);
        // SAFETY: `buf.base_ptr()` holds the emitted prologue, `tb_ptr`
        // points to a valid translated TB in `buf`, and `env.ptr()`
        // matches the registered slot layout.
        let raw = unsafe {
            let prologue: TbEntryFn = core::mem::transmute(self.buf.base_ptr());
            prologue(env.ptr(), tb_ptr)
        };
        decode_tb_exit(raw)
    }
}

#[test]
fn conformance_goto_tb_chaining() {
    let mut h = TbHarness::new(0);

    for slot in [0usize, 1] {
        let base_pc = 0x2000 + (slot as u64) * 0x1000;
        let exit_val = if slot == 0 {
            TB_EXIT_IDX0
        } else {
            TB_EXIT_IDX1
        };
        let tb0 = h.compile(base_pc, |c, io| {
            let k = c.new_const(Type::I64, 10);
            let sum = c.new_temp(Type::I64);
            c.gen_insn_start(base_pc);
            c.gen_add(Type::I64, sum, io.at(W::I64, 0), k);
            c.gen_mov(Type::I64, io.at(W::I64, 0), sum);
            c.gen_goto_tb(slot as u32);
            c.gen_exit_tb(exit_val);
        });
        let tb1 = h.compile(base_pc + 0x100, |c, io| {
            let k = c.new_const(Type::I64, 100);
            let tag = c.new_const(Type::I64, 0xbeef_0000 + slot as u64);
            let sum = c.new_temp(Type::I64);
            c.gen_insn_start(base_pc + 0x100);
            c.gen_add(Type::I64, sum, io.at(W::I64, 0), k);
            c.gen_mov(Type::I64, io.at(W::I64, 0), sum);
            emit_out(c, io, W::I64, 0, tag);
            c.gen_exit_tb(0x42);
        });
        let tb2 = h.compile(base_pc + 0x200, |c, io| {
            let k = c.new_const(Type::I64, 1000);
            let tag = c.new_const(Type::I64, 0xcafe_0000 + slot as u64);
            let sum = c.new_temp(Type::I64);
            c.gen_insn_start(base_pc + 0x200);
            c.gen_add(Type::I64, sum, io.at(W::I64, 0), k);
            c.gen_mov(Type::I64, io.at(W::I64, 0), sum);
            emit_out(c, io, W::I64, 0, tag);
            c.gen_exit_tb(0x43);
        });

        // Unchained: TB0 updates slot 0 and exits via its own slot.
        let mut env = Env::small();
        env.set_slot(0, 1);
        assert_eq!(h.exec_tb(tb0, &mut env), (Some(tb0), slot));
        assert_eq!(env.slot(0), 11);
        assert_eq!(env.slot(OUT), 0);

        // Chain TB0[slot] -> TB1: one invocation runs through TB1.
        assert_eq!(
            h.tb_store.chain(tb0, slot, tb1, &h.buf, &h.backend),
            ChainOutcome::Patched
        );
        assert_eq!(
            h.tb_store.chain(tb0, slot, tb1, &h.buf, &h.backend),
            ChainOutcome::Already
        );
        env.set_slot(0, 1);
        env.set_slot(OUT, 0);
        assert_eq!(h.exec_tb(tb0, &mut env), (None, 0x42));
        assert_eq!(env.slot(0), 111);
        assert_eq!(env.slot(OUT), 0xbeef_0000 + slot as u64);

        // Re-chain TB0[slot] -> TB2; invalidating TB1 must not
        // unlink the new edge to TB2.
        assert_eq!(
            h.tb_store.chain(tb0, slot, tb2, &h.buf, &h.backend),
            ChainOutcome::Patched
        );
        h.tb_store.invalidate(tb1, &h.buf, &h.backend);
        env.set_slot(0, 1);
        env.set_slot(OUT, 0);
        assert_eq!(h.exec_tb(tb0, &mut env), (None, 0x43));
        assert_eq!(env.slot(0), 1011);
        assert_eq!(env.slot(OUT), 0xcafe_0000 + slot as u64);

        // Unlink by invalidating TB2: reset_jump restores TB0's exit.
        h.tb_store.invalidate(tb2, &h.buf, &h.backend);
        env.set_slot(0, 1);
        env.set_slot(OUT, 0);
        assert_eq!(h.exec_tb(tb0, &mut env), (Some(tb0), slot));
        assert_eq!(env.slot(0), 11);
        assert_eq!(env.slot(OUT), 0);

        // Invalidated target cannot be re-chained.
        assert_eq!(
            h.tb_store.chain(tb0, slot, tb2, &h.buf, &h.backend),
            ChainOutcome::Skipped
        );
    }

    // Two-exit TB with independent slot 0 and slot 1 chains.
    let tb_br = h.compile(0x5000, |c, io| {
        let zero = c.new_const(Type::I64, 0);
        let l1 = c.new_label();
        c.gen_insn_start(0x5000);
        c.gen_brcond(Type::I64, io.at(W::I64, 0), zero, Cond::Ne, l1);
        c.gen_goto_tb(0);
        c.gen_exit_tb(TB_EXIT_IDX0);
        c.gen_set_label(l1);
        c.gen_goto_tb(1);
        c.gen_exit_tb(TB_EXIT_IDX1);
    });
    let tb_a = h.compile(0x5100, |c, io| {
        let v = c.new_const(Type::I64, 0x1111);
        c.gen_insn_start(0x5100);
        emit_out(c, io, W::I64, 0, v);
        c.gen_exit_tb(0x51);
    });
    let tb_b = h.compile(0x5200, |c, io| {
        let v = c.new_const(Type::I64, 0x2222);
        c.gen_insn_start(0x5200);
        emit_out(c, io, W::I64, 0, v);
        c.gen_exit_tb(0x52);
    });
    assert_eq!(
        h.tb_store.chain(tb_br, 0, tb_a, &h.buf, &h.backend),
        ChainOutcome::Patched
    );
    assert_eq!(
        h.tb_store.chain(tb_br, 1, tb_b, &h.buf, &h.backend),
        ChainOutcome::Patched
    );

    let mut env = Env::small();
    env.set_slot(0, 0);
    assert_eq!(h.exec_tb(tb_br, &mut env), (None, 0x51));
    assert_eq!(env.slot(OUT), 0x1111);
    env.set_slot(0, 1);
    assert_eq!(h.exec_tb(tb_br, &mut env), (None, 0x52));
    assert_eq!(env.slot(OUT), 0x2222);

    // Invalidating tb_a unlinks slot 0 while slot 1 stays chained.
    h.tb_store.invalidate(tb_a, &h.buf, &h.backend);
    env.set_slot(0, 0);
    env.set_slot(OUT, 0);
    assert_eq!(h.exec_tb(tb_br, &mut env), (Some(tb_br), 0));
    assert_eq!(env.slot(OUT), 0);
    env.set_slot(0, 1);
    assert_eq!(h.exec_tb(tb_br, &mut env), (None, 0x52));
    assert_eq!(env.slot(OUT), 0x2222);

    h.tb_store.invalidate(tb_b, &h.buf, &h.backend);
    env.set_slot(0, 1);
    env.set_slot(OUT, 0);
    assert_eq!(h.exec_tb(tb_br, &mut env), (Some(tb_br), 1));
    assert_eq!(env.slot(OUT), 0);
}

#[test]
fn conformance_goto_tb_exit_request() {
    const NEG_SLOT: usize = SLOTS - 1;
    let mut h = TbHarness::new((NEG_SLOT * 8) as i32);

    let tb0 = h.compile(0x6000, |c, io| {
        let k = c.new_const(Type::I64, 10);
        let sum = c.new_temp(Type::I64);
        c.gen_insn_start(0x6000);
        c.gen_add(Type::I64, sum, io.at(W::I64, 0), k);
        c.gen_mov(Type::I64, io.at(W::I64, 0), sum);
        c.gen_goto_tb(0);
        c.gen_exit_tb(TB_EXIT_IDX0);
    });
    let tb1 = h.compile(0x6100, |c, io| {
        let k = c.new_const(Type::I64, 100);
        let sum = c.new_temp(Type::I64);
        c.gen_insn_start(0x6100);
        c.gen_add(Type::I64, sum, io.at(W::I64, 0), k);
        c.gen_mov(Type::I64, io.at(W::I64, 0), sum);
        c.gen_exit_tb(0x44);
    });
    assert_eq!(
        h.tb_store.chain(tb0, 0, tb1, &h.buf, &h.backend),
        ChainOutcome::Patched
    );

    let mut env = Env::small();
    // neg_align == 0: direct chain executes TB1.
    env.set_slot(NEG_SLOT, 0);
    env.set_slot(0, 1);
    assert_eq!(h.exec_tb(tb0, &mut env), (None, 0x44));
    assert_eq!(env.slot(0), 111);

    // neg_align < 0: exit request breaks the patched jump.
    env.set_slot(NEG_SLOT, (-1i32) as u32 as u64);
    env.set_slot(0, 1);
    assert_eq!(h.exec_tb(tb0, &mut env), (Some(tb0), 0));
    assert_eq!(env.slot(0), 11);

    // Clearing neg_align resumes the chain without re-patching.
    env.set_slot(NEG_SLOT, 0);
    env.set_slot(0, 1);
    assert_eq!(h.exec_tb(tb0, &mut env), (None, 0x44));
    assert_eq!(env.slot(0), 111);
}

#[test]
fn conformance_goto_ptr() {
    let mut h = TbHarness::new(0);

    let tb1 = h.compile(0x7000, |c, io| {
        let k = c.new_const(Type::I64, 0x10);
        let tag = c.new_const(Type::I64, 0xaaaa);
        let sum = c.new_temp(Type::I64);
        c.gen_insn_start(0x7000);
        c.gen_add(Type::I64, sum, io.at(W::I64, 1), k);
        c.gen_mov(Type::I64, io.at(W::I64, 1), sum);
        emit_out(c, io, W::I64, 0, tag);
        c.gen_exit_tb(0x61);
    });
    let tb2 = h.compile(0x7100, |c, io| {
        let k = c.new_const(Type::I64, 0x20);
        let tag = c.new_const(Type::I64, 0xbbbb);
        let sum = c.new_temp(Type::I64);
        c.gen_insn_start(0x7100);
        c.gen_add(Type::I64, sum, io.at(W::I64, 1), k);
        c.gen_mov(Type::I64, io.at(W::I64, 1), sum);
        emit_out(c, io, W::I64, 0, tag);
        c.gen_exit_tb(0x62);
    });
    let ptr1 = h.tb_host_ptr(tb1);
    let ptr2 = h.tb_host_ptr(tb2);

    // Runtime target pointer loaded from a global slot.
    let tb_dyn = h.compile(0x7200, |c, io| {
        let k = c.new_const(Type::I64, 1);
        let sum = c.new_temp(Type::I64);
        c.gen_insn_start(0x7200);
        c.gen_add(Type::I64, sum, io.at(W::I64, 1), k);
        c.gen_mov(Type::I64, io.at(W::I64, 1), sum);
        c.gen_goto_ptr(io.at(W::I64, 0));
    });
    // Constant target pointer loaded via new_const.
    let tb_const = h.compile(0x7300, |c, io| {
        let k = c.new_const(Type::I64, 2);
        let target = c.new_const(Type::I64, ptr2);
        let sum = c.new_temp(Type::I64);
        c.gen_insn_start(0x7300);
        c.gen_add(Type::I64, sum, io.at(W::I64, 1), k);
        c.gen_mov(Type::I64, io.at(W::I64, 1), sum);
        c.gen_goto_ptr(target);
    });

    let mut env = Env::small();
    env.set_slot(0, ptr1);
    env.set_slot(1, 5);
    assert_eq!(h.exec_tb(tb_dyn, &mut env), (None, 0x61));
    assert_eq!(env.slot(1), 5 + 1 + 0x10);
    assert_eq!(env.slot(OUT), 0xaaaa);

    env.set_slot(0, ptr2);
    env.set_slot(1, 5);
    assert_eq!(h.exec_tb(tb_dyn, &mut env), (None, 0x62));
    assert_eq!(env.slot(1), 5 + 1 + 0x20);
    assert_eq!(env.slot(OUT), 0xbbbb);

    env.set_slot(1, 5);
    env.set_slot(OUT, 0);
    assert_eq!(h.exec_tb(tb_const, &mut env), (None, 0x62));
    assert_eq!(env.slot(1), 5 + 2 + 0x20);
    assert_eq!(env.slot(OUT), 0xbbbb);
}

// ---------------------------------------------------------------
// Guest memory: QemuLd / QemuSt (direct and SoftMmuConfig)
// ---------------------------------------------------------------

const TEST_TLB_SIZE: usize = 64;
const TEST_TLB_MASK: u64 = (TEST_TLB_SIZE - 1) as u64;
const TEST_PAGE_SIZE: usize = 4096;

/// Guest virtual base for SoftMMU RAM pages. Chosen so that
/// `(vpn ^ (vpn >> 8)) & mask != vpn & mask`, exercising the
/// folded TLB index hash.
const SOFTMMU_RAM_GVA: u64 = 0x8030_0000;
/// Guest virtual base for SoftMMU MMIO (`addend == -1`).
const SOFTMMU_MMIO_GVA: u64 = 0x1000_0000;

fn test_tlb_index(addr: u64) -> usize {
    let vpn = addr >> 12;
    ((vpn ^ (vpn >> 8)) & TEST_TLB_MASK) as usize
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TestTlbEntry {
    addr_read: u64,
    addr_write: u64,
    addend: u64,
    dirty: u8,
}

impl TestTlbEntry {
    const INVALID: Self = Self {
        addr_read: u64::MAX,
        addr_write: u64::MAX,
        addend: 0,
        dirty: 0,
    };
}

/// CPU state for `QemuLd`/`QemuSt` conformance tests.
#[repr(C)]
struct MmuEnv {
    slots: [u64; SLOTS],
    guest_base: u64,
    tlb_ptr: *mut TestTlbEntry,
    fault_cause: u64,
    fault_pc: u64,
    ram_ptr: *mut u8,
    ram_len: usize,
    ram_base_gva: u64,
    load_calls: u64,
    store_calls: u64,
    last_addr: u64,
    last_val: u64,
    last_size: u32,
    mmio_read_val: u64,
    mmio_written_val: u64,
    inject_fault: u64,
    fill_tlb_on_miss: bool,
}

fn size_mask(size: u32) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (size * 8)) - 1
    }
}

#[machina_accel::jit_abi]
unsafe fn test_mmu_load_helper(env_ptr: *mut u8, gva: u64, size: u32) -> u64 {
    // SAFETY: `env_ptr` points to a live `MmuEnv` owned by the test.
    let env = &mut *(env_ptr as *mut MmuEnv);
    env.load_calls += 1;
    env.last_addr = gva;
    env.last_size = size;
    if env.inject_fault != 0 {
        env.fault_cause = env.inject_fault;
        return 0;
    }
    if let Some(off) = gva.checked_sub(env.ram_base_gva) {
        let off = off as usize;
        let n = size as usize;
        if off.checked_add(n).is_some_and(|end| end <= env.ram_len) {
            let mut val = 0u64;
            for i in 0..n {
                let b = *env.ram_ptr.add(off + i);
                val |= (b as u64) << (8 * i);
            }
            if env.fill_tlb_on_miss {
                let page = gva & !0xFFF;
                let idx = test_tlb_index(gva);
                let host_page =
                    env.ram_ptr.add((page - env.ram_base_gva) as usize);
                let entry = &mut *env.tlb_ptr.add(idx);
                entry.addr_read = page;
                entry.addend =
                    (host_page as usize).wrapping_sub(page as usize) as u64;
            }
            return val;
        }
    }
    env.mmio_read_val & size_mask(size)
}

#[machina_accel::jit_abi]
unsafe fn test_mmu_store_helper(
    env_ptr: *mut u8,
    gva: u64,
    val: u64,
    size: u32,
) {
    // SAFETY: `env_ptr` points to a live `MmuEnv` owned by the test.
    let env = &mut *(env_ptr as *mut MmuEnv);
    env.store_calls += 1;
    env.last_addr = gva;
    env.last_val = val;
    env.last_size = size;
    if env.inject_fault != 0 {
        env.fault_cause = env.inject_fault;
        return;
    }
    if let Some(off) = gva.checked_sub(env.ram_base_gva) {
        let off = off as usize;
        let n = size as usize;
        if off.checked_add(n).is_some_and(|end| end <= env.ram_len) {
            for i in 0..n {
                *env.ram_ptr.add(off + i) = (val >> (8 * i)) as u8;
            }
            if env.fill_tlb_on_miss {
                let page = gva & !0xFFF;
                let idx = test_tlb_index(gva);
                let host_page =
                    env.ram_ptr.add((page - env.ram_base_gva) as usize);
                let entry = &mut *env.tlb_ptr.add(idx);
                entry.addr_write = page;
                entry.addend =
                    (host_page as usize).wrapping_sub(page as usize) as u64;
            }
            return;
        }
    }
    env.mmio_written_val = val & size_mask(size);
}

fn test_softmmu_config() -> SoftMmuConfig {
    SoftMmuConfig {
        tlb_ptr_offset: offset_of!(MmuEnv, tlb_ptr),
        entry_size: size_of::<TestTlbEntry>(),
        addr_read_off: offset_of!(TestTlbEntry, addr_read),
        addr_write_off: offset_of!(TestTlbEntry, addr_write),
        addend_off: offset_of!(TestTlbEntry, addend),
        index_mask: TEST_TLB_MASK,
        load_helper: test_mmu_load_helper as *const () as u64,
        store_helper: test_mmu_store_helper as *const () as u64,
        fault_cause_offset: offset_of!(MmuEnv, fault_cause),
        fault_pc_offset: offset_of!(MmuEnv, fault_pc),
        dirty_offset: offset_of!(TestTlbEntry, dirty),
        tb_ret_addr: 0,
        fast_tag_mode: false,
    }
}

/// Deterministic guest RAM bytes containing both high-bit-set
/// (`>= 0x80`) and low-bit (`< 0x80`) values at every alignment.
fn make_ram_pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let x = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            ((x ^ (x >> 29)) as u8) ^ if i & 1 == 0 { 0x80 } else { 0x00 }
        })
        .collect()
}

fn read_le(mem: &[u8], off: usize, n: u32) -> u64 {
    (0..n as usize).fold(0u64, |acc, i| acc | (mem[off + i] as u64) << (8 * i))
}

fn apply_memop_sign(raw: u64, memop: MemOp) -> u64 {
    let n = memop.size_bytes();
    let masked = raw & size_mask(n);
    if memop.is_signed() && n < 8 {
        let sh = 64 - n * 8;
        (((masked << sh) as i64) >> sh) as u64
    } else {
        masked
    }
}

/// Reusable code buffer and backing state for `QemuLd`/`QemuSt`
/// tests. Emits each TB sequentially to avoid reusing code
/// addresses.
struct MmuHarness {
    backend: HostBackend,
    buf: CodeBuffer,
    ram: Vec<u8>,
    tlb: Box<[TestTlbEntry; TEST_TLB_SIZE]>,
    env: MmuEnv,
}

impl MmuHarness {
    fn new(softmmu: bool) -> Self {
        let mut backend = new_host_backend();
        backend.set_guest_base_offset(offset_of!(MmuEnv, guest_base));
        if softmmu {
            backend.mmio = Some(test_softmmu_config());
        }
        let mut buf = CodeBuffer::new(1 << 20).unwrap();
        backend.emit_prologue(&mut buf);
        backend.emit_epilogue(&mut buf);

        let mut ram = make_ram_pattern(2 * TEST_PAGE_SIZE);
        let mut tlb = Box::new([TestTlbEntry::INVALID; TEST_TLB_SIZE]);
        let ram_ptr = ram.as_mut_ptr();
        let ram_len = ram.len();
        let tlb_ptr = tlb.as_mut_ptr();
        let env = MmuEnv {
            slots: [0; SLOTS],
            guest_base: ram_ptr as usize as u64,
            tlb_ptr,
            fault_cause: 0,
            fault_pc: 0,
            ram_ptr,
            ram_len,
            ram_base_gva: SOFTMMU_RAM_GVA,
            load_calls: 0,
            store_calls: 0,
            last_addr: 0,
            last_val: 0,
            last_size: 0,
            mmio_read_val: 0,
            mmio_written_val: 0,
            inject_fault: 0,
            fill_tlb_on_miss: false,
        };
        Self {
            backend,
            buf,
            ram,
            tlb,
            env,
        }
    }

    fn reset_ram(&mut self) {
        let len = self.ram.len();
        self.ram.copy_from_slice(&make_ram_pattern(len));
    }

    fn clear_tlb(&mut self) {
        self.tlb.fill(TestTlbEntry::INVALID);
    }

    fn map_ram_page(&mut self, page_idx: usize, read: bool, write: bool) {
        let gva = SOFTMMU_RAM_GVA + (page_idx * TEST_PAGE_SIZE) as u64;
        // SAFETY: `page_idx * TEST_PAGE_SIZE` is within `self.ram`.
        let host =
            unsafe { self.ram.as_mut_ptr().add(page_idx * TEST_PAGE_SIZE) };
        let idx = test_tlb_index(gva);
        self.tlb[idx] = TestTlbEntry {
            addr_read: if read { gva } else { u64::MAX },
            addr_write: if write { gva } else { u64::MAX },
            addend: (host as usize).wrapping_sub(gva as usize) as u64,
            dirty: 0,
        };
    }

    fn map_mmio_page(&mut self, gva: u64) {
        let page = gva & !0xFFF;
        let idx = test_tlb_index(page);
        self.tlb[idx] = TestTlbEntry {
            addr_read: page,
            addr_write: page,
            addend: u64::MAX,
            dirty: 0,
        };
    }

    fn reset_counters(&mut self) {
        self.env.slots = [0; SLOTS];
        self.env.fault_cause = 0;
        self.env.fault_pc = 0;
        self.env.load_calls = 0;
        self.env.store_calls = 0;
        self.env.last_addr = 0;
        self.env.last_val = 0;
        self.env.last_size = 0;
        self.env.mmio_written_val = 0;
        self.env.inject_fault = 0;
        self.env.fill_tlb_on_miss = false;
    }

    fn compile(&mut self, build: impl FnOnce(&mut Context, &Io)) -> usize {
        if self.buf.remaining() < 4096 {
            self.buf = CodeBuffer::new(1 << 20).unwrap();
            self.backend.emit_prologue(&mut self.buf);
            self.backend.emit_epilogue(&mut self.buf);
        }
        let mut ctx = Context::new();
        let io = setup_io(&mut ctx, &self.backend);
        build(&mut ctx, &io);
        translate(&mut ctx, &self.backend, &mut self.buf)
            .expect("QemuLd/QemuSt translation failed")
    }

    fn exec_at(&mut self, tb_off: usize) -> usize {
        let tb_ptr = self.buf.ptr_at(tb_off);
        let env_ptr = &mut self.env as *mut MmuEnv as *mut u8;
        // SAFETY: `self.buf` contains valid prologue and TB code, and
        // `self.env` outlives the call with matching field offsets.
        let raw = unsafe {
            let prologue: TbEntryFn = core::mem::transmute(self.buf.base_ptr());
            prologue(env_ptr, tb_ptr)
        };
        let (_, code) = decode_tb_exit(raw);
        code
    }
}

struct QemuLdSpec {
    name: &'static str,
    memop: MemOp,
    widths: &'static [W],
}

const QEMU_LOADS: &[QemuLdSpec] = &[
    QemuLdSpec {
        name: "ub",
        memop: MemOp::ub(),
        widths: &[W::I32, W::I64],
    },
    QemuLdSpec {
        name: "sb",
        memop: MemOp::sb(),
        widths: &[W::I32, W::I64],
    },
    QemuLdSpec {
        name: "uw",
        memop: MemOp::uw(),
        widths: &[W::I32, W::I64],
    },
    QemuLdSpec {
        name: "sw",
        memop: MemOp::sw(),
        widths: &[W::I32, W::I64],
    },
    QemuLdSpec {
        name: "ul",
        memop: MemOp::ul(),
        widths: &[W::I32, W::I64],
    },
    QemuLdSpec {
        name: "sl",
        memop: MemOp::sl(),
        widths: &[W::I64],
    },
    QemuLdSpec {
        name: "uq",
        memop: MemOp::uq(),
        widths: &[W::I64],
    },
];

struct QemuStSpec {
    name: &'static str,
    memop: MemOp,
    widths: &'static [W],
}

const QEMU_STORES: &[QemuStSpec] = &[
    QemuStSpec {
        name: "st8",
        memop: MemOp::ub(),
        widths: &[W::I32, W::I64],
    },
    QemuStSpec {
        name: "st16",
        memop: MemOp::uw(),
        widths: &[W::I32, W::I64],
    },
    QemuStSpec {
        name: "st32",
        memop: MemOp::ul(),
        widths: &[W::I32, W::I64],
    },
    QemuStSpec {
        name: "st64",
        memop: MemOp::uq(),
        widths: &[W::I64],
    },
];

#[test]
fn conformance_qemu_ld_st_direct() {
    let mut h = MmuHarness::new(false);
    let mut rep = Report::new();
    let sentinel = 0x1234_5678_9abc_def0u64;

    // Direct loads via [guest_base + addr].
    let ld_offs = [0usize, 1, 3, 7, 0x100, 0xff9, 0xffe, 0xfff, 0x1000];
    for spec in QEMU_LOADS {
        let n = spec.memop.size_bytes();
        for &w in spec.widths {
            let tb = h.compile(|c, io| {
                let kept = c.new_temp(Type::I64);
                let val = c.new_temp(w.ty());
                let k = c.new_const(Type::I64, 0x55);
                c.gen_insn_start(0x8000);
                c.gen_add(Type::I64, kept, io.at(W::I64, 1), k);
                c.gen_qemu_ld(
                    w.ty(),
                    val,
                    io.at(W::I64, 0),
                    spec.memop.bits() as u32,
                );
                emit_out(c, io, w, 0, val);
                emit_out(c, io, W::I64, 1, kept);
                c.gen_exit_tb(0);
            });
            for &off in &ld_offs {
                h.reset_counters();
                h.env.slots[0] = off as u64;
                h.env.slots[1] = sentinel;
                let code = h.exec_at(tb);
                let want =
                    apply_memop_sign(read_le(&h.ram, off, n), spec.memop);
                let got = if code == 0 {
                    Ok(vec![h.env.slots[OUT]])
                } else {
                    Err(format!("exit {code:#x}"))
                };
                rep.check(
                    || {
                        format!(
                            "direct qemu_ld {} {w:?} off={off:#x}",
                            spec.name
                        )
                    },
                    got,
                    &[want],
                    w.mask(),
                );
                assert_eq!(h.env.slots[OUT + 1], sentinel.wrapping_add(0x55));
            }
        }
    }

    // Direct stores via [guest_base + addr].
    let st_offs = [0x20usize, 0x21, 0x23, 0xfff, 0x1000];
    for spec in QEMU_STORES {
        let n = spec.memop.size_bytes() as usize;
        for &w in spec.widths {
            let tb = h.compile(|c, io| {
                let kept = c.new_temp(Type::I64);
                let k = c.new_const(Type::I64, 0x77);
                c.gen_insn_start(0x8100);
                c.gen_add(Type::I64, kept, io.at(W::I64, 2), k);
                c.gen_qemu_st(
                    w.ty(),
                    io.at(w, 1),
                    io.at(W::I64, 0),
                    spec.memop.bits() as u32,
                );
                emit_out(c, io, W::I64, 0, kept);
                c.gen_exit_tb(0);
            });
            for &off in &st_offs {
                for raw_val in [0x8877_6655_4433_2211u64, u64::MAX, 0] {
                    let val = raw_val & w.mask();
                    h.reset_ram();
                    let lo = off.saturating_sub(16);
                    let hi = (off + n + 16).min(h.ram.len());
                    let mut want = h.ram[lo..hi].to_vec();
                    for i in 0..n {
                        want[off - lo + i] = (val >> (8 * i)) as u8;
                    }
                    h.reset_counters();
                    h.env.slots[0] = off as u64;
                    h.env.slots[1] = val;
                    h.env.slots[2] = sentinel;
                    let code = h.exec_at(tb);
                    assert_eq!(code, 0);
                    assert_eq!(h.env.slots[OUT], sentinel.wrapping_add(0x77));
                    rep.runs += 1;
                    if h.ram[lo..hi] != want {
                        rep.fails.push(format!(
                            "direct qemu_st {} {w:?} off={off:#x} \
                             val={val:#x}: memory mismatch",
                            spec.name
                        ));
                    }
                }
            }
        }
    }

    rep.finish("qemu_ld_st_direct");
}

#[test]
fn conformance_softmmu_fast_path() {
    let mut h = MmuHarness::new(true);
    let mut rep = Report::new();
    let sentinel = 0xfeed_face_cafe_babeu64;
    let tlb_idx0 = test_tlb_index(SOFTMMU_RAM_GVA);
    let tlb_idx1 = test_tlb_index(SOFTMMU_RAM_GVA + TEST_PAGE_SIZE as u64);

    // Fast-path loads: TLB hit to RAM, zero helper calls, dirty untouched.
    for spec in QEMU_LOADS {
        let n = spec.memop.size_bytes();
        let end_in_page = TEST_PAGE_SIZE - n as usize;
        let offs = [0usize, 1, 3, 7, 0x100, end_in_page, TEST_PAGE_SIZE + 5];
        for &w in spec.widths {
            let tb = h.compile(|c, io| {
                let kept = c.new_temp(Type::I64);
                let val = c.new_temp(w.ty());
                let k = c.new_const(Type::I64, 0x1234);
                c.gen_insn_start(0x9000);
                c.gen_add(Type::I64, kept, io.at(W::I64, 1), k);
                c.gen_qemu_ld(
                    w.ty(),
                    val,
                    io.at(W::I64, 0),
                    spec.memop.bits() as u32,
                );
                emit_out(c, io, w, 0, val);
                emit_out(c, io, W::I64, 1, kept);
                c.gen_exit_tb(0);
            });
            for &off in &offs {
                h.clear_tlb();
                h.map_ram_page(0, true, false);
                h.map_ram_page(1, true, false);
                h.reset_counters();
                h.env.slots[0] = SOFTMMU_RAM_GVA + off as u64;
                h.env.slots[1] = sentinel;
                let code = h.exec_at(tb);
                let want =
                    apply_memop_sign(read_le(&h.ram, off, n), spec.memop);
                let got = if code == 0 {
                    Ok(vec![h.env.slots[OUT]])
                } else {
                    Err(format!("exit {code:#x}"))
                };
                rep.check(
                    || format!("fast qemu_ld {} {w:?} off={off:#x}", spec.name),
                    got,
                    &[want],
                    w.mask(),
                );
                assert_eq!(
                    h.env.load_calls, 0,
                    "fast load {} {w:?} off={off:#x} fell back to helper",
                    spec.name
                );
                assert_eq!(h.env.slots[OUT + 1], sentinel.wrapping_add(0x1234));
                assert_eq!(h.tlb[tlb_idx0].dirty, 0);
                assert_eq!(h.tlb[tlb_idx1].dirty, 0);
            }
        }
    }

    // Fast-path stores: TLB hit to RAM, zero helper calls, dirty == 1.
    for spec in QEMU_STORES {
        let n = spec.memop.size_bytes() as usize;
        let end_in_page = TEST_PAGE_SIZE - n;
        let offs = [0x10usize, 0x11, 0x13, end_in_page, TEST_PAGE_SIZE + 0x20];
        for &w in spec.widths {
            let tb = h.compile(|c, io| {
                let kept = c.new_temp(Type::I64);
                let k = c.new_const(Type::I64, 0x4321);
                c.gen_insn_start(0x9100);
                c.gen_add(Type::I64, kept, io.at(W::I64, 2), k);
                c.gen_qemu_st(
                    w.ty(),
                    io.at(w, 1),
                    io.at(W::I64, 0),
                    spec.memop.bits() as u32,
                );
                emit_out(c, io, W::I64, 0, kept);
                c.gen_exit_tb(0);
            });
            for &off in &offs {
                let val = 0x8877_6655_4433_2211u64 & w.mask();
                h.reset_ram();
                h.clear_tlb();
                h.map_ram_page(0, false, true);
                h.map_ram_page(1, false, true);
                let lo = off.saturating_sub(16);
                let hi = (off + n + 16).min(h.ram.len());
                let mut want = h.ram[lo..hi].to_vec();
                for i in 0..n {
                    want[off - lo + i] = (val >> (8 * i)) as u8;
                }
                h.reset_counters();
                h.env.slots[0] = SOFTMMU_RAM_GVA + off as u64;
                h.env.slots[1] = val;
                h.env.slots[2] = sentinel;
                let code = h.exec_at(tb);
                assert_eq!(code, 0);
                assert_eq!(
                    h.env.store_calls, 0,
                    "fast store {} {w:?} off={off:#x} fell back to helper",
                    spec.name
                );
                let expected_idx = if off < TEST_PAGE_SIZE {
                    tlb_idx0
                } else {
                    tlb_idx1
                };
                let other_idx = if off < TEST_PAGE_SIZE {
                    tlb_idx1
                } else {
                    tlb_idx0
                };
                assert_eq!(
                    h.tlb[expected_idx].dirty, 1,
                    "fast store {} {w:?} off={off:#x} did not mark dirty",
                    spec.name
                );
                assert_eq!(h.tlb[other_idx].dirty, 0);
                assert_eq!(h.env.slots[OUT], sentinel.wrapping_add(0x4321));
                rep.runs += 1;
                if h.ram[lo..hi] != want {
                    rep.fails.push(format!(
                        "fast qemu_st {} {w:?} off={off:#x}: memory mismatch",
                        spec.name
                    ));
                }
            }
        }
    }

    rep.finish("softmmu_fast_path");
}

#[test]
fn conformance_softmmu_slow_path() {
    let mut h = MmuHarness::new(true);
    let mut rep = Report::new();
    let sentinel = 0x1357_2468_ace0_bdf1u64;

    // 1. TLB miss (invalid entry and permission-tag mismatch) for loads
    //    and stores, covering slow-path sign extension and live temps.
    for spec in QEMU_LOADS {
        let n = spec.memop.size_bytes();
        for &w in spec.widths {
            let tb = h.compile(|c, io| {
                let kept = c.new_temp(Type::I64);
                let val = c.new_temp(w.ty());
                let k = c.new_const(Type::I64, 0x222);
                c.gen_insn_start(0xa000);
                c.gen_add(Type::I64, kept, io.at(W::I64, 1), k);
                c.gen_qemu_ld(
                    w.ty(),
                    val,
                    io.at(W::I64, 0),
                    spec.memop.bits() as u32,
                );
                emit_out(c, io, w, 0, val);
                emit_out(c, io, W::I64, 1, kept);
                c.gen_exit_tb(0);
            });
            for write_only in [false, true] {
                h.clear_tlb();
                if write_only {
                    // Valid write tag, invalid read tag -> load must miss.
                    h.map_ram_page(0, false, true);
                }
                let off = 0x40usize;
                let gva = SOFTMMU_RAM_GVA + off as u64;
                h.reset_counters();
                h.env.slots[0] = gva;
                h.env.slots[1] = sentinel;
                let code = h.exec_at(tb);
                let want =
                    apply_memop_sign(read_le(&h.ram, off, n), spec.memop);
                let got = if code == 0 {
                    Ok(vec![h.env.slots[OUT]])
                } else {
                    Err(format!("exit {code:#x}"))
                };
                rep.check(
                    || {
                        format!(
                            "miss qemu_ld {} {w:?} write_only={write_only}",
                            spec.name
                        )
                    },
                    got,
                    &[want],
                    w.mask(),
                );
                assert_eq!(h.env.load_calls, 1);
                assert_eq!(h.env.last_addr, gva);
                assert_eq!(h.env.last_size, n);
                assert_eq!(h.env.slots[OUT + 1], sentinel.wrapping_add(0x222));
            }
        }
    }

    for spec in QEMU_STORES {
        let n = spec.memop.size_bytes() as usize;
        for &w in spec.widths {
            let tb = h.compile(|c, io| {
                let kept = c.new_temp(Type::I64);
                let k = c.new_const(Type::I64, 0x333);
                c.gen_insn_start(0xa100);
                c.gen_add(Type::I64, kept, io.at(W::I64, 2), k);
                c.gen_qemu_st(
                    w.ty(),
                    io.at(w, 1),
                    io.at(W::I64, 0),
                    spec.memop.bits() as u32,
                );
                emit_out(c, io, W::I64, 0, kept);
                c.gen_exit_tb(0);
            });
            for read_only in [false, true] {
                h.reset_ram();
                h.clear_tlb();
                if read_only {
                    // Valid read tag, invalid write tag -> store must miss.
                    h.map_ram_page(0, true, false);
                }
                let off = 0x80usize;
                let gva = SOFTMMU_RAM_GVA + off as u64;
                let val = 0x1122_3344_5566_7788u64 & w.mask();
                h.reset_counters();
                h.env.slots[0] = gva;
                h.env.slots[1] = val;
                h.env.slots[2] = sentinel;
                assert_eq!(h.exec_at(tb), 0);
                assert_eq!(h.env.store_calls, 1);
                assert_eq!(h.env.last_addr, gva);
                assert_eq!(h.env.last_size, n as u32);
                assert_eq!(
                    read_le(&h.ram, off, n as u32),
                    val & size_mask(n as u32)
                );
                assert_eq!(h.env.slots[OUT], sentinel.wrapping_add(0x333));
                assert_eq!(h.tlb[test_tlb_index(gva)].dirty, 0);
            }
        }
    }

    // Dynamic TLB refill: first run misses and fills TLB; second run of
    // the same TB takes the fast path without invoking the helper.
    {
        let ld_tb = h.compile(|c, io| {
            let val = c.new_temp(Type::I64);
            c.gen_insn_start(0xa200);
            c.gen_qemu_ld(
                Type::I64,
                val,
                io.at(W::I64, 0),
                MemOp::uq().bits() as u32,
            );
            emit_out(c, io, W::I64, 0, val);
            c.gen_exit_tb(0);
        });
        let st_tb = h.compile(|c, io| {
            c.gen_insn_start(0xa210);
            c.gen_qemu_st(
                Type::I64,
                io.at(W::I64, 1),
                io.at(W::I64, 0),
                MemOp::uq().bits() as u32,
            );
            c.gen_exit_tb(0);
        });
        let off = 0x200usize;
        let gva = SOFTMMU_RAM_GVA + off as u64;
        h.reset_ram();
        h.clear_tlb();
        h.reset_counters();
        h.env.fill_tlb_on_miss = true;
        h.env.slots[0] = gva;
        let expected = read_le(&h.ram, off, 8);
        assert_eq!(h.exec_at(ld_tb), 0);
        assert_eq!(h.env.load_calls, 1);
        assert_eq!(h.env.slots[OUT], expected);
        // Second invocation hits the refilled TLB entry.
        h.env.slots[OUT] = 0;
        assert_eq!(h.exec_at(ld_tb), 0);
        assert_eq!(h.env.load_calls, 1);
        assert_eq!(h.env.slots[OUT], expected);

        // Store refill: miss -> fills addr_write, second store hits fast path.
        h.env.slots[1] = 0xdead_beef_0123_4567;
        assert_eq!(h.exec_at(st_tb), 0);
        assert_eq!(h.env.store_calls, 1);
        assert_eq!(read_le(&h.ram, off, 8), 0xdead_beef_0123_4567);
        assert_eq!(h.tlb[test_tlb_index(gva)].dirty, 0);
        h.env.slots[1] = 0x0102_0304_0506_0708;
        assert_eq!(h.exec_at(st_tb), 0);
        assert_eq!(h.env.store_calls, 1);
        assert_eq!(read_le(&h.ram, off, 8), 0x0102_0304_0506_0708);
        assert_eq!(h.tlb[test_tlb_index(gva)].dirty, 1);
    }

    // 2. Cross-page access: even when both pages are mapped in the TLB,
    //    multi-byte accesses straddling the 4 KiB boundary dispatch to
    //    the slow path; 1-byte access at 0xfff stays on the fast path.
    {
        h.reset_ram();
        let cross_loads: &[(&str, MemOp, W, &[usize])] = &[
            ("uw", MemOp::uw(), W::I64, &[0xfff]),
            ("sw", MemOp::sw(), W::I64, &[0xfff]),
            ("ul", MemOp::ul(), W::I64, &[0xffd, 0xffe, 0xfff]),
            ("sl", MemOp::sl(), W::I64, &[0xffd, 0xffe, 0xfff]),
            ("uq", MemOp::uq(), W::I64, &[0xff9, 0xffc, 0xfff]),
        ];
        for &(name, memop, w, offs) in cross_loads {
            let n = memop.size_bytes();
            let tb = h.compile(|c, io| {
                let val = c.new_temp(w.ty());
                c.gen_insn_start(0xa300);
                c.gen_qemu_ld(
                    w.ty(),
                    val,
                    io.at(W::I64, 0),
                    memop.bits() as u32,
                );
                emit_out(c, io, w, 0, val);
                c.gen_exit_tb(0);
            });
            for &off in offs {
                h.clear_tlb();
                h.map_ram_page(0, true, true);
                h.map_ram_page(1, true, true);
                let gva = SOFTMMU_RAM_GVA + off as u64;
                h.reset_counters();
                h.env.slots[0] = gva;
                let code = h.exec_at(tb);
                let want = apply_memop_sign(read_le(&h.ram, off, n), memop);
                let got = if code == 0 {
                    Ok(vec![h.env.slots[OUT]])
                } else {
                    Err(format!("exit {code:#x}"))
                };
                rep.check(
                    || format!("cross-page qemu_ld {name} off={off:#x}"),
                    got,
                    &[want],
                    w.mask(),
                );
                assert_eq!(h.env.load_calls, 1);
                assert_eq!(h.env.last_addr, gva);
                assert_eq!(h.env.last_size, n);
            }
        }

        let cross_stores: &[(&str, MemOp, &[usize])] = &[
            ("st16", MemOp::uw(), &[0xfff]),
            ("st32", MemOp::ul(), &[0xffd, 0xfff]),
            ("st64", MemOp::uq(), &[0xff9, 0xffc, 0xfff]),
        ];
        for &(name, memop, offs) in cross_stores {
            let n = memop.size_bytes() as usize;
            let tb = h.compile(|c, io| {
                c.gen_insn_start(0xa310);
                c.gen_qemu_st(
                    Type::I64,
                    io.at(W::I64, 1),
                    io.at(W::I64, 0),
                    memop.bits() as u32,
                );
                c.gen_exit_tb(0);
            });
            for &off in offs {
                h.reset_ram();
                h.clear_tlb();
                h.map_ram_page(0, true, true);
                h.map_ram_page(1, true, true);
                let gva = SOFTMMU_RAM_GVA + off as u64;
                let val = 0xf0e1_d2c3_b4a5_9687u64;
                h.reset_counters();
                h.env.slots[0] = gva;
                h.env.slots[1] = val;
                assert_eq!(h.exec_at(tb), 0);
                assert_eq!(
                    h.env.store_calls, 1,
                    "cross-page {name} off={off:#x} did not hit slow path"
                );
                assert_eq!(h.env.last_addr, gva);
                assert_eq!(h.env.last_size, n as u32);
                assert_eq!(
                    read_le(&h.ram, off, n as u32),
                    val & size_mask(n as u32)
                );
                assert_eq!(h.tlb[test_tlb_index(SOFTMMU_RAM_GVA)].dirty, 0);
            }
        }

        // 1-byte load/store at 0xfff does NOT cross a page boundary.
        let b_ld = h.compile(|c, io| {
            let val = c.new_temp(Type::I64);
            c.gen_insn_start(0xa320);
            c.gen_qemu_ld(
                Type::I64,
                val,
                io.at(W::I64, 0),
                MemOp::ub().bits() as u32,
            );
            emit_out(c, io, W::I64, 0, val);
            c.gen_exit_tb(0);
        });
        let b_st = h.compile(|c, io| {
            c.gen_insn_start(0xa330);
            c.gen_qemu_st(
                Type::I64,
                io.at(W::I64, 1),
                io.at(W::I64, 0),
                MemOp::ub().bits() as u32,
            );
            c.gen_exit_tb(0);
        });
        h.reset_ram();
        h.clear_tlb();
        h.map_ram_page(0, true, true);
        h.reset_counters();
        h.env.slots[0] = SOFTMMU_RAM_GVA + 0xfff;
        assert_eq!(h.exec_at(b_ld), 0);
        assert_eq!(h.env.load_calls, 0);
        assert_eq!(h.env.slots[OUT], h.ram[0xfff] as u64);
        h.env.slots[1] = 0x5a;
        assert_eq!(h.exec_at(b_st), 0);
        assert_eq!(h.env.store_calls, 0);
        assert_eq!(h.ram[0xfff], 0x5a);
        assert_eq!(h.tlb[test_tlb_index(SOFTMMU_RAM_GVA)].dirty, 1);
    }

    // 3. MMIO (`addend == -1`): TLB tag matches, sentinel forces slow path.
    {
        let mmio_val = 0xfedc_ba98_8765_4381u64;
        for spec in QEMU_LOADS {
            let n = spec.memop.size_bytes();
            for &w in spec.widths {
                let tb = h.compile(|c, io| {
                    let kept = c.new_temp(Type::I64);
                    let val = c.new_temp(w.ty());
                    let k = c.new_const(Type::I64, 0x444);
                    c.gen_insn_start(0xa400);
                    c.gen_add(Type::I64, kept, io.at(W::I64, 1), k);
                    c.gen_qemu_ld(
                        w.ty(),
                        val,
                        io.at(W::I64, 0),
                        spec.memop.bits() as u32,
                    );
                    emit_out(c, io, w, 0, val);
                    emit_out(c, io, W::I64, 1, kept);
                    c.gen_exit_tb(0);
                });
                h.clear_tlb();
                h.map_mmio_page(SOFTMMU_MMIO_GVA);
                h.reset_counters();
                h.env.mmio_read_val = mmio_val;
                let gva = SOFTMMU_MMIO_GVA + 0x18;
                h.env.slots[0] = gva;
                h.env.slots[1] = sentinel;
                let code = h.exec_at(tb);
                let want = apply_memop_sign(mmio_val, spec.memop);
                let got = if code == 0 {
                    Ok(vec![h.env.slots[OUT]])
                } else {
                    Err(format!("exit {code:#x}"))
                };
                rep.check(
                    || format!("mmio qemu_ld {} {w:?}", spec.name),
                    got,
                    &[want],
                    w.mask(),
                );
                assert_eq!(h.env.load_calls, 1);
                assert_eq!(h.env.last_addr, gva);
                assert_eq!(h.env.last_size, n);
                assert_eq!(h.env.slots[OUT + 1], sentinel.wrapping_add(0x444));
            }
        }

        for spec in QEMU_STORES {
            let n = spec.memop.size_bytes();
            for &w in spec.widths {
                let tb = h.compile(|c, io| {
                    let kept = c.new_temp(Type::I64);
                    let k = c.new_const(Type::I64, 0x555);
                    c.gen_insn_start(0xa410);
                    c.gen_add(Type::I64, kept, io.at(W::I64, 2), k);
                    c.gen_qemu_st(
                        w.ty(),
                        io.at(w, 1),
                        io.at(W::I64, 0),
                        spec.memop.bits() as u32,
                    );
                    emit_out(c, io, W::I64, 0, kept);
                    c.gen_exit_tb(0);
                });
                h.clear_tlb();
                h.map_mmio_page(SOFTMMU_MMIO_GVA);
                h.reset_counters();
                let gva = SOFTMMU_MMIO_GVA + 0x20;
                let val = 0xa1b2_c3d4_e5f6_0718u64 & w.mask();
                h.env.slots[0] = gva;
                h.env.slots[1] = val;
                h.env.slots[2] = sentinel;
                assert_eq!(h.exec_at(tb), 0);
                assert_eq!(h.env.store_calls, 1);
                assert_eq!(h.env.last_addr, gva);
                assert_eq!(h.env.last_size, n);
                assert_eq!(h.env.mmio_written_val, val & size_mask(n));
                assert_eq!(h.tlb[test_tlb_index(SOFTMMU_MMIO_GVA)].dirty, 0);
                assert_eq!(h.env.slots[OUT], sentinel.wrapping_add(0x555));
            }
        }
    }

    // 4. Slow-path signed byte load under varying live-temp counts so
    //    the output and live temps exercise multiple allocatable
    //    registers.
    for n_live in 0..=6usize {
        let tb = h.compile(|c, io| {
            c.gen_insn_start(0xa500);
            let mut live = Vec::with_capacity(n_live);
            for i in 0..n_live {
                let t = c.new_temp(Type::I64);
                let k = c.new_const(Type::I64, (i as u64 + 1) * 0x101);
                c.gen_add(Type::I64, t, io.at(W::I64, 1), k);
                live.push(t);
            }
            let val = c.new_temp(Type::I32);
            c.gen_qemu_ld(
                Type::I32,
                val,
                io.at(W::I64, 0),
                MemOp::sb().bits() as u32,
            );
            emit_out(c, io, W::I32, 0, val);
            if let Some(&first) = live.first() {
                let mut acc = first;
                for &t in &live[1..] {
                    let next = c.new_temp(Type::I64);
                    c.gen_add(Type::I64, next, acc, t);
                    acc = next;
                }
                emit_out(c, io, W::I64, 1, acc);
            }
            c.gen_exit_tb(0);
        });
        h.clear_tlb();
        h.map_mmio_page(SOFTMMU_MMIO_GVA);
        h.reset_counters();
        h.env.mmio_read_val = 0x0081;
        h.env.slots[0] = SOFTMMU_MMIO_GVA + 0x30;
        h.env.slots[1] = sentinel;
        let code = h.exec_at(tb);
        let got = if code == 0 {
            Ok(vec![h.env.slots[OUT]])
        } else {
            Err(format!("exit {code:#x}"))
        };
        rep.check(
            || format!("mmio qemu_ld sb I32 n_live={n_live}"),
            got,
            &[0xffff_ff81],
            W::I32.mask(),
        );
        if n_live > 0 {
            let want_sum = (0..n_live).fold(0u64, |acc, i| {
                acc.wrapping_add(sentinel.wrapping_add((i as u64 + 1) * 0x101))
            });
            assert_eq!(h.env.slots[OUT + 1], want_sum);
        }
    }

    rep.finish("softmmu_slow_path");
}

#[test]
fn conformance_softmmu_fault_exit() {
    let mut h = MmuHarness::new(true);
    let pc1 = 0x8000_0000_1000u64;
    // Full 64-bit PC (non-zero high 32 bits) to check both InsnStart halves.
    let pc2 = 0xffff_8000_1234_5678u64;
    let pc3 = 0xffff_8000_1234_567cu64;
    let fault_addr = 0xdead_0000u64;

    // Faulting QemuLd across widths and signedness.
    for &(name, memop, w) in &[
        ("ub", MemOp::ub(), W::I64),
        ("sb", MemOp::sb(), W::I32),
        ("sw", MemOp::sw(), W::I64),
        ("sl", MemOp::sl(), W::I64),
        ("uq", MemOp::uq(), W::I64),
    ] {
        let tb = h.compile(|c, io| {
            let pre = c.new_const(Type::I64, 0x1111_2222);
            let post_a = c.new_const(Type::I64, 0xbad0_0000);
            let post_b = c.new_const(Type::I64, 0xdead_beef);
            let val = c.new_temp(w.ty());

            c.gen_insn_start(pc1);
            emit_out(c, io, W::I64, 0, pre);

            c.gen_insn_start(pc2);
            c.gen_qemu_ld(w.ty(), val, io.at(W::I64, 0), memop.bits() as u32);

            // Must NOT execute once the helper sets fault_cause != 0.
            c.gen_insn_start(pc3);
            emit_out(c, io, W::I64, 0, post_a);
            emit_out(c, io, W::I64, 1, post_b);
            emit_out(c, io, w, 2, val);
            c.gen_exit_tb(0x77);
        });

        h.clear_tlb();
        h.reset_counters();
        h.env.inject_fault = 5;
        h.env.slots[0] = fault_addr;
        let exit = h.exec_at(tb);
        assert_eq!(
            exit, TB_EXIT_NOCHAIN as usize,
            "faulting qemu_ld {name} {w:?} must exit with TB_EXIT_NOCHAIN"
        );
        assert_eq!(h.env.load_calls, 1);
        assert_eq!(h.env.fault_cause, 5);
        assert_eq!(h.env.fault_pc, pc2);
        assert_eq!(h.env.slots[OUT], 0x1111_2222);
        assert_eq!(h.env.slots[OUT + 1], 0);
        assert_eq!(h.env.slots[OUT + 2], 0);
    }

    // Faulting QemuSt across widths.
    for &(name, memop, w) in &[
        ("st8", MemOp::ub(), W::I32),
        ("st16", MemOp::uw(), W::I64),
        ("st32", MemOp::ul(), W::I32),
        ("st64", MemOp::uq(), W::I64),
    ] {
        let tb = h.compile(|c, io| {
            let pre = c.new_const(Type::I64, 0x3333_4444);
            let post_a = c.new_const(Type::I64, 0xbad0_0000);
            let post_b = c.new_const(Type::I64, 0xdead_beef);

            c.gen_insn_start(pc1);
            emit_out(c, io, W::I64, 0, pre);

            c.gen_insn_start(pc2);
            c.gen_qemu_st(
                w.ty(),
                io.at(w, 1),
                io.at(W::I64, 0),
                memop.bits() as u32,
            );

            // Must NOT execute once the helper sets fault_cause != 0.
            c.gen_insn_start(pc3);
            emit_out(c, io, W::I64, 0, post_a);
            emit_out(c, io, W::I64, 1, post_b);
            c.gen_exit_tb(0x78);
        });

        h.clear_tlb();
        h.reset_counters();
        h.env.inject_fault = 7;
        h.env.slots[0] = fault_addr;
        h.env.slots[1] = 0x5566_7788_99aa_bbcc & w.mask();
        let exit = h.exec_at(tb);
        assert_eq!(
            exit, TB_EXIT_NOCHAIN as usize,
            "faulting qemu_st {name} {w:?} must exit with TB_EXIT_NOCHAIN"
        );
        assert_eq!(h.env.store_calls, 1);
        assert_eq!(h.env.fault_cause, 7);
        assert_eq!(h.env.fault_pc, pc2);
        assert_eq!(h.env.slots[OUT], 0x3333_4444);
        assert_eq!(h.env.slots[OUT + 1], 0);
    }
}
