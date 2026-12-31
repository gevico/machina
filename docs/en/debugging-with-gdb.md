# Debugging Machina with GDB

Machina provides Python GDB helper scripts under `scripts/gdb/` to simplify both host-side emulator debugging (`rust-gdb` attached to `target/debug/machina`) and guest-side remote debugging (`riscv64-elf-gdb` attached to `machina -s -S`).

## Architecture

| File | Role |
|---|---|
| `scripts/gdb/machina-gdb.py` | Entry point sourced by GDB; registers Rust stdlib printers and loads helper modules |
| `scripts/gdb/helper/constants.py` | Single source of truth for Machina type paths, offsets, register names, and CSR tables |
| `scripts/gdb/helper/layout.py` | Generic Rust wrapper readers (`Atomic*`, `Arc`, `Box`, `Option`, `Vec`, `parking_lot`, `DeviceRegs`) |
| `scripts/gdb/helper/printers.py` | GDB pretty-printer collection (`machina`) for noisy internal wrapper types |
| `scripts/gdb/helper/runtime.py` | Machina domain traversal (CPU, CSRs, TLB, PMP, Sv39/Sv48 page-table walk, AddressSpace, TbStore, Machine, IR) and `$machina_*` convenience functions |
| `scripts/gdb/helper/commands.py` | `machina-*` user commands |
| `scripts/gdb/helper/gdb_bridge.py` | Thin wrappers around the GDB Python API and aligned table formatting |

## Loading the Helpers

### Host Emulator Debugging

Launch `rust-gdb` on the debug `machina` binary with the helpers preloaded:

```bash
just gdb -M riscv64-ref -nographic -kernel path/to/kernel
```

Or source manually inside any GDB session:

```gdb
(gdb) source scripts/gdb/machina-gdb.py
```

### Remote Guest Debugging

Start Machina paused with its GDB stub listening on port `1234`:

```bash
machina -M riscv64-ref -nographic -s -S -kernel path/to/guest.elf
```

In another terminal, attach a RISC-V GDB client with the helpers preloaded:

```bash
just gdb-guest 1234 path/to/guest.elf
```

Or connect manually:

```gdb
(gdb) source scripts/gdb/machina-gdb.py
(gdb) machina-connect localhost:1234
```

## Pretty-Printers

The `machina` pretty-printer collection collapses noisy `UnsafeCell` and lock internals into readable summaries:

| Printer | Matched Rust Types |
|---|---|
| `AtomicScalar` | `core::sync::atomic::Atomic*` (`AtomicBool`, `AtomicU64`, `AtomicI32`, ...) |
| `GuestAddr` | `machina_core::address::{GPA, GVA, HVA}` |
| `DeviceRegs` | `machina_core::device_cell::{DeviceRegs, DeviceRefCell, DeviceCell}` |
| `ParkingLotMutex` | `lock_api::mutex::Mutex<parking_lot::raw_mutex::RawMutex, T>` |
| `ParkingLotRwLock` | `lock_api::rwlock::RwLock<parking_lot::raw_rwlock::RawRwLock, T>` |
| `ExitFlagSlot` | `machina_accel::exec::exit_flag::ExitFlagSlot` |
| `TlbEntry` | `machina_guest_riscv::riscv::mmu::TlbEntry`, `machina_guest_loongarch::loongarch::mmu::FastTlbEntry` |
| `TranslationBlock` | `machina_accel::ir::tb::TranslationBlock` |

Use `p/r <expr>` in GDB whenever you need the raw DWARF struct layout.

## Convenience Functions

Convenience functions return typed pointers (`*T`) so you can navigate deep Machina objects without spelling out lock or smart-pointer internals:

| Function | Returns |
|---|---|
| `$machina_rv_cpu(expr)` | `*RiscvCpu` from `FullSystemCpu`, `Box<FullSystemCpu>`, or `RiscvCpu` |
| `$machina_la_cpu(expr)` | `*LoongArchCpu` from `LoongArchFullSystemCpu` or `LoongArchCpu` |
| `$machina_as(expr)` | `*AddressSpace` from `Machine`, `FullSystemCpu`, or `Arc<AddressSpace>` |
| `$machina_flat_view(expr)` | `*FlatView` from `AddressSpace` or `Machine` |
| `$machina_tb(store, idx)` | `*TranslationBlock` from `ExecEnv`, `SharedState`, or `TbStore` |

## Commands

| Command | Mode | Description |
|---|---|---|
| `machina-version` | Both | Print Machina workspace version |
| `machina-connect [host:port]` | Remote | Connect to Machina's `-gdb` RSP stub (defaults to `localhost:1234`) |
| `machina-regs [expr]` | Both | Print RISC-V or LoongArch GPRs with ABI names, PC, and summary metadata |
| `machina-csrs [expr]` | Both | Print and decode RISC-V (`mstatus`, `satp`, `mcause`, `mie`/`mip`, ...) or LoongArch CSRs |
| `machina-ptwalk <gva> [expr]` | Both | Walk RISC-V Sv39/Sv48/Sv57 page tables and print every PTE level and final GPA |
| `machina-pmp [expr]` | Both | Decode active RISC-V PMP regions (`TOR`/`NA4`/`NAPOT`, `L/R/W/X`, `[start, end)`) and `mseccfg` |
| `machina-tlb [expr]` | Host | List valid entries in RISC-V `Mmu::tlb` or LoongArch `fast_tlb` |
| `machina-memmap [expr]` | Host | Print flattened `AddressSpace` / `FlatView` GPA ranges (`RAM`/`ROM`/`MMIO`) |
| `machina-tbs [expr] [limit]` | Host | Print `TbStore` summary and recent `TranslationBlock` entries |
| `machina-stats [expr]` | Host | Print `ExecStats` lookup and chaining breakdown |
| `machina-devices [expr]` | Host | List devicetree-probed `DtInstance` devices on a `Machine` |
| `machina-ir [expr]` | Host | Dump TCG IR operations in an `accel::ir::Context` |

When `[expr]` is omitted in host mode, commands automatically inspect common frame locals (`self`, `fs`, `cpu`, `shared`, `env`, `machine`, `ir`).

## Smoke Test

Run the end-to-end smoke test (boots a live `machina` RISC-V instance with `-gdb -S`, connects GDB, loads `scripts/gdb/machina-gdb.py`, and verifies printers, functions, commands, stepping, and Sv39 page-table walking):

```bash
just gdb-smoke-test
```

## Maintenance Convention

Rust definitions whose field names or layout are read by `scripts/gdb/` carry a `// COUPLED: scripts/gdb/...` marker. When editing a coupled struct, update the referenced helper module in the same commit:

```bash
rg -n "COUPLED: scripts/gdb" accel/ guest/ libs/ memory/ platform/ system/
```
