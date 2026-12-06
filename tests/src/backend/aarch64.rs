//! AArch64 emitter word tests.  Expected words come from
//! clang (`clang -c --target=aarch64-linux-gnu`), see
//! `.wp-logs/t31.s`.

use machina_accel::aarch64::{emitter, regs};
use machina_accel::code_buffer::CodeBuffer;

fn word(f: impl FnOnce(&mut CodeBuffer)) -> u32 {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(f);
    buf.read_u32(0)
}

fn words(f: impl FnOnce(&mut CodeBuffer)) -> Vec<u32> {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(f);
    let n = buf.offset() / 4;
    (0..n).map(|i| buf.read_u32(i * 4)).collect()
}

#[test]
fn test_add_reg() {
    // add x0, x1, x2
    assert_eq!(
        word(|b| emitter::add_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0x8b02_0020
    );
    // add w0, w1, w2
    assert_eq!(
        word(|b| emitter::add_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x0b02_0020
    );
    // add x30, x1, x2
    assert_eq!(
        word(|b| emitter::add_reg(b, true, regs::X30, regs::X1, regs::X2)),
        0x8b02_003e
    );
}

#[test]
fn test_sub_reg() {
    // sub x0, x1, x2
    assert_eq!(
        word(|b| emitter::sub_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0xcb02_0020
    );
    // sub w0, w1, w2
    assert_eq!(
        word(|b| emitter::sub_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x4b02_0020
    );
    // sub x30, x1, x2
    assert_eq!(
        word(|b| emitter::sub_reg(b, true, regs::X30, regs::X1, regs::X2)),
        0xcb02_003e
    );
}

#[test]
fn test_neg() {
    // neg x0, x1 / neg w2, w3, from .wp-logs/neg_uxtw.s
    assert_eq!(
        word(|b| emitter::neg(b, true, regs::X0, regs::X1)),
        0xcb01_03e0
    );
    assert_eq!(
        word(|b| emitter::neg(b, false, regs::X2, regs::X3)),
        0x4b03_03e2
    );
}

#[test]
fn test_adds_reg() {
    // adds x0, x1, x2
    assert_eq!(
        word(|b| emitter::adds_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0xab02_0020
    );
    // adds w0, w1, w2
    assert_eq!(
        word(|b| emitter::adds_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x2b02_0020
    );
}

#[test]
fn test_subs_reg() {
    // subs x0, x1, x2
    assert_eq!(
        word(|b| emitter::subs_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0xeb02_0020
    );
    // subs w0, w1, w2
    assert_eq!(
        word(|b| emitter::subs_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x6b02_0020
    );
}

#[test]
fn test_add_imm() {
    // add x0, x1, #0
    assert_eq!(
        word(|b| emitter::add_imm(b, true, regs::X0, regs::X1, 0, false)),
        0x9100_0020
    );
    // add x0, x1, #4095
    assert_eq!(
        word(|b| emitter::add_imm(b, true, regs::X0, regs::X1, 4095, false)),
        0x913f_fc20
    );
    // add x0, x1, #4095, lsl #12
    assert_eq!(
        word(|b| emitter::add_imm(b, true, regs::X0, regs::X1, 4095, true)),
        0x917f_fc20
    );
    // add w0, w1, #0
    assert_eq!(
        word(|b| emitter::add_imm(b, false, regs::X0, regs::X1, 0, false)),
        0x1100_0020
    );
}

#[test]
fn test_sub_imm() {
    // sub x0, x1, #0
    assert_eq!(
        word(|b| emitter::sub_imm(b, true, regs::X0, regs::X1, 0, false)),
        0xd100_0020
    );
    // sub x0, x1, #4095
    assert_eq!(
        word(|b| emitter::sub_imm(b, true, regs::X0, regs::X1, 4095, false)),
        0xd13f_fc20
    );
    // sub x0, x1, #4095, lsl #12
    assert_eq!(
        word(|b| emitter::sub_imm(b, true, regs::X0, regs::X1, 4095, true)),
        0xd17f_fc20
    );
    // sub w0, w1, #4095, lsl #12
    assert_eq!(
        word(|b| emitter::sub_imm(b, false, regs::X0, regs::X1, 4095, true)),
        0x517f_fc20
    );
}

#[test]
fn test_adds_imm() {
    // adds x0, x1, #0
    assert_eq!(
        word(|b| emitter::adds_imm(b, true, regs::X0, regs::X1, 0, false)),
        0xb100_0020
    );
    // adds x0, x1, #4095
    assert_eq!(
        word(|b| emitter::adds_imm(b, true, regs::X0, regs::X1, 4095, false)),
        0xb13f_fc20
    );
    // adds x0, x1, #4095, lsl #12
    assert_eq!(
        word(|b| emitter::adds_imm(b, true, regs::X0, regs::X1, 4095, true)),
        0xb17f_fc20
    );
}

#[test]
fn test_subs_imm() {
    // subs x0, x1, #0
    assert_eq!(
        word(|b| emitter::subs_imm(b, true, regs::X0, regs::X1, 0, false)),
        0xf100_0020
    );
    // subs x0, x1, #4095
    assert_eq!(
        word(|b| emitter::subs_imm(b, true, regs::X0, regs::X1, 4095, false)),
        0xf13f_fc20
    );
    // subs x0, x1, #4095, lsl #12
    assert_eq!(
        word(|b| emitter::subs_imm(b, true, regs::X0, regs::X1, 4095, true)),
        0xf17f_fc20
    );
}

#[test]
fn test_mov_reg() {
    // orr x0, xzr, x1
    assert_eq!(
        word(|b| emitter::mov_reg(b, true, regs::X0, regs::X1)),
        0xaa01_03e0
    );
    // orr w0, wzr, w1
    assert_eq!(
        word(|b| emitter::mov_reg(b, false, regs::X0, regs::X1)),
        0x2a01_03e0
    );
}

#[test]
fn test_mov_sp() {
    // add sp, x1, #0
    assert_eq!(
        word(|b| emitter::mov_sp(b, regs::SP, regs::X1)),
        0x9100_003f
    );
}

#[test]
fn test_and_reg() {
    // and x0, x1, x2
    assert_eq!(
        word(|b| emitter::and_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0x8a02_0020
    );
    // and w0, w1, w2
    assert_eq!(
        word(|b| emitter::and_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x0a02_0020
    );
}

#[test]
fn test_orr_reg() {
    // orr x0, x1, x2
    assert_eq!(
        word(|b| emitter::orr_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0xaa02_0020
    );
    // orr w0, w1, w2
    assert_eq!(
        word(|b| emitter::orr_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x2a02_0020
    );
}

#[test]
fn test_eor_reg() {
    // eor x0, x1, x2
    assert_eq!(
        word(|b| emitter::eor_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0xca02_0020
    );
    // eor w0, w1, w2
    assert_eq!(
        word(|b| emitter::eor_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x4a02_0020
    );
}

#[test]
fn test_ands_reg() {
    // ands x0, x1, x2
    assert_eq!(
        word(|b| emitter::ands_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0xea02_0020
    );
    // ands w0, w1, w2
    assert_eq!(
        word(|b| emitter::ands_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x6a02_0020
    );
}

#[test]
fn test_bic_reg() {
    // bic x0, x1, x2
    assert_eq!(
        word(|b| emitter::bic_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0x8a22_0020
    );
    // bic w0, w1, w2
    assert_eq!(
        word(|b| emitter::bic_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x0a22_0020
    );
}

#[test]
fn test_orn_reg() {
    // orn x0, x1, x2
    assert_eq!(
        word(|b| emitter::orn_reg(b, true, regs::X0, regs::X1, regs::X2)),
        0xaa22_0020
    );
    // orn w0, w1, w2
    assert_eq!(
        word(|b| emitter::orn_reg(b, false, regs::X0, regs::X1, regs::X2)),
        0x2a22_0020
    );
}

#[test]
fn test_mvn() {
    // mvn x0, x1
    assert_eq!(
        word(|b| emitter::mvn(b, true, regs::X0, regs::X1)),
        0xaa21_03e0
    );
    // mvn w0, w1
    assert_eq!(
        word(|b| emitter::mvn(b, false, regs::X0, regs::X1)),
        0x2a21_03e0
    );
}

#[test]
fn test_encode_logical_imm() {
    assert_eq!(emitter::encode_logical_imm(0xff, true), Some((1, 0, 7)));
    assert_eq!(emitter::encode_logical_imm(0xff00, true), Some((1, 56, 7)));
    assert_eq!(
        emitter::encode_logical_imm(0x5555_5555_5555_5555, true),
        Some((0, 0, 60))
    );
    assert_eq!(
        emitter::encode_logical_imm(0x0f0f_0f0f_0f0f_0f0f, true),
        Some((0, 0, 51))
    );
    assert_eq!(
        emitter::encode_logical_imm(0x8000_0000_0000_0000, true),
        Some((1, 1, 0))
    );
    assert_eq!(
        emitter::encode_logical_imm(0x7fff_ffff_ffff_ffff, true),
        Some((1, 0, 62))
    );
    assert_eq!(
        emitter::encode_logical_imm(0xffff_0000_ffff_0000, true),
        Some((0, 16, 15))
    );
    assert_eq!(
        emitter::encode_logical_imm(0xffff_fffe, false),
        Some((0, 31, 30))
    );
    assert_eq!(emitter::encode_logical_imm(0x3c, false), Some((0, 30, 3)));
    assert_eq!(emitter::encode_logical_imm(0, true), None);
    assert_eq!(emitter::encode_logical_imm(u64::MAX, true), None);
    assert_eq!(emitter::encode_logical_imm(0x1234_5678, true), None);
    assert_eq!(emitter::encode_logical_imm(0x1234_5678, false), None);
}

#[test]
fn test_and_imm() {
    // and x0, x1, #0xff
    assert_eq!(
        word(|b| {
            emitter::and_imm(b, true, regs::X0, regs::X1, 0xff);
        }),
        0x9240_1c20
    );
    // and x0, x1, #0xff00
    assert_eq!(
        word(|b| {
            emitter::and_imm(b, true, regs::X0, regs::X1, 0xff00);
        }),
        0x9278_1c20
    );
    // and x0, x1, #0x5555_5555_5555_5555
    assert_eq!(
        word(|b| {
            emitter::and_imm(
                b,
                true,
                regs::X0,
                regs::X1,
                0x5555_5555_5555_5555,
            );
        }),
        0x9200_f020
    );
    // and x0, x1, #0x0f0f_0f0f_0f0f_0f0f
    assert_eq!(
        word(|b| {
            emitter::and_imm(
                b,
                true,
                regs::X0,
                regs::X1,
                0x0f0f_0f0f_0f0f_0f0f,
            );
        }),
        0x9200_cc20
    );
    // and x0, x1, #0x8000_0000_0000_0000
    assert_eq!(
        word(|b| {
            emitter::and_imm(
                b,
                true,
                regs::X0,
                regs::X1,
                0x8000_0000_0000_0000,
            );
        }),
        0x9241_0020
    );
    // and x0, x1, #0x7fff_ffff_ffff_ffff
    assert_eq!(
        word(|b| {
            emitter::and_imm(
                b,
                true,
                regs::X0,
                regs::X1,
                0x7fff_ffff_ffff_ffff,
            );
        }),
        0x9240_f820
    );
    // and x0, x1, #0xffff_0000_ffff_0000
    assert_eq!(
        word(|b| {
            emitter::and_imm(
                b,
                true,
                regs::X0,
                regs::X1,
                0xffff_0000_ffff_0000,
            );
        }),
        0x9210_3c20
    );
    // and w0, w1, #0xffff_fffe
    assert_eq!(
        word(|b| {
            emitter::and_imm(b, false, regs::X0, regs::X1, 0xffff_fffe);
        }),
        0x121f_7820
    );
    // and w0, w1, #0x3c
    assert_eq!(
        word(|b| {
            emitter::and_imm(b, false, regs::X0, regs::X1, 0x3c);
        }),
        0x121e_0c20
    );
}

#[test]
fn test_orr_eor_ands_imm() {
    // orr x0, x1, #0xff
    assert_eq!(
        word(|b| {
            emitter::orr_imm(b, true, regs::X0, regs::X1, 0xff);
        }),
        0xb240_1c20
    );
    // eor x0, x1, #0xff
    assert_eq!(
        word(|b| {
            emitter::eor_imm(b, true, regs::X0, regs::X1, 0xff);
        }),
        0xd240_1c20
    );
    // ands x0, x1, #0xff
    assert_eq!(
        word(|b| {
            emitter::ands_imm(b, true, regs::X0, regs::X1, 0xff);
        }),
        0xf240_1c20
    );
}

#[test]
fn test_tst_imm() {
    // tst x1, #0xff
    assert_eq!(
        word(|b| {
            emitter::tst_imm(b, true, regs::X1, 0xff);
        }),
        0xf240_1c3f
    );
    // tst w1, #0x3c
    assert_eq!(
        word(|b| {
            emitter::tst_imm(b, false, regs::X1, 0x3c);
        }),
        0x721e_0c3f
    );
}

#[test]
fn test_logical_imm_unencodable() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    assert!(!emitter::and_imm(&mut buf, true, regs::X0, regs::X1, 0));
    assert!(!emitter::and_imm(
        &mut buf,
        true,
        regs::X0,
        regs::X1,
        u64::MAX
    ));
    assert!(!emitter::and_imm(
        &mut buf,
        true,
        regs::X0,
        regs::X1,
        0x1234_5678
    ));
    assert!(!emitter::and_imm(
        &mut buf,
        false,
        regs::X0,
        regs::X1,
        0xffff_ffff
    ));
    assert!(!emitter::tst_imm(&mut buf, true, regs::X1, 0x1234_5678));
    assert_eq!(buf.offset(), 0);
}

#[test]
fn test_cond_invert() {
    assert_eq!(emitter::Cond::Eq.invert(), emitter::Cond::Ne);
    assert_eq!(emitter::Cond::Ne.invert(), emitter::Cond::Eq);
    assert_eq!(emitter::Cond::Hs.invert(), emitter::Cond::Lo);
    assert_eq!(emitter::Cond::Lo.invert(), emitter::Cond::Hs);
    assert_eq!(emitter::Cond::Mi.invert(), emitter::Cond::Pl);
    assert_eq!(emitter::Cond::Pl.invert(), emitter::Cond::Mi);
    assert_eq!(emitter::Cond::Vs.invert(), emitter::Cond::Vc);
    assert_eq!(emitter::Cond::Vc.invert(), emitter::Cond::Vs);
    assert_eq!(emitter::Cond::Hi.invert(), emitter::Cond::Ls);
    assert_eq!(emitter::Cond::Ls.invert(), emitter::Cond::Hi);
    assert_eq!(emitter::Cond::Ge.invert(), emitter::Cond::Lt);
    assert_eq!(emitter::Cond::Lt.invert(), emitter::Cond::Ge);
    assert_eq!(emitter::Cond::Gt.invert(), emitter::Cond::Le);
    assert_eq!(emitter::Cond::Le.invert(), emitter::Cond::Gt);
    assert_eq!(emitter::Cond::Al.invert(), emitter::Cond::Al);
}

#[test]
fn test_mov_imm() {
    // Expected words from clang; see `.wp-logs/t33.s`.
    let cases: &[(bool, u64, &[u32])] = &[
        (true, 0, &[0xd280_0000]),
        (true, 1, &[0xd280_0020]),
        (true, 0xffff, &[0xd29f_ffe0]),
        (true, 0x1_0000, &[0xd2a0_0020]),
        (true, u64::MAX, &[0x9280_0000]),
        (true, 0xffff_ffff_ffff_0000, &[0x929f_ffe0]),
        (true, 0x5555_5555_5555_5555, &[0xb200_f3e0]),
        (
            true,
            0x1234_5678_9abc_def0,
            &[0xd29b_de00, 0xf2b3_5780, 0xf2ca_cf00, 0xf2e2_4680],
        ),
        (true, 0xffff_1234_ffff_5678, &[0x9295_30e0, 0xf2c2_4680]),
        (true, 0x0000_ffff_0000_1234, &[0xd282_4680, 0xf2df_ffe0]),
        (false, 0xffff_fffe, &[0x1280_0020]),
        (false, 0x1234_5678, &[0x528a_cf00, 0x72a2_4680]),
    ];
    for &(sf, value, expected) in cases {
        let got = words(|b| {
            let n = emitter::mov_imm(b, sf, regs::X0, value);
            assert_eq!(n, expected.len(), "mov_imm count for {value:#x}");
        });
        assert_eq!(got, expected, "mov_imm words for {value:#x}");
    }
}

#[test]
fn test_madd_msub_mul_mneg() {
    // Expected words from clang; see `.wp-logs/t34.s`.
    // madd x0, x1, x2, x3
    assert_eq!(
        word(|b| emitter::madd(
            b,
            true,
            regs::X0,
            regs::X1,
            regs::X2,
            regs::X3
        )),
        0x9b02_0c20
    );
    // madd w0, w1, w2, w3
    assert_eq!(
        word(|b| emitter::madd(
            b,
            false,
            regs::X0,
            regs::X1,
            regs::X2,
            regs::X3
        )),
        0x1b02_0c20
    );
    // madd x30, x1, x2, x3
    assert_eq!(
        word(|b| emitter::madd(
            b,
            true,
            regs::X30,
            regs::X1,
            regs::X2,
            regs::X3
        )),
        0x9b02_0c3e
    );
    // msub x0, x1, x2, x3
    assert_eq!(
        word(|b| emitter::msub(
            b,
            true,
            regs::X0,
            regs::X1,
            regs::X2,
            regs::X3
        )),
        0x9b02_8c20
    );
    // msub w0, w1, w2, w3
    assert_eq!(
        word(|b| emitter::msub(
            b,
            false,
            regs::X0,
            regs::X1,
            regs::X2,
            regs::X3
        )),
        0x1b02_8c20
    );
    // msub x30, x1, x2, x3
    assert_eq!(
        word(|b| emitter::msub(
            b,
            true,
            regs::X30,
            regs::X1,
            regs::X2,
            regs::X3
        )),
        0x9b02_8c3e
    );
    // mul x0, x1, x2
    assert_eq!(
        word(|b| emitter::mul(b, true, regs::X0, regs::X1, regs::X2)),
        0x9b02_7c20
    );
    // mul w0, w1, w2
    assert_eq!(
        word(|b| emitter::mul(b, false, regs::X0, regs::X1, regs::X2)),
        0x1b02_7c20
    );
    // mul x30, x1, x2
    assert_eq!(
        word(|b| emitter::mul(b, true, regs::X30, regs::X1, regs::X2)),
        0x9b02_7c3e
    );
    // mul xzr, x1, x2
    assert_eq!(
        word(|b| emitter::mul(b, true, regs::XZR, regs::X1, regs::X2)),
        0x9b02_7c3f
    );
    // mneg x0, x1, x2
    assert_eq!(
        word(|b| emitter::mneg(b, true, regs::X0, regs::X1, regs::X2)),
        0x9b02_fc20
    );
    // mneg w0, w1, w2
    assert_eq!(
        word(|b| emitter::mneg(b, false, regs::X0, regs::X1, regs::X2)),
        0x1b02_fc20
    );
    // mneg x30, x1, x2
    assert_eq!(
        word(|b| emitter::mneg(b, true, regs::X30, regs::X1, regs::X2)),
        0x9b02_fc3e
    );
    // mneg xzr, x1, x2
    assert_eq!(
        word(|b| emitter::mneg(b, true, regs::XZR, regs::X1, regs::X2)),
        0x9b02_fc3f
    );
}

#[test]
fn test_smulh_umulh_smull_umull() {
    // Expected words from clang; see `.wp-logs/t34.s`.
    // smulh x0, x1, x2
    assert_eq!(
        word(|b| emitter::smulh(b, regs::X0, regs::X1, regs::X2)),
        0x9b42_7c20
    );
    // smulh x30, x1, x2
    assert_eq!(
        word(|b| emitter::smulh(b, regs::X30, regs::X1, regs::X2)),
        0x9b42_7c3e
    );
    // umulh x0, x1, x2
    assert_eq!(
        word(|b| emitter::umulh(b, regs::X0, regs::X1, regs::X2)),
        0x9bc2_7c20
    );
    // umulh x30, x1, x2
    assert_eq!(
        word(|b| emitter::umulh(b, regs::X30, regs::X1, regs::X2)),
        0x9bc2_7c3e
    );
    // smull x0, w1, w2
    assert_eq!(
        word(|b| emitter::smull(b, regs::X0, regs::X1, regs::X2)),
        0x9b22_7c20
    );
    // smull x30, w1, w2
    assert_eq!(
        word(|b| emitter::smull(b, regs::X30, regs::X1, regs::X2)),
        0x9b22_7c3e
    );
    // umull x0, w1, w2
    assert_eq!(
        word(|b| emitter::umull(b, regs::X0, regs::X1, regs::X2)),
        0x9ba2_7c20
    );
    // umull x30, w1, w2
    assert_eq!(
        word(|b| emitter::umull(b, regs::X30, regs::X1, regs::X2)),
        0x9ba2_7c3e
    );
}

#[test]
fn test_sdiv_udiv() {
    // Expected words from clang; see `.wp-logs/t34.s`.
    // sdiv x0, x1, x2
    assert_eq!(
        word(|b| emitter::sdiv(b, true, regs::X0, regs::X1, regs::X2)),
        0x9ac2_0c20
    );
    // sdiv w0, w1, w2
    assert_eq!(
        word(|b| emitter::sdiv(b, false, regs::X0, regs::X1, regs::X2)),
        0x1ac2_0c20
    );
    // sdiv x30, x1, x2
    assert_eq!(
        word(|b| emitter::sdiv(b, true, regs::X30, regs::X1, regs::X2)),
        0x9ac2_0c3e
    );
    // udiv x0, x1, x2
    assert_eq!(
        word(|b| emitter::udiv(b, true, regs::X0, regs::X1, regs::X2)),
        0x9ac2_0820
    );
    // udiv w0, w1, w2
    assert_eq!(
        word(|b| emitter::udiv(b, false, regs::X0, regs::X1, regs::X2)),
        0x1ac2_0820
    );
    // udiv x30, x1, x2
    assert_eq!(
        word(|b| emitter::udiv(b, true, regs::X30, regs::X1, regs::X2)),
        0x9ac2_083e
    );
}

#[test]
fn test_lslv_lsrv_asrv_rorv() {
    // Expected words from clang; see `.wp-logs/t34.s`.
    // lslv x0, x1, x2
    assert_eq!(
        word(|b| emitter::lslv(b, true, regs::X0, regs::X1, regs::X2)),
        0x9ac2_2020
    );
    // lslv w0, w1, w2
    assert_eq!(
        word(|b| emitter::lslv(b, false, regs::X0, regs::X1, regs::X2)),
        0x1ac2_2020
    );
    // lslv x30, x1, x2
    assert_eq!(
        word(|b| emitter::lslv(b, true, regs::X30, regs::X1, regs::X2)),
        0x9ac2_203e
    );
    // lsrv x0, x1, x2
    assert_eq!(
        word(|b| emitter::lsrv(b, true, regs::X0, regs::X1, regs::X2)),
        0x9ac2_2420
    );
    // lsrv w0, w1, w2
    assert_eq!(
        word(|b| emitter::lsrv(b, false, regs::X0, regs::X1, regs::X2)),
        0x1ac2_2420
    );
    // lsrv x30, x1, x2
    assert_eq!(
        word(|b| emitter::lsrv(b, true, regs::X30, regs::X1, regs::X2)),
        0x9ac2_243e
    );
    // asrv x0, x1, x2
    assert_eq!(
        word(|b| emitter::asrv(b, true, regs::X0, regs::X1, regs::X2)),
        0x9ac2_2820
    );
    // asrv w0, w1, w2
    assert_eq!(
        word(|b| emitter::asrv(b, false, regs::X0, regs::X1, regs::X2)),
        0x1ac2_2820
    );
    // asrv x30, x1, x2
    assert_eq!(
        word(|b| emitter::asrv(b, true, regs::X30, regs::X1, regs::X2)),
        0x9ac2_283e
    );
    // rorv x0, x1, x2
    assert_eq!(
        word(|b| emitter::rorv(b, true, regs::X0, regs::X1, regs::X2)),
        0x9ac2_2c20
    );
    // rorv w0, w1, w2
    assert_eq!(
        word(|b| emitter::rorv(b, false, regs::X0, regs::X1, regs::X2)),
        0x1ac2_2c20
    );
    // rorv x30, x1, x2
    assert_eq!(
        word(|b| emitter::rorv(b, true, regs::X30, regs::X1, regs::X2)),
        0x9ac2_2c3e
    );
}

#[test]
fn test_bitfield_raw() {
    // ubfm x0, x1, #3, #10
    assert_eq!(
        word(|b| emitter::ubfm(b, true, regs::X0, regs::X1, 3, 10)),
        0xd343_2820
    );
    // ubfm w0, w1, #3, #10
    assert_eq!(
        word(|b| emitter::ubfm(b, false, regs::X0, regs::X1, 3, 10)),
        0x5303_2820
    );
    // ubfm x30, x1, #63, #62
    assert_eq!(
        word(|b| emitter::ubfm(b, true, regs::X30, regs::X1, 63, 62)),
        0xd37f_f83e
    );
    // sbfm x0, x1, #3, #10
    assert_eq!(
        word(|b| emitter::sbfm(b, true, regs::X0, regs::X1, 3, 10)),
        0x9343_2820
    );
    // sbfm w0, w1, #3, #10
    assert_eq!(
        word(|b| emitter::sbfm(b, false, regs::X0, regs::X1, 3, 10)),
        0x1303_2820
    );
    // bfm x0, x1, #3, #10
    assert_eq!(
        word(|b| emitter::bfm(b, true, regs::X0, regs::X1, 3, 10)),
        0xb343_2820
    );
    // bfm w0, w1, #3, #10
    assert_eq!(
        word(|b| emitter::bfm(b, false, regs::X0, regs::X1, 3, 10)),
        0x3303_2820
    );
}

#[test]
fn test_ubfx_sbfx() {
    // ubfx x0, x1, #0, #1
    assert_eq!(
        word(|b| emitter::ubfx(b, true, regs::X0, regs::X1, 0, 1)),
        0xd340_0020
    );
    // ubfx x0, x1, #8, #16
    assert_eq!(
        word(|b| emitter::ubfx(b, true, regs::X0, regs::X1, 8, 16)),
        0xd348_5c20
    );
    // ubfx x0, x1, #0, #64
    assert_eq!(
        word(|b| emitter::ubfx(b, true, regs::X0, regs::X1, 0, 64)),
        0xd340_fc20
    );
    // ubfx x0, x1, #63, #1
    assert_eq!(
        word(|b| emitter::ubfx(b, true, regs::X0, regs::X1, 63, 1)),
        0xd37f_fc20
    );
    // ubfx w0, w1, #0, #1
    assert_eq!(
        word(|b| emitter::ubfx(b, false, regs::X0, regs::X1, 0, 1)),
        0x5300_0020
    );
    // ubfx w0, w1, #4, #12
    assert_eq!(
        word(|b| emitter::ubfx(b, false, regs::X0, regs::X1, 4, 12)),
        0x5304_3c20
    );
    // ubfx w0, w1, #0, #32
    assert_eq!(
        word(|b| emitter::ubfx(b, false, regs::X0, regs::X1, 0, 32)),
        0x5300_7c20
    );
    // ubfx w0, w1, #31, #1
    assert_eq!(
        word(|b| emitter::ubfx(b, false, regs::X0, regs::X1, 31, 1)),
        0x531f_7c20
    );
    // sbfx x0, x1, #0, #1
    assert_eq!(
        word(|b| emitter::sbfx(b, true, regs::X0, regs::X1, 0, 1)),
        0x9340_0020
    );
    // sbfx x0, x1, #8, #16
    assert_eq!(
        word(|b| emitter::sbfx(b, true, regs::X0, regs::X1, 8, 16)),
        0x9348_5c20
    );
    // sbfx x0, x1, #0, #64
    assert_eq!(
        word(|b| emitter::sbfx(b, true, regs::X0, regs::X1, 0, 64)),
        0x9340_fc20
    );
    // sbfx x0, x1, #63, #1
    assert_eq!(
        word(|b| emitter::sbfx(b, true, regs::X0, regs::X1, 63, 1)),
        0x937f_fc20
    );
    // sbfx w0, w1, #0, #1
    assert_eq!(
        word(|b| emitter::sbfx(b, false, regs::X0, regs::X1, 0, 1)),
        0x1300_0020
    );
    // sbfx w0, w1, #4, #12
    assert_eq!(
        word(|b| emitter::sbfx(b, false, regs::X0, regs::X1, 4, 12)),
        0x1304_3c20
    );
    // sbfx w0, w1, #0, #32
    assert_eq!(
        word(|b| emitter::sbfx(b, false, regs::X0, regs::X1, 0, 32)),
        0x1300_7c20
    );
    // sbfx w0, w1, #31, #1
    assert_eq!(
        word(|b| emitter::sbfx(b, false, regs::X0, regs::X1, 31, 1)),
        0x131f_7c20
    );
}

#[test]
fn test_bfxil() {
    // bfxil x0, x1, #0, #1
    assert_eq!(
        word(|b| emitter::bfxil(b, true, regs::X0, regs::X1, 0, 1)),
        0xb340_0020
    );
    // bfxil x0, x1, #8, #16
    assert_eq!(
        word(|b| emitter::bfxil(b, true, regs::X0, regs::X1, 8, 16)),
        0xb348_5c20
    );
    // bfxil x0, x1, #0, #64
    assert_eq!(
        word(|b| emitter::bfxil(b, true, regs::X0, regs::X1, 0, 64)),
        0xb340_fc20
    );
    // bfxil x0, x1, #63, #1
    assert_eq!(
        word(|b| emitter::bfxil(b, true, regs::X0, regs::X1, 63, 1)),
        0xb37f_fc20
    );
    // bfxil w0, w1, #0, #1
    assert_eq!(
        word(|b| emitter::bfxil(b, false, regs::X0, regs::X1, 0, 1)),
        0x3300_0020
    );
    // bfxil w0, w1, #4, #12
    assert_eq!(
        word(|b| emitter::bfxil(b, false, regs::X0, regs::X1, 4, 12)),
        0x3304_3c20
    );
    // bfxil w0, w1, #0, #32
    assert_eq!(
        word(|b| emitter::bfxil(b, false, regs::X0, regs::X1, 0, 32)),
        0x3300_7c20
    );
    // bfxil w0, w1, #31, #1
    assert_eq!(
        word(|b| emitter::bfxil(b, false, regs::X0, regs::X1, 31, 1)),
        0x331f_7c20
    );
}

#[test]
fn test_ubfiz_sbfiz_bfi() {
    // ubfiz x0, x1, #0, #1
    assert_eq!(
        word(|b| emitter::ubfiz(b, true, regs::X0, regs::X1, 0, 1)),
        0xd340_0020
    );
    // ubfiz x0, x1, #8, #16
    assert_eq!(
        word(|b| emitter::ubfiz(b, true, regs::X0, regs::X1, 8, 16)),
        0xd378_3c20
    );
    // ubfiz x0, x1, #0, #64
    assert_eq!(
        word(|b| emitter::ubfiz(b, true, regs::X0, regs::X1, 0, 64)),
        0xd340_fc20
    );
    // ubfiz x0, x1, #63, #1
    assert_eq!(
        word(|b| emitter::ubfiz(b, true, regs::X0, regs::X1, 63, 1)),
        0xd341_0020
    );
    // ubfiz w0, w1, #0, #1
    assert_eq!(
        word(|b| emitter::ubfiz(b, false, regs::X0, regs::X1, 0, 1)),
        0x5300_0020
    );
    // ubfiz w0, w1, #4, #12
    assert_eq!(
        word(|b| emitter::ubfiz(b, false, regs::X0, regs::X1, 4, 12)),
        0x531c_2c20
    );
    // ubfiz w0, w1, #0, #32
    assert_eq!(
        word(|b| emitter::ubfiz(b, false, regs::X0, regs::X1, 0, 32)),
        0x5300_7c20
    );
    // ubfiz w0, w1, #31, #1
    assert_eq!(
        word(|b| emitter::ubfiz(b, false, regs::X0, regs::X1, 31, 1)),
        0x5301_0020
    );
    // sbfiz x0, x1, #0, #1
    assert_eq!(
        word(|b| emitter::sbfiz(b, true, regs::X0, regs::X1, 0, 1)),
        0x9340_0020
    );
    // sbfiz x0, x1, #8, #16
    assert_eq!(
        word(|b| emitter::sbfiz(b, true, regs::X0, regs::X1, 8, 16)),
        0x9378_3c20
    );
    // sbfiz x0, x1, #0, #64
    assert_eq!(
        word(|b| emitter::sbfiz(b, true, regs::X0, regs::X1, 0, 64)),
        0x9340_fc20
    );
    // sbfiz x0, x1, #63, #1
    assert_eq!(
        word(|b| emitter::sbfiz(b, true, regs::X0, regs::X1, 63, 1)),
        0x9341_0020
    );
    // sbfiz w0, w1, #0, #1
    assert_eq!(
        word(|b| emitter::sbfiz(b, false, regs::X0, regs::X1, 0, 1)),
        0x1300_0020
    );
    // sbfiz w0, w1, #4, #12
    assert_eq!(
        word(|b| emitter::sbfiz(b, false, regs::X0, regs::X1, 4, 12)),
        0x131c_2c20
    );
    // sbfiz w0, w1, #0, #32
    assert_eq!(
        word(|b| emitter::sbfiz(b, false, regs::X0, regs::X1, 0, 32)),
        0x1300_7c20
    );
    // sbfiz w0, w1, #31, #1
    assert_eq!(
        word(|b| emitter::sbfiz(b, false, regs::X0, regs::X1, 31, 1)),
        0x1301_0020
    );
    // bfi x0, x1, #0, #1
    assert_eq!(
        word(|b| emitter::bfi(b, true, regs::X0, regs::X1, 0, 1)),
        0xb340_0020
    );
    // bfi x0, x1, #8, #16
    assert_eq!(
        word(|b| emitter::bfi(b, true, regs::X0, regs::X1, 8, 16)),
        0xb378_3c20
    );
    // bfi x0, x1, #0, #64
    assert_eq!(
        word(|b| emitter::bfi(b, true, regs::X0, regs::X1, 0, 64)),
        0xb340_fc20
    );
    // bfi x0, x1, #63, #1
    assert_eq!(
        word(|b| emitter::bfi(b, true, regs::X0, regs::X1, 63, 1)),
        0xb341_0020
    );
    // bfi w0, w1, #0, #1
    assert_eq!(
        word(|b| emitter::bfi(b, false, regs::X0, regs::X1, 0, 1)),
        0x3300_0020
    );
    // bfi w0, w1, #4, #12
    assert_eq!(
        word(|b| emitter::bfi(b, false, regs::X0, regs::X1, 4, 12)),
        0x331c_2c20
    );
    // bfi w0, w1, #0, #32
    assert_eq!(
        word(|b| emitter::bfi(b, false, regs::X0, regs::X1, 0, 32)),
        0x3300_7c20
    );
    // bfi w0, w1, #31, #1
    assert_eq!(
        word(|b| emitter::bfi(b, false, regs::X0, regs::X1, 31, 1)),
        0x3301_0020
    );
}

#[test]
fn test_shift_imm() {
    // lsl x0, x1, #0
    assert_eq!(
        word(|b| emitter::lsl_imm(b, true, regs::X0, regs::X1, 0)),
        0xd340_fc20
    );
    // lsl x0, x1, #1
    assert_eq!(
        word(|b| emitter::lsl_imm(b, true, regs::X0, regs::X1, 1)),
        0xd37f_f820
    );
    // lsl x0, x1, #63
    assert_eq!(
        word(|b| emitter::lsl_imm(b, true, regs::X0, regs::X1, 63)),
        0xd341_0020
    );
    // lsl w0, w1, #0
    assert_eq!(
        word(|b| emitter::lsl_imm(b, false, regs::X0, regs::X1, 0)),
        0x5300_7c20
    );
    // lsl w0, w1, #1
    assert_eq!(
        word(|b| emitter::lsl_imm(b, false, regs::X0, regs::X1, 1)),
        0x531f_7820
    );
    // lsl w0, w1, #31
    assert_eq!(
        word(|b| emitter::lsl_imm(b, false, regs::X0, regs::X1, 31)),
        0x5301_0020
    );
    // lsr x0, x1, #0
    assert_eq!(
        word(|b| emitter::lsr_imm(b, true, regs::X0, regs::X1, 0)),
        0xd340_fc20
    );
    // lsr x0, x1, #1
    assert_eq!(
        word(|b| emitter::lsr_imm(b, true, regs::X0, regs::X1, 1)),
        0xd341_fc20
    );
    // lsr x0, x1, #63
    assert_eq!(
        word(|b| emitter::lsr_imm(b, true, regs::X0, regs::X1, 63)),
        0xd37f_fc20
    );
    // lsr w0, w1, #0
    assert_eq!(
        word(|b| emitter::lsr_imm(b, false, regs::X0, regs::X1, 0)),
        0x5300_7c20
    );
    // lsr w0, w1, #1
    assert_eq!(
        word(|b| emitter::lsr_imm(b, false, regs::X0, regs::X1, 1)),
        0x5301_7c20
    );
    // lsr w0, w1, #31
    assert_eq!(
        word(|b| emitter::lsr_imm(b, false, regs::X0, regs::X1, 31)),
        0x531f_7c20
    );
    // asr x0, x1, #0
    assert_eq!(
        word(|b| emitter::asr_imm(b, true, regs::X0, regs::X1, 0)),
        0x9340_fc20
    );
    // asr x0, x1, #1
    assert_eq!(
        word(|b| emitter::asr_imm(b, true, regs::X0, regs::X1, 1)),
        0x9341_fc20
    );
    // asr x0, x1, #63
    assert_eq!(
        word(|b| emitter::asr_imm(b, true, regs::X0, regs::X1, 63)),
        0x937f_fc20
    );
    // asr w0, w1, #0
    assert_eq!(
        word(|b| emitter::asr_imm(b, false, regs::X0, regs::X1, 0)),
        0x1300_7c20
    );
    // asr w0, w1, #1
    assert_eq!(
        word(|b| emitter::asr_imm(b, false, regs::X0, regs::X1, 1)),
        0x1301_7c20
    );
    // asr w0, w1, #31
    assert_eq!(
        word(|b| emitter::asr_imm(b, false, regs::X0, regs::X1, 31)),
        0x131f_7c20
    );
}

#[test]
fn test_extr_ror_imm() {
    // extr x0, x1, x2, #0
    assert_eq!(
        word(|b| emitter::extr(b, true, regs::X0, regs::X1, regs::X2, 0)),
        0x93c2_0020
    );
    // extr x0, x1, x2, #63
    assert_eq!(
        word(|b| emitter::extr(b, true, regs::X0, regs::X1, regs::X2, 63)),
        0x93c2_fc20
    );
    // extr x30, x1, x2, #32
    assert_eq!(
        word(|b| emitter::extr(b, true, regs::X30, regs::X1, regs::X2, 32)),
        0x93c2_803e
    );
    // extr w0, w1, w2, #0
    assert_eq!(
        word(|b| emitter::extr(b, false, regs::X0, regs::X1, regs::X2, 0)),
        0x1382_0020
    );
    // extr w0, w1, w2, #31
    assert_eq!(
        word(|b| emitter::extr(b, false, regs::X0, regs::X1, regs::X2, 31)),
        0x1382_7c20
    );
    // ror x0, x1, #0
    assert_eq!(
        word(|b| emitter::ror_imm(b, true, regs::X0, regs::X1, 0)),
        0x93c1_0020
    );
    // ror x0, x1, #1
    assert_eq!(
        word(|b| emitter::ror_imm(b, true, regs::X0, regs::X1, 1)),
        0x93c1_0420
    );
    // ror x0, x1, #63
    assert_eq!(
        word(|b| emitter::ror_imm(b, true, regs::X0, regs::X1, 63)),
        0x93c1_fc20
    );
    // ror w0, w1, #0
    assert_eq!(
        word(|b| emitter::ror_imm(b, false, regs::X0, regs::X1, 0)),
        0x1381_0020
    );
    // ror w0, w1, #1
    assert_eq!(
        word(|b| emitter::ror_imm(b, false, regs::X0, regs::X1, 1)),
        0x1381_0420
    );
    // ror w0, w1, #31
    assert_eq!(
        word(|b| emitter::ror_imm(b, false, regs::X0, regs::X1, 31)),
        0x1381_7c20
    );
}

#[test]
fn test_clz_rbit_rev() {
    // clz x0, x1
    assert_eq!(
        word(|b| emitter::clz(b, true, regs::X0, regs::X1)),
        0xdac0_1020
    );
    // clz w0, w1
    assert_eq!(
        word(|b| emitter::clz(b, false, regs::X0, regs::X1)),
        0x5ac0_1020
    );
    // clz x30, x1
    assert_eq!(
        word(|b| emitter::clz(b, true, regs::X30, regs::X1)),
        0xdac0_103e
    );
    // rbit x0, x1
    assert_eq!(
        word(|b| emitter::rbit(b, true, regs::X0, regs::X1)),
        0xdac0_0020
    );
    // rbit w0, w1
    assert_eq!(
        word(|b| emitter::rbit(b, false, regs::X0, regs::X1)),
        0x5ac0_0020
    );
    // rev16 x0, x1
    assert_eq!(
        word(|b| emitter::rev16(b, true, regs::X0, regs::X1)),
        0xdac0_0420
    );
    // rev16 w0, w1
    assert_eq!(
        word(|b| emitter::rev16(b, false, regs::X0, regs::X1)),
        0x5ac0_0420
    );
    // rev32 x0, x1
    assert_eq!(word(|b| emitter::rev32(b, regs::X0, regs::X1)), 0xdac0_0820);
    // rev32 x30, x1
    assert_eq!(
        word(|b| emitter::rev32(b, regs::X30, regs::X1)),
        0xdac0_083e
    );
    // rev x0, x1
    assert_eq!(
        word(|b| emitter::rev(b, true, regs::X0, regs::X1)),
        0xdac0_0c20
    );
    // rev w0, w1
    assert_eq!(
        word(|b| emitter::rev(b, false, regs::X0, regs::X1)),
        0x5ac0_0820
    );
}

#[test]
fn test_sxt_uxt() {
    // sxtb x0, w1
    assert_eq!(
        word(|b| emitter::sxtb(b, true, regs::X0, regs::X1)),
        0x9340_1c20
    );
    // sxtb w0, w1
    assert_eq!(
        word(|b| emitter::sxtb(b, false, regs::X0, regs::X1)),
        0x1300_1c20
    );
    // sxth x0, w1
    assert_eq!(
        word(|b| emitter::sxth(b, true, regs::X0, regs::X1)),
        0x9340_3c20
    );
    // sxth w0, w1
    assert_eq!(
        word(|b| emitter::sxth(b, false, regs::X0, regs::X1)),
        0x1300_3c20
    );
    // sxtw x0, w1
    assert_eq!(word(|b| emitter::sxtw(b, regs::X0, regs::X1)), 0x9340_7c20);
    // uxtb w0, w1
    assert_eq!(word(|b| emitter::uxtb(b, regs::X0, regs::X1)), 0x5300_1c20);
    // uxth w0, w1
    assert_eq!(word(|b| emitter::uxth(b, regs::X0, regs::X1)), 0x5300_3c20);
    // uxtw x0, w1
    assert_eq!(word(|b| emitter::uxtw(b, regs::X0, regs::X1)), 0xd340_7c20);
}

#[test]
fn test_csel_csinc_csinv_csneg() {
    use emitter::Cond;

    // csel x0, x1, x2, eq
    assert_eq!(
        word(|b| emitter::csel(
            b,
            true,
            regs::X0,
            regs::X1,
            regs::X2,
            Cond::Eq
        )),
        0x9a82_0020
    );
    // csel w0, w1, w2, ne
    assert_eq!(
        word(|b| emitter::csel(
            b,
            false,
            regs::X0,
            regs::X1,
            regs::X2,
            Cond::Ne
        )),
        0x1a82_1020
    );
    // csinc x3, x4, x5, ge
    assert_eq!(
        word(|b| emitter::csinc(
            b,
            true,
            regs::X3,
            regs::X4,
            regs::X5,
            Cond::Ge
        )),
        0x9a85_a483
    );
    // csinv x6, x7, x8, lt
    assert_eq!(
        word(|b| emitter::csinv(
            b,
            true,
            regs::X6,
            regs::X7,
            regs::X8,
            Cond::Lt
        )),
        0xda88_b0e6
    );
    // csneg x9, x10, x11, al
    assert_eq!(
        word(|b| emitter::csneg(
            b,
            true,
            regs::X9,
            regs::X10,
            regs::X11,
            Cond::Al
        )),
        0xda8b_e549
    );
}

#[test]
fn test_cset_csetm_cinc_cneg() {
    use emitter::Cond;

    // cset x12, eq
    assert_eq!(
        word(|b| emitter::cset(b, true, regs::X12, Cond::Eq)),
        0x9a9f_17ec
    );
    // cset w13, ne
    assert_eq!(
        word(|b| emitter::cset(b, false, regs::X13, Cond::Ne)),
        0x1a9f_07ed
    );
    // csetm x14, ge
    assert_eq!(
        word(|b| emitter::csetm(b, true, regs::X14, Cond::Ge)),
        0xda9f_b3ee
    );
    // csetm w15, lt
    assert_eq!(
        word(|b| emitter::csetm(b, false, regs::X15, Cond::Lt)),
        0x5a9f_a3ef
    );
    // cinc x16, x17, eq
    assert_eq!(
        word(|b| emitter::cinc(b, true, regs::X16, regs::X17, Cond::Eq)),
        0x9a91_1630
    );
    // cinc w18, w19, ne
    assert_eq!(
        word(|b| emitter::cinc(b, false, regs::X18, regs::X19, Cond::Ne)),
        0x1a93_0672
    );
    // cneg x20, x21, ge
    assert_eq!(
        word(|b| emitter::cneg(b, true, regs::X20, regs::X21, Cond::Ge)),
        0xda95_b6b4
    );
    // cneg w22, w23, lt
    assert_eq!(
        word(|b| emitter::cneg(b, false, regs::X22, regs::X23, Cond::Lt)),
        0x5a97_a6f6
    );
}

#[test]
fn test_cmp_cmn_tst_aliases() {
    // cmp x0, x1
    assert_eq!(
        word(|b| emitter::cmp_reg(b, true, regs::X0, regs::X1)),
        0xeb01_001f
    );
    // cmp w2, w3
    assert_eq!(
        word(|b| emitter::cmp_reg(b, false, regs::X2, regs::X3)),
        0x6b03_005f
    );
    // cmp x4, #100
    assert_eq!(
        word(|b| emitter::cmp_imm(b, true, regs::X4, 100, false)),
        0xf101_909f
    );
    // cmp x5, #1, lsl #12
    assert_eq!(
        word(|b| emitter::cmp_imm(b, true, regs::X5, 1, true)),
        0xf140_04bf
    );
    // cmn x6, x7
    assert_eq!(
        word(|b| emitter::cmn_reg(b, true, regs::X6, regs::X7)),
        0xab07_00df
    );
    // cmn w8, w9
    assert_eq!(
        word(|b| emitter::cmn_reg(b, false, regs::X8, regs::X9)),
        0x2b09_011f
    );
    // cmn x10, #50
    assert_eq!(
        word(|b| emitter::cmn_imm(b, true, regs::X10, 50, false)),
        0xb100_c95f
    );
    // cmn x11, #2, lsl #12
    assert_eq!(
        word(|b| emitter::cmn_imm(b, true, regs::X11, 2, true)),
        0xb140_097f
    );
    // tst x12, x13
    assert_eq!(
        word(|b| emitter::tst_reg(b, true, regs::X12, regs::X13)),
        0xea0d_019f
    );
    // tst w14, w15
    assert_eq!(
        word(|b| emitter::tst_reg(b, false, regs::X14, regs::X15)),
        0x6a0f_01df
    );
}

#[test]
fn test_adc_sbc_and_carry_helpers() {
    // adc x0, x1, x2
    assert_eq!(
        word(|b| emitter::adc(b, true, regs::X0, regs::X1, regs::X2)),
        0x9a02_0020
    );
    // adc w3, w4, w5
    assert_eq!(
        word(|b| emitter::adc(b, false, regs::X3, regs::X4, regs::X5)),
        0x1a05_0083
    );
    // adcs x6, x7, x8
    assert_eq!(
        word(|b| emitter::adcs(b, true, regs::X6, regs::X7, regs::X8)),
        0xba08_00e6
    );
    // adcs w9, w10, w11
    assert_eq!(
        word(|b| emitter::adcs(b, false, regs::X9, regs::X10, regs::X11)),
        0x3a0b_0149
    );
    // sbc x12, x13, x14
    assert_eq!(
        word(|b| emitter::sbc(b, true, regs::X12, regs::X13, regs::X14)),
        0xda0e_01ac
    );
    // sbc w15, w16, w17
    assert_eq!(
        word(|b| emitter::sbc(b, false, regs::X15, regs::X16, regs::X17)),
        0x5a11_020f
    );
    // sbcs x18, x19, x20
    assert_eq!(
        word(|b| emitter::sbcs(b, true, regs::X18, regs::X19, regs::X20)),
        0xfa14_0272
    );
    // sbcs w21, w22, w23
    assert_eq!(
        word(|b| emitter::sbcs(b, false, regs::X21, regs::X22, regs::X23)),
        0x7a17_02d5
    );
    // set_carry: cmp xzr, xzr, leaves C = 1
    assert_eq!(word(|b| emitter::set_carry(b)), 0xeb1f_03ff);
    // clear_carry: cmn xzr, xzr, leaves C = 0
    assert_eq!(word(|b| emitter::clear_carry(b)), 0xab1f_03ff);
}

#[test]
fn test_b() {
    // b . + 0
    assert_eq!(word(|b| emitter::b(b, 0)), 0x1400_0000);
    // b . + 4
    assert_eq!(word(|b| emitter::b(b, 1)), 0x1400_0001);
    // b . - 4
    assert_eq!(word(|b| emitter::b(b, -1)), 0x17ff_ffff);
    // b . + 134217724 (max positive imm26)
    assert_eq!(word(|b| emitter::b(b, 33_554_431)), 0x15ff_ffff);
    // b . - 134217728 (min negative imm26)
    assert_eq!(word(|b| emitter::b(b, -33_554_432)), 0x1600_0000);
}

#[test]
fn test_bl() {
    // bl . + 0
    assert_eq!(word(|b| emitter::bl(b, 0)), 0x9400_0000);
    // bl . + 4
    assert_eq!(word(|b| emitter::bl(b, 1)), 0x9400_0001);
    // bl . - 4
    assert_eq!(word(|b| emitter::bl(b, -1)), 0x97ff_ffff);
    // bl . + 134217724 (max positive imm26)
    assert_eq!(word(|b| emitter::bl(b, 33_554_431)), 0x95ff_ffff);
    // bl . - 134217728 (min negative imm26)
    assert_eq!(word(|b| emitter::bl(b, -33_554_432)), 0x9600_0000);
}

#[test]
fn test_b_cond() {
    use emitter::Cond;
    // b.eq . + 0
    assert_eq!(word(|b| emitter::b_cond(b, Cond::Eq, 0)), 0x5400_0000);
    // b.eq . + 4
    assert_eq!(word(|b| emitter::b_cond(b, Cond::Eq, 1)), 0x5400_0020);
    // b.eq . - 4
    assert_eq!(word(|b| emitter::b_cond(b, Cond::Eq, -1)), 0x54ff_ffe0);
    // b.eq . + 1048572 (max positive imm19)
    assert_eq!(word(|b| emitter::b_cond(b, Cond::Eq, 262_143)), 0x547f_ffe0);
    // b.eq . - 1048576 (min negative imm19)
    assert_eq!(
        word(|b| emitter::b_cond(b, Cond::Eq, -262_144)),
        0x5480_0000
    );
    // b.ne . + 4
    assert_eq!(word(|b| emitter::b_cond(b, Cond::Ne, 1)), 0x5400_0021);
}

#[test]
fn test_cbz_cbnz() {
    // cbz x0, . + 0
    assert_eq!(word(|b| emitter::cbz(b, true, regs::X0, 0)), 0xb400_0000);
    // cbz x0, . + 4
    assert_eq!(word(|b| emitter::cbz(b, true, regs::X0, 1)), 0xb400_0020);
    // cbz x0, . - 4
    assert_eq!(word(|b| emitter::cbz(b, true, regs::X0, -1)), 0xb4ff_ffe0);
    // cbz x3, . + 1048572 (max positive imm19)
    assert_eq!(
        word(|b| emitter::cbz(b, true, regs::X3, 262_143)),
        0xb47f_ffe3
    );
    // cbz x3, . - 1048576 (min negative imm19)
    assert_eq!(
        word(|b| emitter::cbz(b, true, regs::X3, -262_144)),
        0xb480_0003
    );
    // cbz w7, . + 4
    assert_eq!(word(|b| emitter::cbz(b, false, regs::X7, 1)), 0x3400_0027);
    // cbnz x0, . + 0
    assert_eq!(word(|b| emitter::cbnz(b, true, regs::X0, 0)), 0xb500_0000);
    // cbnz x0, . + 4
    assert_eq!(word(|b| emitter::cbnz(b, true, regs::X0, 1)), 0xb500_0020);
    // cbnz x0, . - 4
    assert_eq!(word(|b| emitter::cbnz(b, true, regs::X0, -1)), 0xb5ff_ffe0);
    // cbnz x5, . + 1048572 (max positive imm19)
    assert_eq!(
        word(|b| emitter::cbnz(b, true, regs::X5, 262_143)),
        0xb57f_ffe5
    );
    // cbnz x5, . - 1048576 (min negative imm19)
    assert_eq!(
        word(|b| emitter::cbnz(b, true, regs::X5, -262_144)),
        0xb580_0005
    );
    // cbnz w9, . + 4
    assert_eq!(word(|b| emitter::cbnz(b, false, regs::X9, 1)), 0x3500_0029);
}

#[test]
fn test_tbz_tbnz() {
    // tbz x2, #0, . + 0
    assert_eq!(word(|b| emitter::tbz(b, regs::X2, 0, 0)), 0x3600_0002);
    // tbz x2, #0, . + 4
    assert_eq!(word(|b| emitter::tbz(b, regs::X2, 0, 1)), 0x3600_0022);
    // tbz x2, #0, . - 4
    assert_eq!(word(|b| emitter::tbz(b, regs::X2, 0, -1)), 0x3607_ffe2);
    // tbz x4, #31, . + 32764 (max positive imm14)
    assert_eq!(word(|b| emitter::tbz(b, regs::X4, 31, 8191)), 0x36fb_ffe4);
    // tbz x6, #63, . - 32768 (min negative imm14)
    assert_eq!(word(|b| emitter::tbz(b, regs::X6, 63, -8192)), 0xb6fc_0006);
    // tbnz x2, #0, . + 0
    assert_eq!(word(|b| emitter::tbnz(b, regs::X2, 0, 0)), 0x3700_0002);
    // tbnz x2, #0, . + 4
    assert_eq!(word(|b| emitter::tbnz(b, regs::X2, 0, 1)), 0x3700_0022);
    // tbnz x2, #0, . - 4
    assert_eq!(word(|b| emitter::tbnz(b, regs::X2, 0, -1)), 0x3707_ffe2);
    // tbnz x4, #31, . + 32764 (max positive imm14)
    assert_eq!(word(|b| emitter::tbnz(b, regs::X4, 31, 8191)), 0x37fb_ffe4);
    // tbnz x6, #63, . - 32768 (min negative imm14)
    assert_eq!(word(|b| emitter::tbnz(b, regs::X6, 63, -8192)), 0xb7fc_0006);
}

#[test]
fn test_branch_register_forms() {
    // br x0
    assert_eq!(word(|b| emitter::br(b, regs::X0)), 0xd61f_0000);
    // br x5
    assert_eq!(word(|b| emitter::br(b, regs::X5)), 0xd61f_00a0);
    // blr x0
    assert_eq!(word(|b| emitter::blr(b, regs::X0)), 0xd63f_0000);
    // blr x7
    assert_eq!(word(|b| emitter::blr(b, regs::X7)), 0xd63f_00e0);
    // ret
    assert_eq!(word(|b| emitter::ret(b, regs::X30)), 0xd65f_03c0);
    // ret x9
    assert_eq!(word(|b| emitter::ret(b, regs::X9)), 0xd65f_0120);
    // ret_lr: ret with the implicit x30 operand
    assert_eq!(word(|b| emitter::ret_lr(b)), 0xd65f_03c0);
    // nop
    assert_eq!(word(|b| emitter::nop(b)), 0xd503_201f);
}

#[test]
fn test_branch_range() {
    use emitter::BranchKind;
    assert_eq!(
        emitter::branch_range(BranchKind::Imm26),
        (-134_217_728, 134_217_724)
    );
    assert_eq!(
        emitter::branch_range(BranchKind::Imm19),
        (-1_048_576, 1_048_572)
    );
    assert_eq!(emitter::branch_range(BranchKind::Imm14), (-32_768, 32_764));
}

#[test]
fn test_patch_branch_round_trip() {
    use emitter::BranchKind;

    // Imm26 (B): emit a placeholder, surrounded by NOPs, then patch
    // it to the same +134217724 displacement used in test_b, and
    // check the NOPs around it are untouched.
    let ws = words(|b| {
        emitter::nop(b);
        emitter::b(b, 0);
        emitter::nop(b);
        emitter::patch_branch(b, 4, BranchKind::Imm26, 4 + 134_217_724);
    });
    assert_eq!(ws, [0xd503_201f, 0x15ff_ffff, 0xd503_201f]);

    // Imm19 (CBZ): patch to the +1048572 displacement used in
    // test_cbz_cbnz, checking neighboring NOPs stay untouched.
    let ws = words(|b| {
        emitter::nop(b);
        emitter::cbz(b, true, regs::X3, 0);
        emitter::nop(b);
        emitter::patch_branch(b, 4, BranchKind::Imm19, 4 + 1_048_572);
    });
    assert_eq!(ws, [0xd503_201f, 0xb47f_ffe3, 0xd503_201f]);

    // Imm14 (TBNZ): patch to the +32764 displacement used in
    // test_tbz_tbnz, checking neighboring NOPs stay untouched.
    let ws = words(|b| {
        emitter::nop(b);
        emitter::tbnz(b, regs::X4, 31, 0);
        emitter::nop(b);
        emitter::patch_branch(b, 4, BranchKind::Imm14, 4 + 32_764);
    });
    assert_eq!(ws, [0xd503_201f, 0x37fb_ffe4, 0xd503_201f]);
}

#[test]
fn test_ldr_str_uimm() {
    use emitter::MemSize;

    // ldrb w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldr(b, MemSize::B, regs::X0, regs::X1, 0);
        }),
        0x3940_0020
    );
    // ldrb w0, [x1, #4095]: maximum encodable byte offset
    assert_eq!(
        word(|b| {
            emitter::ldr(b, MemSize::B, regs::X0, regs::X1, 4095);
        }),
        0x397f_fc20
    );
    // strb w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::str_(b, MemSize::B, regs::X0, regs::X1, 0);
        }),
        0x3900_0020
    );
    // strb w0, [x1, #4095]
    assert_eq!(
        word(|b| {
            emitter::str_(b, MemSize::B, regs::X0, regs::X1, 4095);
        }),
        0x393f_fc20
    );
    // ldrh w0, [x1, #8190]: maximum encodable halfword offset
    assert_eq!(
        word(|b| {
            emitter::ldr(b, MemSize::H, regs::X0, regs::X1, 8190);
        }),
        0x797f_fc20
    );
    // strh w0, [x1, #8190]
    assert_eq!(
        word(|b| {
            emitter::str_(b, MemSize::H, regs::X0, regs::X1, 8190);
        }),
        0x793f_fc20
    );
    // ldr w0, [x1, #16380]: maximum encodable word offset
    assert_eq!(
        word(|b| {
            emitter::ldr(b, MemSize::W, regs::X0, regs::X1, 16380);
        }),
        0xb97f_fc20
    );
    // str w0, [x1, #16380]
    assert_eq!(
        word(|b| {
            emitter::str_(b, MemSize::W, regs::X0, regs::X1, 16380);
        }),
        0xb93f_fc20
    );
    // ldr x0, [x1, #32760]: maximum encodable doubleword offset
    assert_eq!(
        word(|b| {
            emitter::ldr(b, MemSize::X, regs::X0, regs::X1, 32760);
        }),
        0xf97f_fc20
    );
    // str x0, [x1, #32760]
    assert_eq!(
        word(|b| {
            emitter::str_(b, MemSize::X, regs::X0, regs::X1, 32760);
        }),
        0xf93f_fc20
    );
}

#[test]
fn test_ldr_str_uimm_unencodable() {
    use emitter::MemSize;

    let mut buf = CodeBuffer::new(4096).unwrap();
    // One past the maximum byte offset.
    assert!(!emitter::ldr(
        &mut buf,
        MemSize::B,
        regs::X0,
        regs::X1,
        4096
    ));
    // Not a multiple of the halfword access width.
    assert!(!emitter::ldr(&mut buf, MemSize::H, regs::X0, regs::X1, 1));
    // One past the maximum doubleword offset.
    assert!(!emitter::str_(
        &mut buf,
        MemSize::X,
        regs::X0,
        regs::X1,
        32768
    ));
    assert_eq!(buf.offset(), 0);
}

#[test]
fn test_ldrs_uimm() {
    use emitter::MemSize;

    // ldrsb w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::B, false, regs::X0, regs::X1, 0);
        }),
        0x39c0_0020
    );
    // ldrsb w0, [x1, #4095]
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::B, false, regs::X0, regs::X1, 4095);
        }),
        0x39ff_fc20
    );
    // ldrsb x0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::B, true, regs::X0, regs::X1, 0);
        }),
        0x3980_0020
    );
    // ldrsb x0, [x1, #4095]
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::B, true, regs::X0, regs::X1, 4095);
        }),
        0x39bf_fc20
    );
    // ldrsh w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::H, false, regs::X0, regs::X1, 0);
        }),
        0x79c0_0020
    );
    // ldrsh w0, [x1, #8190]
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::H, false, regs::X0, regs::X1, 8190);
        }),
        0x79ff_fc20
    );
    // ldrsh x0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::H, true, regs::X0, regs::X1, 0);
        }),
        0x7980_0020
    );
    // ldrsh x0, [x1, #8190]
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::H, true, regs::X0, regs::X1, 8190);
        }),
        0x79bf_fc20
    );
    // ldrsw x0, [x1]: LDRSW only has the 64-bit form.
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::W, true, regs::X0, regs::X1, 0);
        }),
        0xb980_0020
    );
    // ldrsw x0, [x1, #16380]
    assert_eq!(
        word(|b| {
            emitter::ldrs(b, MemSize::W, true, regs::X0, regs::X1, 16380);
        }),
        0xb9bf_fc20
    );
}

