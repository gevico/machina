//! Zero-cost safe JIT helper trampolines.
//!
//! Guest frontends (`guest/riscv`, `guest/loongarch`) and `system` write
//! helper functions in 100% safe Rust taking `&mut Env`. This module (inside
//! the `machina-accel` trusted core) generates monomorphized `#[jit_abi]`
//! `unsafe extern` trampolines and exposes only their opaque `u64` addresses
//! to `ir.gen_call(...)` and `SoftMmuConfig`, so upper-layer crates enforce
//! `#![forbid(unsafe_code)]` while keeping zero runtime overhead and sound
//! Rust APIs.

use std::any::TypeId;
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use crate::jit_abi;

#[derive(Clone, Copy, PartialEq, Eq)]
enum HelperEnvKind {
    Pure,
    Typed(TypeId),
}

fn helper_registry() -> &'static RwLock<HashMap<u64, HelperEnvKind>> {
    static REG: OnceLock<RwLock<HashMap<u64, HelperEnvKind>>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(HashMap::new()))
}

fn register_helper(addr: u64, kind: HelperEnvKind) -> u64 {
    let reg = helper_registry();
    if reg.read().unwrap().get(&addr).copied() == Some(kind) {
        return addr;
    }
    reg.write().unwrap().insert(addr, kind);
    addr
}

/// Verify that `addr` was produced by `accel::helper` for either a pure
/// numeric helper (`Some(false)`) or a typed helper matching `Env` or its
/// `#[repr(C)]` `BaseEnv` prefix (`Some(true)`). Returns `None` when `addr`
/// is unregistered or belongs to a different `Env` type.
#[must_use]
pub(crate) fn registered_helper_requires_env<Env: 'static, BaseEnv: 'static>(
    addr: u64,
) -> Option<bool> {
    let reg = helper_registry().read().unwrap();
    match reg.get(&addr).copied() {
        Some(HelperEnvKind::Pure) => Some(false),
        Some(HelperEnvKind::Typed(tid)) => (tid == TypeId::of::<Env>()
            || tid == TypeId::of::<BaseEnv>())
        .then_some(true),
        None => None,
    }
}

/// Safe JIT helper taking `(&mut Env) -> u64`.
pub trait JitHelper0<Env> {
    fn call(env: &mut Env) -> u64;
}

/// Safe JIT helper taking `(&mut Env, u64) -> u64`.
pub trait JitHelper1<Env> {
    fn call(env: &mut Env, a0: u64) -> u64;
}

/// Safe JIT helper taking `(&mut Env, u64, u64) -> u64`.
pub trait JitHelper2<Env> {
    fn call(env: &mut Env, a0: u64, a1: u64) -> u64;
}

/// Safe JIT helper taking `(&mut Env, u64, u64, u64) -> u64`.
pub trait JitHelper3<Env> {
    fn call(env: &mut Env, a0: u64, a1: u64, a2: u64) -> u64;
}

/// Safe JIT helper taking `(&mut Env, u64, u64, u64, u64) -> u64`.
pub trait JitHelper4<Env> {
    fn call(env: &mut Env, a0: u64, a1: u64, a2: u64, a3: u64) -> u64;
}

