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

use std::panic::{catch_unwind, AssertUnwindSafe};

use machina_accel::code_buffer::CodeBuffer;
use machina_accel::ir::{Cond, Context, TempIdx, Type};
use machina_accel::translate::translate_and_execute;
use machina_accel::{new_host_backend, HostCodeGen};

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
