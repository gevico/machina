//! Platform-specific memory allocation and setjmp/longjmp.
//!
//! Provides RWX executable memory and a portable
//! setjmp/longjmp pair for the JIT overflow-abort path.
//! All abstractions are pure Rust — no C source files.

// ── Memory allocation ─────────────────────────────────────────────

/// Allocate a region of read-write-execute memory.
///
/// Returns a raw pointer on success.
///
/// # Safety
/// The returned pointer must be freed with [`free_rwx`] using the
/// same `size`.
#[cfg(unix)]
pub unsafe fn alloc_rwx(size: usize) -> std::io::Result<*mut u8> {
    // MAP_JIT subjects the mapping to hardware-enforced W^X on Apple
    // Silicon: writes only succeed while the thread's JIT write
    // protection is lifted.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let map_flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_JIT;
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let map_flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
            map_flags,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    Ok(ptr as *mut u8)
}

/// Detect whether this process is translated by Rosetta 2.
///
/// The result is cached: the sysctl value never changes during a
/// process lifetime.
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
fn running_under_rosetta() -> bool {
    use std::sync::OnceLock;
    static TRANSLATED: OnceLock<bool> = OnceLock::new();
    *TRANSLATED.get_or_init(|| {
        let mut val: i32 = 0;
        let mut len = std::mem::size_of::<i32>();
        // SAFETY: sysctlbyname queries the read-only integer sysctl
        // "sysctl.proc_translated"; val and len are valid for the
        // duration of the call.
        let ret = unsafe {
            libc::sysctlbyname(
                c"sysctl.proc_translated".as_ptr(),
                &mut val as *mut i32 as *mut _,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        ret == 0 && val == 1
    })
}

/// Free memory allocated by [`alloc_rwx`].
///
/// Under Rosetta 2, munmap can leave stale translations behind when
/// another thread reuses the address. On macOS x86_64 the range is
/// instead re-protected PROT_NONE so the address stays reserved.
///
/// # Safety
/// `ptr` and `size` must match a prior [`alloc_rwx`] call.
#[cfg(unix)]
pub unsafe fn free_rwx(ptr: *mut u8, size: usize) {
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    if running_under_rosetta() {
        // SAFETY: Re-map the range just freed with PROT_NONE and
        // MAP_FIXED; ptr and size match a prior alloc_rwx call and
        // no other mapping covers this range. Pages are released,
        // the address stays reserved and is never reused for code.
        unsafe {
            libc::mmap(
                ptr as *mut _,
                size,
                libc::PROT_NONE,
                libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        return;
    }
    // SAFETY: ptr and size match a prior alloc_rwx call and the
    // region is not shared with any other mapping.
    unsafe { libc::munmap(ptr as *mut libc::c_void, size) };
}

/// Change permissions to read-execute only.
#[cfg(unix)]
pub fn set_rx(ptr: *mut u8, size: usize) -> std::io::Result<()> {
    let ret = unsafe {
        libc::mprotect(
            ptr as *mut libc::c_void,
            size,
            libc::PROT_READ | libc::PROT_EXEC,
        )
    };
    if ret != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Change permissions to read-write only.
#[cfg(unix)]
pub fn set_rw(ptr: *mut u8, size: usize) -> std::io::Result<()> {
    let ret = unsafe {
        libc::mprotect(
            ptr as *mut libc::c_void,
            size,
            libc::PROT_READ | libc::PROT_WRITE,
        )
    };
    if ret != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Return the OS page size.
#[cfg(unix)]
pub fn page_size() -> usize {
    // SAFETY: sysconf is always safe to call.
    let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if sz <= 0 {
        4096
    } else {
        sz as usize
    }
}

// ── W^X write-scope hooks ──────────────────────────────────────────

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    // libSystem exports sys_icache_invalidate; the libc crate does
    // not declare it.
    fn sys_icache_invalidate(start: *const std::ffi::c_void, len: usize);
}

/// Begin a JIT write phase.
///
/// On macOS arm64 this lifts the thread's JIT write protection so
/// the MAP_JIT code buffer can be written; other platforms are
/// no-ops.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn jit_write_begin() {
    // SAFETY: pthread_jit_write_protect_np only toggles the current
    // thread's JIT write protection; 0 lifts it for the MAP_JIT
    // buffer.
    unsafe { libc::pthread_jit_write_protect_np(0) };
}

/// Begin a JIT write phase; no-op off macOS arm64.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub fn jit_write_begin() {}

/// End a JIT write phase over `[ptr, ptr + len)`.
///
/// On macOS arm64 this re-applies write protection and invalidates
/// the instruction cache for the range; on Linux arm64 it performs
/// the cache maintenance so written code is visible to instruction
/// fetch; other platforms are no-ops.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn jit_write_end(ptr: *const u8, len: usize) {
    // SAFETY: pthread_jit_write_protect_np(1) re-applies write
    // protection on the current thread's JIT pages.
    unsafe { libc::pthread_jit_write_protect_np(1) };
    if len != 0 {
        // SAFETY: [ptr, ptr + len) lies inside the live MAP_JIT
        // allocation just written; sys_icache_invalidate is a pure
        // cache operation over that range.
        unsafe { sys_icache_invalidate(ptr.cast(), len) };
    }
}

/// End a JIT write phase over `[ptr, ptr + len)`; clean and
/// invalidate the data and instruction caches so freshly written
/// code is visible to instruction fetch.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub fn jit_write_end(ptr: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let ctr: u64;
    // SAFETY: mrs reads CTR_EL0, a read-only system register with
    // no side effects.
    unsafe { core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr) };
    let dline = 4usize << ((ctr >> 16) & 0xf);
    let iline = 4usize << (ctr & 0xf);
    let end = ptr as usize + len;
    let mut addr = ptr as usize;
    while addr < end {
        // SAFETY: dc cvau cleans the data-cache line at addr; addr
        // is inside the live code buffer written by this thread.
        unsafe { core::arch::asm!("dc cvau, {}", in(reg) addr) };
        addr += dline;
    }
    // SAFETY: dsb ish orders the cache cleans before the
    // invalidations below.
    unsafe { core::arch::asm!("dsb ish") };
    let mut addr = ptr as usize;
    while addr < end {
        // SAFETY: ic ivau invalidates the instruction-cache line at
        // addr inside the live code buffer.
        unsafe { core::arch::asm!("ic ivau, {}", in(reg) addr) };
        addr += iline;
    }
    // SAFETY: dsb ish + isb complete the invalidations and
    // synchronize context before the code runs.
    unsafe { core::arch::asm!("dsb ish", "isb") };
}

/// End a JIT write phase; no-op off macOS and Linux arm64.
#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "aarch64"),
)))]
pub fn jit_write_end(_ptr: *const u8, _len: usize) {}

