//! RISC-V frontend — RV64 user-mode instruction translation.

pub mod cpu;
pub mod cpu_model;
pub mod crypto;
pub mod csr;
pub mod exception;
pub mod ext;
mod fpu;
mod insn_decode;
pub mod mmu;
pub mod pmp;
mod trans;
pub mod vector;
pub mod vendor;

use crate::{DisasContextBase, DisasJumpType, TranslatorOps};
use cpu::{
    fpr_offset, gpr_offset, LOAD_RES_OFFSET, LOAD_VAL_OFFSET, NUM_GPRS,
    PC_OFFSET,
};
use ext::RiscvCfg;
use machina_accel::ir::tb::{EXCP_UNDEF, TB_EXIT_IDX0};
use machina_accel::ir::{Context, TempIdx, Type};
use machina_memory::ram::GuestCodeView;

// ---------------------------------------------------------------
// Disassembly context
// ---------------------------------------------------------------

/// RISC-V disassembly context (extends `DisasContextBase`).
pub struct RiscvDisasContext {
    /// Generic base fields (pc, is_jmp, counters).
    pub base: DisasContextBase,
    /// Extension configuration for this translation.
    pub cfg: RiscvCfg,
    /// IR temp for the env pointer (fixed to the backend's env
    /// register).
    pub env: TempIdx,
    /// IR temps for guest GPRs x0-x31 (globals).
    pub gpr: [TempIdx; NUM_GPRS],
    /// IR temps for guest FPRs f0-f31 (globals).
    pub fpr: [TempIdx; NUM_GPRS],
    /// IR temp for the guest PC (global).
    pub pc: TempIdx,
    /// IR temp for LR reservation address (global).
    pub load_res: TempIdx,
    /// IR temp for LR loaded value (global).
    pub load_val: TempIdx,
    /// IR temp for the fault PC field (global). Written
    /// before each memory op for precise mepc.
    pub fault_pc: TempIdx,
    /// Pre-fetched cross-page 32-bit instruction (if
    /// the instruction spans two physical pages). When
    /// non-zero, fetch_insn32 returns this instead of
    /// reading from guest_base.
    pub cross_page_insn: u32,
    /// Virtual PC at which cross_page_insn applies.
    /// fetch_insn32 only uses the pre-fetched value
    /// when pc_next == cross_page_pc.
    pub cross_page_pc: u64,
    /// Virtual address of the page boundary (pc_first's
    /// page start + 0x1000). translate_insn terminates
    /// the TB when pc_next reaches this limit.
    pub page_byte_limit: u64,
    /// Raw instruction word being decoded.
    pub opcode: u32,
    /// Length of the current instruction (2 or 4).
    pub cur_insn_len: u32,
    /// Safe guest-code memory view for instruction fetching.
    pub code: GuestCodeView,
    /// Address of the CSR helper function for JIT call.
    pub csr_helper: u64,
    /// Address of the full-system LR helper function.
    pub lr_helper: u64,
    /// Address of the full-system SC helper function.
    pub sc_helper: u64,
    /// Address of the full-system AMO helper function.
    pub amo_helper: u64,
    /// Address of the full-system AMOCAS helper function.
    pub amocas_helper: u64,
    /// Address of the full-system CBO helper function.
    pub cbo_helper: u64,
    /// Address of the full-system RVV memory helper function.
    pub vmem_helper: u64,
    /// Byte offset of `RiscvCpu::jmp_cache` from `env` (0 = disabled).
    pub jmp_cache_offset: i64,
    /// Known privilege level (`0=U, 1=S, 3=M`) from `tb_flags`.
    pub tb_priv: u8,
    /// Known `mstatus.FS` (0..=3) from `tb_flags` (`None` = runtime check).
    pub tb_fs: Option<u8>,
    /// Known `mstatus.VS` (0..=3) from `tb_flags` (`None` = runtime check).
    pub tb_vs: Option<u8>,
    /// Known `frm` (0..=7) from `tb_flags` (`None` = unknown at translate time).
    pub tb_frm: Option<u8>,
    /// Encoded RVV 128-bit LMUL=1 full-VL fast SEW (`1=8b, 2=16b, 3=32b,
    /// 4=64b`, `0` = generic helper path).
    pub tb_rvv_fast_sew: u8,
    /// Whether the host backend supports native RNE IEEE-754 scalar FP ops.
    pub use_native_fp: bool,
    /// Whether the host backend supports native 128-bit NEON RVV ops.
    pub use_native_rvv: bool,
}