#[test]
fn test_ldur_stur() {
    use emitter::MemSize;

    // ldurb w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldur(b, MemSize::B, regs::X0, regs::X1, 0);
        }),
        0x3840_0020
    );
    // ldurb w0, [x1, #255]: maximum encodable unscaled offset
    assert_eq!(
        word(|b| {
            emitter::ldur(b, MemSize::B, regs::X0, regs::X1, 255);
        }),
        0x384f_f020
    );
    // ldurb w0, [x1, #-256]: minimum encodable unscaled offset
    assert_eq!(
        word(|b| {
            emitter::ldur(b, MemSize::B, regs::X0, regs::X1, -256);
        }),
        0x3850_0020
    );
    // sturb w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::stur(b, MemSize::B, regs::X0, regs::X1, 0);
        }),
        0x3800_0020
    );
    // sturb w0, [x1, #255]
    assert_eq!(
        word(|b| {
            emitter::stur(b, MemSize::B, regs::X0, regs::X1, 255);
        }),
        0x380f_f020
    );
    // ldurh w0, [x1, #255]
    assert_eq!(
        word(|b| {
            emitter::ldur(b, MemSize::H, regs::X0, regs::X1, 255);
        }),
        0x784f_f020
    );
    // sturh w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::stur(b, MemSize::H, regs::X0, regs::X1, 0);
        }),
        0x7800_0020
    );
    // ldur w0, [x1, #-256]
    assert_eq!(
        word(|b| {
            emitter::ldur(b, MemSize::W, regs::X0, regs::X1, -256);
        }),
        0xb850_0020
    );
    // stur w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::stur(b, MemSize::W, regs::X0, regs::X1, 0);
        }),
        0xb800_0020
    );
    // ldur x0, [x1, #255]
    assert_eq!(
        word(|b| {
            emitter::ldur(b, MemSize::X, regs::X0, regs::X1, 255);
        }),
        0xf84f_f020
    );
    // stur x0, [x1, #-256]
    assert_eq!(
        word(|b| {
            emitter::stur(b, MemSize::X, regs::X0, regs::X1, -256);
        }),
        0xf810_0020
    );
}

