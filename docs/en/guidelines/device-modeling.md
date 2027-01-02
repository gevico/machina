# Machina Device Modeling Standard

This document defines the canonical engineering standard, architectural
contract, and conformance test requirements for adding any new hardware device
model to Machina. Both human contributors and external AI agents invoking the
`machina-device-modeling` skill must satisfy every mandatory requirement below.

## 1. Crate Placement Matrix

Place every new device model and its devicetree driver in the matching
subsystem crate under `hw/`:

| Hardware Category | Crate Directory | Package Name | Driver Export |
|---|---|---|---|
| Serial / UART / Console | `hw/char/` | `machina-hw-char` | `hw/char/src/dt.rs` |
| Interrupt Controller | `hw/intc/` | `machina-hw-intc` | `hw/intc/src/dt.rs` |
| Timer / PWM / Counter | `hw/timer/` | `machina-hw-timer` | `hw/timer/src/dt.rs` |
| Watchdog Timer | `hw/watchdog/` | `machina-hw-watchdog` | `hw/watchdog/src/dt.rs` |
| GPIO / Keys / Power | `hw/gpio/` | `machina-hw-gpio` | `hw/gpio/src/dt.rs` |
| Real Time Clock | `hw/rtc/` | `machina-hw-rtc` | `hw/rtc/src/dt.rs` |
| I2C / SMBus Controller & Slave | `hw/i2c/` | `machina-hw-i2c` | `hw/i2c/src/dt.rs` |
| SPI / SSI Controller & Flash | `hw/ssi/` | `machina-hw-ssi` | `hw/ssi/src/dt.rs` |
| SD / MMC / SDHCI | `hw/sd/` | `machina-hw-sd` | `hw/sd/src/dt.rs` |
| Environmental / Bus Sensor | `hw/sensor/` | `machina-hw-sensor` | `hw/sensor/src/dt.rs` |
| DMA Engine | `hw/dma/` | `machina-hw-dma` | `hw/dma/src/dt.rs` |
| Block / Flash Storage | `hw/storage/` | `machina-hw-storage` | `hw/storage/src/dt.rs` |
| VirtIO Peripheral | `hw/virtio/` | `machina-hw-virtio` | `hw/virtio/src/dt.rs` |
| Display / VGA / VirtIO GPU | `hw/display/` | `machina-hw-display` | `hw/display/src/dt.rs` |
| PCIe Host Bridge & Endpoints | `hw/pci/` | `machina-hw-pci` | `hw/pci/src/dt.rs` |
| Ethernet NIC / MAC / PHY | `hw/net/` | `machina-hw-net` | `hw/net/src/dt.rs` |
| USB Host Controller & Class Devices | `hw/usb/` | `machina-hw-usb` | `hw/usb/src/dt.rs` |
| Bluetooth HCI Controller | `hw/bt/` | `machina-hw-bt` | `hw/bt/src/dt.rs` |
| WiFi (802.11) Controller | `hw/wifi/` | `machina-hw-wifi` | `hw/wifi/src/dt.rs` |
| Firmware Config / Mailbox | `hw/firmware/` | `machina-hw-firmware` | `hw/firmware/src/dt.rs` |
| SoC Clock / Reset / Misc / Stub | `hw/misc/` | `machina-hw-misc` | `hw/misc/src/dt.rs` |
| ARM / AArch64 CPU & PSCI | `hw/arm/` | `machina-hw-arm` | `hw/arm/src/dt.rs` |
| RISC V Specific SoC Peripheral | `hw/riscv/` | `machina-hw-riscv` | `hw/riscv/src/dt.rs` |
| LoongArch Specific SoC Peripheral | `hw/loongarch/` | `machina-hw-loongarch` | `hw/loongarch/src/dt.rs` |

Only create a new `hw/<subsystem>/` crate if no existing category fits; when
creating a new crate, add it to `Cargo.toml`, add `#![forbid(unsafe_code)]`,
and register its `dt::dt_drivers` function in `platform/src/registry.rs`.

## 2. Mandatory Architectural Rules

Every rule in this section is verified automatically by
`tests/src/source_cleanliness.rs` across all `hw/<subsystem>/src/**/*.rs`
files.

### 2.1 Safety and Cleanliness

* Every crate under `hw/` must keep `#![forbid(unsafe_code)]` and contain zero
  `unsafe` blocks.
* Do not embed QEMU source references, QEMU commit hashes, or C QOM terms
  (`ParentField`, `ParentInit`, `qom_isa`, `ObjectType`).
* Format all code with `cargo fmt`, keep lines within 80 columns, write concise
  English comments only where nonobvious hardware semantics require explanation,
  and pass `just clippy` with zero warnings.

### 2.2 MOM Object Model

