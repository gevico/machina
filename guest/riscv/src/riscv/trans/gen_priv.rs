//! Privileged gen helpers: CSR read/write, priv exit.

use super::super::cpu::{
    FFLAGS_OFFSET, FRM_OFFSET, UCAUSE_OFFSET, UEPC_OFFSET, UIE_OFFSET,
    UIP_OFFSET, USCRATCH_OFFSET, USTATUS_OFFSET, UTVAL_OFFSET, UTVEC_OFFSET,
};
use super::super::fpu;
use super::super::RiscvDisasContext;
use machina_accel::ir::context::Context;
use machina_accel::ir::types::Type;
use machina_accel::ir::TempIdx;

// CSR numbers (user-level).
const CSR_USTATUS: i64 = 0x000;
const CSR_FFLAGS: i64 = 0x001;
const CSR_FRM: i64 = 0x002;
const CSR_FCSR: i64 = 0x003;
const CSR_UIE: i64 = 0x004;
const CSR_UTVEC: i64 = 0x005;
const CSR_VSTART: i64 = 0x008;
const CSR_USCRATCH: i64 = 0x040;
const CSR_UEPC: i64 = 0x041;
const CSR_UCAUSE: i64 = 0x042;
const CSR_UTVAL: i64 = 0x043;
const CSR_UIP: i64 = 0x044;
const CSR_SSTATUS: i64 = 0x100;
const CSR_SIE: i64 = 0x104;
const CSR_STVEC: i64 = 0x105;
const CSR_SCOUNTEREN: i64 = 0x106;
const CSR_SSCRATCH: i64 = 0x140;
const CSR_SEPC: i64 = 0x141;
const CSR_SCAUSE: i64 = 0x142;
const CSR_STVAL: i64 = 0x143;
const CSR_SIP: i64 = 0x144;
const CSR_MSTATUS: i64 = 0x300;
const CSR_MIE: i64 = 0x304;
const CSR_MTVEC: i64 = 0x305;
const CSR_MSCRATCH: i64 = 0x340;
const CSR_MEPC: i64 = 0x341;
const CSR_MCAUSE: i64 = 0x342;
const CSR_MTVAL: i64 = 0x343;
const CSR_MIP: i64 = 0x344;
const CSR_MINSTRET: i64 = 0xB02;
const CSR_MINSTRETH: i64 = 0xB82;
const CSR_CYCLE: i64 = 0xC00;
const CSR_TIME: i64 = 0xC01;
const CSR_INSTRET: i64 = 0xC02;

impl RiscvDisasContext {
    /// Emit a TB exit for privileged CSR access.
    /// PC is synced to the current instruction so the
    /// exec loop can re-decode and execute at runtime.
    pub(super) fn gen_priv_csr_exit(&mut self, ir: &mut Context) {
        use machina_accel::ir::tb::EXCP_RISCV_PRIV_CSR;
        let cur_pc = self.base.pc_next;
        let pc = ir.new_const(Type::I64, cur_pc);
        ir.gen_mov(Type::I64, self.pc, pc);
        ir.gen_exit_tb(EXCP_RISCV_PRIV_CSR);
        self.base.is_jmp = crate::DisasJumpType::NoReturn;
    }

