---
name: machina-device-modeling
description: Use when adding, completing, or dynamically synthesizing a Machina peripheral device model from DTS, DTB, driver source code, or TRM specifications, then building, testing, and running it live.
license: MIT
---

# Machina Dynamic Device Modeling

Use this skill when a user supplies dynamic runtime inputs (such as a board
DTS/DTB, an overlay, Linux/bootloader/RTOS/bare metal driver source code, register
manual excerpts, or a guest kernel/firmware binary) and wants Machina to
automatically identify missing peripheral models, implement them cleanly, pass
all conformance checks, compile, and run immediately.

Read `docs/en/guidelines/device-modeling.md` (or
`docs/zh/guidelines/device-modeling.md`) for the complete normative standard.

## Dynamic Inputs You May Receive

* Board devicetree: `.dts`, `.dtb`, `.overlay`, or `-B <root> -M <board>`.
* Driver source or spec: C/Rust driver source (`drivers/*.c`, headers, SDK
  code) or register table excerpts.
* Target software image (optional): `-kernel`, `-bios`, `-initrd`, `-drive`,
  or `-device loader,...` to boot and verify live MMIO interaction.

## End to End Workflow

### Phase 1: Discover Missing Devices from DTS

1. Build or locate `machina`, then run structured DTS gap discovery:
   ```bash
   cargo build -p machina-emu
   ./target/debug/machina --inspect-dts <path/to/board.dts> --json
   # Or with board roots and overlays:
   ./target/debug/machina -B <root> -M <board> --overlay <file> --inspect-dts --json
   ```
2. Inspect every entry in `unbound` with `"kind": "missing_device"`. Record:
   * `path`, `compatible` strings, translated `reg` windows (`addr`, `size`),
   * `interrupts` / `interrupts_extended`, `clocks`, `clock_frequency`, and
   * all extra `properties`.
3. Cross check existing drivers before writing anything new:
   ```bash
   ./target/debug/machina --list-compatibles --json
   ```
   If an existing driver already models the hardware under a different alias,
   confirm behavioral compatibility before adding a compatible string alias.
4. For noncritical peripherals that only need a diagnostic or fault stub during
   early bring up, you can generate an `--overlay` substituting
   `compatible = "machina,fault-stub";` instead of writing a full model.

### Phase 2: Extract Hardware Contract from Driver Source / Spec

From the provided driver source code or hardware manual, extract a concise
contract before editing Rust code:

1. **MMIO Register Table**: offset, width (`U8`/`U16`/`U32`/`U64`), reset
   value, bitfields, access mode (`Ro`/`Rw`/`Wo`/`W1c`/`W1s`/`Rc`), and write
   side effects (status clear, FIFO push/pop, DMA kick, timer reload, soft
   reset).
2. **External Connections**: IRQ lines (level vs edge, enable/mask/status
   registers, or PCIe INTx / MSI / MSI X), clocks (input frequency, gating,
   divider), DMA descriptor rings (`AddressSpace`), host backends (`NetBackend`,
   `BlockBackend`, `CharFrontend`), wireless mediums (`VirtualBtMedium`,
   `VirtualWifiMedium`), or parent bus (`SysBus`, `PciHostBridge`, `UsbBus`,
   I2C/SSI/SD).
3. **Reset Semantics**: power on defaults, IRQ lowering, FIFO/DMA ring/timer
   cleanup, PCIe Command/BAR clear, USB address return to 0.
4. **Behavior First Porting Discipline** (for C driver or reference simulator
   sources, following `rust-anything` and `BeautifulRust` porting patterns):
   * Port observable hardware behavior rather than translating C line by line.
   * Replace C global state, raw pointers, magic integers, and `errno` codes
     with owned structs, `Option`, `Result`, enums, and `RegisterBank`.
   * Preserve hardware quirks and edge cases (such as division by zero,
     signed overflow wrapping, W1C bits, and reset defaults) explicitly and
     lock them down with differential or golden cases before optimizing.
   * Never introduce silent defaults (`unwrap_or_default`) that mask missing
     register behavior or unsupported paths.
