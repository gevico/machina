# 使用 GDB Helper 调试 Machina

Machina 在 `scripts/gdb/` 目录下提供 Python GDB 辅助脚本，同时覆盖宿主侧仿真器调试（使用 `rust-gdb` 调试 `target/debug/machina` 进程）与客户机远程调试（使用 `riscv64-elf-gdb` 连接 `machina -s -S`）。

## 模块结构

| 文件 | 职责 |
|---|---|
| `scripts/gdb/machina-gdb.py` | GDB 入口脚本，自动注册 Rust 标准库打印器并加载各辅助模块 |
| `scripts/gdb/helper/constants.py` | 集中维护 Machina 类型路径、布局常量、寄存器别名与 CSR 列表 |
| `scripts/gdb/helper/layout.py` | 读取通用 Rust 包装类型（`Atomic*`、`Arc`、`Box`、`Option`、`Vec`、`parking_lot`、`DeviceRegs`） |
| `scripts/gdb/helper/printers.py` | 注册 `machina` 漂亮打印器集合，折叠 `UnsafeCell` 与锁包装细节 |
| `scripts/gdb/helper/runtime.py` | 遍历 Machina 运行时对象（CPU、CSR、TLB、PMP、Sv39/Sv48 页表、AddressSpace、TbStore、Machine、IR）并注册 `$machina_*` 便捷函数 |
| `scripts/gdb/helper/commands.py` | 提供 `machina-*` 自定义调试命令 |
| `scripts/gdb/helper/gdb_bridge.py` | 封装 GDB Python API 与对齐表格输出 |

## 加载方式

### 调试宿主侧 Machina 仿真器

使用 `Justfile` 启动 `rust-gdb` 并自动加载脚本：

```bash
just gdb -M riscv64-ref -nographic -kernel path/to/kernel
```

或在已有 GDB 会话中手动加载：

```gdb
(gdb) source scripts/gdb/machina-gdb.py
```

### 调试运行在 Machina 中的客户机

以暂停状态启动 Machina 并开启 GDB 远程服务：

```bash
machina -M riscv64-ref -nographic -s -S -kernel path/to/guest.elf
```

在另一个终端中连接并自动加载辅助脚本：

```bash
just gdb-guest 1234 path/to/guest.elf
```

或手动执行：

```gdb
(gdb) source scripts/gdb/machina-gdb.py
(gdb) machina-connect localhost:1234
```

## 漂亮打印器

`machina` 打印器集合会自动简化以下类型的显示：

| 打印器 | 匹配的 Rust 类型 |
|---|---|
| `AtomicScalar` | `core::sync::atomic::Atomic*`（`AtomicBool`、`AtomicU64`、`AtomicI32` 等） |
| `GuestAddr` | `machina_core::address::{GPA, GVA, HVA}` |
| `DeviceRegs` | `machina_core::device_cell::{DeviceRegs, DeviceRefCell, DeviceCell}` |
| `ParkingLotMutex` | `lock_api::mutex::Mutex<parking_lot::raw_mutex::RawMutex, T>` |
| `ParkingLotRwLock` | `lock_api::rwlock::RwLock<parking_lot::raw_rwlock::RawRwLock, T>` |
| `ExitFlagSlot` | `machina_accel::exec::exit_flag::ExitFlagSlot` |
| `TlbEntry` | `machina_guest_riscv::riscv::mmu::TlbEntry`、`machina_guest_loongarch::loongarch::mmu::FastTlbEntry` |
| `TranslationBlock` | `machina_accel::ir::tb::TranslationBlock` |

需要查看原始 DWARF 字段布局时，可使用 `p/r <expr>`。

## 便捷函数

便捷函数直接返回带类型的指针（`*T`），省去逐层展开智能指针与锁结构的操作：

| 函数 | 返回值 |
|---|---|
| `$machina_rv_cpu(expr)` | 从 `FullSystemCpu`、`Box<FullSystemCpu>` 或 `RiscvCpu` 提取 `*RiscvCpu` |
| `$machina_la_cpu(expr)` | 从 `LoongArchFullSystemCpu` 或 `LoongArchCpu` 提取 `*LoongArchCpu` |
| `$machina_as(expr)` | 从 `Machine`、`FullSystemCpu` 或 `Arc<AddressSpace>` 提取 `*AddressSpace` |
| `$machina_flat_view(expr)` | 从 `AddressSpace` 或 `Machine` 解锁并提取 `*FlatView` |
| `$machina_tb(store, idx)` | 从 `ExecEnv`、`SharedState` 或 `TbStore` 按索引提取 `*TranslationBlock` |

## 调试命令

| 命令 | 模式 | 说明 |
|---|---|---|
| `machina-version` | 通用 | 输出当前 Machina 工作区版本号 |
| `machina-connect [host:port]` | 远程 | 连接 Machina 的 `-gdb` RSP 服务（默认 `localhost:1234`） |
| `machina-regs [expr]` | 通用 | 按 ABI 名称输出 RISC-V 或 LoongArch 通用寄存器、PC 与核心状态 |
| `machina-csrs [expr]` | 通用 | 输出并解码 RISC-V（`mstatus`、`satp`、`mcause`、`mie`/`mip` 等）或 LoongArch CSR |
| `machina-ptwalk <gva> [expr]` | 通用 | 逐级遍历 RISC-V Sv39/Sv48/Sv57 页表并打印各级 PTE 与最终物理地址 |
| `machina-pmp [expr]` | 通用 | 解码启用中的 RISC-V PMP 规则（`TOR`/`NA4`/`NAPOT`、`L/R/W/X`、起止地址）与 `mseccfg` |
| `machina-tlb [expr]` | 宿主 | 列出 RISC-V `Mmu::tlb` 或 LoongArch `fast_tlb` 中全部有效条目 |
| `machina-memmap [expr]` | 宿主 | 打印 `AddressSpace` / `FlatView` 展平后的物理地址区间表（`RAM`/`ROM`/`MMIO`） |
| `machina-tbs [expr] [limit]` | 宿主 | 输出 `TbStore` 概要及最近的 `TranslationBlock` 列表 |
| `machina-stats [expr]` | 宿主 | 输出 `ExecStats` 查找命中率与块链接统计 |
| `machina-devices [expr]` | 宿主 | 列出 `Machine` 中经设备树探测实例化的设备列表 |
| `machina-ir [expr]` | 宿主 | 转储 `accel::ir::Context` 中的 TCG IR 指令序列 |

宿主模式下省略 `[expr]` 时，命令会自动从当前调用帧中查找 `self`、`fs`、`cpu`、`shared`、`env`、`machine`、`ir` 等常见局部变量。

## 冒烟测试

运行端到端 GDB 冒烟测试（自动启动带 `-gdb -S` 的真实 `machina` 进程并接入 GDB 校验打印器、函数、命令、单步执行与 Sv39 页表遍历）：

```bash
just gdb-smoke-test
```

## 维护约定

被 `scripts/gdb/` 读取的 Rust 结构体均带有 `// COUPLED: scripts/gdb/...` 注释标记；修改这些结构体布局时需同步更新对应辅助脚本：

```bash
rg -n "COUPLED: scripts/gdb" accel/ guest/ libs/ memory/ platform/ system/
```