#[test]
fn test_ldur_stur_unencodable() {
    use emitter::MemSize;

    let mut buf = CodeBuffer::new(4096).unwrap();
    // One past the maximum unscaled offset.
    assert!(!emitter::ldur(
        &mut buf,
        MemSize::X,
        regs::X0,
        regs::X1,
        256
    ));
    // One past the minimum unscaled offset.
    assert!(!emitter::stur(
        &mut buf,
        MemSize::X,
        regs::X0,
        regs::X1,
        -257
    ));
    assert_eq!(buf.offset(), 0);
}

#[test]
fn test_ldurs_unscaled() {
    use emitter::MemSize;

    // ldursb w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldurs(b, MemSize::B, false, regs::X0, regs::X1, 0);
        }),
        0x38c0_0020
    );
    // ldursb x0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldurs(b, MemSize::B, true, regs::X0, regs::X1, 0);
        }),
        0x3880_0020
    );
    // ldursh w0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldurs(b, MemSize::H, false, regs::X0, regs::X1, 0);
        }),
        0x78c0_0020
    );
    // ldursh x0, [x1]
    assert_eq!(
        word(|b| {
            emitter::ldurs(b, MemSize::H, true, regs::X0, regs::X1, 0);
        }),
        0x7880_0020
    );
    // ldursw x0, [x1]: LDURSW only has the 64-bit form.
    assert_eq!(
        word(|b| {
            emitter::ldurs(b, MemSize::W, true, regs::X0, regs::X1, 0);
        }),
        0xb880_0020
    );
}

