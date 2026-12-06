/// Sums three arguments through the host JIT ABI.
#[machina_accel::jit_abi]
unsafe fn add3(a: u64, b: u64, c: u64) -> u64 {
    a + b + c
}

/// Safe `pub` fn through the same attribute.
#[machina_accel::jit_abi]
pub fn triple(x: u64) -> u64 {
    x * 3
}

#[test]
fn jit_abi_unsafe_fn() {
    let f: machina_accel::jit_fn_ptr!(unsafe fn(u64, u64, u64) -> u64) = add3;
    // Safety: `add3` is a pure arithmetic helper.
    assert_eq!(unsafe { f(1, 2, 3) }, 6);
}

#[test]
fn jit_abi_safe_pub_fn() {
    let f: machina_accel::jit_fn_ptr!(unsafe fn(u64) -> u64) = triple;
    // Safety: `triple` is a pure arithmetic helper.
    assert_eq!(unsafe { f(14) }, 42);
}