    /// Generate a helper call for a known-legal hot CSR operation.
    /// Returns `true` if emitted inline, or `false` if delegated to
    /// `gen_priv_csr_exit` (for rare, trapping, or counter/PMP/SATP CSRs).
    pub(super) fn gen_csr_helper(
        &mut self,
        ir: &mut Context,
        csr: i64,
        rs1_val: TempIdx,
        rs1_idx: i64,
        funct3: u32,
        rd: i64,
    ) -> bool {
        let writes = csr_op_writes(funct3, rs1_idx);
        let inline_ok = match csr {
            CSR_SSTATUS | CSR_SIE | CSR_STVEC | CSR_SCOUNTEREN
            | CSR_SSCRATCH | CSR_SEPC | CSR_SCAUSE | CSR_STVAL | CSR_SIP => {
                self.tb_priv >= 1
            }
            CSR_MSTATUS | CSR_MIE | CSR_MTVEC | CSR_MSCRATCH | CSR_MEPC
            | CSR_MCAUSE | CSR_MTVAL | CSR_MIP => self.tb_priv >= 3,
            CSR_TIME => !writes && self.tb_priv >= 1,
            _ => false,
        };
        if !inline_ok {
            self.gen_priv_csr_exit(ir);
            return false;
        }
        // Sync PC so raise_exception has correct mepc.
        let cur_pc = self.base.pc_next;
        let pc = ir.new_const(Type::I64, cur_pc);
        ir.gen_mov(Type::I64, self.pc, pc);

        let csr_arg = ir.new_const(Type::I64, csr as u64);
        let rs1_arg = ir.new_const(Type::I64, rs1_idx as u64);
        let f3_arg = ir.new_const(Type::I64, funct3 as u64);
        let old = self.gen_helper_call_checked(
            ir,
            self.csr_helper,
            &[self.env, csr_arg, rs1_val, rs1_arg, f3_arg],
        );
        self.gen_set_gpr(ir, rd, old);

        // Advance PC past the CSR instruction (helper
        // synced PC to cur_pc for exception handling,
        // but on normal return we need next_pc).
        let next_pc = cur_pc + self.cur_insn_len as u64;
        let next = ir.new_const(Type::I64, next_pc);
        ir.gen_mov(Type::I64, self.pc, next);

        // Writes to vstart, sstatus, mstatus, or interrupt enable/pending CSRs
        // can invalidate TB-cached native RVV/FP assumptions or unmask pending
        // interrupts; end the TB so the exec loop re-probes live CSR state.
        // Clearing only SIE/SPIE via CSRRCI cannot unmask interrupts or change
        // FS/VS/SUM/MXR, so `local_irq_disable()` stays inside the TB.
        let sstatus_irq_disable_only =
            csr == CSR_SSTATUS && funct3 == 7 && (rs1_idx & !0x22) == 0;
        if writes
            && !sstatus_irq_disable_only
            && matches!(
                csr,
                CSR_VSTART
                    | CSR_SSTATUS
                    | CSR_MSTATUS
                    | CSR_SIE
                    | CSR_MIE
                    | CSR_SIP
                    | CSR_MIP
            )
        {
            self.tb_rvv_fast_sew = 0;
            if matches!(csr, CSR_SSTATUS | CSR_MSTATUS) {
                self.tb_fs = None;
                self.tb_vs = None;
            }
            ir.gen_exit_tb(machina_accel::ir::tb::TB_EXIT_NOCHAIN);
            self.base.is_jmp = crate::DisasJumpType::NoReturn;
        }
        true
    }

