# Machina Agent Guide

This file is the shared source of project instructions for AI agents and
human contributors working in this repository. Tool-specific files such as
`CLAUDE.md`, `GEMINI.md`, and `.github/copilot-instructions.md` should stay
thin and point back here.

Detailed coding guidelines live under `docs/en/` (English) and `docs/zh/`
(Chinese). When in doubt, this file takes precedence.

## Repo Layout

- **Rust workspace**: Machina is a multi-crate Rust workspace.
- **Documentation**: User and developer docs live in `docs/en/` and
  `docs/zh/`.
- **Tests**: All tests live in the `tests/` crate (`machina-tests`).
- **Tools**: Developer tools live under `tools/` and `scripts/`.
- **Agent skills**: Reusable agent workflows live under `.agents/skills/`.
- **Build artifacts**: Cargo output lives under `target/` and must not be
  committed.

## Agent Skills

Skills live under `.agents/skills/<skill-name>/SKILL.md`. Agents that support
skills should load the matching skill before starting the task. Agents without
native skill support should read the corresponding `SKILL.md` file directly
and follow it as task-specific guidance.

Use these specialized skills for common tasks:

- `machina-code-explorer`: Find definitions, call sites, crate boundaries,
  device models, target code, or QEMU-inspired subsystem mappings.
- `machina-device-modeling`: Standardize and dynamically synthesize new
  peripheral device models from DTS, driver source code, or specs, then build,
  test, and run them live.
- `machina-build`: Build Machina, run `cargo check`, or debug Rust build
  failures.
- `machina-testing`: Choose, add, list, or run Machina tests, including
  targeted `machina-tests` filters.
- `machina-code-reviewer`: Review Machina PRs, local diffs, commits, or
  mailing-list patch series.
- `machina-issue-helper`: Summarize or prepare to debug GitHub issues, bug
  reports, feature requests, or reproduction notes.
- `machina-qemu-oracle`: Compare Machina behavior with QEMU or use oracle and
  difftest tooling.

Validate skill metadata with:

```bash
just check-agent-skills
```

## Source Code Layout

Machina is a pure virtual Cargo workspace (`default-members = ["cli"]`) with no
top-level `src/` directory:

- **`cli/`**: `machina` CLI executable, difftest runner, and argument handling.
- **`catalog/`**: Embedded & installable hardware catalog (`boards/`, `socs/`,
  `include/`, `snippets/`, `firmware/`).
- **`platform/`**: Devicetree-driven board discovery, fixups, boot protocols,
  and machine assembly (`Machine`, `HwRoot`).
- **`accel/`**: Execution loop, DBT compiler (AArch64 and x86_64 backends),
  IR optimizer, register allocator, and CPU run state.
- **`guest/`**: Guest architecture decoders, translators, MMU, and CPU state
  (`riscv/`, `loongarch/`).
- **`hw/`**: Device models and devicetree drivers (`core/`, `char/`, `intc/`,
  `virtio/`, `riscv/`, `loongarch/`, `dma/`, `firmware/`, `gpio/`, `i2c/`,
  `misc/`, `rtc/`, `sd/`, `sensor/`, `ssi/`, `storage/`, `timer/`, `watchdog/`).
- **`memory/`**: Address spaces, memory regions, and transactions.
- **`system/`**: Multi-vCPU execution, power state, GDB/monitor hooks, and
  SMP orchestration.
- **`monitor/`**: QMP/HMP monitor handling.
- **`gdbstub/`**: GDB remote protocol support.
- **`libs/`**: Foundational low-level libraries (`core/`, `util/`, `decode/`,
  `disas/`, `softfloat/`, `dt/`).
- **`firmware/`**: Boot firmware sources (RustSBI) and build scripts.
- **`tests/`**: Centralized `machina-tests` crate, `tests/mtest`, and
  `tests/images/`.
- **`tools/`**: Developer and oracle tooling.
- **`scripts/`**: CI, smoke test, and release scripts.

## Quick Start

```bash
just build          # build all crates (debug)
just release        # build all crates (release)
just test           # run all tests
just clippy         # lint with -D warnings
just fmt            # auto-format
just fmt-check      # check formatting
just docs           # generate rustdocs
just clean          # clean build artifacts
```

## Boundary Constraints

### Unsafe Rust