* Derive `#[derive(machina_hw_core::SysBusDevice)]` with `#[mom(state = state, ...)]`
  for every memory mapped SysBus device, or `#[derive(machina_hw_core::MDevice)]`
  for child devices attached to I2C, SSI, or SD buses.
* Never hand write `attach_to_bus`, `register_mmio`, `realize_onto`,
  `unrealize_from`, `realized`, `object_info`, or `with_mdevice`.
* Declare `before_unrealize = [...]` in `#[mom(...)]` to lower active IRQs and
  stop timers before a device is unrealized.

### 2.3 Private Registers and `RegisterBank`

* Keep register state structs private (`struct FooRegs`, never `pub struct *Regs`)
  and store them inside `machina_core::device_cell::DeviceRegs<T>` (never raw
  `Mutex<FooRegs>` or `DeviceRefCell<FooRegs>`).
* Prefer `machina_hw_core::regbank::{RegisterBank, RegisterSpec, FieldSpec, FieldAccess, RegWidth}`
  for all named MMIO register blocks. `RegisterBank` enforces reset values,
  read only and write 1 to clear bit semantics, write masks, and automatic
  diagnostic tracing (`unmapped_read`, `unmapped_write`, `ro_write`).
* Honor MMIO access width (`size` in `{1, 2, 4, 8}`), return safe values on
  unmapped or out of bounds offsets, and never panic on guest MMIO traffic.

### 2.4 Unified Clock and Timer Contract

* Peripheral device models must **never** import `VirtualClock`,
  `QuantumScheduler`, `TimeDomain`, or `EventQueue` directly.
* Use only the unified peripheral facade:
  * `machina_hw_core::clock::{ClockSource, DeviceClock, TimerToken}` for
    reading time (`now_ns` / `now_ps`), scheduling one shot timeouts
    (`schedule_after_ns` / `cancel`), and tracking hardware clock frequency and
    gating.
  * `machina_hw_timer::{Ptimer, policy}` for periodic or one shot hardware
    countdown timers.
* In `DtDriver::probe`, resolve clocks through
  `ctx.resolve_clock_or_default(default_freq_hz)` or `ctx.clock_source()`.
  Attaching a resolved `DeviceClock` to `Ptimer::attach_device_clock` binds
  both frequency/gating and the machine timebase automatically when
  `ClockRegistry::bind_virtual_clock` runs.

### 2.5 Interrupts, DMA, and Reset

* Expose outbound IRQs through `InterruptSource` or `IrqLine` and wire them in
  `DtDevice::connect` (never hardcode IRQ numbers in Rust).
* For DMA capable devices, hold `Option<Arc<AddressSpace>>` supplied via
  `ctx.dma_space()` / `DtDevice::connect` and perform bounds checked transfers
  through `AddressSpace::{read_bytes, write_bytes}`.
* Implement `reset_runtime(&self)` and forward `DtDevice::reset(&self)` to it.
  Reset must restore register defaults, clear FIFOs and pending flags, stop
  running timers, lower outbound IRQs, and remain idempotent across repeated
  calls.

### 2.6 Devicetree First Assembly

* Provide a `static BINDING: DtBinding` with accurate `compatible` strings,
  nonempty `description`, and complete `properties` specifications (`reg`,
  `interrupts`, `clocks`, `clock-frequency`, and device specific properties).
* Validate minimum MMIO window size via `ctx.mmio_min(0, MMIO_SIZE)?`.
* Register the driver inside `pub fn dt_drivers() -> &'static [&'static dyn DtDriver]`
  in `hw/<subsystem>/src/dt.rs`.
* Canonical reference implementation: `hw/watchdog/src/k230.rs` and
  `hw/watchdog/src/dt.rs`.

## 3. Six Layer Conformance Test Standard

All tests live centrally under `tests/src/` (never in library `#[cfg(test)]`).
Use the shared helpers in `tests/src/device_conformance.rs` so every new device
model covers all six layers:

1. **MOM Lifecycle and Identity**: Reject `realize_onto()` before
   `attach_to_bus()`, succeed after attaching, reject double `realize_onto()`,
   verify `object_info().local_id`, succeed on `unrealize_from()`, and reject
   double `unrealize_from()`.
2. **Register Map, Access Width, and Bounds Conformance**: Verify power on
   reset values (`assert_mmio_reset_values`), read only invariance
   (`assert_mmio_readonly_register`), write 1 to clear / write masks
   (`assert_mmio_w1c_bits`), and panic free handling across widths 1/2/4/8,
   unaligned offsets, and out of bounds addresses
   (`assert_mmio_bounds_and_widths_safe`).