5. **Crate Placement**: pick the exact `hw/<subsystem>/` crate from the matrix
   in `docs/en/guidelines/device-modeling.md` (Section 1), including
   `hw/arm/`, `hw/pci/`, `hw/net/`, `hw/usb/`, `hw/bt/`, `hw/wifi/`, and
   `hw/display/` for complex subsystems.

### Phase 3: Implement Device Model and Devicetree Driver

Follow `hw/watchdog/src/k230.rs` and `hw/watchdog/src/dt.rs` as the canonical
reference implementation. Every model must obey these rules (enforced by CI in
`tests/src/source_cleanliness.rs`):

* `#![forbid(unsafe_code)]`: zero `unsafe` blocks anywhere under `hw/`.
* Zero QEMU references, zero commit hashes, zero C QOM terms.
* MOM derive macro ONLY:
  `#[derive(machina_hw_core::SysBusDevice)]` with `#[mom(state = state, ...)]`
  (or `MDevice` for I2C/SSI/SD children). Never hand write `attach_to_bus`,
  `register_mmio`, `realize_onto`, `unrealize_from`, `object_info`, or
  `with_mdevice`.
* Private register state wrapped in `DeviceRegs<T>` and backed by
  `machina_hw_core::regbank::RegisterBank` whenever the device has named MMIO
  registers.
* Unified clock and timer facade ONLY: use `ClockSource`, `DeviceClock`,
  `TimerToken`, and `Ptimer` via `ctx.resolve_clock_or_default(...)` or
  `ctx.clock_source()`. **Never** import `VirtualClock`, `QuantumScheduler`,
  `TimeDomain`, or `EventQueue` inside a peripheral model.
* Implement `reset_runtime(&self)` and call it from `DtDevice::reset(&self)`.
* Wire `DtBinding`, `DtDriver::probe` (checking `ctx.mmio_min(0, MMIO_SIZE)?`),
  and `DtDevice::connect`, then append `&MyDeviceDriver` to `dt_drivers()` in
  `hw/<subsystem>/src/dt.rs`.

Minimal skeleton for a new SysBus MMIO device (`hw/<subsys>/src/<dev>.rs`):

```rust
use std::sync::Arc;

use machina_core::device_cell::DeviceRegs;
use machina_hw_core::bus::SysBusDeviceState;
use machina_hw_core::irq::InterruptSource;
use machina_hw_core::regbank::{
    FieldAccess, FieldSpec, RegWidth, RegisterBank, RegisterSpec,
};
use machina_memory::region::MmioOps;

pub const MMIO_SIZE: u64 = 0x100;
pub const CTRL: u64 = 0x00;
pub const STAT: u64 = 0x04;

struct MyDevRegs {
    bank: RegisterBank,
}

impl MyDevRegs {
    fn new(name: &str) -> Self {
        let specs = vec![
            RegisterSpec::new("CTRL", CTRL, RegWidth::U32)
                .field(FieldSpec::new("EN", 0, 1, FieldAccess::Rw))
                .field(FieldSpec::new("IRQ_EN", 1, 1, FieldAccess::Rw)),
            RegisterSpec::new("STAT", STAT, RegWidth::U32)
                .field(FieldSpec::new("INT", 0, 1, FieldAccess::W1c)),
        ];
        Self {
            bank: RegisterBank::new(name, specs),
        }
    }
}

#[derive(machina_hw_core::SysBusDevice)]
#[mom(state = state, lock = "parking_lot", irq = "manual", before_unrealize = lower_irq)]
pub struct MyDev {
    state: parking_lot::Mutex<SysBusDeviceState>,
    regs: DeviceRegs<MyDevRegs>,
    irq: parking_lot::Mutex<Option<InterruptSource>>,
}

pub struct MyDevMmio(pub Arc<MyDev>);

impl MmioOps for MyDevMmio {
    fn read(&self, offset: u64, size: u32) -> u64 {
        self.0.regs.lock().bank.read(offset, size).unwrap_or(0)
    }

    fn write(&self, offset: u64, size: u32, val: u64) {
        let _ = self.0.regs.lock().bank.write(offset, size, val);
    }
}
```

