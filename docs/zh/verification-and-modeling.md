# 仿真验证、可观测性与多机建模指南

> 目标读者：使用 Machina 进行确定性仿真、时钟树建模、故障注入、外设建模与多板卡协同测试的固件工程师与系统验证开发者。

Machina 提供五组相互配合的验证与建模子系统，覆盖命令行、监视器、设备树层与 Rust 编程接口：

* **声明式寄存器建模**：`hw/core/src/regbank.rs` 中的 `RegisterBank`
* **确定性虚拟时间与离散事件架构**：`--virtual-time`、`VirtualClock`、`EventQueue`、`QuantumScheduler`、`TimeDomain` 与 `TimeDomainCoordinator`
* **层级设备时钟树**：`DeviceClock`、`ClockRegistry` 与 `fixed-clock` 设备树绑定
* **统一追踪、故障注入与定时激励**：命令行追踪参数、HMP/MMP 监视器命令、`FaultInjector` 与 `StimulusQueue`
* **多机虚拟互联与外部设备树覆盖**：`MultiMachineSession`、带延迟虚拟 UART/CAN/Ethernet 互联及 `machina,fault-stub`

## 1. 声明式寄存器建模（`RegisterBank`）

源码位置：`hw/core/src/regbank.rs`（`machina_hw_core::regbank`）

`RegisterBank` 用声明式的寄存器与位域定义替代外设中重复手写的偏移匹配和位掩码处理。`K230Wdt`（`hw/watchdog/src/k230.rs`）、`SiFiveGpio`（`hw/gpio/src/sifive_gpio.rs`）和 `FaultStubDevice`（`hw/misc/src/fault_stub.rs`）均已基于该模块实现寄存器存储与访问控制。

### 核心类型

| 类型 | 作用 |
|------|------|
| `RegWidth` | 寄存器自然位宽：`U8`（1 字节）、`U16`（2 字节）、`U32`（4 字节）、`U64`（8 字节） |
| `FieldAccess` | 寄存器或位域访问策略：`Ro`、`Rw`、`Wo`、`W1c`、`W1s`、`Rc`、`Reserved` |
| `FieldSpec` | 位域描述，包含 `name`、`lsb`、`width`、`access` 以及可选的 `with_reset(val)` |
| `RegisterSpec` | 寄存器描述，包含 `name`、`offset`、`width`、可选 `reset(val)`、`access(mode)`、`allow_sizes(&[...])` 和 `field(...)` |
| `RegisterBank` | 经过校验的寄存器组，统一处理 MMIO 读写、复位、内部直接访问与异常诊断 |

### 访问策略语义

| 策略 | MMIO 读取 | MMIO 写入 |
|------|-----------|-----------|
| `Ro` | 返回当前值 | 忽略写入 |
| `Rw` | 返回当前值 | 更新存储值 |
| `Wo` | 返回 `0` | 更新存储值 |
| `W1c` | 返回当前值 | 将写入值中为 `1` 的对应位清零 |
| `W1s` | 返回当前值 | 将写入值中为 `1` 的对应位置 `1` |
| `Rc` | 返回当前值并将对应位清零 | 忽略写入 |
| `Reserved` | 返回 `0` | 忽略写入 |

### 构造校验与访问诊断

* `RegisterBank::new` 在构造时校验所有寄存器偏移与位域布局：若存在重复偏移、零宽度位域、超出寄存器位宽或位域重叠，会立即触发断言失败。
* `reset()` 将每个寄存器恢复为 `computed_reset()` 计算得到的复位值（合并寄存器默认值与位域默认值）。
* `read(offset, size)` 与 `write(offset, size, val)` 会校验访问宽度（默认仅允许自然位宽，可通过 `allow_sizes` 放宽）。访问未映射偏移或非法宽度时，计数器 `diag_count()` 递增，通过 `machina_util::trace::trace_reg_diag` 输出 `REG_DIAG` 记录并返回 `None`。
* 设备模型内部可通过 `raw(offset)`、`set_raw(offset, val)`、`field(offset, name)` 和 `set_field(offset, name, val)` 直接读写状态而不触发客户机访问副作用。

### 使用示例

