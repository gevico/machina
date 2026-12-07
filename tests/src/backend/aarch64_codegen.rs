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
    let at = buf.write_scope(|buf| {
        for _ in 0..4 {
            emitter::nop(buf);
        }
        let at = buf.offset();
        gen.emit_br(buf, 0);
        at
    });
    let got = buf.read_u32(at);

    // `emitter::b` is itself validated against clang
    // (`tests/src/backend/aarch64.rs::test_b`); here we check
    // that `emit_br` computes the same instruction-offset
    // displacement it would.
    let mut expect = CodeBuffer::new(4096).unwrap();
    expect.write_scope(|expect| emitter::b(expect, -4));
    assert_eq!(got, expect.read_u32(0));
}

#[test]
fn emit_br_fwd_then_patch_matches_the_clang_verified_branch_encoding() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    let (label, target) = buf.write_scope(|buf| {
        for _ in 0..4 {
            emitter::nop(buf);
        }
        let label = gen.emit_br_fwd(buf);
        for _ in 0..8 {
            emitter::nop(buf);
        }
        let target = buf.offset();
        (label, target)
    });
    gen.patch_label_use(&mut buf, label, target);
    let got = buf.read_u32(label.offset);

    let mut expect = CodeBuffer::new(4096).unwrap();
    expect.write_scope(|expect| emitter::b(expect, 9));
    assert_eq!(got, expect.read_u32(0));
}

// -- Mov tests --

#[test]
fn tcg_out_mov_64bit_matches_clang_orr_x0_xzr_x1() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_mov(buf, Type::I64, regs::X0, regs::X1);
    });
    // clang: `mov x0, x1` assembles to `orr x0, xzr, x1`.
    assert_eq!(buf.read_u32(0), 0xaa01_03e0);
}

#[test]
fn tcg_out_mov_32bit_matches_clang_orr_w0_wzr_w1() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_mov(buf, Type::I32, regs::X0, regs::X1);
    });
    // clang: `mov w0, w1` assembles to `orr w0, wzr, w1`.
    assert_eq!(buf.read_u32(0), 0x2a01_03e0);
}

#[test]
fn tcg_out_mov_same_reg_emits_nothing() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_mov(buf, Type::I64, regs::X0, regs::X0);
    });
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
    buf.write_scope(|buf| {
        gen.tcg_out_movi(buf, Type::I64, regs::X0, 0);
    });
    assert_eq!(buf.offset(), 4);
    assert_eq!(buf.read_u32(0), 0xd280_0000);
}

#[test]
fn tcg_out_movi_16bit_value_emits_a_single_movz() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_movi(buf, Type::I64, regs::X0, 0x1234);
    });
    assert_eq!(buf.offset(), 4);
    // clang: `mov x0, #0x1234`.
    assert_eq!(buf.read_u32(0), 0xd282_4680);
}

#[test]
fn tcg_out_movi_needing_movz_and_movk() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_movi(buf, Type::I64, regs::X0, 0x5678_1234);
    });
    assert_eq!(buf.offset(), 8);
    // clang: `movz x0, #0x1234` / `movk x0, #0x5678, lsl #16`.
    assert_eq!(buf.read_u32(0), 0xd282_4680);
    assert_eq!(buf.read_u32(4), 0xf2aa_cf00);
}

#[test]
fn tcg_out_movi_logical_immediate() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_movi(buf, Type::I64, regs::X0, 0xff00_ff00_ff00_ff00);
    });
    assert_eq!(buf.offset(), 4);
    // clang: `orr x0, xzr, #0xff00ff00ff00ff00`.
    assert_eq!(buf.read_u32(0), 0xb208_9fe0);
}

// -- tcg_out_ld/tcg_out_st spill tests --