### Phase 3B: Bus Hierarchy and Reusable Parent Base Classes

Always inherit standard bus protocols and capabilities from `machina-hw-core`
parent base classes (`MTypeRegistry::with_builtin_classes()` + `MBus`) so each
concrete chip IP implements **only its chip specific registers and vendor
extensions**:

1. **Unified Bus Abstraction (`MBus`)**:
   All buses (`SysBus`, `PciHostBridge`, `UsbBus`, `MdioBus`, `I2cBus`,
   `SpiBus`, `SdBus`) implement `machina_hw_core::bus::MBus` under the MOM
   class hierarchy (`TYPE_BUS` -> `TYPE_*_BUS`; `TYPE_DEVICE` -> abstract
   parent classes -> concrete chip subclasses).
2. **PCIe Endpoint Subclass (`PciDeviceBase` + `PciHostBridge`)**:
   * Embed `PciDeviceBase` (`TYPE_PCI_DEVICE`) to inherit Type 0 4 KiB config
     space, 32/64 bit BAR probing, `COMMAND.BME` gated
     `dma_read_bytes`/`dma_write_bytes`, and automatic MSI vs INTx routing in
     `raise_irq()`/`lower_irq()`.
   * Subclass implements only its BAR `RegisterBank` and DMA rings; verify
     with `assert_pci_config_conformance`.
3. **Ethernet NIC Subclass (`NetDeviceBase` + `MdioBus` + `GenericPhy`)**:
   * Embed `NetDeviceBase` (`TYPE_NET_DEVICE`) for MAC filtering, link status,
     stats, and `NetBackend` (`TapBackend`, `HubNetBackend`, `PipeBackend`).
   * Attach `GenericPhy` (`TYPE_PHY_DEVICE`) onto `MdioBus` (`TYPE_MDIO_BUS`)
     for standard Clause 22 MDIO PHY support; subclass implements only chip
     specific MAC registers and DMA descriptor rings.
4. **USB Function Subclass (`UsbFunctionBase` + `UsbBus`)**:
   * Host controller owns `UsbBus` (`TYPE_USB_BUS`) and dispatches DMA ring
     transfers via `submit_control` / `submit_data`.
   * Function subclass embeds `UsbFunctionBase` (`TYPE_USB_DEVICE`) to inherit
     Chapter 9 enumeration and per endpoint IN/OUT FIFOs, implementing only
     class/vendor requests and payload logic; verify with
     `assert_usb_enumeration_conformance`.
5. **Bluetooth Controller Subclass (`BtControllerBase` + `BtVendorExt`)**:
   * Embed `BtControllerBase` (`TYPE_BT_DEVICE`) to inherit standard HCI
     commands/events and BLE/ACL radio exchange over `VirtualBtMedium` /
     `BtRadioPort`.
   * Chip subclass only implements `BtVendorExt` (`OGF == 0x3F` vendor opcodes
     and firmware loader) plus its UART H4 (`HciPacket`), USB, or SDIO binding.
6. **WiFi 802.11 Subclass (`WifiControllerBase` + `WifiVendorExt`)**:
   * Embed `WifiControllerBase` (`TYPE_WIFI_DEVICE`) to inherit channel tuning,
     scan/beacon/association state, and 802.11 frames over `VirtualWifiMedium`
     / `WifiRadioPort`.
   * Chip subclass only implements `WifiVendorExt` plus its PCIe/SDIO/USB
     registers and DMA ring or firmware mailbox layout.