```rust
use machina_hw_core::regbank::{
    FieldAccess, FieldSpec, RegWidth, RegisterBank, RegisterSpec,
};

let specs = vec![
    RegisterSpec::new("CR", 0x00, RegWidth::U32)
        .field(FieldSpec::new("EN", 0, 1, FieldAccess::Rw))
        .field(FieldSpec::new("MODE", 1, 2, FieldAccess::Rw).with_reset(1)),
    RegisterSpec::new("STATUS", 0x04, RegWidth::U32)
        .field(FieldSpec::new("IRQ", 0, 1, FieldAccess::W1c)),
    RegisterSpec::new("EOI", 0x08, RegWidth::U32)
        .access(FieldAccess::Rc),
];

let mut bank = RegisterBank::new("demo-dev", specs);
bank.write(0x00, 4, 0b101);
let enabled = bank.field(0x00, "EN");
```

## 2. 确定性虚拟时间与离散事件架构

源码位置：`libs/core/src/event_queue.rs`、`libs/core/src/vtime.rs`、`libs/core/src/time_domain.rs`、`libs/core/src/wfi.rs`、`hw/intc/src/aclint.rs`、`system/src/cpus.rs`、`system/src/loongarch_cpu.rs`

Machina 提供指令级与事件级确定性虚拟时间，以 `u128` 皮秒主时基（`PS_PER_SEC = 10^12`、`PS_PER_NS = 10^3`）驱动客户机定时器、多核 vCPU 调度、定时激励与多机通信链路，使相同输入脱离宿主机时钟抖动并产生可复现的执行轨迹。

### 命令行用法

通过 `--virtual-time` 启用确定性虚拟时间：

```bash
# 使用默认配置（quantum=1024, cpu-freq=1000000000, freq=10000000, pacing=off）
./target/release/machina -M riscv64-ref -nographic -bios none \
    -kernel firmware.elf --virtual-time

# 自定义时间片、CPU 指令时钟频率与虚拟定时器频率
./target/release/machina -M riscv64-ref -nographic -smp 2 -bios none \
    -kernel firmware.elf \
    --virtual-time quantum=512,cpu-freq=500000000,freq=10000000

# 开启 1:1 宿主机实时限速以用于交互式运行
./target/release/machina -M riscv64-ref -nographic -bios none \
    -kernel firmware.elf --virtual-time pacing=on
```

| 参数键 | 默认值 | 说明 |
|--------|--------|------|
| `quantum` | `1024` | 每个调度时间片内单个 vCPU 执行的客户机指令预算（`DEFAULT_QUANTUM_INSNS`） |
| `cpu-freq` | `1000000000` | 虚拟 CPU 指令时钟频率，单位 Hz（`DEFAULT_CPU_FREQ_HZ`，默认 1 GHz；同时接受 `cpu_freq`） |
| `freq` | `10000000` | 虚拟定时器频率，单位 Hz（`DEFAULT_VTIME_FREQ_HZ`，对应 RISC-V 标准 10 MHz `mtime`） |
| `pacing` | `off` | 实时限速开关（`on`/`true`/`1` 或 `off`/`false`/`0`），对应 `VirtualTimeConfig::real_time_pacing` |

传入 `default`、`auto` 或省略参数值时，使用默认 `VirtualTimeConfig`。

### 皮秒 `VirtualClock`、`EventQueue` 与 `QuantumScheduler`

```mermaid
flowchart LR
    B["翻译块预算：min(quantum, insns_until_next_event)"] --> V["vCPU 执行翻译块片段"]
    V --> A["VirtualClock::advance_by_insns_at_hz"]
    A --> E["EventQueue::dispatch_due"]
    E --> Q["QuantumScheduler::arrive_quantum"]
    Q --> S["TimeDomainCoordinator::sync_domain"]
    S --> W{"全部活跃 vCPU 均处于 WFI？"}
    W -->|"否"| B
    W -->|"是"| D["VirtualClock::warp_to_next_event"]
    D --> E
```

* **`EventQueue`**（`machina_core::event_queue`）：线程安全的皮秒级离散事件优先队列，按 `(at_ps, seq)` 确定性排序。
  * `schedule_ps(at_ps, tag, cb)` 注册事件回调 `EventCallback`（`Arc<dyn Fn(u128) + Send + Sync>`）并返回唯一 `EventId`。
  * `cancel(id)` 与 `cancel_by_tag(tag)` 取消待触发事件。
  * `rescale_tag(tag, now_ps, old_freq_hz, new_freq_hz)` 在外设 `DeviceClock` 频率变化时以防溢出算术按比例重算匹配标签事件的剩余皮秒数。
  * `dispatch_due(now_ps)` 在调用每个回调前释放内部互斥锁，使回调可以安全地继续预约或取消事件而不会产生死锁。
