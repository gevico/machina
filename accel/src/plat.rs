//! Platform-specific executable memory allocation.
//!
//! Provides RWX executable memory for the JIT code buffer.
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
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn set_rx(ptr: *mut u8, size: usize) -> std::io::Result<()> {
    // MAP_JIT pages reject mprotect W^X toggles with EACCES; Apple
    // Silicon enforces W^X per-thread via pthread_jit_write_protect_np.
    jit_write_end(ptr, size);
    Ok(())
}

/// Change permissions to read-execute only.
#[cfg(all(unix, not(all(target_os = "macos", target_arch = "aarch64"))))]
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
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn set_rw(_ptr: *mut u8, _size: usize) -> std::io::Result<()> {
    // MAP_JIT pages reject mprotect W^X toggles with EACCES; lift the
    // current thread's JIT write protection instead.
    jit_write_begin();
    Ok(())
}

/// Change permissions to read-write only.
#[cfg(all(unix, not(all(target_os = "macos", target_arch = "aarch64"))))]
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

/// Start address of every cache line of `line` bytes that overlaps
/// `[start, start + len)`.
///
/// `dc cvau` and `ic ivau` act on the whole line containing their
/// operand, so the walk begins at the line holding `start` rather
/// than at `start` itself; otherwise a range that begins inside a
/// line and ends in the next one leaves the second line stale.
/// `line` must be a power of two.
pub fn cache_line_starts(
    start: usize,
    len: usize,
    line: usize,
) -> impl Iterator<Item = usize> {
    debug_assert!(line.is_power_of_two());
    let first = start & !(line - 1);
    let end = if len == 0 { first } else { start + len };
    (first..end).step_by(line)
}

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
    for addr in cache_line_starts(ptr as usize, len, dline) {
        // SAFETY: dc cvau cleans the data-cache line containing
        // addr; every line returned overlaps the live code buffer
        // range written by this thread.
        unsafe { core::arch::asm!("dc cvau, {}", in(reg) addr) };
    }
    // SAFETY: dsb ish orders the cache cleans before the
    // invalidations below.
    unsafe { core::arch::asm!("dsb ish") };
    for addr in cache_line_starts(ptr as usize, len, iline) {
        // SAFETY: ic ivau invalidates the instruction-cache line
        // containing addr; every line returned overlaps the live
        // code buffer range.
        unsafe { core::arch::asm!("ic ivau, {}", in(reg) addr) };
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
