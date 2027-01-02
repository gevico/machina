# Machina 外设建模规范与测试标准

本文档定义在 Machina 中新增硬件外设模型的统一架构规范、接口约束与六层一致性测试标准。无论是人工贡献者还是调用 `machina-device-modeling` Skill 的外部 AI Agent，都必须严格满足以下要求。

## 1. Crate 归属矩阵

按外设功能分类，将设备模型与设备树驱动放入 `hw/` 下对应的子系统 crate：

| 硬件类别 | Crate 目录 | 包名 | 驱动注册文件 |
|---|---|---|---|
| 串口 / UART / 控制台 | `hw/char/` | `machina-hw-char` | `hw/char/src/dt.rs` |
| 中断控制器 | `hw/intc/` | `machina-hw-intc` | `hw/intc/src/dt.rs` |
| 定时器 / PWM / 计数器 | `hw/timer/` | `machina-hw-timer` | `hw/timer/src/dt.rs` |
| 看门狗定时器 | `hw/watchdog/` | `machina-hw-watchdog` | `hw/watchdog/src/dt.rs` |
| GPIO / 按键 / 电源控制 | `hw/gpio/` | `machina-hw-gpio` | `hw/gpio/src/dt.rs` |
| 实时时钟（RTC） | `hw/rtc/` | `machina-hw-rtc` | `hw/rtc/src/dt.rs` |
| I2C / SMBus 控制器与从设备 | `hw/i2c/` | `machina-hw-i2c` | `hw/i2c/src/dt.rs` |
| SPI / SSI 控制器与 Flash | `hw/ssi/` | `machina-hw-ssi` | `hw/ssi/src/dt.rs` |
| SD / MMC / SDHCI | `hw/sd/` | `machina-hw-sd` | `hw/sd/src/dt.rs` |
| 传感器（温湿度等总线外设） | `hw/sensor/` | `machina-hw-sensor` | `hw/sensor/src/dt.rs` |
| DMA 控制器 | `hw/dma/` | `machina-hw-dma` | `hw/dma/src/dt.rs` |
| 块存储 / 并行 Flash | `hw/storage/` | `machina-hw-storage` | `hw/storage/src/dt.rs` |
| VirtIO 设备 | `hw/virtio/` | `machina-hw-virtio` | `hw/virtio/src/dt.rs` |
| 显示器 / VGA / VirtIO-GPU | `hw/display/` | `machina-hw-display` | `hw/display/src/dt.rs` |
| PCIe 主桥与端点设备 | `hw/pci/` | `machina-hw-pci` | `hw/pci/src/dt.rs` |
| 以太网卡 / MAC / PHY | `hw/net/` | `machina-hw-net` | `hw/net/src/dt.rs` |
| USB 主控与功能设备 | `hw/usb/` | `machina-hw-usb` | `hw/usb/src/dt.rs` |
| 蓝牙 HCI 控制器 | `hw/bt/` | `machina-hw-bt` | `hw/bt/src/dt.rs` |
| WiFi (802.11) 控制器 | `hw/wifi/` | `machina-hw-wifi` | `hw/wifi/src/dt.rs` |
| 固件配置 / Mailbox | `hw/firmware/` | `machina-hw-firmware` | `hw/firmware/src/dt.rs` |
| SoC 时钟 / 复位 / 杂项 / 故障桩 | `hw/misc/` | `machina-hw-misc` | `hw/misc/src/dt.rs` |
| ARM / AArch64 CPU 与 PSCI | `hw/arm/` | `machina-hw-arm` | `hw/arm/src/dt.rs` |
| RISC-V 专用 SoC 外设 | `hw/riscv/` | `machina-hw-riscv` | `hw/riscv/src/dt.rs` |
| LoongArch 专用 SoC 外设 | `hw/loongarch/` | `machina-hw-loongarch` | `hw/loongarch/src/dt.rs` |

仅当现有分类均不适用时才新建 `hw/<subsystem>/` crate；新建后需加入根目录 `Cargo.toml`、在 crate 根声明 `#![forbid(unsafe_code)]`，并在 `platform/src/registry.rs` 的 `SOURCES` 中注册 `dt::dt_drivers`。

