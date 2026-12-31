<h1 align="center">Machina</h1>

<p align="center">
  <a href="README.md">English</a> | 中文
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
  使用 Rust 编写的高性能、设备树驱动全系统仿真器，支持 RISC-V、LoongArch64 与异构多核机器。
</p>

## 演示

### 基准测试对比（Machina vs QEMU 11.1.1 TCG）

Apple Silicon（`aarch64-apple-darwin`）实机顺序测试，覆盖 CoreMark 1.0、Dhrystone 2.1、RVV 1.0 SAXPY、FP64 FMA 与内存流 5 项负载，几何平均加速 **3.35x**：

<p align="center">
  <img src="docs/assets/demo-bench.gif" alt="Machina 与 QEMU 11.1.1 TCG 实机基准测试对比" width="860">
</p>

### CoreMark 1.0 实机对比（Machina vs QEMU TCG）

运行同一份 GCC 16.1.0 编译的 RISC-V 64 ELF（90,000 次迭代，官方校验通过），画内计时器保持真实墙钟读数并以 4x 倍速播放（Machina **7,833** / **11.53s** 对比 QEMU TCG **2,423** / **37.17s**，加速 **3.22x**）：

<p align="center">
  <img src="docs/assets/demo-coremark.gif" alt="CoreMark 1.0 实机对比 Machina 与 QEMU TCG" width="900">
</p>

## 编译与运行

### 编译

```bash
git clone https://github.com/gevico/machina.git
cd machina
just release
```

### 运行

```bash
# 查看内置板卡列表
./target/release/machina --list-boards

# 使用内置镜像启动 Linux 并进入交互 Shell
./target/release/machina -M riscv64-ref -cpu c908 -m 512 -nographic \
  -bios builtin \
  -kernel tests/images/k230-linux/Image \
  -initrd tests/images/k230-linux/rootfs.cpio.gz \
  -append "earlycon=ns16550a,mmio,0x10000000 console=ttyS0 root=/dev/ram rdinit=/bin/sh"

# 运行裸机二进制
./target/release/machina -M riscv64-ref -nographic -bios none -kernel app.bin

# 加载外部设备树板卡工程目录
./target/release/machina -B ./my-boards -M my-board -nographic -bios none -kernel app.bin

# 启动 RISC-V + LoongArch64 异构双核机器
./target/release/machina -M hetero-demo -smp 2 -nographic -bios none \
  -device loader,file=rv.elf,cpu-num=0 \
  -device loader,file=la.elf,cpu-num=1

# 暂停在首条指令等待 GDB 连接（另一终端执行 `just gdb-guest 1234 app.elf`）
./target/release/machina -M riscv64-ref -nographic -bios none -kernel app.elf -s -S
```

在 `-nographic` 模式下，先按 `Ctrl+A` 松开再按 `X` 退出（按 `H` 查看帮助）。

## 参与贡献

参与贡献请查阅 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 许可证

[MIT](LICENSE)