* **`VirtualClock`**（`machina_core::vtime`）：维护 `u128` 皮秒主时钟（`now_ps()`、`now_ns()`）并直接持有 `Arc<EventQueue>`（`event_queue()`）。
  * `ticks()` 与 `ticks_at_hz(freq_hz)` 以防溢出算术将皮秒换算为指定频率下的节拍数，`VirtualClock::ps_for_ticks(ticks, freq_hz)` 执行向上取整逆换算。
  * `advance_by_insns(insns)` 与 `advance_by_insns_at_hz(insns, cpu_freq_hz)` 按核心频率精确累计指令余数并推进皮秒时间，支持通过 `FullSystemCpu::set_vtime_cpu_freq_hz` 与 `LoongArchFullSystemCpu::set_vtime_cpu_freq_hz` 配置异构核心频率。
  * `insns_until_next_event(cpu_freq_hz)` 使 vCPU 将单次翻译块执行预算（`GuestCpu::virtual_time_budget`）截断为 `min(remaining_quantum, insns_until_next_event).max(1)`，确保事件在精确的指令边界触发。
  * `warp_to_next_event()` 在不休眠宿主机的情况下直接跃迁至最早待触发事件并派发所有到期回调。
  * `pace_to_host(stop_check)` 在开启 `real_time_pacing` 时以不超过 5 ms 的可中断分片将虚拟时间限速到宿主机实时时钟。
* **`QuantumScheduler`**（`machina_core::vtime`）：协调单个 `TimeDomain` 内的多核 vCPU 按时间片同步执行（`arrive_quantum` / `arrive_quantum_with_insns`），支持调试暂停让出栅栏（`enter_pause` / `leave_pause`）；当所有活跃 vCPU 都进入 WFI（`enter_wfi` / `enter_wfi_with_insns`）时直接调用 `warp_to_next_event()` 跃迁时间，并通过内部事件观察者在有新事件入队或重算时立即唤醒等待线程。
* **`TimeDomain` 与 `TimeDomainCoordinator`**（`machina_core::time_domain`）：每个 `TimeDomain` 封装独立的一组 `VirtualClock` 与 `QuantumScheduler`；`TimeDomainCoordinator` 管理多个时间域以及通过 `add_link(domain_a, domain_b, link_latency_ps)` 建立的双向链路，通过 `safe_horizon_ps`、`wait_for_horizon` 与 `sync_domain` 严格执行保守延迟上界约束 `current_ps <= min_neighbor(neighbor_ps + link_latency_ps)`。协调器在内部互斥锁下统一维护各 vCPU 的 WFI 与退出状态（`enter_vcpu_wfi`、`leave_vcpu_wfi`、`exit_vcpu`、`mark_vcpu_running`），当全部活跃时间域均处于 WFI 或同步等待状态时，选择全局最早且满足安全约束的待触发事件所在时间域执行跃迁，彻底消除跨时间域死锁。
* **统一外设时钟与定时器抽象**：
  * 外设模型只需调用 `ClockSource`、`DeviceClock` 与 `Ptimer`（`machina_hw_core::clock` 与 `machina_hw_timer`），无需引入或感知底层的 `VirtualClock`、`QuantumScheduler` 或 `TimeDomain` 实现。
  * `ClockRegistry` 持有共享的 `ClockSource`，并通过 `DtProbeCtx::clock_source()` 以及 `resolve_clock()` / `resolve_clock_or_default()` 自动注入到外设时钟中；机器启动时仅需调用 `ClockRegistry::bind_virtual_clock`，即可统一将 `Aclint`、`Ptimer`、`K230Wdt`、`SiFiveEAon`、`GpioKey` 及后续外设自动接入当前 `EventQueue`。
  * RISC-V Sstc（`stimecmp`）与 LoongArch 架构定时器的 `IDLE` 到期事件直接以 `sstc-hart-<N>` 与 `loongarch-idle-timer` 标签调度到 `EventQueue`。
