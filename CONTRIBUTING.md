# Contributing to Machina

Thank you for contributing to Machina. This document summarizes the core
coding standards, Rust guidelines, and Git commit conventions enforced across
the repository. For extended guides, see
[docs/en/contributing.md](docs/en/contributing.md) and
[docs/zh/contributing.md](docs/zh/contributing.md).

## Rust & Code Style

- **Formatting**: Run `just fmt` (`cargo fmt --all`) before committing.
  `just fmt-check` must pass in CI.
- **Line width & indentation**: Maximum **80 columns** for all source code and
  code comments; 4-space indentation, no tabs. Markdown files are exempt from
  the 80-column limit.
- **Linting**: `just clippy` (`cargo clippy --workspace -- -D warnings -A
  clippy::pedantic -A clippy::nursery`) must pass with zero warnings on Linux,
  macOS, and Windows targets.
- **Comments**: Write code comments in concise English and place them only at
  key logic points or non-obvious invariants.
- **Unsafe Rust boundary (3-crate TCB)**:
  - `unsafe` Rust is permitted **only** inside `accel/`, `memory/`, and
    `libs/os/`.
  - Every other workspace crate enforces `#![forbid(unsafe_code)]`, verified
    automatically by
    `source_cleanliness::workspace_crates_outside_tcb_forbid_unsafe_code`.
  - Every `unsafe` block inside the 3-crate TCB must remain narrowly scoped
    and include a concise `// SAFETY:` comment explaining why the invariants
    hold.
- **Test centralization**:
  - Place all unit, integration, and regression tests under `tests/`
    (`machina-tests`).
  - Do not add `#[cfg(test)] mod tests` blocks inside library crates; expose
    minimal `pub` interfaces when test access is required.
  - Every bug fix should include a regression test; every new feature should
    cover expected paths, edge cases, and error paths.

## Commit Message Style

Keep commits small, logical, and bisectable: **one module or one subsystem per
commit**, with `cargo check --workspace --tests` passing at every commit.

### Subject Line

```text
<module>: <imperative summary>
```

- **Length**: `<= 72` characters.
- **Language**: English, imperative mood (`add`, `fix`, `harden`, `remove`),
  lowercase after the colon, no trailing period.
- **Scope**: Name a single crate or subsystem matching the directory layout
  (`memory`, `core`, `accel`, `guest/riscv`, `guest/loongarch`, `hw/intc`,
  `system`, `platform`, `gdbstub`, `cli`, `scripts/gdb`, `tests`, `docs`).

Good examples:

```text
memory: use uniform AtomicU64 words in RamBlock
accel: validate backend guest_base_offset against Env size
guest/riscv: bump RAM version on set_ram rebind
gdbstub: reject trailing lone escape byte in binary X packets
docs: update README and add CONTRIBUTING.md
```

Avoid grouping unrelated subsystems into one commit (for example,
`accel,memory,system: misc fixes`).

### Commit Body

- Separate the body from the subject line with one blank line.
- Wrap body lines at **<= 72–80 columns**.
- Describe **what** changed and **why** — include root causes, concurrency or
  safety invariants, and ISA/hardware specification references when relevant.
- End every commit with a Developer Certificate of Origin sign-off using
  `git commit -s`:

```text
Signed-off-by: Your Name <you@example.com>
```

- Do not add `Co-Authored-By` trailers or automated tool signatures to commit
  messages or pull requests.

Example commit:

```text
gdbstub: reject trailing lone escape byte in binary X packets

Validate that RSP binary X memory-write headers contain strict unsigned
hexadecimal address and length fields, reject trailing lone 0x7d escape
bytes, and verify the unescaped byte count matches the declared length.

Signed-off-by: Your Name <you@example.com>
```

## Pull Request Workflow

1. Create a topic branch from `main` using a descriptive prefix such as
   `feat/`, `fix/`, `refactor/`, `docs/`, or `test/`.
2. Run the local quality gates before pushing:

   ```bash
   just fmt-check
   just clippy
   just test
   ```

   When modifying `gdbstub/` or `scripts/gdb/`, also run:

   ```bash
   just gdb-smoke-test
   ```

   When modifying `.agents/`, also run:

   ```bash
   just check-agent-skills
   ```

3. Open a pull request against `main` with a concise summary of changes and
   verification results.