/// Safe JIT helper taking `(&mut Env, u64, u64, u64, u64, u64) -> u64`.
pub trait JitHelper5<Env> {
    fn call(env: &mut Env, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> u64;
}

/// Safe SoftMMU load helper taking `(&mut Env, u64, u32) -> u64`.
pub trait JitLoadHelper<Env> {
    fn call(env: &mut Env, gva: u64, size: u32) -> u64;
}

/// Safe SoftMMU store helper taking `(&mut Env, u64, u64, u32)`.
pub trait JitStoreHelper<Env> {
    fn call(env: &mut Env, gva: u64, val: u64, size: u32);
}

/// Safe pure JIT helper taking `(u64) -> u64`.
pub trait JitPure1 {
    fn call(a0: u64) -> u64;
}

/// Safe pure JIT helper taking `(u64, u64) -> u64`.
pub trait JitPure2 {
    fn call(a0: u64, a1: u64) -> u64;
}

/// Safe pure JIT helper taking `(u64, u64, u64) -> u64`.
pub trait JitPure3 {
    fn call(a0: u64, a1: u64, a2: u64) -> u64;
}

/// Safe pure JIT helper taking `(i64, i64) -> i64`.
pub trait JitPure2I64 {
    fn call(a0: i64, a1: i64) -> i64;
}

#[jit_abi]
unsafe fn trampoline_0<Env, H: JitHelper0<Env>>(env: *mut u8) -> u64 {
    // SAFETY: JIT generated code passes the pinned active vCPU env pointer.
    let cpu = unsafe { &mut *env.cast::<Env>() };
    H::call(cpu)
}

#[jit_abi]
unsafe fn trampoline_1<Env, H: JitHelper1<Env>>(env: *mut u8, a0: u64) -> u64 {
    // SAFETY: JIT generated code passes the pinned active vCPU env pointer.
    let cpu = unsafe { &mut *env.cast::<Env>() };
    H::call(cpu, a0)
}

#[jit_abi]
unsafe fn trampoline_2<Env, H: JitHelper2<Env>>(
    env: *mut u8,
    a0: u64,
    a1: u64,
) -> u64 {
    // SAFETY: JIT generated code passes the pinned active vCPU env pointer.
    let cpu = unsafe { &mut *env.cast::<Env>() };
    H::call(cpu, a0, a1)
}

#[jit_abi]
unsafe fn trampoline_3<Env, H: JitHelper3<Env>>(
    env: *mut u8,
    a0: u64,
    a1: u64,
    a2: u64,
) -> u64 {
    // SAFETY: JIT generated code passes the pinned active vCPU env pointer.
    let cpu = unsafe { &mut *env.cast::<Env>() };
    H::call(cpu, a0, a1, a2)
}

#[jit_abi]
unsafe fn trampoline_4<Env, H: JitHelper4<Env>>(
    env: *mut u8,
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
) -> u64 {
    // SAFETY: JIT generated code passes the pinned active vCPU env pointer.
    let cpu = unsafe { &mut *env.cast::<Env>() };
    H::call(cpu, a0, a1, a2, a3)
}

#[jit_abi]
unsafe fn trampoline_5<Env, H: JitHelper5<Env>>(
    env: *mut u8,
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
) -> u64 {
    // SAFETY: JIT generated code passes the pinned active vCPU env pointer.
    let cpu = unsafe { &mut *env.cast::<Env>() };
    H::call(cpu, a0, a1, a2, a3, a4)
}

#[jit_abi]
unsafe fn trampoline_load<Env, H: JitLoadHelper<Env>>(
    env: *mut u8,
    gva: u64,
    size: u32,
) -> u64 {
    // SAFETY: JIT generated code passes the pinned active vCPU env pointer.
    let cpu = unsafe { &mut *env.cast::<Env>() };
    H::call(cpu, gva, size)
}

#[jit_abi]
unsafe fn trampoline_store<Env, H: JitStoreHelper<Env>>(
    env: *mut u8,
    gva: u64,
    val: u64,
    size: u32,
) {
    // SAFETY: JIT generated code passes the pinned active vCPU env pointer.
    let cpu = unsafe { &mut *env.cast::<Env>() };
    H::call(cpu, gva, val, size);
}

#[jit_abi]
fn trampoline_pure_1<H: JitPure1>(a0: u64) -> u64 {
    H::call(a0)
}

#[jit_abi]
fn trampoline_pure_2<H: JitPure2>(a0: u64, a1: u64) -> u64 {
    H::call(a0, a1)
}

#[jit_abi]
fn trampoline_pure_3<H: JitPure3>(a0: u64, a1: u64, a2: u64) -> u64 {
    H::call(a0, a1, a2)
}

#[jit_abi]
fn trampoline_pure_2_i64<H: JitPure2I64>(a0: i64, a1: i64) -> i64 {
    H::call(a0, a1)
}

#[must_use]
pub fn addr_0<Env: 'static, H: JitHelper0<Env>>() -> u64 {
    register_helper(
        trampoline_0::<Env, H> as *const () as u64,
        HelperEnvKind::Typed(TypeId::of::<Env>()),
    )
}

#[must_use]
pub fn addr_1<Env: 'static, H: JitHelper1<Env>>() -> u64 {
    register_helper(
        trampoline_1::<Env, H> as *const () as u64,
        HelperEnvKind::Typed(TypeId::of::<Env>()),
    )
}

#[must_use]
pub fn addr_2<Env: 'static, H: JitHelper2<Env>>() -> u64 {
    register_helper(
        trampoline_2::<Env, H> as *const () as u64,
        HelperEnvKind::Typed(TypeId::of::<Env>()),
    )
}

#[must_use]
pub fn addr_3<Env: 'static, H: JitHelper3<Env>>() -> u64 {
    register_helper(
        trampoline_3::<Env, H> as *const () as u64,
        HelperEnvKind::Typed(TypeId::of::<Env>()),
    )
}

#[must_use]
pub fn addr_4<Env: 'static, H: JitHelper4<Env>>() -> u64 {
    register_helper(
        trampoline_4::<Env, H> as *const () as u64,
        HelperEnvKind::Typed(TypeId::of::<Env>()),
    )
}

#[must_use]
pub fn addr_5<Env: 'static, H: JitHelper5<Env>>() -> u64 {
    register_helper(
        trampoline_5::<Env, H> as *const () as u64,
        HelperEnvKind::Typed(TypeId::of::<Env>()),
    )
}

#[must_use]
pub fn addr_load<Env: 'static, H: JitLoadHelper<Env>>() -> u64 {
    register_helper(
        trampoline_load::<Env, H> as *const () as u64,
        HelperEnvKind::Typed(TypeId::of::<Env>()),
    )
}

#[must_use]
pub fn addr_store<Env: 'static, H: JitStoreHelper<Env>>() -> u64 {
    register_helper(
        trampoline_store::<Env, H> as *const () as u64,
        HelperEnvKind::Typed(TypeId::of::<Env>()),
    )
}