## 2. 强制架构规范

下列规范由 `tests/src/source_cleanliness.rs` 动态扫描 `hw/<subsystem>/src/**/*.rs` 自动校验。

### 2.1 内存安全与源码洁净

* `hw/` 下所有 crate 必须声明 `#![forbid(unsafe_code)]`，严禁出现 `unsafe`。
* 禁止在源码与注释中嵌入 QEMU 源码路径、提交哈希或 C QOM 术语（`ParentField`、`ParentInit`、`qom_isa`、`ObjectType`）。
* 严格保持 80 列行宽、`cargo fmt` 格式化、仅在关键硬件逻辑处编写简洁英文注释，并通过 `just clippy` 零告警检查。

### 2.2 MOM 设备对象模型

* 内存映射的系统总线外设统一使用 `#[derive(machina_hw_core::SysBusDevice)]` 配合 `#[mom(state = state, ...)]`；挂接在 I2C / SSI / SD 等子总线上的从设备使用 `#[derive(machina_hw_core::MDevice)]`。
* 禁止手写 `attach_to_bus`、`register_mmio`、`realize_onto`、`unrealize_from`、`realized`、`object_info`、`with_mdevice` 转发方法。
* 通过 `#[mom(..., before_unrealize = [...])]` 在设备反实例化前拉低输出中断并停止定时器。

### 2.3 私有寄存器状态与 `RegisterBank`

* 寄存器结构体必须保持私有（`struct FooRegs`，禁止 `pub struct *Regs`），且统一封装在 `machina_core::device_cell::DeviceRegs<T>` 中，禁止直接使用裸 `Mutex<FooRegs>` 或 `DeviceRefCell<FooRegs>`。
* 具有命名寄存器布局的 MMIO 外设优先使用 `machina_hw_core::regbank::{RegisterBank, RegisterSpec, FieldSpec, FieldAccess, RegWidth}` 声明复位值、只读/写 1 清零/写 1 置位/写掩码等语义，并自动接入诊断追踪（`unmapped_read`、`unmapped_write`、`ro_write`）。
* 正确处理 1/2/4/8 字节访问宽度，未映射偏移与越界访问必须返回安全值，严禁因客户机 MMIO 访问触发崩溃。

### 2.4 统一时钟与定时器接口

* 外设模型**严禁**直接引入 `VirtualClock`、`QuantumScheduler`、`TimeDomain` 或 `EventQueue`。
* 外设仅调用统一抽象层：
  * `machina_hw_core::clock::{ClockSource, DeviceClock, TimerToken}`：读取当前时间（`now_ns` / `now_ps`）、预约单次超时（`schedule_after_ns` / `cancel`）以及响应硬件时钟频率缩放与门控开关。
  * `machina_hw_timer::{Ptimer, policy}`：实现周期或单次倒计时硬件定时器。
* 在 `DtDriver::probe` 中通过 `ctx.resolve_clock_or_default(default_freq_hz)` 或 `ctx.clock_source()` 获取时钟；将解析出的 `DeviceClock` 传入 `Ptimer::attach_device_clock` 后，机器在启动时调用 `ClockRegistry::bind_virtual_clock` 即可自动完成虚拟时间、WFI 时间跃迁与多时间域协同绑定，无需修改平台层代码。

### 2.5 中断、DMA 与复位

* 通过 `InterruptSource` 或 `IrqLine` 驱动外部中断，并在 `DtDevice::connect` 中从设备树解析连线，禁止在 Rust 中硬编码中断号。
* 需要 DMA 的外设持有 `Option<Arc<AddressSpace>>`（从设备树上下文注入），统一通过 `AddressSpace::{read_bytes, write_bytes}` 执行带边界检查的内存读写。
* 实现 `reset_runtime(&self)` 并在 `DtDevice::reset(&self)` 中转发调用，确保复位时恢复全部寄存器默认值、清空 FIFO 与挂起状态、停止定时器、拉低全部中断线，且多次重复复位幂等。

### 2.6 设备树驱动注册