#[test]
fn test_ldr_str_reg_offset() {
    use emitter::MemSize;

    // ldrb w0, [x1, x2]
    assert_eq!(
        word(|b| {
            emitter::ldr_reg(
                b,
                MemSize::B,
                regs::X0,
                regs::X1,
                regs::X2,
                false,
            );
        }),
        0x3862_6820
    );
    // strb w0, [x1, x2]
    assert_eq!(
        word(|b| {
            emitter::str_reg(
                b,
                MemSize::B,
                regs::X0,
                regs::X1,
                regs::X2,
                false,
            );
        }),
        0x3822_6820
    );
    // ldrh w0, [x1, x2]: no shift
    assert_eq!(
        word(|b| {
            emitter::ldr_reg(
                b,
                MemSize::H,
                regs::X0,
                regs::X1,
                regs::X2,
                false,
            );
        }),
        0x7862_6820
    );
    // ldrh w0, [x1, x2, lsl #1]: shifted by the access scale
    assert_eq!(
        word(|b| {
            emitter::ldr_reg(b, MemSize::H, regs::X0, regs::X1, regs::X2, true);
        }),
        0x7862_7820
    );
    // ldr w0, [x1, x2]
    assert_eq!(
        word(|b| {
            emitter::ldr_reg(
                b,
                MemSize::W,
                regs::X0,
                regs::X1,
                regs::X2,
                false,
            );
        }),
        0xb862_6820
    );
    // ldr w0, [x1, x2, lsl #2]
    assert_eq!(
        word(|b| {
            emitter::ldr_reg(b, MemSize::W, regs::X0, regs::X1, regs::X2, true);
        }),
        0xb862_7820
    );
    // str w0, [x1, x2]
    assert_eq!(
        word(|b| {
            emitter::str_reg(
                b,
                MemSize::W,
                regs::X0,
                regs::X1,
                regs::X2,
                false,
            );
        }),
        0xb822_6820
    );
    // ldr x0, [x1, x2]
    assert_eq!(
        word(|b| {
            emitter::ldr_reg(
                b,
                MemSize::X,
                regs::X0,
                regs::X1,
                regs::X2,
                false,
            );
        }),
        0xf862_6820
    );
    // ldr x0, [x1, x2, lsl #3]
    assert_eq!(
        word(|b| {
            emitter::ldr_reg(b, MemSize::X, regs::X0, regs::X1, regs::X2, true);
        }),
        0xf862_7820
    );
    // str x0, [x1, x2]
    assert_eq!(
        word(|b| {
            emitter::str_reg(
                b,
                MemSize::X,
                regs::X0,
                regs::X1,
                regs::X2,
                false,
            );
        }),
        0xf822_6820
    );
    // str x0, [x1, x2, lsl #3]
    assert_eq!(
        word(|b| {
            emitter::str_reg(b, MemSize::X, regs::X0, regs::X1, regs::X2, true);
        }),
        0xf822_7820
    );
}

