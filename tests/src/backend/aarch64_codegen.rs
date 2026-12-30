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
        backend.set_guest_base_offset(0);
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
    backend.set_guest_base_offset(0);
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
    backend.set_guest_base_offset(0);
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
    backend.set_guest_base_offset(0);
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

// -- T3b.5 host Ld*/St* and guest QemuLd/QemuSt tests --

#[test]
fn default_guest_base_offset_matches_x86_64() {
    let gen = Aarch64CodeGen::new();
    assert_eq!(
        gen.guest_base_offset,
        machina_accel::x86_64::emitter::DEFAULT_GUEST_BASE_OFFSET
    );
    assert_eq!(gen.guest_base_offset, 520);
}

#[test]
fn host_ld_st_uses_ldur_stur_for_unscaled_simm9_offsets() {
    use machina_accel::ir::{Op, OpIdx, Opcode};

    let gen = Aarch64CodeGen::new();
    let ctx = Context::new();
    let ld_op = Op::new(OpIdx(0), Opcode::Ld, Type::I64);
    let lds_op = Op::new(OpIdx(1), Opcode::Ld8S, Type::I64);
    let st_op = Op::new(OpIdx(2), Opcode::St, Type::I64);

    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|buf| {
        gen.tcg_out_op(
            buf,
            &ctx,
            &ld_op,
            &[regs::X0],
            &[regs::X1],
            &[(-8i32) as u32],
        );
        gen.tcg_out_op(
            buf,
            &ctx,
            &lds_op,
            &[regs::X2],
            &[regs::X1],
            &[(-256i32) as u32],
        );
        gen.tcg_out_op(
            buf,
            &ctx,
            &st_op,
            &[],
            &[regs::X3, regs::X1],
            &[255u32],
        );
    });

    let mut expect = CodeBuffer::new(4096).unwrap();
    expect.write_scope(|b| {
        assert!(emitter::ldur(
            b,
            emitter::MemSize::X,
            regs::X0,
            regs::X1,
            -8
        ));
        assert!(emitter::ldurs(
            b,
            emitter::MemSize::B,
            true,
            regs::X2,
            regs::X1,
            -256
        ));
        assert!(emitter::stur(
            b,
            emitter::MemSize::X,
            regs::X3,
            regs::X1,
            255
        ));
    });
    assert_eq!(buf.offset(), expect.offset());
    for off in (0..buf.offset()).step_by(4) {
        assert_eq!(buf.read_u32(off), expect.read_u32(off));
    }
}

