<h1 align="center">Machina</h1>

<p align="center">
  English | <a href="README.zh.md">中文</a>
</p>

<p align="center">
  <a href="https://github.com/gevico/machina/actions/workflows/check.yml"><img src="https://github.com/gevico/machina/actions/workflows/check.yml/badge.svg" alt="Check"></a>
  <a href="https://github.com/gevico/machina/actions/workflows/machina-tests.yml"><img src="https://github.com/gevico/machina/actions/workflows/machina-tests.yml/badge.svg" alt="Tests"></a>
  <img src="https://img.shields.io/badge/Rust-2021-orange?logo=rust" alt="Rust">
  <img src="https://img.shields.io/badge/Hosts-Linux%20%7C%20macOS%20%7C%20Windows-blue" alt="Hosts">
  <img src="https://img.shields.io/badge/Guests-RISC--V%2064%20%7C%20LoongArch64-teal" alt="Guests">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-green" alt="License: MIT"></a>
</p>

<p align="center">
  A fast, devicetree-driven full-system emulator in Rust for RISC-V, LoongArch64, and heterogeneous multi-core machines.
</p>

## Highlights

- **Fast native JIT**: AArch64 and x86_64 host backends averaging **3.8x** faster than QEMU 11.1 TCG on Apple Silicon.
- **Broad ISA support**: RISC-V RVA22/RVA23 (`V` / RVV 1.0, scalar crypto, bitmanip, AIA, Sstc, Smepmp, T-Head C908) and LoongArch64.
- **Devicetree-composed machines**: Built-in `riscv64-ref`, `k230`, `loongarch64-ref`, and `hetero-demo` (RISC-V + LoongArch), plus external `-B` board directories and DTS overlays.
- **Debugging built in**: GDB remote stub with Python helpers, QMP/HMP monitor, and QEMU instruction-level difftest.

## Performance

Release build vs. QEMU 11.1.1 TCG on Apple Silicon (`aarch64-apple-darwin`):

| Workload | Machina (ms) | QEMU TCG (ms) | Speedup |
|---|---:|---:|---:|
| `mem_stream_10x` | 135.2 | 278.5 | **2.06x** |
| `fp64_fma` | 176.6 | 739.0 | **4.19x** |
| `jalr_dispatch_3x` | 108.6 | 648.0 | **5.97x** |
| `rvv_saxpy_6x` | 169.2 | 664.9 | **3.93x** |
| `int_mixed_call` | 95.8 | 382.0 | **3.99x** |
| **Geomean** | — | — | **3.81x** |

## Quick Start

### Build

```bash
git clone https://github.com/gevico/machina.git
cd machina
just release
```

### Run

```bash
# List available boards
./target/release/machina --list-boards

# Boot a RISC-V kernel with built-in SBI
./target/release/machina -M riscv64-ref -cpu rva23 -smp 2 -m 256 -nographic \
  -bios builtin -kernel path/to/Image

# Boot a bare-metal binary
./target/release/machina -M riscv64-ref -nographic -bios none -kernel path/to/app.bin

# Load an external devicetree board project
./target/release/machina -B ./my-boards -M my-board -nographic -bios none -kernel app.bin

# Boot a heterogeneous RISC-V + LoongArch machine
./target/release/machina -M hetero-demo -smp 2 -nographic -bios none \
  -device loader,file=rv.bin,addr=0x80000000,cpu-num=0,force-raw=on \
  -device loader,file=la.bin,addr=0x90000000,cpu-num=1,force-raw=on

# Wait for GDB on tcp::1234 (connect with `just gdb-guest 1234 app.elf`)
./target/release/machina -M riscv64-ref -nographic -bios none -kernel app.elf -s -S
```

### Console Shortcuts (`-nographic`)

Press and release `Ctrl+A`, then press:

| Key | Action |
|---|---|
| `X` | Exit emulator |
| `C` | Toggle monitor console |
| `H` | Show help |

## Documentation & Contributing

- **[Documentation Index](docs/README.md)** — guides, hardware model, and GDB debugging ([EN](docs/en/debugging-with-gdb.md) / [ZH](docs/zh/debugging-with-gdb.md))
- **[Contributing Guide](CONTRIBUTING.md)** — coding standards, Rust rules, and commit conventions

## License

[MIT](LICENSE)