    pub(super) fn gen_csr_read(
        &self,
        ir: &mut Context,
        csr: i64,
    ) -> Option<TempIdx> {
        match csr {
            CSR_FFLAGS => {
                if self.use_native_fp {
                    ir.gen_fp_sync();
                }
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, FFLAGS_OFFSET);
                let mask = ir.new_const(Type::I64, fpu::FFLAGS_MASK);
                let out = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, out, v, mask);
                Some(out)
            }
            CSR_FRM => {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, FRM_OFFSET);
                let mask = ir.new_const(Type::I64, fpu::FRM_MASK);
                let out = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, out, v, mask);
                Some(out)
            }
            CSR_FCSR => {
                if self.use_native_fp {
                    ir.gen_fp_sync();
                }
                let fflags = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, fflags, self.env, FFLAGS_OFFSET);
                let fmask = ir.new_const(Type::I64, fpu::FFLAGS_MASK);
                ir.gen_and(Type::I64, fflags, fflags, fmask);
                let frm = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, frm, self.env, FRM_OFFSET);
                let rmask = ir.new_const(Type::I64, fpu::FRM_MASK);
                ir.gen_and(Type::I64, frm, frm, rmask);
                let shift = ir.new_const(Type::I64, 5);
                let frm_shift = ir.new_temp(Type::I64);
                ir.gen_shl(Type::I64, frm_shift, frm, shift);
                let out = ir.new_temp(Type::I64);
                ir.gen_or(Type::I64, out, fflags, frm_shift);
                Some(out)
            }
            CSR_USTATUS => {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, USTATUS_OFFSET);
                Some(v)
            }
            CSR_UIE => {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, UIE_OFFSET);
                Some(v)
            }
            CSR_UTVEC => {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, UTVEC_OFFSET);
                Some(v)
            }
            CSR_USCRATCH => {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, USCRATCH_OFFSET);
                Some(v)
            }
            CSR_UEPC => {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, UEPC_OFFSET);
                Some(v)
            }
            CSR_UCAUSE => {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, UCAUSE_OFFSET);
                Some(v)
            }
            CSR_UTVAL => {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, UTVAL_OFFSET);
                Some(v)
            }
            CSR_UIP => {
                let v = ir.new_temp(Type::I64);
                ir.gen_ld(Type::I64, v, self.env, UIP_OFFSET);
                Some(v)
            }
            CSR_CYCLE | CSR_TIME | CSR_INSTRET => None,
            _ => None,
        }
    }

    pub(super) fn csr_write_ends_tb(csr: i64) -> bool {
        matches!(csr, CSR_FRM | CSR_FCSR)
    }

    pub(super) fn finish_csr_tb_exit(&mut self, ir: &mut Context) {
        let next_pc = self.base.pc_next + self.cur_insn_len as u64;
        let c = ir.new_const(Type::I64, next_pc);
        ir.gen_mov(Type::I64, self.pc, c);
        ir.gen_exit_tb(machina_accel::ir::tb::TB_EXIT_NOCHAIN);
        self.base.is_jmp = crate::DisasJumpType::NoReturn;
    }

    pub(super) fn gen_csr_write(
        &mut self,
        ir: &mut Context,
        csr: i64,
        val: TempIdx,
    ) -> bool {
        match csr {
            CSR_FFLAGS => {
                if self.use_native_fp {
                    ir.gen_fp_sync();
                }
                let mask = ir.new_const(Type::I64, fpu::FFLAGS_MASK);
                let v = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, v, val, mask);
                ir.gen_st(Type::I64, v, self.env, FFLAGS_OFFSET);
                self.gen_set_fs_dirty(ir);
                true
            }
            CSR_FRM => {
                let mask = ir.new_const(Type::I64, fpu::FRM_MASK);
                let v = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, v, val, mask);
                ir.gen_st(Type::I64, v, self.env, FRM_OFFSET);
                self.gen_set_fs_dirty(ir);
                self.tb_frm = None;
                true
            }
            CSR_FCSR => {
                if self.use_native_fp {
                    ir.gen_fp_sync();
                }
                let fmask = ir.new_const(Type::I64, fpu::FFLAGS_MASK);
                let fflags = ir.new_temp(Type::I64);
                ir.gen_and(Type::I64, fflags, val, fmask);
                ir.gen_st(Type::I64, fflags, self.env, FFLAGS_OFFSET);
                let shift = ir.new_const(Type::I64, 5);
                let frm = ir.new_temp(Type::I64);
                ir.gen_shr(Type::I64, frm, val, shift);
                let rmask = ir.new_const(Type::I64, fpu::FRM_MASK);
                ir.gen_and(Type::I64, frm, frm, rmask);
                ir.gen_st(Type::I64, frm, self.env, FRM_OFFSET);
                self.gen_set_fs_dirty(ir);
                self.tb_frm = None;
                true
            }
            CSR_USTATUS => {
                ir.gen_st(Type::I64, val, self.env, USTATUS_OFFSET);
                true
            }
            CSR_UIE => {
                ir.gen_st(Type::I64, val, self.env, UIE_OFFSET);
                true
            }
            CSR_UTVEC => {
                ir.gen_st(Type::I64, val, self.env, UTVEC_OFFSET);
                true
            }
            CSR_USCRATCH => {
                ir.gen_st(Type::I64, val, self.env, USCRATCH_OFFSET);
                true
            }
            CSR_UEPC => {
                ir.gen_st(Type::I64, val, self.env, UEPC_OFFSET);
                true
            }
            CSR_UCAUSE => {
                ir.gen_st(Type::I64, val, self.env, UCAUSE_OFFSET);
                true
            }
            CSR_UTVAL => {
                ir.gen_st(Type::I64, val, self.env, UTVAL_OFFSET);
                true
            }
            CSR_UIP => {
                ir.gen_st(Type::I64, val, self.env, UIP_OFFSET);
                true
            }
            CSR_CYCLE | CSR_TIME | CSR_INSTRET => false,
            _ => false,
        }
    }

    pub(super) fn suppress_instret_write_increment(
        &self,
        ir: &mut Context,
        csr: i64,
        funct3: u32,
        rs1_idx: i64,
    ) {
        if writes_instret_counter(csr, funct3, rs1_idx) {
            ir.instret_discarded =
                u16::try_from(self.base.num_insns).unwrap_or(u16::MAX);
        }
    }
}

fn csr_op_writes(funct3: u32, rs1_idx: i64) -> bool {
    match funct3 {
        1 | 5 => true,
        2 | 3 | 6 | 7 => rs1_idx != 0,
        _ => false,
    }
}

fn writes_instret_counter(csr: i64, funct3: u32, rs1_idx: i64) -> bool {
    csr_op_writes(funct3, rs1_idx)
        && matches!(csr, CSR_INSTRET | CSR_MINSTRET | CSR_MINSTRETH)
}
