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

// -- Frame tests --
//
// Expected words come from clang (`clang --target=aarch64-linux-gnu
// -c .wp-logs/t3b2.s`); see that file for the assembly.

#[test]
fn emit_prologue_matches_the_clang_verified_sequence() {
    let mut gen = Aarch64CodeGen::new();
    gen.guest_base_offset = 8;
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.emit_prologue(&mut buf);

    // stp x29,x30,[sp,#-16]! / stp x19,x20 .. x27,x28, each
    // [sp,#-16]! / sub sp,sp,#1,lsl #12 / sub sp,sp,#0x80 /
    // mov x19,x0 / ldr x28,[x19,#8] / br x1.
    let expect: [u32; 11] = [
        0xa9bf_7bfd,
        0xa9bf_53f3,
        0xa9bf_5bf5,
        0xa9bf_63f7,
        0xa9bf_6bf9,
        0xa9bf_73fb,
        0xd140_07ff,
        0xd102_03ff,
        0xaa00_03f3,
        0xf940_067c,
        0xd61f_0020,
    ];
    let n = buf.offset() / 4;
    let got: Vec<u32> = (0..n).map(|i| buf.read_u32(i * 4)).collect();
    assert_eq!(got, expect);
    assert_eq!(gen.prologue_offset, 0);
    assert_eq!(gen.code_gen_start, buf.offset());
}

#[test]
fn emit_epilogue_matches_the_clang_verified_sequence() {
    let mut gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.emit_epilogue(&mut buf);

    // mov x0,#0 / add sp,sp,#1,lsl #12 / add sp,sp,#0x80 /
    // ldp x27,x28 .. x19,x20, each [sp],#16 / ldp x29,x30,[sp],#16
    // / ret.
    let expect: [u32; 10] = [
        0xd280_0000,
        0x9140_07ff,
        0x9102_03ff,
        0xa8c1_73fb,
        0xa8c1_6bf9,
        0xa8c1_63f7,
        0xa8c1_5bf5,
        0xa8c1_53f3,
        0xa8c1_7bfd,
        0xd65f_03c0,
    ];
    let n = buf.offset() / 4;
    let got: Vec<u32> = (0..n).map(|i| buf.read_u32(i * 4)).collect();
    assert_eq!(got, expect);
}

#[test]
fn epilogue_entry_offsets_land_on_their_claimed_instruction() {
    let mut gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.emit_epilogue(&mut buf);

    assert_eq!(gen.epilogue_return_zero_offset, 0);
    assert_eq!(buf.read_u32(gen.epilogue_return_zero_offset), 0xd280_0000);
    assert_eq!(gen.tb_ret_offset, 4);
    assert_eq!(buf.read_u32(gen.tb_ret_offset), 0x9140_07ff);
    assert_eq!(gen.epilogue_offset(), gen.tb_ret_offset);
}

// -- tcg_out_movi tests --

#[test]
fn tcg_out_movi_zero_emits_a_single_movz() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.tcg_out_movi(&mut buf, Type::I64, regs::X0, 0);
    assert_eq!(buf.offset(), 4);
    assert_eq!(buf.read_u32(0), 0xd280_0000);
}

#[test]
fn tcg_out_movi_16bit_value_emits_a_single_movz() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.tcg_out_movi(&mut buf, Type::I64, regs::X0, 0x1234);
    assert_eq!(buf.offset(), 4);
    // clang: `mov x0, #0x1234`.
    assert_eq!(buf.read_u32(0), 0xd282_4680);
}

#[test]
fn tcg_out_movi_needing_movz_and_movk() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.tcg_out_movi(&mut buf, Type::I64, regs::X0, 0x5678_1234);
    assert_eq!(buf.offset(), 8);
    // clang: `movz x0, #0x1234` / `movk x0, #0x5678, lsl #16`.
    assert_eq!(buf.read_u32(0), 0xd282_4680);
    assert_eq!(buf.read_u32(4), 0xf2aa_cf00);
}

#[test]
fn tcg_out_movi_logical_immediate() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.tcg_out_movi(&mut buf, Type::I64, regs::X0, 0xff00_ff00_ff00_ff00);
    assert_eq!(buf.offset(), 4);
    // clang: `orr x0, xzr, #0xff00ff00ff00ff00`.
    assert_eq!(buf.read_u32(0), 0xb208_9fe0);
}

// -- tcg_out_ld/tcg_out_st spill tests --

#[test]
fn tcg_out_st_ld_scaled_offset_uses_the_immediate_form() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    gen.tcg_out_st(&mut buf, Type::I64, regs::X2, regs::ENV, 4088);
    gen.tcg_out_ld(&mut buf, Type::I64, regs::X2, regs::ENV, 4088);
    assert_eq!(buf.offset(), 8);
    // clang: `str x2, [x19, #4088]` / `ldr x2, [x19, #4088]`.
    assert_eq!(buf.read_u32(0), 0xf907_fe62);
    assert_eq!(buf.read_u32(4), 0xf947_fe62);
}

#[test]
fn tcg_out_st_ld_unencodable_offset_materialises_it_in_tmp0() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    // 4089 is not a multiple of 8, so it does not fit the scaled
    // imm12 field and must fall back to TMP0 + register-offset
    // addressing, carrying the offset whole rather than truncating
    // it into an unscaled or 12-bit immediate field.
    gen.tcg_out_st(&mut buf, Type::I64, regs::X2, regs::ENV, 4089);
    gen.tcg_out_ld(&mut buf, Type::I64, regs::X2, regs::ENV, 4089);
    assert_eq!(buf.offset(), 16);
    // clang: `mov x16, #4089` / `str x2, [x19, x16]`, then the
    // same pair for the load.
    assert_eq!(buf.read_u32(0), 0xd281_ff30);
    assert_eq!(buf.read_u32(4), 0xf830_6a62);
    assert_eq!(buf.read_u32(8), 0xd281_ff30);
    assert_eq!(buf.read_u32(12), 0xf870_6a62);
}
