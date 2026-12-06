//! AArch64 emitter word tests.  Expected words come from
//! clang (`clang -c --target=aarch64-linux-gnu`), see
//! `.wp-logs/t31.s`.

use machina_accel::aarch64::{emitter, regs};
use machina_accel::code_buffer::CodeBuffer;

fn word(f: impl FnOnce(&mut CodeBuffer)) -> u32 {
    let mut buf = CodeBuffer::new(4096).unwrap();
    f(&mut buf);
    buf.read_u32(0)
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