#[cfg(target_arch = "aarch64")]
#[test]
fn exec_qemu_ld_st_direct_sizes_signedness_bswap_and_i32_addr() {
    use machina_accel::ir::MemOp;
    use machina_accel::translate::translate_and_execute;

    const RAM_BASE: u64 = 0x8000_0000;
    let mut ram = vec![0u8; 4096];
    let guest_base = (ram.as_mut_ptr() as u64).wrapping_sub(RAM_BASE);

    // 128 u64 slots -> 1024 bytes, covering DEFAULT_GUEST_BASE_OFFSET (520).
    let mut env_words = vec![0u64; 128];
    env_words[520 / 8] = guest_base;

    let mut backend = Aarch64CodeGen::new();
    let mut buf = CodeBuffer::new(1 << 16).unwrap();
    backend.emit_prologue(&mut buf);
    backend.emit_epilogue(&mut buf);

    let mut ctx = Context::new();
    backend.init_context(&mut ctx);
    let env = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
    let out: Vec<_> = (0..12)
        .map(|i| ctx.new_global(Type::I64, env, (i * 8) as i64, "out"))
        .collect();
    // Upper 32 bits carry garbage to verify I32 addr zero-extension.
    env_words[16] = 0xdead_beef_0000_0100;

    ctx.gen_insn_start(0x4000);

    // Store 64-bit pattern at RAM_BASE + 0x10 via QemuSt.
    let addr0 = ctx.new_const(Type::I64, RAM_BASE + 0x10);
    let val64 = ctx.new_const(Type::I64, 0x8123_4567_89ab_cde0);
    ctx.gen_qemu_st(Type::I64, val64, addr0, u32::from(MemOp::uq().bits()));

    // Read back with every size / signedness combination.
    let t_ub = ctx.new_temp(Type::I64);
    let t_sb = ctx.new_temp(Type::I64);
    let t_uw = ctx.new_temp(Type::I64);
    let t_sw = ctx.new_temp(Type::I64);
    let t_ul = ctx.new_temp(Type::I64);
    let t_sl = ctx.new_temp(Type::I64);
    let t_uq = ctx.new_temp(Type::I64);
    ctx.gen_qemu_ld(Type::I64, t_ub, addr0, u32::from(MemOp::ub().bits()));
    ctx.gen_qemu_ld(Type::I64, t_sb, addr0, u32::from(MemOp::sb().bits()));
    ctx.gen_qemu_ld(Type::I64, t_uw, addr0, u32::from(MemOp::uw().bits()));
    ctx.gen_qemu_ld(Type::I64, t_sw, addr0, u32::from(MemOp::sw().bits()));
    ctx.gen_qemu_ld(Type::I64, t_ul, addr0, u32::from(MemOp::ul().bits()));
    ctx.gen_qemu_ld(Type::I64, t_sl, addr0, u32::from(MemOp::sl().bits()));
    ctx.gen_qemu_ld(Type::I64, t_uq, addr0, u32::from(MemOp::uq().bits()));
    ctx.gen_mov(Type::I64, out[0], t_ub);
    ctx.gen_mov(Type::I64, out[1], t_sb);
    ctx.gen_mov(Type::I64, out[2], t_uw);
    ctx.gen_mov(Type::I64, out[3], t_sw);
    ctx.gen_mov(Type::I64, out[4], t_ul);
    ctx.gen_mov(Type::I64, out[5], t_sl);
    ctx.gen_mov(Type::I64, out[6], t_uq);

    // Big-endian (BSWAP) store & load for 16-, 32-, and 64-bit.
    let addr_be = ctx.new_const(Type::I64, RAM_BASE + 0x40);
    let be16 = MemOp::new(MemOp::SIZE_16 | MemOp::BSWAP);
    let be16s = MemOp::new(MemOp::SIZE_16 | MemOp::SIGN | MemOp::BSWAP);
    let be32 = MemOp::new(MemOp::SIZE_32 | MemOp::BSWAP);
    let be32s = MemOp::new(MemOp::SIZE_32 | MemOp::SIGN | MemOp::BSWAP);
    let be64 = MemOp::new(MemOp::SIZE_64 | MemOp::BSWAP);

    let v16 = ctx.new_const(Type::I64, 0x80fe);
    ctx.gen_qemu_st(Type::I64, v16, addr_be, u32::from(be16.bits()));
    let r_be16s = ctx.new_temp(Type::I64);
    ctx.gen_qemu_ld(Type::I64, r_be16s, addr_be, u32::from(be16s.bits()));
    ctx.gen_mov(Type::I64, out[7], r_be16s);

    let addr_be32 = ctx.new_const(Type::I64, RAM_BASE + 0x48);
    let v32 = ctx.new_const(Type::I64, 0x8123_4567);
    ctx.gen_qemu_st(Type::I64, v32, addr_be32, u32::from(be32.bits()));
    let r_be32s = ctx.new_temp(Type::I64);
    ctx.gen_qemu_ld(Type::I64, r_be32s, addr_be32, u32::from(be32s.bits()));
    ctx.gen_mov(Type::I64, out[8], r_be32s);

    let addr_be64 = ctx.new_const(Type::I64, RAM_BASE + 0x50);
    ctx.gen_qemu_st(Type::I64, val64, addr_be64, u32::from(be64.bits()));
    let r_be64 = ctx.new_temp(Type::I64);
    ctx.gen_qemu_ld(Type::I64, r_be64, addr_be64, u32::from(be64.bits()));
    ctx.gen_mov(Type::I64, out[9], r_be64);

    // Narrow stores (byte over word).
    let addr_sub = ctx.new_const(Type::I64, RAM_BASE + 0x80);
    let v_sub = ctx.new_const(Type::I64, 0x1122_3344);
    ctx.gen_qemu_st(Type::I64, v_sub, addr_sub, u32::from(MemOp::ul().bits()));
    let b_val = ctx.new_const(Type::I64, 0xaa);
    ctx.gen_qemu_st(Type::I64, b_val, addr_sub, u32::from(MemOp::ub().bits()));
    let r_sub = ctx.new_temp(Type::I64);
    ctx.gen_qemu_ld(Type::I64, r_sub, addr_sub, u32::from(MemOp::ul().bits()));
    ctx.gen_mov(Type::I64, out[10], r_sub);

    // Verify dst == addr aliasing on I64.
    let alias_t = ctx.new_temp(Type::I64);
    ctx.gen_mov(Type::I64, alias_t, addr0);
    ctx.gen_qemu_ld(Type::I64, alias_t, alias_t, u32::from(MemOp::uq().bits()));
    ctx.gen_mov(Type::I64, out[11], alias_t);

    ctx.gen_exit_tb(0);

    // SAFETY: `env_words` and `ram` outlive the call and match the
    // registered globals and guest_base offset.
    let rc = unsafe {
        translate_and_execute(
            &mut ctx,
            &backend,
            &mut buf,
            env_words.as_mut_ptr() as *mut u8,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(env_words[0], 0xe0);
    assert_eq!(env_words[1], (-32i8) as i64 as u64);
    assert_eq!(env_words[2], 0xcde0);
    assert_eq!(env_words[3], (0xcde0u16 as i16) as i64 as u64);
    assert_eq!(env_words[4], 0x89ab_cde0);
    assert_eq!(env_words[5], (0x89ab_cde0u32 as i32) as i64 as u64);
    assert_eq!(env_words[6], 0x8123_4567_89ab_cde0);
    assert_eq!(&ram[0x40..0x42], &0x80feu16.to_be_bytes());
    assert_eq!(env_words[7], (0x80feu16 as i16) as i64 as u64);
    assert_eq!(&ram[0x48..0x4c], &0x8123_4567u32.to_be_bytes());
    assert_eq!(env_words[8], (0x8123_4567u32 as i32) as i64 as u64);
    assert_eq!(&ram[0x50..0x58], &0x8123_4567_89ab_cde0u64.to_be_bytes());
    assert_eq!(env_words[9], 0x8123_4567_89ab_cde0);
    assert_eq!(env_words[10], 0x1122_33aa);
    assert_eq!(env_words[11], 0x8123_4567_89ab_cde0);

    // Also test I32 guest address zero-extension on direct path.
    env_words[520 / 8] = ram.as_mut_ptr() as u64;
    let mut ctx32 = Context::new();
    backend.init_context(&mut ctx32);
    let env32 = ctx32.new_fixed(Type::I64, ctx32.env_reg(), "env");
    let g_addr32 = ctx32.new_global(Type::I32, env32, 16 * 8, "addr32");
    let g_out32 = ctx32.new_global(Type::I64, env32, 0, "out32");
    ctx32.gen_insn_start(0x4100);
    let v_tag = ctx32.new_const(Type::I64, 0xfeed_face_cafe_babe);
    ctx32.gen_qemu_st(
        Type::I64,
        v_tag,
        g_addr32,
        u32::from(MemOp::uq().bits()),
    );
    let r_tag = ctx32.new_temp(Type::I64);
    ctx32.gen_qemu_ld(
        Type::I64,
        r_tag,
        g_addr32,
        u32::from(MemOp::uq().bits()),
    );
    ctx32.gen_mov(Type::I64, g_out32, r_tag);
    ctx32.gen_exit_tb(0);

    // SAFETY: `env_words` and `ram` outlive the call; `g_addr32`
    // zero-extends 0x100 within `ram`.
    let rc32 = unsafe {
        translate_and_execute(
            &mut ctx32,
            &backend,
            &mut buf,
            env_words.as_mut_ptr() as *mut u8,
        )
    };
    assert_eq!(rc32, 0);
    assert_eq!(env_words[0], 0xfeed_face_cafe_babe);
    assert_eq!(
        u64::from_le_bytes(ram[0x100..0x108].try_into().unwrap()),
        0xfeed_face_cafe_babe
    );
}

#[cfg(target_arch = "aarch64")]
mod softmmu_tests {
    use std::mem::{offset_of, size_of};

    use machina_accel::aarch64::Aarch64CodeGen;
    use machina_accel::code_buffer::CodeBuffer;
    use machina_accel::ir::tb::TB_EXIT_NOCHAIN;
    use machina_accel::ir::{Context, MemOp, Type};
    use machina_accel::softmmu::SoftMmuConfig;
    use machina_accel::translate::translate_and_execute;
    use machina_accel::HostCodeGen;

    const TLB_SIZE: usize = 256;
    const TLB_INVALID_TAG: u64 = u64::MAX;
    const TLB_MMIO_ADDEND: u64 = u64::MAX;

    /// Matches the 40-byte non-power-of-two layout of `RiscvCpu`'s
    /// `TlbEntry` to exercise general `entry_size` scaling.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct TestTlbEntry {
        addr_read: u64,
        addr_write: u64,
        addr_code: u64,
        addend: u64,
        dirty: u8,
    }

    impl Default for TestTlbEntry {
        fn default() -> Self {
            Self {
                addr_read: TLB_INVALID_TAG,
                addr_write: TLB_INVALID_TAG,
                addr_code: TLB_INVALID_TAG,
                addend: 0,
                dirty: 0,
            }
        }
    }

    #[repr(C)]
    struct TestSoftMmuEnv {
        slots: [u64; 24],
        tlb_ptr: *mut TestTlbEntry,
        mem_fault_cause: u64,
        fault_pc: u64,
        guest_base: u64,
        load_calls: u64,
        store_calls: u64,
        last_gva: u64,
        last_val: u64,
        last_size: u64,
        inject_fault: u64,
        mmio_ret: u64,
        ram_ptr: *mut u8,
        ram_base: u64,
        ram_len: u64,
    }

    fn tlb_index(gva: u64) -> usize {
        let vpn = gva >> 12;
        ((vpn ^ (vpn >> 8)) as usize) & (TLB_SIZE - 1)
    }

    #[machina_accel::jit_abi]
    unsafe fn helper_load(env: *mut u8, gva: u64, size: u32) -> u64 {
        let e = &mut *(env as *mut TestSoftMmuEnv);
        e.load_calls += 1;
        e.last_gva = gva;
        e.last_size = u64::from(size);
        if e.inject_fault != 0 {
            e.mem_fault_cause = e.inject_fault;
            return 0;
        }
        if !e.ram_ptr.is_null()
            && gva >= e.ram_base
            && gva.saturating_add(u64::from(size)) <= e.ram_base + e.ram_len
        {
            let off = (gva - e.ram_base) as usize;
            let mut v = 0u64;
            for i in 0..size as usize {
                v |= u64::from(*e.ram_ptr.add(off + i)) << (i * 8);
            }
            return v;
        }
        e.mmio_ret
    }

    #[machina_accel::jit_abi]
    unsafe fn helper_store(env: *mut u8, gva: u64, val: u64, size: u32) {
        let e = &mut *(env as *mut TestSoftMmuEnv);
        e.store_calls += 1;
        e.last_gva = gva;
        e.last_val = val;
        e.last_size = u64::from(size);
        if e.inject_fault != 0 {
            e.mem_fault_cause = e.inject_fault;
            return;
        }
        if !e.ram_ptr.is_null()
            && gva >= e.ram_base
            && gva.saturating_add(u64::from(size)) <= e.ram_base + e.ram_len
        {
            let off = (gva - e.ram_base) as usize;
            for i in 0..size as usize {
                *e.ram_ptr.add(off + i) = (val >> (i * 8)) as u8;
            }
        }
    }

    fn make_backend() -> (Aarch64CodeGen, CodeBuffer) {
        let mut backend = Aarch64CodeGen::new();
        backend.set_guest_base_offset(offset_of!(TestSoftMmuEnv, guest_base));
        backend.mmio = Some(SoftMmuConfig {
            tlb_ptr_offset: offset_of!(TestSoftMmuEnv, tlb_ptr),
            entry_size: size_of::<TestTlbEntry>(),
            addr_read_off: offset_of!(TestTlbEntry, addr_read),
            addr_write_off: offset_of!(TestTlbEntry, addr_write),
            addend_off: offset_of!(TestTlbEntry, addend),
            index_mask: (TLB_SIZE - 1) as u64,
            load_helper: helper_load as *const () as u64,
            store_helper: helper_store as *const () as u64,
            fault_cause_offset: offset_of!(TestSoftMmuEnv, mem_fault_cause),
            fault_pc_offset: offset_of!(TestSoftMmuEnv, fault_pc),
            dirty_offset: offset_of!(TestTlbEntry, dirty),
            tb_ret_addr: 0,
            fast_tag_mode: false,
        });
        let mut buf = CodeBuffer::new(1 << 16).unwrap();
        backend.emit_prologue(&mut buf);
        backend.emit_epilogue(&mut buf);
        (backend, buf)
    }

    fn new_env(
        tlb: &mut [TestTlbEntry; TLB_SIZE],
        ram: &mut [u8],
        ram_base: u64,
    ) -> TestSoftMmuEnv {
        TestSoftMmuEnv {
            slots: [0; 24],
            tlb_ptr: tlb.as_mut_ptr(),
            mem_fault_cause: 0,
            fault_pc: 0,
            guest_base: 0,
            load_calls: 0,
            store_calls: 0,
            last_gva: 0,
            last_val: 0,
            last_size: 0,
            inject_fault: 0,
            mmio_ret: 0,
            ram_ptr: ram.as_mut_ptr(),
            ram_base,
            ram_len: ram.len() as u64,
        }
    }

    #[test]
    fn exec_softmmu_tlb_hit_load_store_and_dirty_bit() {
        const PAGE: u64 = 0x8001_2000;
        let mut tlb = Box::new([TestTlbEntry::default(); TLB_SIZE]);
        let mut ram = vec![0u8; 4096];
        let idx = tlb_index(PAGE);
        tlb[idx] = TestTlbEntry {
            addr_read: PAGE,
            addr_write: PAGE,
            addr_code: PAGE,
            addend: (ram.as_mut_ptr() as u64).wrapping_sub(PAGE),
            dirty: 0,
        };

        let mut env = new_env(&mut tlb, &mut ram, PAGE);
        let (backend, mut buf) = make_backend();
        let mut ctx = Context::new();
        backend.init_context(&mut ctx);
        let env_r = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
        let out0 = ctx.new_global(Type::I64, env_r, 0, "out0");
        let out1 = ctx.new_global(Type::I64, env_r, 8, "out1");
        let out2 = ctx.new_global(Type::I64, env_r, 16, "out2");

        ctx.gen_insn_start(0x5000);
        // Access at exact end of page (0xff8, 8 bytes) stays on fast path.
        let end_addr = ctx.new_const(Type::I64, PAGE + 0xff8);
        let val = ctx.new_const(Type::I64, 0xfedc_ba98_7654_3290);
        ctx.gen_qemu_st(
            Type::I64,
            val,
            end_addr,
            u32::from(MemOp::uq().bits()),
        );
        let r_uq = ctx.new_temp(Type::I64);
        let r_sb = ctx.new_temp(Type::I64);
        let r_sl = ctx.new_temp(Type::I64);
        ctx.gen_qemu_ld(
            Type::I64,
            r_uq,
            end_addr,
            u32::from(MemOp::uq().bits()),
        );
        ctx.gen_qemu_ld(
            Type::I64,
            r_sb,
            end_addr,
            u32::from(MemOp::sb().bits()),
        );
        let hi_word = ctx.new_const(Type::I64, PAGE + 0xffc);
        ctx.gen_qemu_ld(
            Type::I64,
            r_sl,
            hi_word,
            u32::from(MemOp::sl().bits()),
        );
        ctx.gen_mov(Type::I64, out0, r_uq);
        ctx.gen_mov(Type::I64, out1, r_sb);
        ctx.gen_mov(Type::I64, out2, r_sl);
        ctx.gen_exit_tb(0);

        // SAFETY: `env`, `tlb`, and `ram` outlive execution and match
        // the `SoftMmuConfig` field offsets.
        let rc = unsafe {
            translate_and_execute(
                &mut ctx,
                &backend,
                &mut buf,
                (&mut env as *mut TestSoftMmuEnv) as *mut u8,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(env.load_calls, 0, "TLB hit load must not call helper");
        assert_eq!(env.store_calls, 0, "TLB hit store must not call helper");
        assert_eq!(tlb[idx].dirty, 1, "fast-path store must set dirty bit");
        assert_eq!(env.slots[0], 0xfedc_ba98_7654_3290);
        assert_eq!(env.slots[1], (0x90u8 as i8) as i64 as u64);
        assert_eq!(env.slots[2], (0xfedc_ba98u32 as i32) as i64 as u64);
    }

    #[test]
    fn exec_softmmu_readonly_page_hits_load_and_misses_store() {
        const PAGE: u64 = 0x8004_0000;
        let mut tlb = Box::new([TestTlbEntry::default(); TLB_SIZE]);
        let mut ram = vec![0u8; 4096];
        ram[0x10..0x18]
            .copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        let idx = tlb_index(PAGE);
        tlb[idx] = TestTlbEntry {
            addr_read: PAGE,
            addr_write: TLB_INVALID_TAG,
            addr_code: TLB_INVALID_TAG,
            addend: (ram.as_mut_ptr() as u64).wrapping_sub(PAGE),
            dirty: 0,
        };

        let mut env = new_env(&mut tlb, &mut ram, PAGE);
        let (backend, mut buf) = make_backend();
        let mut ctx = Context::new();
        backend.init_context(&mut ctx);
        let env_r = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
        let out0 = ctx.new_global(Type::I64, env_r, 0, "out0");

        ctx.gen_insn_start(0x5080);
        let addr = ctx.new_const(Type::I64, PAGE + 0x10);
        let r = ctx.new_temp(Type::I64);
        ctx.gen_qemu_ld(Type::I64, r, addr, u32::from(MemOp::uq().bits()));
        ctx.gen_mov(Type::I64, out0, r);
        let v = ctx.new_const(Type::I64, 0x99aa_bbcc_ddee_ff00);
        ctx.gen_qemu_st(Type::I64, v, addr, u32::from(MemOp::uq().bits()));
        ctx.gen_exit_tb(0);

        // SAFETY: `env`, `tlb`, and `ram` outlive execution.
        let rc = unsafe {
            translate_and_execute(
                &mut ctx,
                &backend,
                &mut buf,
                (&mut env as *mut TestSoftMmuEnv) as *mut u8,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(env.load_calls, 0, "read-only page load must hit fast path");
        assert_eq!(
            env.store_calls, 1,
            "read-only page store must miss to slow path"
        );
        assert_eq!(env.slots[0], 0x1122_3344_5566_7788);
        assert_eq!(tlb[idx].dirty, 0);
    }

    #[test]
    fn exec_softmmu_tlb_miss_preserves_caller_saved_and_extends() {
        const PAGE: u64 = 0x8002_0000;
        let mut tlb = Box::new([TestTlbEntry::default(); TLB_SIZE]);
        let mut ram = vec![0u8; 4096];
        let mut env = new_env(&mut tlb, &mut ram, PAGE);
        // Seed 12 live input values to saturate caller-saved X0-X15.
        for i in 0..12 {
            env.slots[i] =
                0x1000_0000_0000_0001u64.wrapping_mul((i + 1) as u64);
        }

        let (backend, mut buf) = make_backend();
        let mut ctx = Context::new();
        backend.init_context(&mut ctx);
        let env_r = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
        let live_in: Vec<_> = (0..12)
            .map(|i| ctx.new_global(Type::I64, env_r, (i * 8) as i64, "lin"))
            .collect();
        let out_ld = ctx.new_global(Type::I64, env_r, 12 * 8, "out_ld");
        let out_sum = ctx.new_global(Type::I64, env_r, 13 * 8, "out_sum");

        ctx.gen_insn_start(0x5100);
        let temps: Vec<_> = live_in
            .iter()
            .map(|&g| {
                let t = ctx.new_temp(Type::I64);
                ctx.gen_mov(Type::I64, t, g);
                t
            })
            .collect();

        // Store negative 16-bit value via TLB miss, then load signed.
        let addr = ctx.new_const(Type::I64, PAGE + 0x20);
        let val = ctx.new_const(Type::I64, 0x8042);
        ctx.gen_qemu_st(Type::I64, val, addr, u32::from(MemOp::uw().bits()));
        let loaded = ctx.new_temp(Type::I64);
        ctx.gen_qemu_ld(Type::I64, loaded, addr, u32::from(MemOp::sw().bits()));
        ctx.gen_mov(Type::I64, out_ld, loaded);

        let mut acc = temps[0];
        for &t in &temps[1..] {
            let next = ctx.new_temp(Type::I64);
            ctx.gen_add(Type::I64, next, acc, t);
            acc = next;
        }
        ctx.gen_mov(Type::I64, out_sum, acc);
        ctx.gen_exit_tb(0);

        // SAFETY: `env`, `tlb`, and `ram` outlive execution.
        let rc = unsafe {
            translate_and_execute(
                &mut ctx,
                &backend,
                &mut buf,
                (&mut env as *mut TestSoftMmuEnv) as *mut u8,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(env.store_calls, 1);
        assert_eq!(env.load_calls, 1);
        assert_eq!(env.last_gva, PAGE + 0x20);
        assert_eq!(env.last_size, 2);
        assert_eq!(env.slots[12], (0x8042u16 as i16) as i64 as u64);
        let want_sum: u64 =
            env.slots[..12].iter().fold(0u64, |a, &x| a.wrapping_add(x));
        assert_eq!(env.slots[13], want_sum);
    }

    #[test]
    fn exec_softmmu_invalid_tag_on_top_page_must_miss() {
        // Guard against tag comparisons that ignore low 12 bits:
        // TLB_INVALID_TAG is u64::MAX, whose upper 52 bits match
        // 0xffff_ffff_ffff_f000.
        const TOP_PAGE_ADDR: u64 = 0xffff_ffff_ffff_f008;
        let mut tlb = Box::new([TestTlbEntry::default(); TLB_SIZE]);
        let mut ram = Vec::new();
        let mut env = new_env(&mut tlb, &mut ram, 0);
        env.mmio_ret = 0x1234_5678_9abc_def0;

        let (backend, mut buf) = make_backend();
        let mut ctx = Context::new();
        backend.init_context(&mut ctx);
        let env_r = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
        let out0 = ctx.new_global(Type::I64, env_r, 0, "out0");

        ctx.gen_insn_start(0x5200);
        let addr = ctx.new_const(Type::I64, TOP_PAGE_ADDR);
        let r = ctx.new_temp(Type::I64);
        ctx.gen_qemu_ld(Type::I64, r, addr, u32::from(MemOp::uq().bits()));
        ctx.gen_mov(Type::I64, out0, r);
        ctx.gen_exit_tb(0);

        // SAFETY: `env` and `tlb` outlive execution.
        let rc = unsafe {
            translate_and_execute(
                &mut ctx,
                &backend,
                &mut buf,
                (&mut env as *mut TestSoftMmuEnv) as *mut u8,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(env.load_calls, 1);
        assert_eq!(env.last_gva, TOP_PAGE_ADDR);
        assert_eq!(env.slots[0], 0x1234_5678_9abc_def0);
    }

    #[test]
    fn exec_softmmu_cross_page_takes_slow_path() {
        const PAGE0: u64 = 0x8003_0000;
        const PAGE1: u64 = 0x8003_1000;
        let mut tlb = Box::new([TestTlbEntry::default(); TLB_SIZE]);
        let mut ram = vec![0u8; 8192];
        // Map both pages in the TLB so only the cross-page check
        // forces the slow path.
        let idx0 = tlb_index(PAGE0);
        let idx1 = tlb_index(PAGE1);
        tlb[idx0] = TestTlbEntry {
            addr_read: PAGE0,
            addr_write: PAGE0,
            addr_code: PAGE0,
            addend: (ram.as_mut_ptr() as u64).wrapping_sub(PAGE0),
            dirty: 0,
        };
        tlb[idx1] = TestTlbEntry {
            addr_read: PAGE1,
            addr_write: PAGE1,
            addr_code: PAGE1,
            addend: (ram.as_mut_ptr() as u64).wrapping_sub(PAGE0),
            dirty: 0,
        };

        let mut env = new_env(&mut tlb, &mut ram, PAGE0);
        let (backend, mut buf) = make_backend();
        let mut ctx = Context::new();
        backend.init_context(&mut ctx);
        let env_r = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
        let out0 = ctx.new_global(Type::I64, env_r, 0, "out0");

        ctx.gen_insn_start(0x5300);
        // 8-byte store and load straddling PAGE0/PAGE1 at offset 0xffc.
        let cross_addr = ctx.new_const(Type::I64, PAGE0 + 0xffc);
        let val = ctx.new_const(Type::I64, 0x0102_0304_0506_0708);
        ctx.gen_qemu_st(
            Type::I64,
            val,
            cross_addr,
            u32::from(MemOp::uq().bits()),
        );
        let r = ctx.new_temp(Type::I64);
        ctx.gen_qemu_ld(
            Type::I64,
            r,
            cross_addr,
            u32::from(MemOp::uq().bits()),
        );
        ctx.gen_mov(Type::I64, out0, r);
        ctx.gen_exit_tb(0);

        // SAFETY: `env`, `tlb`, and `ram` outlive execution.
        let rc = unsafe {
            translate_and_execute(
                &mut ctx,
                &backend,
                &mut buf,
                (&mut env as *mut TestSoftMmuEnv) as *mut u8,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(env.store_calls, 1, "cross-page store must use slow path");
        assert_eq!(env.load_calls, 1, "cross-page load must use slow path");
        assert_eq!(env.slots[0], 0x0102_0304_0506_0708);
        assert_eq!(tlb[idx0].dirty, 0, "slow-path store must not touch dirty");
    }

    #[test]
    fn exec_softmmu_mmio_sentinel_takes_slow_path() {
        const MMIO_PAGE: u64 = 0x1000_0000;
        let mut tlb = Box::new([TestTlbEntry::default(); TLB_SIZE]);
        let mut ram = Vec::new();
        let idx = tlb_index(MMIO_PAGE);
        tlb[idx] = TestTlbEntry {
            addr_read: MMIO_PAGE,
            addr_write: MMIO_PAGE,
            addr_code: TLB_INVALID_TAG,
            addend: TLB_MMIO_ADDEND,
            dirty: 0,
        };

        let mut env = new_env(&mut tlb, &mut ram, 0);
        env.mmio_ret = 0x0000_0000_cafe_babe;

        let (backend, mut buf) = make_backend();
        let mut ctx = Context::new();
        backend.init_context(&mut ctx);
        let env_r = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
        let out0 = ctx.new_global(Type::I64, env_r, 0, "out0");

        ctx.gen_insn_start(0x5400);
        let addr = ctx.new_const(Type::I64, MMIO_PAGE + 0x14);
        let val = ctx.new_const(Type::I64, 0xdead_beef);
        ctx.gen_qemu_st(Type::I64, val, addr, u32::from(MemOp::ul().bits()));
        let r = ctx.new_temp(Type::I64);
        ctx.gen_qemu_ld(Type::I64, r, addr, u32::from(MemOp::ul().bits()));
        ctx.gen_mov(Type::I64, out0, r);
        ctx.gen_exit_tb(0);

        // SAFETY: `env` and `tlb` outlive execution.
        let rc = unsafe {
            translate_and_execute(
                &mut ctx,
                &backend,
                &mut buf,
                (&mut env as *mut TestSoftMmuEnv) as *mut u8,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(env.store_calls, 1);
        assert_eq!(env.load_calls, 1);
        assert_eq!(env.last_val, 0xdead_beef);
        assert_eq!(env.slots[0], 0xcafe_babe);
        assert_eq!(tlb[idx].dirty, 0);
    }

    #[test]
    fn exec_softmmu_fault_exits_tb_with_nochain_and_preserves_fault_pc() {
        for (is_store, cause, pc) in
            [(false, 5u64, 0x6004u64), (true, 7, 0x6008)]
        {
            let mut tlb = Box::new([TestTlbEntry::default(); TLB_SIZE]);
            let mut ram = Vec::new();
            let mut env = new_env(&mut tlb, &mut ram, 0);
            env.inject_fault = cause;

            let (backend, mut buf) = make_backend();
            let mut ctx = Context::new();
            backend.init_context(&mut ctx);
            let env_r = ctx.new_fixed(Type::I64, ctx.env_reg(), "env");
            let sentinel = ctx.new_global(Type::I64, env_r, 0, "sentinel");

            ctx.gen_insn_start(pc);
            let addr = ctx.new_const(Type::I64, 0xdead_0000);
            if is_store {
                let v = ctx.new_const(Type::I64, 0x42);
                ctx.gen_qemu_st(
                    Type::I64,
                    v,
                    addr,
                    u32::from(MemOp::uq().bits()),
                );
            } else {
                let r = ctx.new_temp(Type::I64);
                ctx.gen_qemu_ld(
                    Type::I64,
                    r,
                    addr,
                    u32::from(MemOp::uq().bits()),
                );
            }
            // Must not be reached once the helper latches a fault.
            let marker = ctx.new_const(Type::I64, 0xbad0_bad0);
            ctx.gen_mov(Type::I64, sentinel, marker);
            ctx.gen_exit_tb(0);

            // SAFETY: `env` and `tlb` outlive execution.
            let rc = unsafe {
                translate_and_execute(
                    &mut ctx,
                    &backend,
                    &mut buf,
                    (&mut env as *mut TestSoftMmuEnv) as *mut u8,
                )
            };
            assert_eq!(rc, TB_EXIT_NOCHAIN as usize);
            assert_eq!(env.mem_fault_cause, cause);
            assert_eq!(env.fault_pc, pc);
            assert_eq!(
                env.slots[0], 0,
                "instructions after faulting access must not execute"
            );
        }
    }
}