#[test]
fn tcg_out_st_ld_scaled_offset_uses_the_immediate_form() {
    let gen = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_st(buf, Type::I64, regs::X2, regs::ENV, 4088);
        gen.tcg_out_ld(buf, Type::I64, regs::X2, regs::ENV, 4088);
    });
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
    buf.write_scope(|buf| {
        gen.tcg_out_st(buf, Type::I64, regs::X2, regs::ENV, 4089);
        gen.tcg_out_ld(buf, Type::I64, regs::X2, regs::ENV, 4089);
    });
    assert_eq!(buf.offset(), 16);
    // clang: `mov x16, #4089` / `str x2, [x19, x16]`, then the
    // same pair for the load.
    assert_eq!(buf.read_u32(0), 0xd281_ff30);
    assert_eq!(buf.read_u32(4), 0xf830_6a62);
    assert_eq!(buf.read_u32(8), 0xd281_ff30);
    assert_eq!(buf.read_u32(12), 0xf870_6a62);
}

// -- Native execution tests for integer ops --

#[cfg(target_arch = "aarch64")]
#[test]
fn exec_neg_and_not_i32_and_i64() {
    use machina_accel::translate::translate_and_execute;

    let cases: &[u64] = &[
        0,
        1,
        2,
        0x7fff_ffff,
        0x8000_0000,
        0xffff_ffff,
        0x7fff_ffff_ffff_ffff,
        0x8000_0000_0000_0000,
        u64::MAX,
        0x1234_5678_9abc_def0,
    ];
    for &a in cases {
        let mut slots = [0u64; 16];
        slots[0] = a;
        let mut backend = Aarch64CodeGen::new();
        let mut buf = CodeBuffer::new(1 << 16).unwrap();
        backend.emit_prologue(&mut buf);
        backend.emit_epilogue(&mut buf);

        let mut ctx = Context::new();
        backend.init_context(&mut ctx);
        let env = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
        let in64 = ctx.new_global(Type::I64, env, 0, "in64");
        let in32 = ctx.new_global(Type::I32, env, 0, "in32");
        let out_neg64 = ctx.new_global(Type::I64, env, 8, "out_neg64");
        let out_not64 = ctx.new_global(Type::I64, env, 16, "out_not64");
        let out_neg32 = ctx.new_global(Type::I32, env, 24, "out_neg32");
        let out_not32 = ctx.new_global(Type::I32, env, 32, "out_not32");

        let t1 = ctx.new_temp(Type::I64);
        let t2 = ctx.new_temp(Type::I64);
        let t3 = ctx.new_temp(Type::I32);
        let t4 = ctx.new_temp(Type::I32);
        ctx.gen_insn_start(0x1000);
        ctx.gen_neg(Type::I64, t1, in64);
        ctx.gen_not(Type::I64, t2, in64);
        ctx.gen_neg(Type::I32, t3, in32);
        ctx.gen_not(Type::I32, t4, in32);
        ctx.gen_mov(Type::I64, out_neg64, t1);
        ctx.gen_mov(Type::I64, out_not64, t2);
        ctx.gen_mov(Type::I32, out_neg32, t3);
        ctx.gen_mov(Type::I32, out_not32, t4);
        ctx.gen_exit_tb(0);

        // SAFETY: `slots` matches the globals registered above.
        let rc = unsafe {
            translate_and_execute(
                &mut ctx,
                &backend,
                &mut buf,
                slots.as_mut_ptr() as *mut u8,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(slots[1], a.wrapping_neg());
        assert_eq!(slots[2], !a);
        assert_eq!(slots[3] as u32, (a as u32).wrapping_neg());
        assert_eq!(slots[4] as u32, !(a as u32));
    }
}

#[cfg(target_arch = "aarch64")]
#[test]
fn exec_div2_i64_slow_path_preserves_live_caller_saved_temps() {
    use machina_accel::translate::translate_and_execute;

    // Keep many live temps across a 128-bit DivU2/DivS2 slow-path
    // helper call so they occupy caller-saved registers X0-X15
    // and verify every one survives intact.
    let mut slots = [0u64; 32];
    slots[0] = 0; // lo
    slots[1] = 1; // hi -> (1:0) / 3 triggers slow path
    slots[2] = 3; // divisor
    for i in 0..12 {
        slots[3 + i] = 0x1111_0000_0000_0001u64.wrapping_mul((i + 1) as u64);
    }

    let mut backend = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(1 << 16).unwrap();
    backend.emit_prologue(&mut buf);
    backend.emit_epilogue(&mut buf);

    let mut ctx = Context::new();
    backend.init_context(&mut ctx);
    let env = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
    let g_lo = ctx.new_global(Type::I64, env, 0, "lo");
    let g_hi = ctx.new_global(Type::I64, env, 8, "hi");
    let g_d = ctx.new_global(Type::I64, env, 16, "d");
    let live_in: Vec<_> = (0..12)
        .map(|i| ctx.new_global(Type::I64, env, ((3 + i) * 8) as i64, "lin"))
        .collect();
    let g_q = ctx.new_global(Type::I64, env, 16 * 8, "q");
    let g_r = ctx.new_global(Type::I64, env, 17 * 8, "r");
    let g_sum = ctx.new_global(Type::I64, env, 18 * 8, "sum");

    ctx.gen_insn_start(0x2000);
    let temps: Vec<_> = live_in
        .iter()
        .map(|&g| {
            let t = ctx.new_temp(Type::I64);
            ctx.gen_mov(Type::I64, t, g);
            t
        })
        .collect();
    let q = ctx.new_temp(Type::I64);
    let r = ctx.new_temp(Type::I64);
    ctx.gen_divu2(Type::I64, q, r, g_lo, g_hi, g_d);
    ctx.gen_mov(Type::I64, g_q, q);
    ctx.gen_mov(Type::I64, g_r, r);

    let mut acc = temps[0];
    for &t in &temps[1..] {
        let next = ctx.new_temp(Type::I64);
        ctx.gen_add(Type::I64, next, acc, t);
        acc = next;
    }
    ctx.gen_mov(Type::I64, g_sum, acc);
    ctx.gen_exit_tb(0);

    // SAFETY: `slots` matches the globals registered above.
    let rc = unsafe {
        translate_and_execute(
            &mut ctx,
            &backend,
            &mut buf,
            slots.as_mut_ptr() as *mut u8,
        )
    };
    assert_eq!(rc, 0);
    let n = 1u128 << 64;
    assert_eq!(slots[16], (n / 3) as u64);
    assert_eq!(slots[17], (n % 3) as u64);
    let want_sum: u64 = slots[3..15]
        .iter()
        .fold(0u64, |acc, &x| acc.wrapping_add(x));
    assert_eq!(slots[18], want_sum);
}

// -- T3b.4 edge-case tests --

#[test]
fn tcg_out_deposit_handles_dst_equals_val_via_tmp0() {
    use machina_accel::ir::{Op, OpIdx, Opcode};

    let gen = Aarch64CodeGen::new();
    let ctx = Context::new();
    let op = Op::new(OpIdx(0), Opcode::Deposit, Type::I64);
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        // dst == val (X1), base == X0, ofs=8, len=16.
        gen.tcg_out_op(
            buf,
            &ctx,
            &op,
            &[regs::X1],
            &[regs::X0, regs::X1],
            &[8, 16],
        );
    });

    let mut expect = CodeBuffer::new(4096).unwrap();
    expect.write_scope(|b| {
        emitter::mov_reg(b, true, regs::TMP0, regs::X0);
        emitter::bfi(b, true, regs::TMP0, regs::X1, 8, 16);
        emitter::mov_reg(b, true, regs::X1, regs::TMP0);
    });
    assert_eq!(buf.offset(), expect.offset());
    for off in (0..buf.offset()).step_by(4) {
        assert_eq!(buf.read_u32(off), expect.read_u32(off));
    }
}