* 定义 `static BINDING: DtBinding`，填写准确的 `compatible`、非空 `description` 与完整的 `properties` 描述（`reg`、`interrupts`、`clocks`、`clock-frequency` 及专有属性）。
* 通过 `ctx.mmio_min(0, MMIO_SIZE)?` 校验最小寄存器窗口长度。
* 在 `hw/<subsystem>/src/dt.rs` 的 `dt_drivers()` 中注册驱动。
* 标准参考实现：`hw/watchdog/src/k230.rs` 与 `hw/watchdog/src/dt.rs`。

## 3. 六层一致性测试标准

全部测试统一放在 `tests/src/` 中（禁止在库内编写 `#[cfg(test)]`），并复用 `tests/src/device_conformance.rs` 提供的标准测试套件覆盖以下六个维度：

1. **MOM 生命周期与对象身份**：校验未挂接总线前 `realize_onto()` 被拒绝、挂接后 `realize_onto()` 成功、重复 `realize_onto()` 被拒绝、`object_info().local_id` 正确、`unrealize_from()` 成功且重复 `unrealize_from()` 被拒绝。
2. **寄存器映射、访问宽度与越界安全**：使用 `assert_mmio_reset_values`、`assert_mmio_readonly_register`、`assert_mmio_w1c_bits` 与 `assert_mmio_bounds_and_widths_safe` 验证复位值、只读与写 1 清零语义，以及 1/2/4/8 字节访问、未对齐偏移与窗口外访问均不触发异常。
3. **复位幂等性与状态回收**：修改寄存器、触发中断或启动定时器后连续两次调用 `reset_runtime()`，通过 `TestIrqRecorder` 确认中断线拉低且寄存器恢复初始值。
4. **驱动可观测功能、中断与时钟语义**：按真实驱动流程执行初始化、配置、触发事件/中断、清除中断与数据传输；涉及定时的外设须验证 `DeviceClock` 动态变频、时钟门控以及 `ClockRegistry::bind_virtual_clock` 下的确定性超时行为。
5. **设备树装配与异常路径**：使用 `assert_dt_compatible_registered`、`probe_and_reset_dts` 与 `assert_dt_probe_fails` 验证驱动已注册、最小 DTS 可完整探测与访问，且过小 `reg` 窗口与缺失/非法必需属性会被正确拒绝。
6. **源码洁净、MTest 与 Functional 门禁**：通过 `just fmt-check`、`just clippy`、`cargo test -p machina-mtest`、`cargo test -p machina-tests --lib -- <device_mod>:: hw_functional:: device_conformance:: source_cleanliness::`，并用 `machina --inspect-dts <board.dts> --json` 确认缺失设备已转为已绑定。
   * **无固件 MTest（`tests/mtest/`，对标 QTest）**：通过 `MTestSession::from_dts` 在不依赖真实固件和内核的前提下，直接执行 MMIO 读写（`readl`/`writel`）、DMA 内存读写（`memread`/`memwrite`）、PCIe ECAM 枚举与 BAR 映射（`pci_probe_bar32`/`pci_map_bar32_and_enable`）以及确定性虚拟时钟步进（`clock_step_ns`）。
   * **无固件 Functional 测试（`tests/src/hw_functional.rs`）**：使用内存动态构造的极简裸机 ELF 或多节点虚拟互连介质（`VirtualEthernetHub`、`VirtualBtMedium`、`VirtualWifiMedium`）完成端到端系统验证；若外部提供了真实客户机内核或固件镜像，再结合 `--trace-device=<node>` 实机验证。

## 4. MOM 总线体系与可复用设备父类

Machina 在 `hw/core/` 中建立统一的 **MOM 类继承与总线体系**（`MTypeRegistry::with_builtin_classes()` + `MBus`）以及各协议的 **可复用设备父类**。具体芯片 IP 子类直接组合对应的协议父类，只需实现芯片私有寄存器布局、DMA 环格式与厂商扩展，即可自动继承标准协议能力、枚举逻辑、中断/DMA 门控与虚拟介质。

### 4.1 统一总线与设备类继承树（`MBus` 与 `MTypeRegistry`）