#[test]
fn test_ldrs_reg_offset() {
    use emitter::MemSize;

    // ldrsb w0, [x1, x2]
    assert_eq!(
        word(|b| {
            emitter::ldrs_reg(
                b,
                MemSize::B,
                false,
                regs::X0,
                regs::X1,
                regs::X2,
                false,
            );
        }),
        0x38e2_6820
    );
    // ldrsb x0, [x1, x2]
    assert_eq!(
        word(|b| {
            emitter::ldrs_reg(
                b,
                MemSize::B,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                false,
            );
        }),
        0x38a2_6820
    );
    // ldrsh w0, [x1, x2, lsl #1]
    assert_eq!(
        word(|b| {
            emitter::ldrs_reg(
                b,
                MemSize::H,
                false,
                regs::X0,
                regs::X1,
                regs::X2,
                true,
            );
        }),
        0x78e2_7820
    );
    // ldrsh x0, [x1, x2, lsl #1]
    assert_eq!(
        word(|b| {
            emitter::ldrs_reg(
                b,
                MemSize::H,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                true,
            );
        }),
        0x78a2_7820
    );
    // ldrsw x0, [x1, x2, lsl #2]: LDRSW only has the 64-bit form.
    assert_eq!(
        word(|b| {
            emitter::ldrs_reg(
                b,
                MemSize::W,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                true,
            );
        }),
        0xb8a2_7820
    );
}