#[test]
fn tcg_out_clz_ctz_preserve_aliased_dst_src_and_fallback() {
    use machina_accel::ir::{Op, OpIdx, Opcode};

    let gen = Aarch64CodeGen::new();
    let ctx = Context::new();
    let clz_op = Op::new(OpIdx(0), Opcode::Clz, Type::I64);
    let ctz_op = Op::new(OpIdx(1), Opcode::Ctz, Type::I32);

    // dst == src == X2, fallback == X3.
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_op(
            buf,
            &ctx,
            &clz_op,
            &[regs::X2],
            &[regs::X2, regs::X3],
            &[],
        );
    });
    let mut expect = CodeBuffer::new(4096).unwrap();
    expect.write_scope(|b| {
        emitter::clz(b, true, regs::TMP0, regs::X2);
        emitter::cmp_imm(b, true, regs::X2, 0, false);
        emitter::csel(
            b,
            true,
            regs::X2,
            regs::X3,
            regs::TMP0,
            emitter::Cond::Eq,
        );
    });
    assert_eq!(buf.offset(), expect.offset());
    for off in (0..buf.offset()).step_by(4) {
        assert_eq!(buf.read_u32(off), expect.read_u32(off));
    }

    // dst == fallback == X4, src == X5.
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_op(
            buf,
            &ctx,
            &ctz_op,
            &[regs::X4],
            &[regs::X5, regs::X4],
            &[],
        );
    });
    let mut expect = CodeBuffer::new(4096).unwrap();
    expect.write_scope(|b| {
        emitter::rbit(b, false, regs::TMP0, regs::X5);
        emitter::clz(b, false, regs::TMP0, regs::TMP0);
        emitter::cmp_imm(b, false, regs::X5, 0, false);
        emitter::csel(
            b,
            false,
            regs::X4,
            regs::X4,
            regs::TMP0,
            emitter::Cond::Eq,
        );
    });
    assert_eq!(buf.offset(), expect.offset());
    for off in (0..buf.offset()).step_by(4) {
        assert_eq!(buf.read_u32(off), expect.read_u32(off));
    }
}