* **Rust 接口配置**：构建机器前设置 `MachineOptions::virtual_time`，或运行前调用 `Machine::set_virtual_time(Some(cfg))`。多机协同场景可通过 `Machine::set_time_domain` 绑定统一时间域。运行期间可通过 `Machine::virtual_clock()`、`Machine::time_domain()` 或监视器命令（`info vtime` / `query-vtime`）查询虚拟时间状态。

## 3. 层级设备时钟树（`DeviceClock` 与 `ClockRegistry`）

源码位置：`hw/core/src/clock.rs`、`hw/core/src/dt/driver.rs`、`hw/misc/src/clock_dt.rs`、`hw/timer/src/lib.rs`、`hw/watchdog/src/k230.rs`、`hw/watchdog/src/dt.rs`

`DeviceClock` 建模层级硬件时钟树，支持倍频/分频向下传播、时钟门控开关与无锁变更通知，使频率切换和门控操作实时作用于挂接的定时器与外设。

### 核心时钟类型与设备树集成

| 类型 | 作用 |
|------|------|
| `DeviceClock` | 时钟节点，提供 `freq_hz()`、`enabled()`、`period_ns()`、`multiplier`/`divider` 子时钟分频传播（`add_child`）及监听回调（`add_listener`、`remove_listener`） |
| `ClockChange` | 变更通知结构体 `{ old_freq_hz, new_freq_hz, old_enabled, new_enabled }` |
| `ClockRegistry` | 线程安全的时钟注册表，按设备树 phandle 与名称索引 `Arc<Mutex<DeviceClock>>`（`register`、`get_by_phandle`、`get_by_name`、`list`） |
| `FixedClockDriver` | `fixed-clock` 设备树节点驱动（`hw/misc/src/clock_dt.rs`），根据 `clock-frequency` 与可选 `clock-output-names` 向 `ClockRegistry` 注册时钟 |

* **无锁传播与通知**：`DeviceClock::set_freq(&clock, freq_hz)` 与 `DeviceClock::set_enabled(&clock, enabled)` 逐节点加锁完成整棵子树的频率与门控更新，在释放全部互斥锁后再逐一触发 `ClockListener` 回调。
* **设备树解析**：设备探针阶段通过 `DtProbeCtx::resolve_clock()` 优先按节点 `clocks` 属性中的 phandle 在 `ClockRegistry` 中查找时钟，未命中时回退读取节点的 `clock-frequency` 属性。构建完成的注册表可通过 `DtBuild::clocks()` 与 `Machine::clocks()` 访问。
* **动态重算与时钟门控**：`Ptimer` 与 `K230Wdt` 通过 `attach_device_clock` 订阅 `DeviceClock`（`K230WdtDriver::probe` 自动完成解析与挂载）。当频率变化时，定时器通过 `EventQueue::rescale_tag` 按比例重算尚未触发的超时事件；当时钟门控关闭（`enabled = false`）时，挂起的超时事件暂停并在重新使能后恢复。

### 时钟树使用示例

```rust
use std::sync::{Arc, Mutex};
use machina_hw_core::clock::{ClockChange, ClockRegistry, DeviceClock};

let pll = Arc::new(Mutex::new(DeviceClock::new(100_000_000)));
let apb = Arc::new(Mutex::new(DeviceClock::new(50_000_000)));
apb.lock().unwrap().divider = 2;
pll.lock().unwrap().add_child(&apb);

let _id = apb.lock().unwrap().add_listener(Arc::new(|c: ClockChange| {
    let _ = (c.old_freq_hz, c.new_freq_hz, c.new_enabled);
}));

let registry = ClockRegistry::new();
registry.register(Some(1), "apb_clk", Arc::clone(&apb));

// 将 pll 更新为 200 MHz 并传播 100 MHz 至 apb，释放锁后通知监听器
DeviceClock::set_freq(&pll, 200_000_000);
// 关闭 pll 与子时钟门控，回调在无锁状态下执行
DeviceClock::set_enabled(&pll, false);
```

## 4. 追踪、监视器命令、定时激励与故障注入

源码位置：`libs/util/src/trace.rs`、`libs/util/src/symbols.rs`、`memory/src/fault_inject.rs`、`libs/core/src/stimulus.rs`、`monitor/src/hmp.rs`、`monitor/src/mmp.rs`、`tests/mtest/src/lib.rs`