```mermaid
flowchart TD
    OBJ["object (抽象基类)"] --> BUS["bus (抽象基类)"]
    OBJ --> DEV["device (抽象基类)"]
    BUS --> SYSBUS["sys-bus (SysBus)"]
    BUS --> PCIBUS["pci-bus (PciHostBridge)"]
    BUS --> USBBUS["usb-bus (UsbBus)"]
    BUS --> MDIOBUS["mdio-bus (MdioBus)"]
    BUS --> I2CBUS["i2c-bus (I2cBus)"]
    BUS --> SPIBUS["spi-bus (SpiBus)"]
    BUS --> SDBUS["sd-bus (SdBus)"]
    DEV --> SYSDEV["sys-bus-device"]
    DEV --> PCIDEV["pci-device (PciDeviceBase)"]
    DEV --> USBDEV["usb-device (UsbFunctionBase)"]
    DEV --> NETDEV["net-device (NetDeviceBase)"]
    DEV --> PHYDEV["phy-device (GenericPhy)"]
    DEV --> BTDEV["bt-device (BtControllerBase)"]
    DEV --> WIFIDEV["wifi-device (WifiControllerBase)"]
```

* 所有总线统一实现 `machina_hw_core::bus::MBus`（`bus_name`、`bus_type`、`child_count`、`reset_bus`）。
* 抽象父类标记 `.with_abstract(true)` 禁止直接实例化；具体芯片类型通过 `MTypeInfo::device("<chip>").with_parent("<parent-class>")` 声明继承关系，通过 `inherited_properties()` 自动继承父类属性，并支持 `is_a("<ancestor>")` 类型判定。

### 4.2 PCIe 主桥与端点父类（`PciHostBridge` 与 `PciDeviceBase`）

* **主桥 / 根复合体**（`pci-host-ecam-generic`、`snps,dw-pcie`）：封装 `PciHostBridge`（`TYPE_PCI_BUS`），通过 `bridge.ecam_mmio()`、`bridge.mmio_window(base)`、`bridge.io_window(base)` 暴露 ECAM 与动态 BAR 窗口，绑定 INTx（`connect_intx`）、MSI（`connect_msi`）与 DMA（`attach_dma_space`）。
* **PCIe 端点子类**（PCIe 网卡 `e1000e` / `rtl8169` / `virtio-net-pci`、NVMe、PCIe xHCI、PCIe WiFi）：
  * 内嵌父类 `PciDeviceBase`（`TYPE_PCI_DEVICE`），自动继承 4 KiB Type 0 配置空间、32/64 位 BAR 探测、受 `COMMAND.BME` 门控的 `dma_read_bytes`/`dma_write_bytes`，以及自动区分 MSI 与 INTx 的 `raise_irq()`/`lower_irq()`。
  * 子类仅需实现自身 BAR 内部的 `RegisterBank` 与 DMA 队列逻辑，并用 `assert_pci_config_conformance` 校验。

### 4.3 以太网卡父类与 MDIO/PHY（`NetDeviceBase`、`MdioBus`、`GenericPhy`）

* 网卡子类内嵌 `NetDeviceBase`（`TYPE_NET_DEVICE`），自动继承 MAC 过滤、链路状态、收发统计与统一 `machina_hw_core::net::NetBackend`（`TapBackend`、`HubNetBackend`、`PipeBackend`）。
* 带外置 PHY 的 MAC 将标准 `GenericPhy`（`TYPE_PHY_DEVICE`）挂接到 `MdioBus`（`TYPE_MDIO_BUS`），开箱提供 IEEE 802.3 Clause 22 PHY 寄存器（BMCR/BMSR/PHYID/ANAR/ANLPAR），Linux `phylink`/`phylib` 无需重复实现即可拉起链路。
* 网卡子类仅需实现芯片专有 MAC 寄存器与 TX/RX DMA 描述符环，通过 `VirtualEthernetHub` 验证二层收发。

### 4.4 USB 总线与功能设备父类（`UsbBus` 与 `UsbFunctionBase`）