3. **Reset Idempotency**: Mutate registers, assert IRQs or arm timers, call
   `reset_runtime()` twice, and confirm clean restoration with lowered IRQs
   (`TestIrqRecorder`).
4. **Functional, IRQ, and Clock/Timer Semantics**: Exercise the real driver
   interaction sequence (probe, configure, trigger event/IRQ, acknowledge,
   FIFO/DMA transfer). For timed devices, verify `DeviceClock` frequency
   scaling, clock gating, and deterministic `ClockRegistry::bind_virtual_clock`
   advancement.
5. **Devicetree Assembly and Error Paths**: Verify `assert_dt_compatible_registered`,
   full `probe_and_reset_dts` assembly with MMIO reads through `AddressSpace`,
   and `assert_dt_probe_fails` for undersized `reg` windows and invalid or
   missing required properties.
6. **Cleanliness, MTest, and Functional Gate**: Pass `just fmt-check`,
   `just clippy`, `cargo test -p machina-mtest`,
   `cargo test -p machina-tests --lib -- <device_mod>:: hw_functional:: device_conformance:: source_cleanliness::`,
   and `machina --inspect-dts <board.dts> --json` confirming zero unexpected
   missing devices.
   * **Firmware Free MTest (`tests/mtest/`)**: Use `MTestSession::from_dts` to
     drive MMIO (`readl`/`writel`), DMA RAM (`memread`/`memwrite`), PCIe ECAM
     (`pci_probe_bar32`/`pci_map_bar32_and_enable`), and virtual time
     (`clock_step_ns`) directly without external firmware or kernel images.
   * **Firmware Free Functional Tests (`tests/src/hw_functional.rs`)**: Exercise
     end to end CPU execution with tiny synthesized in memory ELF images or
     multi node virtual interconnects (`VirtualEthernetHub`, `VirtualBtMedium`,
     `VirtualWifiMedium`). When a user supplies a real guest kernel or firmware
     binary, also run live with `--trace-device=<node>`.

## 4. MOM Bus Hierarchy and Reusable Device Parent Classes

Machina models hardware around an explicit **MOM class and bus hierarchy**
(`MTypeRegistry::with_builtin_classes()` in `hw/core/src/typeinfo.rs`) plus
reusable **protocol parent base classes** in `hw/core/`. Concrete chip IP
subclasses embed the matching parent base class and implement **only their chip
specific registers and vendor extensions**, while inheriting standard bus
protocols, enumeration, DMA gating, interrupt routing, and virtual mediums.

### 4.1 Unified Bus Class Tree (`MBus` and `MTypeRegistry`)