`libs/util/src/trace.rs` 中全部追踪事件均经由统一的行发射通道分发至已启用的文件输出（`init_shared_trace` / `init_trace`）及有界内存环形缓冲区（`enable_ring_buffer`、`recent_events`）。

### 共享追踪命令行参数

| 参数 | 说明 |
|------|------|
| `--trace-device <name>` | 开启指定设备的 MMIO 追踪（可重复传入；支持精确名称、前缀匹配，以及 `*` / `all` 匹配全部设备） |
| `--trace-funcs` | 从 `-kernel` 与 `-device loader` 指定的 ELF 文件加载函数符号表，追踪客户机函数入口 |
| `--trace-log <path>` | 将跨线程结构化追踪事件写入共享日志文件（`init_shared_trace`） |

启用以上任意参数时，Machina 会自动开启有界内存环形缓冲区（默认容量 `4096` 条），即使未配置 `--trace-log`，也可在监视器中通过 `trace-log` 查看最近事件。

### 追踪事件格式

```text
DEV_MMIO W dev=uart@10000000 addr=0x0000000010000000 off=0x0 size=1 val=0x0000000000000041
REG_DIAG W dev=k230-wdt0 off=0x40 size=4 val=0x0000000000000001 reason=unmapped
FUNC cpu=0 pc=0x0000000080000100 sym=main vtime=42
```

* `DEV_MMIO`：当被访问的 `FlatRange::name()` 命中设备过滤规则时由 `trace_device_mmio` 输出。
* `REG_DIAG`：由 `RegisterBank` 未映射/非法宽度诊断及 `FaultStubDevice` 访问触发，通过 `trace_reg_diag` 输出。
* `FUNC`：当 `GuestCpu::on_func_trace` 在 `SymbolTable` 中精确命中函数入口地址时由 `trace_func_entry` 输出；启用虚拟时间时会附加 `vtime=<ticks>` 字段。

### 命令行组合示例

```bash
./target/release/machina -M riscv64-ref -nographic -bios none \
    -kernel firmware.elf \
    --virtual-time quantum=1024 \
    --trace-device uart --trace-funcs \
    --trace-log run.trace \
    -monitor tcp:127.0.0.1:4444
```

### MMIO 故障注入（`FaultInjector`）

每个 `AddressSpace` 持有一个 `Arc<FaultInjector>`（可通过 `Machine::fault_injector()` 获取）。当未安装任何规则时，MMIO 快路径仅执行一次原子标志读取（`is_active()`），不会引入锁开销。

每条 `FaultRule` 包含以下字段：

* **`device`**：精确设备名或以 `*` 结尾的前缀通配符（例如 `uart*` 或 `*`）。
* **`offset` / `offset_end`**：全部偏移（`*`）、单个偏移（`0x10`）或闭区间偏移范围（`0x00..0x1f`）。
* **`direction`**：`FaultDirection::{Read, Write, Both}`。
* **`action`**：
  * `FaultAction::ForceRead(val)`（`force:<hex>`）：将 MMIO 读取返回值强制替换为 `val`。
  * `FaultAction::XorRead(mask)` / `FaultAction::XorWrite(mask)`（`xor:<hex>`）：对读返回值或写入值按掩码执行异或翻转。
  * `FaultAction::DropWrite`（`drop`）：在写操作到达设备模型前将其丢弃。
* **`skip_hits`**（`skip=<n>`）：触发故障前跳过的前 `n` 次匹配访问。
* **`max_triggers`**（`count=<n>`）：可选的最大触发次数上限，达到后规则不再生效。

### 定时激励注入（`StimulusQueue`）

`StimulusQueue`（`machina_core::stimulus`）按 `(at_ps, id)` 确定性顺序保存未来触发的外部输入事件 `StimulusEvent { id, at_ps, action }`：

* `StimulusAction::UartRx { serial, bytes }`：向编号为 `serial` 的串口接收缓冲区注入字节序列。
* `StimulusAction::GpioPin { device, pin, level }`：驱动指定 GPIO 控制器 `device` 的 `pin` 引脚电平。
* `StimulusAction::Message { target, payload }`：向测试框架目标投递自定义字节负载。