#[test]
fn test_stp_ldp() {
    use emitter::PairKind;

    // stp w0, w1, [x2]
    assert_eq!(
        word(|b| {
            emitter::stp(
                b,
                false,
                regs::X0,
                regs::X1,
                regs::X2,
                0,
                PairKind::SignedOffset,
            );
        }),
        0x2900_0440
    );
    // stp w0, w1, [x2, #252]: maximum encodable 32-bit offset
    assert_eq!(
        word(|b| {
            emitter::stp(
                b,
                false,
                regs::X0,
                regs::X1,
                regs::X2,
                252,
                PairKind::SignedOffset,
            );
        }),
        0x291f_8440
    );
    // stp w0, w1, [x2, #-256]: minimum encodable 32-bit offset
    assert_eq!(
        word(|b| {
            emitter::stp(
                b,
                false,
                regs::X0,
                regs::X1,
                regs::X2,
                -256,
                PairKind::SignedOffset,
            );
        }),
        0x2920_0440
    );
    // stp x0, x1, [x2]
    assert_eq!(
        word(|b| {
            emitter::stp(
                b,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                0,
                PairKind::SignedOffset,
            );
        }),
        0xa900_0440
    );
    // stp x0, x1, [x2, #504]: maximum encodable 64-bit offset
    assert_eq!(
        word(|b| {
            emitter::stp(
                b,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                504,
                PairKind::SignedOffset,
            );
        }),
        0xa91f_8440
    );
    // stp x0, x1, [x2, #-512]: minimum encodable 64-bit offset
    assert_eq!(
        word(|b| {
            emitter::stp(
                b,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                -512,
                PairKind::SignedOffset,
            );
        }),
        0xa920_0440
    );
    // ldp w0, w1, [x2]
    assert_eq!(
        word(|b| {
            emitter::ldp(
                b,
                false,
                regs::X0,
                regs::X1,
                regs::X2,
                0,
                PairKind::SignedOffset,
            );
        }),
        0x2940_0440
    );
    // ldp x0, x1, [x2]
    assert_eq!(
        word(|b| {
            emitter::ldp(
                b,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                0,
                PairKind::SignedOffset,
            );
        }),
        0xa940_0440
    );
    // stp x0, x1, [x2, #16]!: pre-index
    assert_eq!(
        word(|b| {
            emitter::stp(
                b,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                16,
                PairKind::PreIndex,
            );
        }),
        0xa981_0440
    );
    // ldp x0, x1, [x2], #-16: post-index, negative immediate
    assert_eq!(
        word(|b| {
            emitter::ldp(
                b,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                -16,
                PairKind::PostIndex,
            );
        }),
        0xa8ff_0440
    );
    // stp x0, x1, [x2, #-16]!: pre-index, negative immediate
    assert_eq!(
        word(|b| {
            emitter::stp(
                b,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                -16,
                PairKind::PreIndex,
            );
        }),
        0xa9bf_0440
    );
    // ldp x0, x1, [x2], #16: post-index
    assert_eq!(
        word(|b| {
            emitter::ldp(
                b,
                true,
                regs::X0,
                regs::X1,
                regs::X2,
                16,
                PairKind::PostIndex,
            );
        }),
        0xa8c1_0440
    );
}