impl RiscvDisasContext {
    /// Create a new context for translating a TB starting at `pc`.
    pub fn new(pc: u64, code: GuestCodeView, cfg: RiscvCfg) -> Self {
        Self {
            base: DisasContextBase {
                pc_first: pc,
                pc_next: pc,
                is_jmp: DisasJumpType::Next,
                num_insns: 0,
                max_insns: 512,
            },
            cfg,
            env: TempIdx(0),
            gpr: [TempIdx(0); NUM_GPRS],
            fpr: [TempIdx(0); NUM_GPRS],
            pc: TempIdx(0),
            load_res: TempIdx(0),
            load_val: TempIdx(0),
            fault_pc: TempIdx(0),
            cross_page_insn: 0,
            cross_page_pc: 0,
            page_byte_limit: (pc & !0xFFF) + 0x1000,
            opcode: 0,
            cur_insn_len: 4,
            code,
            csr_helper: 0,
            lr_helper: 0,
            sc_helper: 0,
            amo_helper: 0,
            amocas_helper: 0,
            cbo_helper: 0,
            vmem_helper: 0,
            jmp_cache_offset: 0,
            tb_priv: 3,
            tb_fs: None,
            tb_vs: None,
            tb_frm: None,
            tb_rvv_fast_sew: 0,
            use_native_fp: false,
            use_native_rvv: false,
        }
    }

    /// Rebind global temp IDs matching the registration layout of
    /// `RiscvTranslator::init_globals` (plus optional `fault_pc` global used
    /// by full-system translation).
    pub fn bind_existing_globals(&mut self, has_fault_pc: bool) {
        self.env = TempIdx(0);
        for (i, slot) in self.gpr.iter_mut().enumerate() {
            *slot = TempIdx(1 + i as u32);
        }
        let base_misc = 1 + NUM_GPRS as u32;
        self.pc = TempIdx(base_misc);
        self.load_res = TempIdx(base_misc + 1);
        self.load_val = TempIdx(base_misc + 2);
        let fpr_base = if has_fault_pc {
            self.fault_pc = TempIdx(base_misc + 3);
            base_misc + 4
        } else {
            base_misc + 3
        };
        for (i, slot) in self.fpr.iter_mut().enumerate() {
            *slot = TempIdx(fpr_base + i as u32);
        }
    }

    /// Fetch a 16-bit half-word at the current PC.
    fn fetch_insn16(&self) -> u16 {
        self.code.fetch_u16(self.base.pc_next).unwrap_or(0)
    }

    /// Fetch a 32-bit instruction at the current PC.
    fn fetch_insn32(&self) -> u32 {
        if self.cross_page_insn != 0 && self.base.pc_next == self.cross_page_pc
        {
            return self.cross_page_insn;
        }
        self.code.fetch_u32(self.base.pc_next).unwrap_or(0)
    }
}

// ---------------------------------------------------------------
// TranslatorOps implementation
// ---------------------------------------------------------------

/// Marker type for the RISC-V translator.
pub struct RiscvTranslator;

impl TranslatorOps for RiscvTranslator {
    type DisasContext = RiscvDisasContext;

    fn init_disas_context(ctx: &mut RiscvDisasContext, ir: &mut Context) {
        // Register the env pointer (fixed to the backend's env
        // register).
        ctx.env = ir.new_fixed(Type::I64, ir.env_reg(), "env");

        // Register guest GPRs as globals at known offsets.
        for (i, slot) in ctx.gpr.iter_mut().enumerate() {
            *slot = ir.new_global(Type::I64, ctx.env, gpr_offset(i), "gpr");
        }

        // Register guest PC as a global.
        ctx.pc = ir.new_global(Type::I64, ctx.env, PC_OFFSET, "pc");

        // Register LR/SC reservation state as globals.
        ctx.load_res =
            ir.new_global(Type::I64, ctx.env, LOAD_RES_OFFSET, "load_res");
        ctx.load_val =
            ir.new_global(Type::I64, ctx.env, LOAD_VAL_OFFSET, "load_val");

        // Register guest FPRs after legacy globals so existing callers that
        // reuse `(env, gpr[0..32], pc, load_res, load_val)` keep stable IDs.
        for (i, slot) in ctx.fpr.iter_mut().enumerate() {
            *slot = ir.new_global(Type::I64, ctx.env, fpr_offset(i), "fpr");
        }
    }

