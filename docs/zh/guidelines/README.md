# Machina 工程与代码审查规范

Machina 将编码与代码审查标准按五个职责视角组织。每次改动均须满足其涉及职责的全部要求。

## 1. 维护者（Maintainer）

- **Crate 边界**：遵循纯虚拟 workspace 分层（`cli/`、`catalog/`、`platform/`、
  `accel/`、`guest/`、`hw/`、`memory/`、`system/`、`monitor/`、`gdbstub/`、
  `libs/`），保持依赖图无环且精简。
- **清除过时设计**：直接替换旧架构，不保留并行的历史兼容路径。
- **提交规范**：英文祈使句 `module: subject`（不超过 72 字符），正文每行不超过
  80 字符，包含 `Signed-off-by`，禁止附带 AI 签名。
- **发布与安装**：增删 crate 或调整目录结构时同步更新 `catalog/`、`just install`
  与 `scripts/publish.sh`。

## 2. DBT 开发者（DBT Developer）

- **双后端一致**：AArch64 与 x86_64 后端均须完整通过 `backend::conformance`
  测试，禁止放宽断言。
- **热路径纪律**：避免逐条指令写回 `fault_pc`、避免退出执行循环时全表扫描 TLB，
  减少 SoftMMU 快路径的宿主寄存器溢出。
- **精确体系结构语义**：所有优化（异常 PC 重建、原生浮点与向量发射、间接跳转缓存、
  TB 链接）必须保持精确异常地址、IEEE-754 标志与 NaN-boxing，以及自修改代码失效。
- **数据驱动**：性能改动须通过 AArch64 与 x86_64 宿主上的 QEMU TCG 对比基准测试验证。

## 3. 安全与内存完备性（Safety & Soundness）

- **三箱最小可信基（TCB）**：所有 `unsafe` Rust 严格收口在三个底层 crate 内：
  `accel/`（DBT/JIT `W^X` 发射执行与 helper 跳板）、`memory/`（客户机 RAM 分配
  与统一字节原子访问）以及 `libs/os/`（宿主系统调用封装）。除集成测试 crate
  `tests/` 外，工作区其余全部 crate 均须声明 `#![forbid(unsafe_code)]`，并由
  `source_cleanliness::workspace_crates_outside_tcb_forbid_unsafe_code` 持续
  校验。
- **最小范围与证明**：禁止移除 `#![forbid(unsafe_code)]` 来绕过借用检查或接口
  设计；可信基内的每个 `unsafe` 块均须附简洁英文 `// SAFETY:` 注释说明不变量。
- **并发与生命周期**：多核 vCPU、DMA、监视器与 GDB 对共享客户机内存的访问统一
  通过 `Arc<RamBlock>` 与 `Arc<AddressSpace>` 的字节原子接口完成，杜绝悬空指针
  与 Rust 数据竞争；跨线程退出通知仅在执行循环借用周期内通过 RAII 守卫绑定。

## 4. 硬件与指令集（Hardware & ISA）

- **设备树优先**：所有板卡、SoC 与外设均通过 DTS 与 `DtDriver` 组装，禁止在 Rust
  代码中硬编码板卡拓扑。
- **指令集精确性**：指令译码、CSR 权限检查、MMU/PMP 异常与中断投递须符合 RISC-V
  与 LoongArch 架构手册，并通过 QEMU difftest 与 oracle 校验。
- **复位与多核一致**：设备须完整实现复位、校验 MMIO 访问宽度并按核精确路由中断与唤醒。
- **外设建模与测试标准**：新增外设模型须遵循 [外设建模规范与测试标准](device-modeling.md) 中的 crate 归属、统一 `ClockSource` / `DeviceClock` / `Ptimer` 接口与六层一致性测试要求。

## 5. 文档与测试（Documentation & Testing）

- **测试集中化**：全部单元测试、集成测试与一致性测试集中在 `tests/`
  （`machina-tests` 或 `tests/mtest`），禁止在库 crate 中添加 `#[cfg(test)]`。
- **回归覆盖**：每次缺陷修复须附带回归测试，每个新特性须覆盖正常、边界与错误路径。
- **中英同步**：修改命令行参数、目录结构或硬件模型工作流时，同步更新 `docs/en/` 与
  `docs/zh/`。