```mermaid
flowchart TD
    OBJ["object (abstract)"] --> BUS["bus (abstract)"]
    OBJ --> DEV["device (abstract)"]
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

* Every bus implements `machina_hw_core::bus::MBus` (`bus_name`, `bus_type`,
  `child_count`, `reset_bus`).
* Abstract parent classes declare `.with_abstract(true)` and cannot be
  instantiated directly. Concrete chip types register with
  `MTypeInfo::device("<chip>").with_parent("<parent-class>")`, inherit parent
  properties via `inherited_properties()`, and support `is_a("<ancestor>")`.

### 4.2 PCIe Host Bridges and Endpoints (`PciHostBridge` & `PciDeviceBase`)

* **Host Bridge / Root Complex** (e.g., `pci-host-ecam-generic`, `snps,dw-pcie`):
  Wrap `PciHostBridge` (`TYPE_PCI_BUS`), expose `bridge.ecam_mmio()` at ECAM
  `reg`, map `bridge.mmio_window(base)` / `bridge.io_window(base)` from DTS
  `ranges`, connect INTx (`connect_intx`), MSI (`connect_msi`), and DMA
  (`attach_dma_space`).
* **PCIe Endpoint Subclass** (PCIe NIC `e1000e` / `rtl8169` / `virtio-net-pci`,
  NVMe, PCIe xHCI, PCIe WiFi):
  * Embed `PciDeviceBase` (`TYPE_PCI_DEVICE`) to inherit Type 0 4 KiB
    `PciConfigSpace`, 32/64 bit BAR probing, `COMMAND.BME` gated
    `dma_read_bytes`/`dma_write_bytes`, and automatic MSI vs INTx delivery via
    `raise_irq()`/`lower_irq()`.
  * Implement only the chip specific BAR `RegisterBank` and DMA ring logic.
  * Validate with `assert_pci_config_conformance`.

### 4.3 Ethernet NICs (`NetDeviceBase`, `MdioBus`, `GenericPhy`)

* Embed `NetDeviceBase` (`TYPE_NET_DEVICE`) to inherit MAC filtering, link
  state, TX/RX statistics, and canonical `machina_hw_core::net::NetBackend`
  (`TapBackend`, `HubNetBackend`, `PipeBackend`).
* Attach `GenericPhy` (`TYPE_PHY_DEVICE`) onto `MdioBus` (`TYPE_MDIO_BUS`) for
  standard IEEE 802.3 Clause 22 PHY registers (BMCR/BMSR/PHYID/ANAR/ANLPAR) so
  Linux `phylink`/`phylib` brings up the link without per MAC PHY boilerplate.
* Subclass NICs implement only chip specific MAC registers and TX/RX DMA
  descriptor rings, tested over `VirtualEthernetHub`.

### 4.4 USB Host Controllers and Functions (`UsbBus` & `UsbFunctionBase`)

* **Host Controllers** (`generic-xhci`, `generic-ehci`, `snps,dwc2`/`dwc3`):
  Own `UsbBus` (`TYPE_USB_BUS`), model controller MMIO via `RegisterBank`,
  walk DMA transfer rings (TRB/qTD) from `Arc<AddressSpace>`, and dispatch via
  `bus.submit_control` / `bus.submit_data`.
* **USB Function Subclasses** (HID, Mass Storage, CDC Ethernet, USB BT, USB
  WiFi): Embed `UsbFunctionBase` (`TYPE_USB_DEVICE`) to inherit Chapter 9
  enumeration, descriptors, address/config state, and per endpoint IN/OUT
  FIFOs; implement only class/vendor requests and payload handling, validated
  with `assert_usb_enumeration_conformance`.

### 4.5 Bluetooth Controllers (`BtControllerBase` & `BtVendorExt`)

* Embed `BtControllerBase` (`TYPE_BT_DEVICE`) to inherit standard Bluetooth
  Core Spec HCI commands (`HCI_Reset`, `Read_Local_Version`, `Read_BD_ADDR`,
  `Read_Buffer_Size`, LE Advertising/Scanning/Connection, ACL over
  `VirtualBtMedium`/`BtRadioPort`) and event framing (`HciPacket`).
* Concrete vendor chips (Broadcom, Intel, Realtek over UART H4, USB, or SDIO)
  only implement `BtVendorExt` (`OGF == 0x3F` vendor opcodes / firmware
  loading) and attach their transport (`CharFrontend` H4, `UsbFunctionBase`,
  or SDIO).

### 4.6 WiFi (802.11) Controllers (`WifiControllerBase` & `WifiVendorExt`)

* Embed `WifiControllerBase` (`TYPE_WIFI_DEVICE`) to inherit MAC/channel state,
  scan/beacon/association lifecycle, and 802.11 frame queues over
  `VirtualWifiMedium`/`WifiRadioPort` with per channel isolation and
  deterministic `ClockSource` delivery.
* Concrete WiFi chips (`iwlwifi`, `ath10k`, `brcmfmac`, `mt76`) implement
  `WifiVendorExt` plus their chip specific PCIe/SDIO/USB registers and DMA
  ring or firmware mailbox layout.

### 4.7 Display, Input, and VirtIO 1.0 PCI (`DisplayControllerBase`, `InputDeviceBase`, `VirtioPciTransport`)

* Embed `DisplayControllerBase` (`TYPE_DISPLAY_DEVICE`) to manage canonical
  `0x00RRGGBB` `DisplaySurface` scanouts and notify attached `DisplaySink`
  frontends (`HeadlessDisplaySink` for automated tests, `NativeWindowSink` in
  `ui/` for direct native OS window rendering without VNC).
* Embed `InputDeviceBase` (`TYPE_INPUT_DEVICE`) to route host keyboard/mouse
  `InputEvent` streams into USB HID, PS/2, or VirtIO Input models.
* Use `BochsVgaPci` (`bochs,display`, PCI `1234:1111`) for UEFI GOP / VBE
  linear framebuffer display and `VirtioPciTransport` (`hw/virtio/src/pci.rs`)
  to expose any `VirtioDevice` (`virtio-blk-pci`, `virtio-net-pci`,
  `virtio-gpu-pci`) as a standard VirtIO 1.0 Modern PCIe endpoint.

## 5. Dynamic Gap Discovery CLI

Before implementing a device model for a board DTS, run:

```bash
# Inspect bound and missing devices in JSON for agent or script workflows
machina --inspect-dts path/to/board.dts --json

# Inspect a catalog board with overlays applied
machina -B ./my-projects -M my-board --overlay ./extra.overlay --inspect-dts --json

# List all registered DT drivers and their required/optional properties
machina --list-compatibles --json
```

Each entry under `unbound` with `"kind": "missing_device"` provides the exact
node `path`, `compatible` strings, translated physical `reg` windows,
`interrupts`, `clocks`, `clock_frequency`, and property names needed to model
the missing peripheral.