可通过 `schedule_ps(at_ps, action)` 按皮秒直接预约，或通过 `schedule_at_tick(tick, freq_hz, action)` 按定时器节拍预约。调用 `attach_virtual_clock` 绑定 `VirtualClock` 后，`StimulusQueue` 会将每条待触发激励以 `STIMULUS_EVENT_TAG`（`"stimulus"`）标签直接调度到时钟的 `EventQueue`，并在到期时触发 `set_on_due` 回调，使 WFI 时间跃迁精确推进至激励触发点。

### HMP 监视器命令

可通过 `-monitor stdio` 启动，或在 `-nographic` 模式下按 `Ctrl+A, C` 切换到监视器控制台：

| 命令 | 说明 |
|------|------|
| `info vtime` | 查看虚拟时钟当前 `ticks`、`insns` 与 `now_ns`（未启用时显示 `disabled`） |
| `trace-device add <name>` | 向 MMIO 设备追踪过滤列表添加设备名或前缀 |
| `trace-device remove <name>` | 移除指定的设备追踪过滤项 |
| `trace-device all` | 开启全部设备的 MMIO 追踪 |
| `trace-device clear` | 清空并关闭全部设备 MMIO 追踪 |
| `trace-device list` | 列出当前生效的设备追踪过滤项 |
| `trace-funcs <on\|off\|status>` | 开启、关闭或查询 ELF 函数入口追踪状态 |
| `trace-log [limit]` | 输出环形缓冲区中最近 `limit` 条追踪事件（默认 `64`） |
| `inject-fault <dev> <off\|*> <read\|write\|both> <force:<hex>\|xor:<hex>\|drop> [skip=<n>] [count=<n>]` | 添加 MMIO 故障注入规则（偏移支持 `start..end` 范围） |
| `inject-fault list` | 列出当前全部故障规则及其编号 |
| `inject-fault remove <id>` | 按编号移除故障规则 |
| `inject-fault clear` | 清空全部故障规则 |
| `inject-uart <serial_idx> <text>` | 立即向串口 `serial_idx` 注入文本字节（支持 `\n`、`\r`、`\t`、`\\` 转义） |
| `inject-uart-at <tick> <serial_idx> <text>` | 预约在虚拟时刻 `<tick>` 向串口 `serial_idx` 注入字节 |
| `inject-gpio <device> <pin> <0\|1>` | 立即设置指定 GPIO 设备的引脚电平（支持 `0`/`low`/`false` 与 `1`/`high`/`true`） |
| `inject-gpio-at <tick> <device> <pin> <0\|1>` | 预约在虚拟时刻 `<tick>` 改变指定 GPIO 引脚电平 |

### MMP（QMP 兼容 JSON）命令

通过 `-monitor tcp:<host>:<port>` 连接后，先发送 `{"execute":"qmp_capabilities"}` 完成握手：

| 命令 | 参数示例 | 返回结果 |
|------|----------|----------|
| `query-vtime` | `{}` | `{"enabled": true, "ticks": 1024, "insns": 102400, "now_ns": 102400}` 或 `{"enabled": false}` |
| `trace-device` | `{"action": "add", "name": "uart"}`（支持 `add`、`remove`、`all`、`clear`、`list`） | `{}` 或 `{"devices": [...]}` |
| `trace-funcs` | `{"enabled": true}` 或 `{"action": "on"\|"off"\|"status"}` | `{"enabled": true}` |
| `trace-log` | `{"limit": 128}` | `{"events": [...]}` |
| `inject-fault` | `{"device": "uart*", "offset": "0x0..0x7", "direction": "read", "action": "force:0xff", "skip": 1, "count": 2}` 或 `{"op": "list"\|"clear"\|"remove", "id": 1}` | `{"id": 1, "ids": [1]}`、`{"rules": [...]}`、`{"removed": true}` 或 `{}` |
| `inject-uart` | `{"serial": 0, "text": "help\n"}` 或 `{"serial": 0, "bytes": [104, 105]}` | `{}` |
| `inject-uart-at` | `{"tick": 5000, "serial": 0, "text": "go\n"}` | `{"id": 1}` |
| `inject-gpio` | `{"device": "gpio@10060000", "pin": 3, "level": 1}` | `{}` |
| `inject-gpio-at` | `{"tick": 8000, "device": "gpio@10060000", "pin": 3, "level": true}` | `{"id": 2}` |

### Rust 测试辅助接口（`machina-mtest`）

`tests/mtest/src/lib.rs` 为集成测试提供封装好的辅助函数：