* **USB 主控制器**（`generic-xhci`、`generic-ehci`、`snps,dwc2`/`dwc3`）：持有 `UsbBus`（`TYPE_USB_BUS`），使用 `RegisterBank` 建模主控寄存器，从 `Arc<AddressSpace>` 解析 DMA 传输环（TRB/qTD）并调用 `bus.submit_control` / `bus.submit_data`。
* **USB 功能子类**（HID、大容量存储、CDC 网卡、USB 蓝牙、USB WiFi）：内嵌 `UsbFunctionBase`（`TYPE_USB_DEVICE`），自动继承 Chapter 9 枚举、二进制描述符、地址/配置状态与各端点收发队列；子类仅需实现类/厂商请求与业务负载，并用 `assert_usb_enumeration_conformance` 校验。

### 4.5 蓝牙控制器父类与厂商扩展（`BtControllerBase` 与 `BtVendorExt`）

* 内嵌 `BtControllerBase`（`TYPE_BT_DEVICE`），自动继承标准蓝牙核心规范 HCI 命令集（`HCI_Reset`、`Read_Local_Version`、`Read_BD_ADDR`、`Read_Buffer_Size`、LE 广播/扫描/连接、基于 `VirtualBtMedium`/`BtRadioPort` 的 ACL 空中收发）与 H4 帧编解码（`HciPacket`）。
* 具体芯片（Broadcom、Intel、Realtek，无论走 UART H4、USB 或 SDIO）仅需实现 `BtVendorExt`（处理 `OGF == 0x3F` 厂商命令与固件下载）并绑定对应传输层。

### 4.6 WiFi（802.11）控制器父类与厂商扩展（`WifiControllerBase` 与 `WifiVendorExt`）

* 内嵌 `WifiControllerBase`（`TYPE_WIFI_DEVICE`），自动继承 MAC/信道管理、扫描/信标/关联状态机以及基于 `VirtualWifiMedium`/`WifiRadioPort` 的 802.11 帧收发与信道隔离能力。
* 具体 WiFi 芯片（`iwlwifi`、`ath10k`、`brcmfmac`、`mt76`）仅需实现 `WifiVendorExt` 固件命令扩展及芯片专有的 PCIe/SDIO/USB 寄存器与 DMA 环。

### 4.7 显示、输入与 VirtIO 1.0 PCI（`DisplayControllerBase`、`InputDeviceBase`、`VirtioPciTransport`）

* 所有显卡/显示控制器内嵌 `DisplayControllerBase`（`TYPE_DISPLAY_DEVICE`），统一维护 `0x00RRGGBB` 扫描输出帧缓冲 `DisplaySurface` 并通知 `DisplaySink`（自动化测试走 `HeadlessDisplaySink`，桌面渲染走 `ui/` 中的 `NativeWindowSink` 原生窗口直出，不走 VNC）。
* 键鼠/触控外设内嵌 `InputDeviceBase`（`TYPE_INPUT_DEVICE`）接收宿主窗口转发的 `InputEvent`。
* 使用 `BochsVgaPci`（`bochs,display`，PCI `1234:1111`）提供 UEFI GOP / VBE 线性帧缓冲显示，使用 `VirtioPciTransport`（`hw/virtio/src/pci.rs`）将任意 `VirtioDevice`（`virtio-blk-pci`、`virtio-net-pci`、`virtio-gpu-pci`）包装为标准 VirtIO 1.0 Modern PCIe 端点。

## 5. 运行时动态缺口探测命令

为目标板卡 DTS 补全缺失模型前，可直接运行以下命令获取结构化设备缺口清单：

```bash
# 以 JSON 格式输出任意 DTS 的已绑定设备与缺失设备详情
machina --inspect-dts path/to/board.dts --json

# 结合板卡目录与 overlay 检查最终合并后的设备树缺口
machina -B ./my-projects -M my-board --overlay ./extra.overlay --inspect-dts --json

# 以 JSON 格式列出当前所有已注册驱动及其属性契约
machina --list-compatibles --json
```

`unbound` 数组中 `"kind": "missing_device"` 的条目会给出精确的节点路径 `path`、`compatible` 列表、已转换物理地址的 `reg` 窗口、`interrupts`、`clocks`、`clock_frequency` 与全部属性名，供开发者或外部 Agent 直接作为建模输入。