#[cfg(target_arch = "aarch64")]
#[test]
fn exec_brcond_backward_loop() {
    use machina_accel::ir::Cond;
    use machina_accel::translate::translate_and_execute;

    let mut slots = [0u64; 16];
    slots[0] = 10; // counter
    slots[1] = 0; // accumulator

    let mut backend = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(1 << 16).unwrap();
    backend.emit_prologue(&mut buf);
    backend.emit_epilogue(&mut buf);

    let mut ctx = Context::new();
    backend.init_context(&mut ctx);
    let env = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
    let g_cnt = ctx.new_global(Type::I64, env, 0, "cnt");
    let g_acc = ctx.new_global(Type::I64, env, 8, "acc");

    let loop_lbl = ctx.new_label();
    let c_zero = ctx.new_const(Type::I64, 0);
    let c_one = ctx.new_const(Type::I64, 1);

    ctx.gen_insn_start(0x3000);
    ctx.gen_set_label(loop_lbl);
    let sum = ctx.new_temp(Type::I64);
    ctx.gen_add(Type::I64, sum, g_acc, g_cnt);
    ctx.gen_mov(Type::I64, g_acc, sum);
    let next = ctx.new_temp(Type::I64);
    ctx.gen_sub(Type::I64, next, g_cnt, c_one);
    ctx.gen_mov(Type::I64, g_cnt, next);
    ctx.gen_brcond(Type::I64, g_cnt, c_zero, Cond::Gt, loop_lbl);
    ctx.gen_exit_tb(0);

    // SAFETY: `slots` matches the globals registered above.
    let rc = unsafe {
        translate_and_execute(
            &mut ctx,
            &backend,
            &mut buf,
            slots.as_mut_ptr() as *mut u8,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(slots[0], 0);
    assert_eq!(slots[1], 55);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn exec_cond_never_and_always_runtime_operands() {
    use machina_accel::ir::Cond;
    use machina_accel::translate::translate_and_execute;

    let mut slots = [0u64; 16];
    slots[0] = 0x1234;
    slots[1] = 0x5678;
    slots[2] = 0xaaaa_bbbb_cccc_dddd;
    slots[3] = 0x1111_2222_3333_4444;

    let mut backend = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(1 << 16).unwrap();
    backend.emit_prologue(&mut buf);
    backend.emit_epilogue(&mut buf);

    let mut ctx = Context::new();
    backend.init_context(&mut ctx);
    let env = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
    let a = ctx.new_global(Type::I64, env, 0, "a");
    let b = ctx.new_global(Type::I64, env, 8, "b");
    let v1 = ctx.new_global(Type::I64, env, 16, "v1");
    let v2 = ctx.new_global(Type::I64, env, 24, "v2");
    let out: Vec<_> = (0..7)
        .map(|i| ctx.new_global(Type::I64, env, ((4 + i) * 8) as i64, "out"))
        .collect();

    ctx.gen_insn_start(0x3100);
    let t0 = ctx.new_temp(Type::I64);
    let t1 = ctx.new_temp(Type::I64);
    let t2 = ctx.new_temp(Type::I64);
    let t3 = ctx.new_temp(Type::I64);
    let t4 = ctx.new_temp(Type::I64);
    let t5 = ctx.new_temp(Type::I64);
    ctx.gen_setcond(Type::I64, t0, a, b, Cond::Never);
    ctx.gen_setcond(Type::I64, t1, a, b, Cond::Always);
    ctx.gen_negsetcond(Type::I64, t2, a, b, Cond::Never);
    ctx.gen_negsetcond(Type::I64, t3, a, b, Cond::Always);
    ctx.gen_movcond(Type::I64, t4, a, b, v1, v2, Cond::Never);
    ctx.gen_movcond(Type::I64, t5, a, b, v1, v2, Cond::Always);
    ctx.gen_mov(Type::I64, out[0], t0);
    ctx.gen_mov(Type::I64, out[1], t1);
    ctx.gen_mov(Type::I64, out[2], t2);
    ctx.gen_mov(Type::I64, out[3], t3);
    ctx.gen_mov(Type::I64, out[4], t4);
    ctx.gen_mov(Type::I64, out[5], t5);

    let l_skip = ctx.new_label();
    let l_done = ctx.new_label();
    let c10 = ctx.new_const(Type::I64, 10);
    let c20 = ctx.new_const(Type::I64, 20);
    ctx.gen_brcond(Type::I64, a, b, Cond::Never, l_skip);
    ctx.gen_mov(Type::I64, out[6], c10);
    ctx.gen_brcond(Type::I64, a, b, Cond::Always, l_done);
    ctx.gen_set_label(l_skip);
    ctx.gen_mov(Type::I64, out[6], c20);
    ctx.gen_set_label(l_done);
    // Ensure a trailing Never branch after Always does not clobber.
    ctx.gen_brcond(Type::I64, a, b, Cond::Never, l_skip);
    ctx.gen_exit_tb(0);

    // SAFETY: `slots` matches the globals registered above.
    let rc = unsafe {
        translate_and_execute(
            &mut ctx,
            &backend,
            &mut buf,
            slots.as_mut_ptr() as *mut u8,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(slots[4], 0);
    assert_eq!(slots[5], 1);
    assert_eq!(slots[6], 0);
    assert_eq!(slots[7], u64::MAX);
    assert_eq!(slots[8], slots[3]);
    assert_eq!(slots[9], slots[2]);
    assert_eq!(slots[10], 10);
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "carry-chain invariant violated")]
fn carry_chain_rejects_mixing_addc_and_subb() {
    use machina_accel::translate::translate;

    let backend = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    let mut ctx = Context::new();
    backend.init_context(&mut ctx);
    let env = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
    let a = ctx.new_global(Type::I64, env, 0, "a");
    let b = ctx.new_global(Type::I64, env, 8, "b");
    let t0 = ctx.new_temp(Type::I64);
    let t1 = ctx.new_temp(Type::I64);
    ctx.gen_addco(Type::I64, t0, a, b);
    ctx.gen_subbi(Type::I64, t1, a, b);
    ctx.gen_exit_tb(0);

    let _ = translate(&mut ctx, &backend, &mut buf);
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "carry-chain invariant violated")]
fn carry_chain_rejects_flag_clobber_between_producer_and_consumer() {
    use machina_accel::translate::translate;

    let backend = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(4096).unwrap();
    let mut ctx = Context::new();
    backend.init_context(&mut ctx);
    let env = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
    let a = ctx.new_global(Type::I64, env, 0, "a");
    let b = ctx.new_global(Type::I64, env, 8, "b");
    let t0 = ctx.new_temp(Type::I64);
    let t1 = ctx.new_temp(Type::I64);
    let t2 = ctx.new_temp(Type::I64);
    ctx.gen_addco(Type::I64, t0, a, b);
    ctx.gen_add(Type::I64, t1, a, b);
    ctx.gen_addci(Type::I64, t2, t0, t1);
    ctx.gen_exit_tb(0);

    let _ = translate(&mut ctx, &backend, &mut buf);
}