* 追踪捕获：`enable_device_trace_capture(&["uart"], 1024)`、`read_trace_events(64)`、`clear_trace_capture()`
* 定时激励：`schedule_uart_rx(&queue, tick, serial_idx, bytes)`、`schedule_gpio_pin(&queue, tick, device, pin, level)`
* 故障注入：`machine_fault_injector(&machine)`、`inject_read_fault(&inj, device, offset, value)`、`inject_drop_write_fault(&inj, device, offset)`

## 5. 多机虚拟互联与外部设备树覆盖

源码位置：`hw/core/src/interconnect.rs`、`hw/virtio/src/net.rs`、`platform/src/session.rs`、`hw/misc/src/fault_stub.rs`、`hw/misc/src/dt.rs`

### 虚拟互联原语

三类虚拟互联均复用统一的链路故障配置 `LinkFaultConfig` 与定时虚拟投递回调 `TimedDeliverFn`（`Arc<dyn Fn(&str, &str, u128, Arc<dyn Fn() + Send + Sync>) + Send + Sync>`），传入 `(src_endpoint, dst_endpoint, latency_ps, deliver)`，按发送端时钟与各接收端时间域时钟确定性调度：

```rust
pub struct LinkFaultConfig {
    pub disconnected: bool, // 为 true 时中断传输并丢弃所有数据
    pub drop_next: u64,     // 丢弃接下来的 N 个字节或帧
    pub corrupt_xor: u8,    // 非零时对负载字节执行异或损坏
}
```

| 互联类型 | 核心类型 | 功能说明 |
|----------|----------|----------|
| 虚拟串口链路 | `VirtualUartLink`、`VirtualUartEndpoint` | 交叉连接的双向 `Chardev` 端点对（`endpoint_a()`、`endpoint_b()`），支持分方向故障注入（`set_fault_a_to_b`、`set_fault_b_to_a`）、分方向定时投递（`set_timed_delivery_a_to_b`、`set_timed_delivery_b_to_a`）与字节计数（`bytes_a_to_b`、`bytes_b_to_a`） |
| 虚拟 CAN 总线 | `VirtualCanBus`、`CanEndpoint`、`CanFrame` | 广播式经典 CAN 总线（支持标准/扩展帧 ID 与最长 8 字节负载），支持按节点接收队列（`recv`、`pending`）、接收回调（`set_rx_callback`）、总线故障注入（`set_fault`）、定时投递（`set_timed_delivery`）与发帧统计（`frames_sent`） |
| 虚拟以太网交换机 | `VirtualEthernetHub`、`EthPort`、`HubNetBackend` | 支持 MAC 地址学习的二层多口交换机（`add_port`、`learned_port`，支持单播转发与广播/组播泛洪）、按端口故障注入（`set_port_fault`）、定时投递（`set_timed_delivery`），以及实现 `NetBackend`、带 Unix 唤醒管道的 VirtIO 网卡后端 `HubNetBackend` |

### 多机协同运行（`MultiMachineSession`）

`MultiMachineSession`（`machina_platform::MultiMachineSession`）在同一进程内管理多个命名 `Machine` 实例，连接它们之间的虚拟通信链路，并在开启虚拟时间时通过统一的 `TimeDomainCoordinator` 协调各机执行。

默认情况下每台机器拥有独立的 `TimeDomain`，带非零 `latency_ps` 互联的机器可在保守延迟窗口内并行推进，并通过目标时间域的 `EventQueue` 按虚拟传播延迟投递串口字节、CAN 帧和以太网帧；若需要多台机器以零延迟共享同一时钟锁步运行，可调用 `group_machines_in_domain` 将其编入同一个 `TimeDomain`。

```mermaid
flowchart LR
    subgraph Coord["MultiMachineSession（TimeDomainCoordinator）"]
        subgraph D0["TimeDomain 0（VirtualClock + QuantumScheduler）"]
            M1["Machine A (node-a)"]
        end
        subgraph D1["TimeDomain 1（VirtualClock + QuantumScheduler）"]
            M2["Machine B (node-b)"]
        end
        U["VirtualUartLink (latency_ps)"]
        C["VirtualCanBus (latency_ps)"]
        E["VirtualEthernetHub (latency_ps)"]
        M1 <--> U <--> M2
        M1 <--> C <--> M2
        M1 <--> E <--> M2
    end
```

