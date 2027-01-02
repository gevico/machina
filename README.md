<h1 align="center">Machina</h1>

<p align="center">
  English | <a href="README.zh.md">中文</a>
</p>

<p align="center">
  <a href="https://github.com/gevico/machina/actions/workflows/check.yml"><img src="https://github.com/gevico/machina/actions/workflows/check.yml/badge.svg" alt="Check"></a>
  <a href="https://github.com/gevico/machina/actions/workflows/machina-tests.yml"><img src="https://github.com/gevico/machina/actions/workflows/machina-tests.yml/badge.svg" alt="Tests"></a>
  <a href="https://github.com/gevico/machina/actions/workflows/macos-arm64.yml"><img src="https://github.com/gevico/machina/actions/workflows/macos-arm64.yml/badge.svg" alt="macOS arm64"></a>
  <img src="https://img.shields.io/badge/Rust-2021-orange?logo=rust" alt="Rust">
  <img src="https://img.shields.io/badge/Hosts-Linux%20%7C%20macOS%20%7C%20Windows-blue" alt="Hosts">
  <img src="https://img.shields.io/badge/Guests-RISC--V%2064%20%7C%20LoongArch64-teal" alt="Guests">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-green" alt="License: MIT"></a>
</p>

<p align="center">
  A fast, devicetree driven full system emulator in Rust for RISC-V, LoongArch64, and heterogeneous multicore machines.
</p>

## Demos

### Benchmark Suite vs. QEMU 11.1.1 TCG

Live sequential benchmarks on Apple Silicon (`aarch64-apple-darwin`, **3.35x** geomean speedup across CoreMark 1.0, Dhrystone 2.1, RVV 1.0 SAXPY, FP64 FMA, and memory stream):

<p align="center">
  <img src="docs/assets/demo-bench.gif" alt="Machina vs QEMU 11.1.1 TCG live benchmark suite" width="860">
</p>

### CoreMark 1.0 Live Run (Machina vs. QEMU TCG)

Synchronized live recording (4x playback, real wall clock timers) running the same GCC 16.1.0 RISC-V binary (90,000 iterations, validated checksums: **7,833** in **11.53s** vs. **2,423** in **37.17s**, **3.22x**):

<p align="center">
  <img src="docs/assets/demo-coremark.gif" alt="CoreMark 1.0 live comparison between Machina and QEMU TCG" width="900">
</p>

## Build & Run

### Build

```bash
git clone https://github.com/gevico/machina.git
cd machina
just release
```

### Run

```bash
# List built-in boards
./target/release/machina --list-boards

# Boot Linux with the bundled kernel and initramfs
./target/release/machina -M riscv64-ref -cpu c908 -m 512 -nographic \
  -bios builtin \
  -kernel tests/images/k230-linux/Image \
  -initrd tests/images/k230-linux/rootfs.cpio.gz \
  -append "earlycon=ns16550a,mmio,0x10000000 console=ttyS0 root=/dev/ram rdinit=/bin/sh"

# Run a bare-metal binary
./target/release/machina -M riscv64-ref -nographic -bios none -kernel app.bin

# Load an external devicetree board project
./target/release/machina -B ./my-boards -M my-board -nographic -bios none -kernel app.bin

# Boot a heterogeneous RISC-V + LoongArch64 machine
./target/release/machina -M hetero-demo -smp 2 -nographic -bios none \
  -device loader,file=rv.elf,cpu-num=0 \
  -device loader,file=la.elf,cpu-num=1

# Wait for GDB on tcp::1234 (connect with `just gdb-guest 1234 app.elf`)
./target/release/machina -M riscv64-ref -nographic -bios none -kernel app.elf -s -S
```

Press `Ctrl+A` then `X` to exit `-nographic` mode (`Ctrl+A` then `H` for help).

## Contributing

To contribute, please read [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[MIT](LICENSE)
