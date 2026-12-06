//! Tests for the AArch64 `HostCodeGen` skeleton: register sets,
//! `init_context`, and the branch/mov primitives that already
//! have a concrete implementation. See `.plan/PLAN.md` for the
//! register table these mirror.

use machina_accel::aarch64::emitter;
use machina_accel::aarch64::regs;
use machina_accel::aarch64::Aarch64CodeGen;
use machina_accel::code_buffer::CodeBuffer;
use machina_accel::ir::{Context, Type};
use machina_accel::HostCodeGen;

// -- Register set tests --

#[test]
fn allocatable_regs_excludes_every_plan_reserved_reg() {
    let gen = Aarch64CodeGen::new();
    let allocatable = gen.allocatable_regs();

    for &reserved in &[
        regs::TMP0,
        regs::TMP1,
        regs::X18,
        regs::ENV,
        regs::GUEST_BASE,
        regs::FP,
        regs::LR,
        regs::SP,
    ] {
        assert!(
            !allocatable.contains(reserved),
            "reg {reserved} must not be allocatable"
        );
    }
}

#[test]
fn allocatable_regs_contains_exactly_the_plan_set() {
    let gen = Aarch64CodeGen::new();
    let allocatable = gen.allocatable_regs();

    // Plan: allocatable = X0-X15, X20-X27.
    let expected: Vec<u8> = (regs::X0..=regs::X15)
        .chain(regs::X20..=regs::X27)
        .collect();
    assert_eq!(allocatable.count() as usize, expected.len());
    for reg in expected {
        assert!(allocatable.contains(reg), "missing allocatable reg {reg}");
    }
}

#[test]
fn caller_saved_regs_matches_plan() {
    let gen = Aarch64CodeGen::new();
    assert_eq!(
        gen.caller_saved_regs(),
        &[
            regs::X0,
            regs::X1,
            regs::X2,
            regs::X3,
            regs::X4,
            regs::X5,
            regs::X6,
            regs::X7,
            regs::X8,
            regs::X9,
            regs::X10,
            regs::X11,
            regs::X12,
            regs::X13,
            regs::X14,
            regs::X15,
        ]
    );
}

#[test]
fn call_arg_regs_matches_plan() {
    let gen = Aarch64CodeGen::new();
    assert_eq!(
        gen.call_arg_regs(),
        &[
            regs::X0,
            regs::X1,
            regs::X2,
            regs::X3,
            regs::X4,
            regs::X5,
            regs::X6,
            regs::X7,
        ]
    );
}

// -- init_context tests --

#[test]
fn init_context_sets_env_reg_to_x19() {
    let gen = Aarch64CodeGen::new();
    let mut ctx = Context::new();
    gen.init_context(&mut ctx);
    assert_eq!(ctx.env_reg(), regs::X19);
}

#[test]
fn init_context_reserves_the_plan_registers_and_sets_a_frame() {
    let gen = Aarch64CodeGen::new();
    let mut ctx = Context::new();
    gen.init_context(&mut ctx);

    assert!(ctx.reserved_regs.contains(regs::SP));
    assert!(ctx.reserved_regs.contains(regs::ENV));
    assert!(ctx.reserved_regs.contains(regs::GUEST_BASE));
    assert!(!ctx.reserved_regs.contains(regs::X20));
    assert!(ctx.frame_reg.is_some());
}

// -- Branch tests --

#[test]
fn emit_br_matches_the_clang_verified_branch_encoding() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    for _ in 0..4 {
        emitter::nop(&mut buf);
    }
    let at = buf.offset();
    gen.emit_br(&mut buf, 0);
    let got = buf.read_u32(at);

    // `emitter::b` is itself validated against clang
    // (`tests/src/backend/aarch64.rs::test_b`); here we check
    // that `emit_br` computes the same instruction-offset
    // displacement it would.
    let mut expect = CodeBuffer::new(4096).unwrap();
    emitter::b(&mut expect, -4);
    assert_eq!(got, expect.read_u32(0));
}

#[test]
fn emit_br_fwd_then_patch_matches_the_clang_verified_branch_encoding() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    for _ in 0..4 {
        emitter::nop(&mut buf);
    }
    let label = gen.emit_br_fwd(&mut buf);
    for _ in 0..8 {
        emitter::nop(&mut buf);
    }
    let target = buf.offset();
    gen.patch_label_use(&mut buf, label, target);
    let got = buf.read_u32(label.offset);

    let mut expect = CodeBuffer::new(4096).unwrap();
    emitter::b(&mut expect, 9);
    assert_eq!(got, expect.read_u32(0));
}

// -- Mov tests --

#[test]
fn tcg_out_mov_64bit_matches_clang_orr_x0_xzr_x1() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.tcg_out_mov(&mut buf, Type::I64, regs::X0, regs::X1);
    // clang: `mov x0, x1` assembles to `orr x0, xzr, x1`.
    assert_eq!(buf.read_u32(0), 0xaa01_03e0);
}

#[test]
fn tcg_out_mov_32bit_matches_clang_orr_w0_wzr_w1() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.tcg_out_mov(&mut buf, Type::I32, regs::X0, regs::X1);
    // clang: `mov w0, w1` assembles to `orr w0, wzr, w1`.
    assert_eq!(buf.read_u32(0), 0x2a01_03e0);
}

#[test]
fn tcg_out_mov_same_reg_emits_nothing() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.tcg_out_mov(&mut buf, Type::I64, regs::X0, regs::X0);
    assert_eq!(buf.offset(), 0);
}
