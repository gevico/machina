use crate::code_buffer::{BufferFull, CodeBuffer};
use crate::ir::Context;
use crate::liveness::liveness_analysis;
use crate::optimize::optimize;
use crate::regalloc::regalloc_and_codegen;
use crate::HostCodeGen;

/// Reasons a translation can fail.
#[derive(Debug)]
pub enum TranslateError {
    /// The code buffer passed its highwater mark; the bytes
    /// emitted so far must be discarded by the caller.
    BufferFull,
}

impl From<BufferFull> for TranslateError {
    fn from(_: BufferFull) -> Self {
        Self::BufferFull
    }
}

/// Full translation pipeline: optimize → liveness → regalloc+codegen.
/// Returns the offset where TB code starts in the buffer.
pub fn translate(
    ctx: &mut Context,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
) -> Result<usize, TranslateError> {
    optimize(ctx);
    liveness_analysis(ctx);
    let tb_start = buf.offset();
    buf.write_scope(|buf| regalloc_and_codegen(ctx, backend, buf))?;
    Ok(tb_start)
}

/// Translate and execute a TB.
///
/// A harness for tests and tools that run one TB in a scratch
/// buffer.  The exec loop does not use it: it calls [`translate`]
/// and recovers from `BufferFull` by retrying with fewer guest
/// instructions or flushing the buffer.
///
/// # Panics
/// Panics when the TB does not fit in `buf`; the harness has no
/// buffer to flush.
///
/// # Safety
/// `env` must point to a valid CPUState-like struct that
/// matches the globals registered in `ctx`.
pub unsafe fn translate_and_execute(
    ctx: &mut Context,
    backend: &impl HostCodeGen,
    buf: &mut CodeBuffer,
    env: *mut u8,
) -> usize {
    let tb_start = translate(ctx, backend, buf)
        .expect("translate_and_execute: TB does not fit in the code buffer");

    // Prologue signature (host JIT ABI):
    //   fn(env: *mut u8, tb_ptr: *const u8) -> usize
    // SysV on x86_64 (RDI/RSI args, RAX result), C elsewhere.
    let prologue_fn: crate::TbEntryFn = core::mem::transmute(buf.base_ptr());
    let tb_ptr = buf.ptr_at(tb_start);
    let raw = prologue_fn(env, tb_ptr);
    // Decode: strip the encoded TB index, return only the
    // exit code (slot number or exception code).
    let (_, exit_code) = crate::ir::tb::decode_tb_exit(raw);
    exit_code
}
