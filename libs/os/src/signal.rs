//! Host signal handling and process termination helpers.

use std::sync::atomic::AtomicU64;
#[cfg(unix)]
use std::sync::atomic::{AtomicPtr, Ordering};

#[cfg(unix)]
static CRASH_PC_PTR: AtomicPtr<AtomicU64> =
    AtomicPtr::new(std::ptr::null_mut());

#[cfg(target_os = "linux")]
#[cfg(target_arch = "x86_64")]
unsafe fn crash_regs(ctx: *const libc::ucontext_t) -> (u64, u64) {
    // SAFETY: signal handler receives a valid kernel-populated `ucontext_t`.
    let regs = &(*ctx).uc_mcontext.gregs;
    (
        regs[libc::REG_RIP as usize] as u64,
        regs[libc::REG_RBP as usize] as u64,
    )
}

#[cfg(target_os = "linux")]
#[cfg(target_arch = "aarch64")]
unsafe fn crash_regs(ctx: *const libc::ucontext_t) -> (u64, u64) {
    // SAFETY: signal handler receives a valid kernel-populated `ucontext_t`.
    let mctx = &(*ctx).uc_mcontext;
    (mctx.pc as u64, mctx.regs[29] as u64)
}

#[cfg(target_os = "macos")]
#[cfg(target_arch = "x86_64")]
unsafe fn crash_regs(ctx: *const libc::ucontext_t) -> (u64, u64) {
    // SAFETY: signal handler receives a valid kernel-populated `ucontext_t`.
    let mctx = &*(*ctx).uc_mcontext;
    (mctx.__ss.__rip, mctx.__ss.__rbp)
}

#[cfg(target_os = "macos")]
#[cfg(target_arch = "aarch64")]
unsafe fn crash_regs(ctx: *const libc::ucontext_t) -> (u64, u64) {
    // SAFETY: signal handler receives a valid kernel-populated `ucontext_t`.
    let mctx = &*(*ctx).uc_mcontext;
    (mctx.__ss.__pc, mctx.__ss.__fp)
}

#[cfg(all(
    unix,
    not(any(
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "macos",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    ))
))]
unsafe fn crash_regs(_ctx: *const libc::ucontext_t) -> (u64, u64) {
    (0, 0)
}

#[cfg(unix)]
extern "C" fn crash_handler(
    _sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    let pc_ptr = CRASH_PC_PTR.load(Ordering::Relaxed);
    let pc = if pc_ptr.is_null() {
        0
    } else {
        // SAFETY: `pc_ptr` points to a `'static AtomicU64`.
        unsafe { (*pc_ptr).load(Ordering::Relaxed) }
    };
    // SAFETY: `info` is supplied by the kernel for `SA_SIGINFO`.
    let fault_addr = unsafe { (*info).si_addr() };
    // SAFETY: `ctx` is a valid `ucontext_t` supplied by the kernel.
    let (rip, rbp) = unsafe { crash_regs(ctx.cast::<libc::ucontext_t>()) };
    crate::term::restore_terminal();
    if rip != 0 || rbp != 0 {
        eprintln!(
            "\nmachina: SIGSEGV at host {:#x}\n\
             rip={:#x} rbp={:#x}\n\
             last TB pc={:#x}",
            fault_addr as u64, rip, rbp, pc,
        );
    } else {
        eprintln!(
            "\nmachina: SIGSEGV at host {:#x}\n\
             last TB pc={:#x}",
            fault_addr as u64, pc,
        );
    }
    crate::term::restore_terminal();
    std::process::exit(139);
}

/// Install a `SIGSEGV`/`SIGBUS` diagnostic handler that reports `last_tb_pc`
/// and restores terminal mode before exiting. No-op on non-Unix hosts.
pub fn install_crash_handler(last_tb_pc: &'static AtomicU64) {
    #[cfg(unix)]
    {
        CRASH_PC_PTR.store(
            std::ptr::from_ref(last_tb_pc).cast_mut(),
            Ordering::Relaxed,
        );
        // SAFETY: `sigaction` is initialized before registering `crash_handler`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = crash_handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
            libc::sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGBUS, &sa, std::ptr::null_mut());
        }
    }
    #[cfg(not(unix))]
    {
        let _ = last_tb_pc;
    }
}

/// Send `SIGTERM` to a child process ID on Unix.
///
/// # Errors
///
/// Returns an error if `kill(2)` fails.
#[cfg(unix)]
pub fn send_sigterm(pid: u32) -> std::io::Result<()> {
    // SAFETY: `kill(2)` is async-signal-safe; the caller passes a live child PID.
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
