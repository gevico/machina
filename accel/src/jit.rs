//! JIT calling-convention helpers.
//!
//! Functions called from JIT-generated code (helper routines and
//! the TB entry prologue) must use one ABI per host architecture.
//! `jit_fn!` expands to `extern "sysv64"` on x86_64 — including
//! Windows x86_64, where the generated code still uses the SysV
//! register convention — and to `extern "C"` on other
//! architectures.

/// Define a JIT helper function with the host JIT ABI.
///
/// The whole function definition is passed to the macro; it
/// expands to the same function declared `extern "sysv64"` on
/// x86_64 and `extern "C"` elsewhere:
///
/// ```ignore
/// machina_accel::jit_fn! {
///     /// # Safety
///     /// `env` must point to a valid CPU state.
///     #[no_mangle]
///     pub unsafe fn helper_div(a: i64, b: i64) -> i64 {
///         if b == 0 { a } else { a / b }
///     }
/// }
/// ```
#[macro_export]
macro_rules! jit_fn {
    (
        $(#[$attr:meta])*
        $vis:vis unsafe fn $name:ident ( $($args:tt)* ) $(-> $ret:ty)? $body:block
    ) => {
        $(#[$attr])*
        #[cfg(target_arch = "x86_64")]
        $vis unsafe extern "sysv64" fn $name ($($args)*) $(-> $ret)? $body

        $(#[$attr])*
        #[cfg(not(target_arch = "x86_64"))]
        $vis unsafe extern "C" fn $name ($($args)*) $(-> $ret)? $body
    };
    (
        $(#[$attr:meta])*
        $vis:vis fn $name:ident ( $($args:tt)* ) $(-> $ret:ty)? $body:block
    ) => {
        $(#[$attr])*
        #[cfg(target_arch = "x86_64")]
        $vis extern "sysv64" fn $name ($($args)*) $(-> $ret)? $body

        $(#[$attr])*
        #[cfg(not(target_arch = "x86_64"))]
        $vis extern "C" fn $name ($($args)*) $(-> $ret)? $body
    };
}

/// Function pointer type for JIT-generated TB entry points.
///
/// Matches the ABI of the backend prologue, i.e. the `jit_fn!`
/// ABI: SysV on x86_64 (any OS), C elsewhere.
#[cfg(target_arch = "x86_64")]
pub type TbEntryFn = unsafe extern "sysv64" fn(*mut u8, *const u8) -> usize;

/// Function pointer type for JIT-generated TB entry points.
///
/// Matches the ABI of the backend prologue, i.e. the `jit_fn!`
/// ABI: SysV on x86_64 (any OS), C elsewhere.
#[cfg(not(target_arch = "x86_64"))]
pub type TbEntryFn = unsafe extern "C" fn(*mut u8, *const u8) -> usize;