#[must_use]
pub fn addr_pure_1<H: JitPure1>() -> u64 {
    register_helper(
        trampoline_pure_1::<H> as *const () as u64,
        HelperEnvKind::Pure,
    )
}

#[must_use]
pub fn addr_pure_2<H: JitPure2>() -> u64 {
    register_helper(
        trampoline_pure_2::<H> as *const () as u64,
        HelperEnvKind::Pure,
    )
}

#[must_use]
pub fn addr_pure_3<H: JitPure3>() -> u64 {
    register_helper(
        trampoline_pure_3::<H> as *const () as u64,
        HelperEnvKind::Pure,
    )
}

#[must_use]
pub fn addr_pure_2_i64<H: JitPure2I64>() -> u64 {
    register_helper(
        trampoline_pure_2_i64::<H> as *const () as u64,
        HelperEnvKind::Pure,
    )
}

/// Obtain the JIT-callable host function address (`u64`) for a safe Rust
/// helper function without requiring any `unsafe` in the caller crate.
#[macro_export]
macro_rules! jit_helper {
    ($env:ty, $func:path, 0) => {{
        struct __H;
        impl $crate::helper::JitHelper0<$env> for __H {
            #[inline(always)]
            fn call(env: &mut $env) -> u64 {
                $func(env)
            }
        }
        $crate::helper::addr_0::<$env, __H>()
    }};
    ($env:ty, $func:path, 1) => {{
        struct __H;
        impl $crate::helper::JitHelper1<$env> for __H {
            #[inline(always)]
            fn call(env: &mut $env, a0: u64) -> u64 {
                $func(env, a0)
            }
        }
        $crate::helper::addr_1::<$env, __H>()
    }};
    ($env:ty, $func:path, 2) => {{
        struct __H;
        impl $crate::helper::JitHelper2<$env> for __H {
            #[inline(always)]
            fn call(env: &mut $env, a0: u64, a1: u64) -> u64 {
                $func(env, a0, a1)
            }
        }
        $crate::helper::addr_2::<$env, __H>()
    }};
    ($env:ty, $func:path, 3) => {{
        struct __H;
        impl $crate::helper::JitHelper3<$env> for __H {
            #[inline(always)]
            fn call(env: &mut $env, a0: u64, a1: u64, a2: u64) -> u64 {
                $func(env, a0, a1, a2)
            }
        }
        $crate::helper::addr_3::<$env, __H>()
    }};
    ($env:ty, $func:path, 4) => {{
        struct __H;
        impl $crate::helper::JitHelper4<$env> for __H {
            #[inline(always)]
            fn call(env: &mut $env, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
                $func(env, a0, a1, a2, a3)
            }
        }
        $crate::helper::addr_4::<$env, __H>()
    }};
    ($env:ty, $func:path, 5) => {{
        struct __H;
        impl $crate::helper::JitHelper5<$env> for __H {
            #[inline(always)]
            fn call(
                env: &mut $env,
                a0: u64,
                a1: u64,
                a2: u64,
                a3: u64,
                a4: u64,
            ) -> u64 {
                $func(env, a0, a1, a2, a3, a4)
            }
        }
        $crate::helper::addr_5::<$env, __H>()
    }};
    ($env:ty, $func:path, load) => {{
        struct __H;
        impl $crate::helper::JitLoadHelper<$env> for __H {
            #[inline(always)]
            fn call(env: &mut $env, gva: u64, size: u32) -> u64 {
                $func(env, gva, size)
            }
        }
        $crate::helper::addr_load::<$env, __H>()
    }};
    ($env:ty, $func:path, store) => {{
        struct __H;
        impl $crate::helper::JitStoreHelper<$env> for __H {
            #[inline(always)]
            fn call(env: &mut $env, gva: u64, val: u64, size: u32) {
                $func(env, gva, val, size);
            }
        }
        $crate::helper::addr_store::<$env, __H>()
    }};
    (pure1, $func:path) => {{
        struct __H;
        impl $crate::helper::JitPure1 for __H {
            #[inline(always)]
            fn call(a0: u64) -> u64 {
                $func(a0)
            }
        }
        $crate::helper::addr_pure_1::<__H>()
    }};
    (pure2, $func:path) => {{
        struct __H;
        impl $crate::helper::JitPure2 for __H {
            #[inline(always)]
            fn call(a0: u64, a1: u64) -> u64 {
                $func(a0, a1)
            }
        }
        $crate::helper::addr_pure_2::<__H>()
    }};
    (pure3, $func:path) => {{
        struct __H;
        impl $crate::helper::JitPure3 for __H {
            #[inline(always)]
            fn call(a0: u64, a1: u64, a2: u64) -> u64 {
                $func(a0, a1, a2)
            }
        }
        $crate::helper::addr_pure_3::<__H>()
    }};
    (pure2_i64, $func:path) => {{
        struct __H;
        impl $crate::helper::JitPure2I64 for __H {
            #[inline(always)]
            fn call(a0: i64, a1: i64) -> i64 {
                $func(a0, a1)
            }
        }
        $crate::helper::addr_pure_2_i64::<__H>()
    }};
}