#[test]
fn test_stp_ldp_unencodable() {
    use emitter::PairKind;

    let mut buf = CodeBuffer::new(4096).unwrap();
    // One past the maximum 32-bit scaled offset.
    assert!(!emitter::stp(
        &mut buf,
        false,
        regs::X0,
        regs::X1,
        regs::X2,
        256,
        PairKind::SignedOffset,
    ));
    // Not a multiple of the 64-bit access width.
    assert!(!emitter::ldp(
        &mut buf,
        true,
        regs::X0,
        regs::X1,
        regs::X2,
        4,
        PairKind::SignedOffset,
    ));
    assert_eq!(buf.offset(), 0);
}

#[test]
fn test_frame_prologue_epilogue() {
    use emitter::PairKind;

    // Backend prologue/epilogue frame sequence:
    //   stp x29, x30, [sp, #-16]!
    //   ldp x29, x30, [sp], #16
    let ws = words(|b| {
        emitter::stp(
            b,
            true,
            regs::FP,
            regs::LR,
            regs::SP,
            -16,
            PairKind::PreIndex,
        );
        emitter::ldp(
            b,
            true,
            regs::FP,
            regs::LR,
            regs::SP,
            16,
            PairKind::PostIndex,
        );
    });
    assert_eq!(ws, [0xa9bf_7bfd, 0xa8c1_7bfd]);
}