    fn tb_start(_ctx: &mut RiscvDisasContext, _ir: &mut Context) {
        // Nothing special for user-mode.
    }

    fn insn_start(ctx: &mut RiscvDisasContext, ir: &mut Context) {
        ir.gen_insn_start(ctx.base.pc_next);
        ctx.base.num_insns += 1;
    }

    fn translate_insn(ctx: &mut RiscvDisasContext, ir: &mut Context) {
        // Fetch 16-bit half-word to determine instruction length.
        let half = ctx.fetch_insn16();
        let decoded = if half & 0x3 != 0x3 {
            // 16-bit compressed instruction — requires C extension.
            if !ctx.cfg.misa.contains(ext::MisaExt::C) {
                false
            } else {
                ctx.opcode = half as u32;
                ctx.cur_insn_len = 2;
                insn_decode::decode16(ctx, ir, half)
            }
        } else {
            // 32-bit instruction
            let insn = ctx.fetch_insn32();
            ctx.opcode = insn;
            ctx.cur_insn_len = 4;
            insn_decode::decode(ctx, ir, insn)
        };

        let decoded = decoded
            || trans::decode_rvv(ctx, ir, ctx.opcode)
            || trans::decode_vendor_thead(ctx, ir, ctx.opcode);

        if !decoded {
            let pc_val = ctx.base.pc_next;
            let pc_const = ir.new_const(Type::I64, pc_val);
            ir.gen_mov(Type::I64, ctx.pc, pc_const);
            ir.gen_exit_tb(EXCP_UNDEF);
            ctx.base.is_jmp = DisasJumpType::NoReturn;
        }

        ctx.base.pc_next += ctx.cur_insn_len as u64;

        // Terminate TB when pc_next reaches the page boundary, or when the
        // next instruction starts 2 bytes before the page boundary and is a
        // 32-bit instruction without a pre-translated cross-page halfword pair
        // (so the next TB starts directly at 0xffe and translates page B).
        // Only override Next; NoReturn (branch/undef) must not be clobbered.
        if ctx.base.is_jmp == DisasJumpType::Next {
            let at_or_past_end = ctx.base.pc_next >= ctx.page_byte_limit;
            let cross_page_32 = !at_or_past_end
                && ctx.base.pc_next + 4 > ctx.page_byte_limit
                && (ctx.fetch_insn16() & 0x3) == 0x3
                && !(ctx.cross_page_insn != 0
                    && ctx.base.pc_next == ctx.cross_page_pc);
            if at_or_past_end || cross_page_32 {
                ctx.base.is_jmp = DisasJumpType::TooMany;
            }
        }
    }

    fn tb_stop(ctx: &mut RiscvDisasContext, ir: &mut Context) {
        ir.tb_icount = ctx.base.num_insns;
        ir.tb_size = ctx.base.pc_next.wrapping_sub(ctx.base.pc_first) as u32;
        match ctx.base.is_jmp {
            DisasJumpType::NoReturn => {
                // TB already terminated by the instruction.
            }
            DisasJumpType::Next | DisasJumpType::TooMany => {
                // Fall through: update PC and return chain slot 0.
                let pc_val = ctx.base.pc_next;
                let pc_const = ir.new_const(Type::I64, pc_val);
                ir.gen_mov(Type::I64, ctx.pc, pc_const);
                ir.gen_goto_tb(0);
                ir.gen_exit_tb(TB_EXIT_IDX0);
            }
        }
    }

    fn base(ctx: &RiscvDisasContext) -> &DisasContextBase {
        &ctx.base
    }

    fn base_mut(ctx: &mut RiscvDisasContext) -> &mut DisasContextBase {
        &mut ctx.base
    }
}
