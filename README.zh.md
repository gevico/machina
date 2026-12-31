<h1 align="center">Machina</h1>

<p align="center">
  <a href="README.md">English</a> | 中文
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
  使用 Rust 编写的高性能、设备树驱动全系统仿真器，支持 RISC-V、LoongArch64 与异构多核机器。
</p>

## 核心特点

- **高性能原生 JIT**：提供 AArch64 与 x86_64 双宿主后端，在 Apple Silicon 上综合执行速度约为 QEMU 11.1 TCG 的 **3.8 倍**。
- **完整的指令集覆盖**：支持 RISC-V RVA22/RVA23（含 `V` / RVV 1.0、标量密码、位操作、AIA、Sstc、Smepmp 与平头哥 C908 扩展）及 LoongArch64。
- **设备树动态组装**：内置 `riscv64-ref`、`k230`、`loongarch64-ref` 与 `hetero-demo`（RISC-V + LoongArch 异构板），支持 `-B` 外部板卡工程目录递归发现与 DTS Overlay 叠加。
- **开箱即用的调试能力**：内置 GDB 远程调试桩与 Python 辅助脚本、QMP/HMP 控制台以及与 QEMU 对拍的指令级 Difftest。

## 性能表现

Apple Silicon（`aarch64-apple-darwin`）发布版对比 QEMU 11.1.1 TCG 实测数据：

| 基准负载 | Machina (ms) | QEMU TCG (ms) | 加速比 |
|---|---:|---:|---:|
| `mem_stream_10x` | 135.2 | 278.5 | **2.06x** |
| `fp64_fma` | 176.6 | 739.0 | **4.19x** |
| `jalr_dispatch_3x` | 108.6 | 648.0 | **5.97x** |
| `rvv_saxpy_6x` | 169.2 | 664.9 | **3.93x** |
| `int_mixed_call` | 95.8 | 382.0 | **3.99x** |
| **几何平均** | — | — | **3.81x** |

## 快速开始

### 构建

```bash
git clone https://github.com/gevico/machina.git
cd machina
just release
```

### 运行

```bash
# 查看可用板卡列表
./target/release/machina --list-boards

# 使用内置 SBI 启动 RISC-V 内核
./target/release/machina -M riscv64-ref -cpu rva23 -smp 2 -m 256 -nographic \
  -bios builtin -kernel path/to/Image

# 直接运行裸机二进制
./target/release/machina -M riscv64-ref -nographic -bios none -kernel path/to/app.bin

# 加载外部设备树板卡工程目录
./target/release/machina -B ./my-boards -M my-board -nographic -bios none -kernel app.bin

# 启动 RISC-V + LoongArch 异构双核板卡
./target/release/machina -M hetero-demo -smp 2 -nographic -bios none \
  -device loader,file=rv.bin,addr=0x80000000,cpu-num=0,force-raw=on \
  -device loader,file=la.bin,addr=0x90000000,cpu-num=1,force-raw=on

# 暂停在首条指令等待 GDB 连接（另一终端执行 `just gdb-guest 1234 app.elf`）
./target/release/machina -M riscv64-ref -nographic -bios none -kernel app.elf -s -S
```

### 终端快捷键（`-nographic`）

先按下并松开 `Ctrl+A`，再按对应按键：

| 按键 | 功能 |
|---|---|
| `X` | 退出仿真器 |
| `C` | 切换 Monitor 控制台 |
| `H` | 显示帮助 |

## 文档与贡献

- **[文档索引](docs/README.md)** — 使用指南、硬件模型与 GDB 调试指南（[中文](docs/zh/debugging-with-gdb.md) / [EN](docs/en/debugging-with-gdb.md)）
- **[贡献指南](CONTRIBUTING.md)** — 代码风格、Rust 约束与 Commit 提交规范

## 许可证

[MIT](LICENSE)