#[test]
fn test_dmb_isb() {
    use emitter::BarrierDomain;

    // dmb ish / dmb ishld / dmb ishst / isb, from .wp-logs/t39.s
    assert_eq!(word(|b| emitter::dmb(b, BarrierDomain::Ish)), 0xd503_3bbf);
    assert_eq!(word(|b| emitter::dmb(b, BarrierDomain::Ishld)), 0xd503_39bf);
    assert_eq!(word(|b| emitter::dmb(b, BarrierDomain::Ishst)), 0xd503_3abf);
    assert_eq!(word(|b| emitter::isb(b)), 0xd503_3fdf);
}

#[test]
fn test_fmov_scalar() {
    // fmov x0, d1 / fmov x3, d4 / fmov x30, d0
    assert_eq!(word(|b| emitter::fmov_d_to_x(b, regs::X0, 1)), 0x9e66_0020);
    assert_eq!(word(|b| emitter::fmov_d_to_x(b, regs::X3, 4)), 0x9e66_0083);
    assert_eq!(word(|b| emitter::fmov_d_to_x(b, regs::X30, 0)), 0x9e66_001e);
    // fmov d0, x1 / fmov d5, x6 / fmov d0, x30
    assert_eq!(word(|b| emitter::fmov_x_to_d(b, 0, regs::X1)), 0x9e67_0020);
    assert_eq!(word(|b| emitter::fmov_x_to_d(b, 5, regs::X6)), 0x9e67_00c5);
    assert_eq!(word(|b| emitter::fmov_x_to_d(b, 0, regs::X30)), 0x9e67_03c0);
}

#[test]
fn test_cnt_addv() {
    // cnt v0.8b, v1.8b / cnt v2.8b, v3.8b
    assert_eq!(word(|b| emitter::cnt_8b(b, 0, 1)), 0x0e20_5820);
    assert_eq!(word(|b| emitter::cnt_8b(b, 2, 3)), 0x0e20_5862);
    // addv b0, v1.8b / addv b2, v3.8b
    assert_eq!(word(|b| emitter::addv_b(b, 0, 1)), 0x0e31_b820);
    assert_eq!(word(|b| emitter::addv_b(b, 2, 3)), 0x0e31_b862);
}

#[test]
fn test_ldr_d_str_d() {
    // ldr d0, [x1] at offset 0
    assert_eq!(
        word(|b| {
            assert!(emitter::ldr_d(b, 0, regs::X1, 0));
        }),
        0xfd40_0020
    );
    // str d0, [x1] at offset 0
    assert_eq!(
        word(|b| {
            assert!(emitter::str_d(b, 0, regs::X1, 0));
        }),
        0xfd00_0020
    );
    // ldr d4, [x5, #32760]: the maximum encodable scaled
    // offset (imm12 == 0xfff).
    assert_eq!(
        word(|b| {
            assert!(emitter::ldr_d(b, 4, regs::X5, 32760));
        }),
        0xfd7f_fca4
    );
    // str d4, [x5, #32760]: same maximum offset.
    assert_eq!(
        word(|b| {
            assert!(emitter::str_d(b, 4, regs::X5, 32760));
        }),
        0xfd3f_fca4
    );
}

#[test]
fn test_ldr_d_str_d_unencodable() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    // Not a multiple of the 64-bit access width.
    assert!(!emitter::ldr_d(&mut buf, 0, regs::X1, 4));
    // One past the maximum 12-bit scaled offset (32760 + 8).
    assert!(!emitter::str_d(&mut buf, 0, regs::X1, 32768));
    assert_eq!(buf.offset(), 0);
}

#[test]
fn test_ctpop_sequence() {
    // The CtPop backend sequence for a 64-bit value in x1,
    // using VTMP0 (v31) as the scratch vector register:
    //   fmov d31, x1
    //   cnt v31.8b, v31.8b
    //   addv b31, v31.8b
    //   fmov x1, d31
    let ws = words(|b| {
        emitter::fmov_x_to_d(b, regs::VTMP0, regs::X1);
        emitter::cnt_8b(b, regs::VTMP0, regs::VTMP0);
        emitter::addv_b(b, regs::VTMP0, regs::VTMP0);
        emitter::fmov_d_to_x(b, regs::X1, regs::VTMP0);
    });
    assert_eq!(ws, [0x9e67_003f, 0x0e20_5bff, 0x0e31_bbff, 0x9e66_03e1]);
}
