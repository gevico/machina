# Machina Engineering Guidelines

Machina organizes its engineering and code-review standards around five roles.
Every change must satisfy the checks of each role whose scope it touches.

## 1. Maintainer

- **Crate boundaries**: Respect the pure virtual workspace layout (`cli/`,
  `catalog/`, `platform/`, `accel/`, `guest/`, `hw/`, `memory/`, `system/`,
  `monitor/`, `gdbstub/`, `libs/`). Keep dependency edges acyclic and narrow.
- **Zero legacy baggage**: Replace obsolete designs directly rather than keeping
  parallel compatibility paths.
- **Commit hygiene**: Imperative `module: subject` (<= 72 chars), body wrapped
  at <= 80 chars, `Signed-off-by` present, no AI attribution lines.
- **Release & install**: Keep `catalog/`, `just install`, and `scripts/publish.sh`
  in sync whenever workspace crates or catalog directories change.

## 2. DBT Developer

- **Backend parity**: Both AArch64 and x86_64 backends must pass all shared
  `backend::conformance` tests without weakening assertions.
- **Hot-path discipline**: Avoid per-instruction memory stores, full-table scans
  on loop exit, and unnecessary host register spills in the SoftMMU fast path.
- **Exact architectural semantics**: Optimizations (PC reconstruction, native FP
  or SIMD lowering, inline indirect branch caches, TB chaining) must preserve
  exact fault PCs, IEEE-754 flags/NaN-boxing, and self-modifying-code
  invalidation.
- **Measured performance**: Validate DBT changes with benchmarks against QEMU
  TCG on both AArch64 and x86_64 hosts.

## 3. Safety & Soundness

- **Three-crate TCB**: `unsafe` Rust is strictly confined to three low-level
  crates: `accel/` (DBT/JIT `W^X` execution and helper trampolines),
  `memory/` (guest RAM allocation and uniform byte-atomic access), and
  `libs/os/` (host OS FFI shims). Every other non-test crate in the workspace
  must declare `#![forbid(unsafe_code)]`, enforced in CI by
  `source_cleanliness::workspace_crates_outside_tcb_forbid_unsafe_code`.
- **Justification & scope**: Never remove `#![forbid(unsafe_code)]` to bypass
  borrow-checker or API design. Every `unsafe` block inside the TCB requires a
  concise `// SAFETY:` comment stating the upheld invariants.
- **Concurrency & lifetime**: Shared guest RAM accesses across vCPUs, DMA,
  monitor, and GDB use uniform byte-atomic `Arc<RamBlock>` / `Arc<AddressSpace>`
  handles without raw pointers or Rust data races; cross-thread exit requests
  bind inline flags only for the active execution loop via RAII guards.

## 4. Hardware & ISA

- **Devicetree-first assembly**: Every board, SoC, and peripheral must assemble
  from DTS + `DtDriver` without board-specific hardcoding in Rust.
- **ISA fidelity**: Instruction decoding, CSR privilege checks, MMU/PMP faults,
  and interrupt delivery must match the RISC-V / LoongArch specifications and
  pass QEMU difftest/oracle checks.
- **Reset & multi-hart parity**: Every device must implement clean reset,
  honor MMIO access width, and route per-hart IRQs and wakeups accurately.
- **Canonical device modeling standard**: Follow
  [Device Modeling Standard](device-modeling.md) for crate placement,
  `RegisterBank`, unified `ClockSource` / `DeviceClock` / `Ptimer` integration,
  and the six layer conformance test requirements.

## 5. Documentation & Testing

- **Centralized tests**: Place all unit, integration, and conformance tests in
  `tests/` (`machina-tests` or `tests/mtest`), never in library `#[cfg(test)]`.
- **Regression coverage**: Every bug fix adds a targeted regression test; every
  new feature tests normal, boundary, and error paths.
- **Bilingual docs**: Keep `docs/en/` and `docs/zh/` synchronized when changing
  CLI flags, workspace layout, or hardware-model workflows.