```rust
use machina_core::vtime::{PS_PER_NS, VirtualTimeConfig};
use machina_platform::MultiMachineSession;

let mut session = MultiMachineSession::new()
    .with_virtual_time(VirtualTimeConfig::default());

session.add_machine("node-a", machine_a)?;
session.add_machine("node-b", machine_b)?;

// 交叉连接 node-a 与 node-b 的 serial0，设置 100 ns 虚拟传播延迟
let uart_link = session.connect_uart_link_with_latency(
    "node-a",
    0,
    "node-b",
    0,
    100 * PS_PER_NS,
)?;

// 关联 CAN 总线与以太网交换机的成员机器与传播延迟
let can_bus = session.connect_can_bus_machines(
    "can0",
    &["node-a", "node-b"],
    500 * PS_PER_NS,
)?;
let eth_hub = session.connect_eth_hub_machines(
    "eth0",
    &["node-a", "node-b"],
    1_000 * PS_PER_NS,
)?;

// 获取跨线程停止句柄，便于从外部线程统一停止全部机器
let stop = session.stop_handle();

// 在 scoped 线程上并发运行所有机器并按名称汇总结果
let results = session.run_all()?;

// 运行后可读取协调器与各机分配的 VirtualClock
let coordinator = session.coordinator();
let clock_a = session.machine_clock("node-a");
```

自定义 `Chardev` 后端也可在构建前通过 `MachineOptions::set_serial_chardev` 或构建后通过 `Machine::attach_serial_chardev` 挂载到指定串口槽位。

### 外部 `--overlay` 设备覆盖与 `machina,fault-stub`

通过命令行 `--overlay <file>`（可重复指定，别名 `-dt-overlay`），无需修改内置板卡清单或重新编译 Rust 代码，即可用设备树覆盖文件替换或新增板卡外设节点。

`machina,fault-stub` 驱动（`hw/misc/src/fault_stub.rs`、`hw/misc/src/dt.rs`）提供可配置的 MMIO 故障桩设备：内部包含由 `RegisterBank` 管理的 16 个 32 位寄存器（`REG0`..`REG15`）及任意偏移扩展存储，并记录读写次数与 `REG_DIAG` 访问轨迹。

#### `machina,fault-stub` 设备树属性

| 属性名 | 类型 | 默认值 | 说明 |
|--------|------|--------|------|
| `reg` | `u32` 列表（必填） | 无 | MMIO 地址窗口 |
| `machina,read-value` | `u32` | `0xffffffff` | 读取操作默认返回的 32 位数值 |
| `machina,sticky-read` | `bool` | `false` | 启用后即使客户机写入新值，读取仍始终返回 `machina,read-value` |
| `machina,ignore-writes` | `bool` | `false` | 忽略对存储值的修改，同时继续累加访问计数并记录追踪日志 |
| `machina,log-access` | `bool` | `true` | 每次 MMIO 访问均输出 `REG_DIAG` 追踪记录（`reason=fault_stub`） |

#### 设备树覆盖文件示例

创建 `watchdog-fault.overlay` 向 `/soc` 新增故障桩节点：

```dts
/dts-v1/;
/plugin/;

/ {
    fragment@0 {
        target-path = "/soc";
        __overlay__ {
            fault_stub@10050000 {
                compatible = "machina,fault-stub";
                reg = <0x0 0x10050000 0x0 0x1000>;
                machina,read-value = <0xdeadbeef>;
                machina,sticky-read;
                machina,ignore-writes;
                machina,log-access;
            };
        };
    };
};
```

先使用 `--dump-dts` 检查合并后的设备树，再配合 `--trace-log` 运行并收集诊断日志：

```bash
# 查看叠加 overlay 后的最终设备树
./target/release/machina -M riscv64-ref \
    --overlay watchdog-fault.overlay --dump-dts

# 启用故障桩运行固件并记录 REG_DIAG 日志
./target/release/machina -M riscv64-ref -nographic -bios none \
    -kernel firmware.elf \
    --overlay watchdog-fault.overlay \
    --trace-log fault-stub.log
```

若需要原地替换板卡上已有的外设节点，只需在 overlay 中指向该目标节点，保持原有 `reg` 地址窗口不变，并将其 `compatible` 属性覆盖为 `"machina,fault-stub"` 即可。
