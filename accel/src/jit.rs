//! JIT calling-convention helpers.
//!
//! Functions called from JIT-generated code (helper routines and
//! the TB entry prologue) must use one ABI per host architecture.
//! The `#[jit_abi]` attribute emits `extern "sysv64"` on x86_64 —
//! including Windows x86_64, where the generated code still uses
//! the SysV register convention — and `extern "C"` on other
//! architectures. The `jit_fn_ptr!` type macro gives the matching
//! function pointer type.

pub use machina_accel_macros::jit_abi;

/// Function pointer type macro for the host JIT ABI.
///
/// `jit_fn_ptr!(unsafe fn(A, B) -> C)` expands to
/// `unsafe extern "sysv64" fn(A, B) -> C` on x86_64 and
/// `unsafe extern "C" fn(A, B) -> C` elsewhere, matching the ABI
/// produced by `#[jit_abi]`.
#[cfg(target_arch = "x86_64")]
#[macro_export]
macro_rules! jit_fn_ptr {
    (unsafe fn($($args:tt)*) -> $ret:ty) => {
        unsafe extern "sysv64" fn($($args)*) -> $ret
    };
}

/// Function pointer type macro for the host JIT ABI.
///
/// `jit_fn_ptr!(unsafe fn(A, B) -> C)` expands to
/// `unsafe extern "sysv64" fn(A, B) -> C` on x86_64 and
/// `unsafe extern "C" fn(A, B) -> C` elsewhere, matching the ABI
/// produced by `#[jit_abi]`.
#[cfg(not(target_arch = "x86_64"))]
#[macro_export]
macro_rules! jit_fn_ptr {
    (unsafe fn($($args:tt)*) -> $ret:ty) => {
        unsafe extern "C" fn($($args)*) -> $ret
    };
}

/// Function pointer type for JIT-generated TB entry points.
///
/// Matches the ABI of the backend prologue, i.e. the `#[jit_abi]`
/// ABI: SysV on x86_64 (any OS), C elsewhere.
pub type TbEntryFn = jit_fn_ptr!(unsafe fn(*mut u8, *const u8) -> usize);