7. **Display, Input, and VirtIO 1.0 PCI (`DisplayControllerBase`, `InputDeviceBase`, `VirtioPciTransport`)**:
   * Display models (`BochsVgaPci`, `VirtioGpu`) embed `DisplayControllerBase`
     and push canonical `0x00RRGGBB` `DisplaySurface` frames to `DisplaySink`
     (`HeadlessDisplaySink` or `machina-ui` `NativeWindowSink`).
   * Wrap any `VirtioDevice` in `VirtioPciTransport` (`hw/virtio/src/pci.rs`)
     to expose standard VirtIO 1.0 Modern PCIe devices (`virtio-blk-pci`,
     `virtio-net-pci`, `virtio-gpu-pci`).

### Phase 4: Add Six Layer Conformance Tests

Never add `#[cfg(test)]` inside `hw/`. Add a centralized test module
`tests/src/hw_<device>.rs`, declare `#[cfg(test)] mod hw_<device>;` in
`tests/src/lib.rs`, and cover all six mandatory layers using
`crate::device_conformance::*`:

1. **MOM Lifecycle**: pre bus `realize_onto()` fails, `attach_to_bus` +
   `realize_onto` succeeds, double `realize_onto()` fails,
   `object_info().local_id` matches, `unrealize_from()` succeeds, double
   `unrealize_from()` fails.
2. **Register Map, Width, and Bounds**: `assert_mmio_reset_values`,
   `assert_mmio_readonly_register`, `assert_mmio_w1c_bits`, and
   `assert_mmio_bounds_and_widths_safe`.
3. **Reset Idempotency**: mutate state and assert IRQ, call `reset_runtime()`
   twice, confirm defaults restored and `TestIrqRecorder::level() == false`.
4. **Functional / IRQ / Clock Semantics**: drive the real driver initialization
   and runtime sequence; for timed peripherals, test `DeviceClock` scaling,
   gating, and `ClockRegistry::bind_virtual_clock` determinism.
5. **Devicetree Assembly and Errors**: `assert_dt_compatible_registered`,
   `probe_and_reset_dts`, and `assert_dt_probe_fails` on undersized `reg` and
   invalid required properties.
6. **MTest and Functional Verification (Firmware Free)**:
   * Add QTest equivalent firmware free MTest cases in `tests/mtest/` using
     `MTestSession::from_dts` (`readl`/`writel`, `memread`/`memwrite`,
     `clock_step_ns`, `pci_probe_bar32`/`pci_map_bar32_and_enable`) so every
     device works without external firmware or OS images.
   * Add end to end firmware free Functional tests in
     `tests/src/hw_functional.rs` (synthesized in memory RISC V bare metal ELF
     or multi node `VirtualEthernetHub`/`VirtualBtMedium`/`VirtualWifiMedium`).
   * Run `source_cleanliness::` to verify every workspace invariant passes.

### Phase 5: Live Compile, Test, and Run Loop

1. Format, lint, and run targeted conformance tests:
   ```bash
   cargo fmt --all
   just fmt-check
   just clippy
   cargo test -p machina-tests --lib -- hw_<device>:: device_conformance:: source_cleanliness::
   ```
2. Rebuild `machina` and recheck DTS coverage:
   ```bash
   cargo build -p machina-emu
   ./target/debug/machina --inspect-dts <path/to/board.dts> --json
   ```
   Confirm the newly added device moved from `unbound` (`missing_device`) into
   `bound`.
3. If the user supplied a guest kernel, firmware, or bare metal binary, run it
   live with device MMIO tracing enabled to observe actual driver interactions:
   ```bash
   ./target/debug/machina -M <path/to/board.dts> -kernel <image> \
       -nographic --trace-device=<node_name> --trace-log=device_trace.log
   ```
   Inspect `device_trace.log` for `unmapped_read`, `unmapped_write`, or
   unexpected polling loops. If the guest driver accesses additional registers
   or status bits, update the model and conformance tests and repeat Phase 5
   until the guest driver probes and runs cleanly.
4. Before finalizing a repository change, run `just test` and keep commits
   atomic per crate (`hw/<subsys>: ...`, `tests: ...`) with `git commit -s`.