/// # Safety
/// The returned pointer must be freed with [`free_rwx`] using the
/// same `size`.
#[cfg(windows)]
pub unsafe fn alloc_rwx(size: usize) -> std::io::Result<*mut u8> {
    use windows_sys::Win32::System::Memory::{
        VirtualAlloc, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE,
    };
    let ptr = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            size,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        )
    };
    if ptr.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    Ok(ptr as *mut u8)
}

/// # Safety
/// `ptr` must match a prior [`alloc_rwx`] call.
#[cfg(windows)]
pub unsafe fn free_rwx(ptr: *mut u8, _size: usize) {
    use windows_sys::Win32::System::Memory::{VirtualFree, MEM_RELEASE};
    unsafe { VirtualFree(ptr as *mut _, 0, MEM_RELEASE) };
}

#[cfg(windows)]
pub fn set_rx(ptr: *mut u8, size: usize) -> std::io::Result<()> {
    use windows_sys::Win32::System::Memory::{
        VirtualProtect, PAGE_EXECUTE_READ,
    };
    let mut old = 0u32;
    let ok = unsafe {
        VirtualProtect(ptr as *mut _, size, PAGE_EXECUTE_READ, &mut old)
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
pub fn set_rw(ptr: *mut u8, size: usize) -> std::io::Result<()> {
    use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READWRITE};
    let mut old = 0u32;
    let ok = unsafe {
        VirtualProtect(ptr as *mut _, size, PAGE_READWRITE, &mut old)
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
pub fn page_size() -> usize {
    use windows_sys::Win32::System::SystemInformation::{
        GetSystemInfo, SYSTEM_INFO,
    };
    let mut info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
    unsafe { GetSystemInfo(&mut info) };
    info.dwPageSize as usize
}

// ── setjmp / longjmp ─────────────────────────────────────────────

/// Opaque buffer for [`do_setjmp`] / [`do_longjmp`].
///
/// On Unix this must be large enough for the platform's
/// `sigjmp_buf`; 512 bytes with 16-byte alignment covers every
/// supported unix (glibc x86-64/aarch64 and macOS both use less).
/// On Windows x64 this holds the 9 non-volatile integer
/// registers (RBP, RBX, RDI, RSI, RSP, R12-R15), the return
/// address (RIP), and the 10 non-volatile XMM registers
/// (XMM6-XMM15) required by the Win64 ABI (240 bytes, 16-byte
/// aligned).
#[cfg(unix)]
#[repr(C, align(16))]
pub struct JmpBuf([u8; 512]);

#[cfg(windows)]
#[repr(C, align(16))]
pub struct JmpBuf([u8; 240]);

/// Save the current register state; return 0 on direct call.
/// When [`do_longjmp`] targets this buffer, returns the supplied
/// non-zero value (matching POSIX longjmp guarantee).
///
/// # Safety
/// `env` must be a valid, non-null pointer to a `JmpBuf`.
#[cfg(unix)]
#[inline(always)]
pub unsafe fn do_setjmp(env: *mut JmpBuf) -> i32 {
    unsafe extern "C" {
        // glibc exports the signal-mask-saving entry point as
        // __sigsetjmp (sigsetjmp is a macro there); macOS
        // libSystem exports a real sigsetjmp symbol instead.
        #[cfg_attr(target_os = "linux", link_name = "__sigsetjmp")]
        fn sigsetjmp(env: *mut JmpBuf, savemask: i32) -> i32;
    }
    unsafe { sigsetjmp(env, 0) }
}

/// # Safety
/// `env` must be a valid, non-null pointer to a `JmpBuf`.
#[cfg(windows)]
#[inline(always)]
pub unsafe fn do_setjmp(env: *mut JmpBuf) -> i32 {
    unsafe extern "C" {
        fn machina_setjmp(env: *mut JmpBuf) -> i32;
    }
    unsafe { machina_setjmp(env) }
}

/// Restore register state saved by [`do_setjmp`] and make it look
/// like `do_setjmp` returned `val` (or 1 if `val` is 0).
///
/// # Safety
/// `env` must have been filled by a preceding [`do_setjmp`] call
/// whose stack frame is still live.
#[cfg(unix)]
pub unsafe fn do_longjmp(env: *mut JmpBuf, val: i32) -> ! {
    unsafe extern "C" {
        fn siglongjmp(env: *mut JmpBuf, val: i32) -> !;
    }
    unsafe { siglongjmp(env, val) }
}

/// # Safety
/// `env` must have been filled by a preceding [`do_setjmp`] call
/// whose stack frame is still live.
#[cfg(windows)]
pub unsafe fn do_longjmp(env: *mut JmpBuf, val: i32) -> ! {
    unsafe extern "C" {
        fn machina_longjmp(env: *mut JmpBuf, val: i32);
    }
    unsafe { machina_longjmp(env, val) };
    // SAFETY: machina_longjmp never returns.
    unsafe { std::hint::unreachable_unchecked() }
}

// ── Windows x64 setjmp / longjmp in pure Rust assembly ──────────
//
// Layout of the 240-byte JmpBuf (offsets in bytes):
//   0   RBP        8   RBX       16  RDI       24  RSI
//  32   RSP(+8)   40   R12       48  R13       56  R14
//  64   R15       72   RIP
//  80   XMM6     96   XMM7     112  XMM8     128  XMM9
// 144   XMM10   160   XMM11    176  XMM12    192  XMM13
// 208   XMM14   224   XMM15
//
// Windows x64 calling convention passes the first argument in RCX.
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
use std::arch::global_asm;

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
global_asm!(
    ".globl machina_setjmp",
    "machina_setjmp:",
    // RCX = *mut JmpBuf — save integer nonvolatiles
    "movq %rbp,  0(%rcx)",
    "movq %rbx,  8(%rcx)",
    "movq %rdi, 16(%rcx)",
    "movq %rsi, 24(%rcx)",
    "leaq 8(%rsp), %rax", // post-ret RSP = entry RSP + 8
    "movq %rax, 32(%rcx)",
    "movq %r12, 40(%rcx)",
    "movq %r13, 48(%rcx)",
    "movq %r14, 56(%rcx)",
    "movq %r15, 64(%rcx)",
    "movq (%rsp), %rax", // return address = saved RIP
    "movq %rax, 72(%rcx)",
    // save XMM nonvolatiles (Win64 ABI: XMM6-XMM15)
    "movdqu %xmm6,   80(%rcx)",
    "movdqu %xmm7,   96(%rcx)",
    "movdqu %xmm8,  112(%rcx)",
    "movdqu %xmm9,  128(%rcx)",
    "movdqu %xmm10, 144(%rcx)",
    "movdqu %xmm11, 160(%rcx)",
    "movdqu %xmm12, 176(%rcx)",
    "movdqu %xmm13, 192(%rcx)",
    "movdqu %xmm14, 208(%rcx)",
    "movdqu %xmm15, 224(%rcx)",
    "xorl %eax, %eax", // return 0
    "ret",
    ".globl machina_longjmp",
    "machina_longjmp:",
    // RCX = *mut JmpBuf, EDX = val
    "movl %edx, %eax",
    "testl %eax, %eax",
    "jnz 1f",
    "movl $1, %eax", // longjmp(env,0) must return 1
    "1:",
    // restore integer nonvolatiles
    "movq  0(%rcx), %rbp",
    "movq  8(%rcx), %rbx",
    "movq 16(%rcx), %rdi",
    "movq 24(%rcx), %rsi",
    "movq 32(%rcx), %rsp",
    "movq 40(%rcx), %r12",
    "movq 48(%rcx), %r13",
    "movq 56(%rcx), %r14",
    "movq 64(%rcx), %r15",
    // restore XMM nonvolatiles
    "movdqu  80(%rcx), %xmm6",
    "movdqu  96(%rcx), %xmm7",
    "movdqu 112(%rcx), %xmm8",
    "movdqu 128(%rcx), %xmm9",
    "movdqu 144(%rcx), %xmm10",
    "movdqu 160(%rcx), %xmm11",
    "movdqu 176(%rcx), %xmm12",
    "movdqu 192(%rcx), %xmm13",
    "movdqu 208(%rcx), %xmm14",
    "movdqu 224(%rcx), %xmm15",
    "jmp *72(%rcx)", // jump to saved RIP
    options(att_syntax),
);