Machina follows a strict three-crate Trusted Computing Base (TCB) for `unsafe`
Rust:

- **`accel/`**: JIT `W^X` code buffer emission/execution, `cpu_exec_loop`,
  inline backend assembly, and monomorphized `#[jit_abi]` helper trampolines.
- **`memory/`**: Host `mmap` guest RAM allocation, safe uniform byte-atomic
  `RamBlock` / `AddressSpace` primitives, and `GuestCodeView`.
- **`libs/os/`**: Host OS FFI shims (`termios`, Linux TAP / Unix pipes /
  `poll`, POSIX `SIGSEGV`/`SIGBUS` diagnostics, `SIGTERM`, and `MmapMut`
  file backing).

Every other workspace crate (`cli`, `platform`, `system`, `guest/*`, `hw/*`,
`catalog`, `monitor`, `gdbstub`, `libs/{core,util,decode,disas,softfloat,dt}`,
`tools/*`, `accel/macros`, `hw/core/macros`, `tests/mtest`) enforces
`#![forbid(unsafe_code)]`, verified by
`source_cleanliness::workspace_crates_outside_tcb_forbid_unsafe_code`. Every
`unsafe` block inside the 3-crate TCB requires a concise `// SAFETY:` comment
and must remain narrowly scoped.

Role-specific coding and review guidelines live in `docs/en/guidelines/` and
`docs/zh/guidelines/`.

### Test Centralization

All tests must live in the `tests/` crate. Do not add tests in individual
crate `#[cfg(test)] mod tests` blocks or per-crate `tests/` directories.
Individual crates expose `pub` interfaces for the test crate to call.

## Development Workflows

### Device Models

- Follow `docs/en/guidelines/device-modeling.md` /
  `docs/zh/guidelines/device-modeling.md` and the `machina-device-modeling`
  skill when adding or synthesizing new peripherals.
- Discover missing DTS devices with `machina --inspect-dts <path> --json` and
  verify against `tests/src/device_conformance.rs` and `source_cleanliness::`.
- Use `RegisterBank`, `DeviceRegs<T>`, `#[derive(SysBusDevice)]`, and the
  unified `ClockSource` / `DeviceClock` / `Ptimer` facade; preserve reset
  behavior, MMIO access width, IRQ delivery, and CPU affinity.
- Use `machina-qemu-oracle` when behavior should match QEMU.

### QEMU Parity

- Keep QEMU observations explicit in test names, comments, or failure output.
- Do not weaken oracle assertions to match broken Machina behavior.
- Prefer narrow regression tests in `tests/src/` before changing behavior.

### Monitor and Tooling

- Monitor and QMP-like behavior belongs under `monitor/`.
- Developer utilities belong under `tools/` or `scripts/`.
- Generated or local-only artifacts must stay out of commits.

## Code Style

- 80-column line width for all code and code comments.
- Markdown documentation is exempt from the 80-column limit.
- 4-space indentation, no tabs.
- Run `cargo fmt` before committing.
- `cargo clippy -- -D warnings` must pass with zero warnings.
- Comments must be English and only at key logic points.

Full style guide: `docs/en/contributing.md` / `docs/zh/contributing.md`.

## Commit Style

- English commit messages.
- Format: `module: subject` in imperative mood, subject <= 72 characters.
- Body: describe what changed and why, wrapped at <= 80 columns.
- Add `Signed-off-by: Name <email>` for commits in this repository.
- Do not add AI-related sign-off lines such as `Co-Authored-By: Claude`.
- Keep commits small and bisectable.

Full git guidelines:
`docs/en/contributing.md#part-4-git-guidelines` /
`docs/zh/contributing.md#part-4-git-指南`.

## Testing Rules

- Every bug fix must add or update a regression test.
- Every new feature must include tests for expected path, edge cases, and
  failure cases.
- A change is not done if tests fail, are silently skipped, or do not check
  the claimed behavior.
- Run the narrowest useful tests while iterating, then full validation before
  finishing.

Full testing guide:
`docs/en/contributing.md#part-5-testing-guide` /
`docs/zh/contributing.md#part-5-测试指南`.

## Quality Gates

Before submitting any change:

1. `just fmt-check` passes.
2. `just clippy` passes.
3. `just test` passes.
4. `just check-agent-skills` passes when `.agents/` changes.
5. Relevant documentation is updated.
