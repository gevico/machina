# Verification, Tracing, and Multi Machine Modeling

> Target audience: firmware engineers, verification authors, and device model developers using Machina for deterministic simulation, clock tree modeling, fault injection, and multi board testing.

Machina provides five verification and modeling subsystems that work together across the CLI, monitor, Devicetree layer, and Rust API:

* **Declarative register modeling** via `RegisterBank` in `hw/core/src/regbank.rs`
* **Deterministic virtual time and discrete event execution** via `--virtual-time`, `VirtualClock`, `EventQueue`, `QuantumScheduler`, `TimeDomain`, and `TimeDomainCoordinator`
* **Hierarchical device clock trees** via `DeviceClock`, `ClockRegistry`, and `fixed-clock` Devicetree bindings
* **Unified tracing, fault injection, and timed stimulus** via CLI flags, HMP/MMP monitor commands, `FaultInjector`, and `StimulusQueue`
* **Multi machine interconnects and overlay overrides** via `MultiMachineSession`, timed virtual UART/CAN/Ethernet fabrics, and `machina,fault-stub`

## 1. Declarative Register Modeling (`RegisterBank`)

Source: `hw/core/src/regbank.rs` (`machina_hw_core::regbank`)

`RegisterBank` replaces repetitive hand written MMIO offset matching and bitmask logic with declarative register and bitfield tables. Devices such as `K230Wdt` (`hw/watchdog/src/k230.rs`), `SiFiveGpio` (`hw/gpio/src/sifive_gpio.rs`), and `FaultStubDevice` (`hw/misc/src/fault_stub.rs`) store their register state in a `RegisterBank`.

### Core Types

| Type | Role |
|------|------|
| `RegWidth` | Natural register width: `U8` (1 byte), `U16` (2 bytes), `U32` (4 bytes), `U64` (8 bytes) |
| `FieldAccess` | Access policy for a register or bitfield: `Ro`, `Rw`, `Wo`, `W1c`, `W1s`, `Rc`, `Reserved` |
| `FieldSpec` | Bitfield descriptor with `name`, `lsb`, `width`, `access`, and optional `with_reset(val)` |
| `RegisterSpec` | Register descriptor with `name`, `offset`, `width`, optional `reset(val)`, `access(mode)`, `allow_sizes(&[...])`, and `field(...)` |
| `RegisterBank` | Validated register table handling MMIO `read`, `write`, `reset`, direct state inspection, and diagnostics |

### Access Policy Semantics

| Policy | MMIO Read | MMIO Write |
|--------|-----------|------------|
| `Ro` | Returns stored bits | Ignored |
| `Rw` | Returns stored bits | Updates stored bits |
| `Wo` | Returns `0` | Updates stored bits |
| `W1c` | Returns stored bits | Clears bits where written value has `1` |
| `W1s` | Returns stored bits | Sets bits where written value has `1` |
| `Rc` | Returns stored bits and clears them to `0` | Ignored |
| `Reserved` | Returns `0` | Ignored |

### Validation and Diagnostics

* `RegisterBank::new` validates the specification upfront and panics if two registers share an offset, if a bitfield has zero width or exceeds the register width, or if two bitfields overlap.
* `reset()` restores every register to its `computed_reset()` value (combining register and bitfield defaults).
* `read(offset, size)` and `write(offset, size, val)` enforce `allowed_widths` (defaulting to the register's natural width unless expanded with `allow_sizes`). On an unmapped offset or disallowed width, the bank increments `diag_count()`, emits a `REG_DIAG` record via `machina_util::trace::trace_reg_diag`, and returns `None`.
* Device internals can bypass guest access rules without side effects using `raw(offset)`, `set_raw(offset, val)`, `field(offset, name)`, and `set_field(offset, name, val)`.

### Example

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

## 2. Deterministic Virtual Time and Discrete Events

Sources: `libs/core/src/event_queue.rs`, `libs/core/src/vtime.rs`, `libs/core/src/time_domain.rs`, `libs/core/src/wfi.rs`, `hw/intc/src/aclint.rs`, `system/src/cpus.rs`, `system/src/loongarch_cpu.rs`

Machina provides instruction level and event level deterministic virtual time backed by a `u128` picosecond master timebase (`PS_PER_SEC = 10^12`, `PS_PER_NS = 10^3`). Guest timers, multi vCPU execution, timed stimulus, and multi machine links are driven from a unified discrete event model so identical inputs produce identical execution traces without host wall clock jitter.

### CLI Usage

Enable deterministic virtual time with `--virtual-time`:

```bash
# Default settings (quantum=1024, cpu-freq=1000000000, freq=10000000, pacing=off)
./target/release/machina -M riscv64-ref -nographic -bios none \
    -kernel firmware.elf --virtual-time

# Custom quantum, CPU instruction clock frequency, and timer frequency
./target/release/machina -M riscv64-ref -nographic -smp 2 -bios none \
    -kernel firmware.elf \
    --virtual-time quantum=512,cpu-freq=500000000,freq=10000000

# Enable 1:1 host real time pacing for interactive runs
./target/release/machina -M riscv64-ref -nographic -bios none \
    -kernel firmware.elf --virtual-time pacing=on
```

| Key | Default | Description |
|-----|---------|-------------|
| `quantum` | `1024` | Retired guest instructions per vCPU scheduling quantum (`DEFAULT_QUANTUM_INSNS`) |
| `cpu-freq` | `1000000000` | Virtual CPU instruction clock frequency in hertz (`DEFAULT_CPU_FREQ_HZ`, 1 GHz; also accepts `cpu_freq`) |
| `freq` | `10000000` | Virtual timer frequency in hertz (`DEFAULT_VTIME_FREQ_HZ`, matching standard 10 MHz RISC V `mtime`) |
| `pacing` | `off` | Real time pacing toggle (`on`/`true`/`1` or `off`/`false`/`0`) for `VirtualTimeConfig::real_time_pacing` |

Passing `default`, `auto`, or omitting the value selects `VirtualTimeConfig::default()`.

### Picosecond `VirtualClock`, `EventQueue`, and `QuantumScheduler`

```mermaid
flowchart LR
    B["TB budget: min(quantum, insns_until_next_event)"] --> V["vCPU executes TB slice"]
    V --> A["VirtualClock::advance_by_insns_at_hz"]
    A --> E["EventQueue::dispatch_due"]
    E --> Q["QuantumScheduler::arrive_quantum"]
    Q --> S["TimeDomainCoordinator::sync_domain"]
    S --> W{"All active vCPUs in WFI?"}
    W -->|"No"| B
    W -->|"Yes"| D["VirtualClock::warp_to_next_event"]
    D --> E
```

* **`EventQueue`** (`machina_core::event_queue`): Thread safe discrete event priority queue ordered deterministically by `(at_ps, seq)`.
  * `schedule_ps(at_ps, tag, cb)` schedules an `EventCallback` (`Arc<dyn Fn(u128) + Send + Sync>`) and returns a unique `EventId`.
  * `cancel(id)` and `cancel_by_tag(tag)` remove pending events.
  * `rescale_tag(tag, now_ps, old_freq_hz, new_freq_hz)` proportionally rescales remaining picoseconds for tagged events using overflow safe arithmetic when a peripheral `DeviceClock` changes frequency.
  * `dispatch_due(now_ps)` releases the internal queue mutex before invoking each callback so callbacks may safely schedule or cancel further events without deadlocking.
* **`VirtualClock`** (`machina_core::vtime`): Owns a `u128` picosecond master clock (`now_ps()`, `now_ns()`) and an `Arc<EventQueue>` (`event_queue()`).
  * `ticks()` and `ticks_at_hz(freq_hz)` convert picoseconds to timer ticks without `u128` overflow; `VirtualClock::ps_for_ticks(ticks, freq_hz)` performs the inverse ceiling conversion.
  * `advance_by_insns(insns)` and `advance_by_insns_at_hz(insns, cpu_freq_hz)` advance virtual time with exact fractional picosecond remainders per core frequency, supporting heterogeneous cores configured via `FullSystemCpu::set_vtime_cpu_freq_hz` and `LoongArchFullSystemCpu::set_vtime_cpu_freq_hz`.
  * `insns_until_next_event(cpu_freq_hz)` lets each vCPU cap its translation block instruction budget (`GuestCpu::virtual_time_budget`) to `min(remaining_quantum, insns_until_next_event).max(1)` so scheduled events fire at exact instruction boundaries.
  * `warp_to_next_event()` advances directly to the earliest pending `EventQueue` timestamp with zero host sleep and dispatches all due events.
  * `pace_to_host(stop_check)` optionally paces virtual execution to host wall clock time in interruptible chunks of at most 5 ms when `real_time_pacing` is enabled.
* **`QuantumScheduler`** (`machina_core::vtime`): Coordinates multiple vCPUs inside a single `TimeDomain`. Active vCPUs synchronize at quantum boundaries (`arrive_quantum` / `arrive_quantum_with_insns`), park cleanly on pause (`enter_pause` / `leave_pause`), and warp virtual time directly to the next scheduled event when all active vCPUs enter WFI (`enter_wfi` / `enter_wfi_with_insns`). An internal `EventQueue` schedule observer wakes parked threads immediately whenever new events are scheduled or rescaled.
* **`TimeDomain` and `TimeDomainCoordinator`** (`machina_core::time_domain`): Each `TimeDomain` pairs a `VirtualClock` and `QuantumScheduler` for a group of tightly coupled vCPUs. `TimeDomainCoordinator` manages multiple domains linked by `add_link(domain_a, domain_b, link_latency_ps)` and enforces the conservative latency bound `current_ps <= min_neighbor(neighbor_ps + link_latency_ps)` via `safe_horizon_ps`, `wait_for_horizon`, and `sync_domain`. Per vCPU WFI and exit transitions (`enter_vcpu_wfi`, `leave_vcpu_wfi`, `exit_vcpu`, `mark_vcpu_running`) are tracked atomically inside the coordinator; when all active domains are parked in WFI or waiting at a horizon, the coordinator resolves global idle states without deadlocking by warping the domain holding the globally earliest safe pending event.
* **Unified peripheral clock and timer integration**:
  * Peripheral device models interact solely with `ClockSource`, `DeviceClock`, and `Ptimer` (`machina_hw_core::clock` and `machina_hw_timer`) without importing simulator `VirtualClock` or `TimeDomain` internals.
  * `ClockRegistry` owns a shared `ClockSource` passed through `DtProbeCtx::clock_source()` and automatically attached to clocks returned by `resolve_clock()` / `resolve_clock_or_default()`. Calling `ClockRegistry::bind_virtual_clock` at machine startup transparently binds `Aclint`, `Ptimer`, `K230Wdt`, `SiFiveEAon`, `GpioKey`, and future peripherals to the active `EventQueue`.
  * RISC V Sstc (`stimecmp`) and LoongArch architectural timer IDLE expirations schedule directly on `EventQueue` under tags `sstc-hart-<N>` and `loongarch-idle-timer`.
* **Programmatic setup**: Configure `MachineOptions::virtual_time` before building a machine or call `Machine::set_virtual_time(Some(cfg))` before running. For coordinated multi machine runs, bind an explicit domain with `Machine::set_time_domain`. Inspect the active clock with `Machine::virtual_clock()`, `Machine::time_domain()`, or monitor commands (`info vtime` / `query-vtime`).

## 3. Hierarchical Device Clocks (`DeviceClock` and `ClockRegistry`)

Sources: `hw/core/src/clock.rs`, `hw/core/src/dt/driver.rs`, `hw/misc/src/clock_dt.rs`, `hw/timer/src/lib.rs`, `hw/watchdog/src/k230.rs`, `hw/watchdog/src/dt.rs`

`DeviceClock` models hierarchical hardware clock trees with propagation, clock gating, and dynamic listener notification so frequency changes and gating take effect deterministically on attached timers and peripherals.

### Core Clock Types and Devicetree Integration

| Type | Role |
|------|------|
| `DeviceClock` | Clock node with `freq_hz()`, `enabled()`, `period_ns()`, `multiplier`/`divider` child scaling (`add_child`), and change listeners (`add_listener`, `remove_listener`) |
| `ClockChange` | Transition payload `{ old_freq_hz, new_freq_hz, old_enabled, new_enabled }` delivered to listeners |
| `ClockRegistry` | Thread safe registry mapping Devicetree phandles and clock names to `Arc<Mutex<DeviceClock>>` (`register`, `get_by_phandle`, `get_by_name`, `list`) |
| `FixedClockDriver` | Devicetree driver for `fixed-clock` nodes (`hw/misc/src/clock_dt.rs`), registering clocks into `ClockRegistry` using `clock-frequency` and optional `clock-output-names` |

* **Lock free propagation and notification**: `DeviceClock::set_freq(&clock, freq_hz)` and `DeviceClock::set_enabled(&clock, enabled)` traverse descendant clocks one mutex at a time, release every clock lock, and then invoke all registered `ClockListener` callbacks with their `ClockChange` payloads.
* **Devicetree resolution**: During board build, `DtProbeCtx::resolve_clock()` looks up the first phandle in a node's `clocks` property inside `ClockRegistry` and falls back to the node's `clock-frequency` property when present. The populated registry is exposed on `DtBuild::clocks()` and `Machine::clocks()`.
* **Dynamic rescaling and clock gating**: `Ptimer` and `K230Wdt` attach a `DeviceClock` via `attach_device_clock` (wired automatically in `K230WdtDriver::probe`). When the attached `DeviceClock` changes frequency, the timer proportionally rescales pending `EventQueue` expirations via `EventQueue::rescale_tag`; when gated off (`enabled = false`), pending expirations pause cleanly and resume when reenabled.

### Clock Tree Example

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

// Propagates 200 MHz to pll and 100 MHz to apb, then notifies listeners.
DeviceClock::set_freq(&pll, 200_000_000);
// Gates pll and apb cleanly without holding locks during callbacks.
DeviceClock::set_enabled(&pll, false);
```

## 4. Tracing, Monitor Commands, Stimulus, and Fault Injection

Sources: `libs/util/src/trace.rs`, `libs/util/src/symbols.rs`, `memory/src/fault_inject.rs`, `libs/core/src/stimulus.rs`, `monitor/src/hmp.rs`, `monitor/src/mmp.rs`, `tests/mtest/src/lib.rs`

All trace emitters in `libs/util/src/trace.rs` route through a single unified line emitter that fans out to any active file sink (`init_shared_trace` / `init_trace`) and the bounded in memory ring buffer (`enable_ring_buffer`, `recent_events`).

### Shared Tracing CLI Flags

| Flag | Description |
|------|-------------|
| `--trace-device <name>` | Enable per device MMIO tracing for `<name>` (repeatable; matches by exact name or prefix, or `*` / `all` for every device) |
| `--trace-funcs` | Load ELF symbols from `-kernel` and `-device loader` ELFs and trace guest function entries |
| `--trace-log <path>` | Write structured trace events from all threads to `<path>` (`init_shared_trace`) |

Activating any of these flags automatically enables the bounded in memory ring buffer (default capacity: `4096` events) so recent events can be inspected interactively through the monitor even without a file sink.

### Trace Event Formats

```text
DEV_MMIO W dev=uart@10000000 addr=0x0000000010000000 off=0x0 size=1 val=0x0000000000000041
REG_DIAG W dev=k230-wdt0 off=0x40 size=4 val=0x0000000000000001 reason=unmapped
FUNC cpu=0 pc=0x0000000080000100 sym=main vtime=42
```

* `DEV_MMIO`: Emitted by `trace_device_mmio` when the accessed MMIO `FlatRange::name()` matches the active device filter.
* `REG_DIAG`: Emitted by `trace_reg_diag` for `RegisterBank` unmapped/invalid width diagnostics and `FaultStubDevice` accesses.
* `FUNC`: Emitted by `trace_func_entry` when `GuestCpu::on_func_trace` matches an exact symbol address in `SymbolTable` (`vtime=` is appended when virtual time is active).

### Example CLI Session

```bash
./target/release/machina -M riscv64-ref -nographic -bios none \
    -kernel firmware.elf \
    --virtual-time quantum=1024 \
    --trace-device uart --trace-funcs \
    --trace-log run.trace \
    -monitor tcp:127.0.0.1:4444
```

### MMIO Fault Injection (`FaultInjector`)

Each `AddressSpace` owns an `Arc<FaultInjector>` accessible via `Machine::fault_injector()`. When no rules are installed, a single relaxed atomic load (`is_active()`) keeps the MMIO fast path unobstructed.

Each `FaultRule` specifies:

* **`device`**: Exact device name, or a prefix wildcard ending with `*` (for example `uart*` or `*`).
* **`offset` / `offset_end`**: All offsets (`*`), an exact offset (`0x10`), or an inclusive offset range (`0x00..0x1f`).
* **`direction`**: `FaultDirection::{Read, Write, Both}`.
* **`action`**:
  * `FaultAction::ForceRead(val)` (`force:<hex>`): Replaces the value returned by an MMIO read.
  * `FaultAction::XorRead(mask)` / `FaultAction::XorWrite(mask)` (`xor:<hex>`): Flips bits on read return values or incoming writes.
  * `FaultAction::DropWrite` (`drop`): Drops the write before it reaches the device model.
* **`skip_hits`** (`skip=<n>`): Number of matching accesses to let through before triggering.
* **`max_triggers`** (`count=<n>`): Optional maximum number of times the rule fires before becoming inert.

### Timed Stimulus Injection (`StimulusQueue`)

`StimulusQueue` (`machina_core::stimulus`) stores deterministic future inputs as `StimulusEvent { id, at_ps, action }` ordered by `(at_ps, id)`:

* `StimulusAction::UartRx { serial, bytes }`: Feeds bytes into serial port `serial`.
* `StimulusAction::GpioPin { device, pin, level }`: Drives pin `pin` on named GPIO controller `device` to `level`.
* `StimulusAction::Message { target, payload }`: Delivers a custom byte payload for test harnesses.

Schedule events directly in picoseconds with `schedule_ps(at_ps, action)` or in timer ticks with `schedule_at_tick(tick, freq_hz, action)`. When attached to a `VirtualClock` (`attach_virtual_clock`), `StimulusQueue` registers each pending stimulus directly on the clock's `EventQueue` under `STIMULUS_EVENT_TAG` (`"stimulus"`) and invokes its `set_on_due` callback on dispatch, ensuring WFI warping advances cleanly to scheduled stimulus events.

### HMP Monitor Commands

Connect via `-monitor stdio` or toggle the console with `Ctrl+A, C` in `-nographic` mode:

| Command | Description |
|---------|-------------|
| `info vtime` | Show virtual clock `ticks`, `insns`, and `now_ns` (or `disabled`) |
| `trace-device add <name>` | Add a device name or prefix to the MMIO trace filter |
| `trace-device remove <name>` | Remove a pattern from the MMIO trace filter |
| `trace-device all` | Enable MMIO tracing for all devices |
| `trace-device clear` | Disable all per device MMIO trace filters |
| `trace-device list` | List active device trace filters |
| `trace-funcs <on\|off\|status>` | Enable, disable, or query ELF function entry tracing |
| `trace-log [limit]` | Print the most recent trace events from the ring buffer (default `64`) |
| `inject-fault <dev> <off\|*> <read\|write\|both> <force:<hex>\|xor:<hex>\|drop> [skip=<n>] [count=<n>]` | Add an MMIO fault rule (supports `start..end` offset ranges) |
| `inject-fault list` | List active MMIO fault rules with their IDs |
| `inject-fault remove <id>` | Remove a fault rule by ID |
| `inject-fault clear` | Clear all MMIO fault rules |
| `inject-uart <serial_idx> <text>` | Inject bytes immediately into serial port `serial_idx` (supports `\n`, `\r`, `\t`, `\\`) |
| `inject-uart-at <tick> <serial_idx> <text>` | Schedule UART receive bytes at virtual tick `<tick>` |
| `inject-gpio <device> <pin> <0\|1>` | Drive a GPIO pin immediately (`0`/`low`/`false` or `1`/`high`/`true`) |
| `inject-gpio-at <tick> <device> <pin> <0\|1>` | Schedule a GPIO pin transition at virtual tick `<tick>` |

### MMP (QMP Compatible JSON) Commands

Connect via `-monitor tcp:<host>:<port>` and send `{"execute":"qmp_capabilities"}` first:

| Command | Example Arguments | Return Payload |
|---------|-------------------|----------------|
| `query-vtime` | `{}` | `{"enabled": true, "ticks": 1024, "insns": 102400, "now_ns": 102400}` or `{"enabled": false}` |
| `trace-device` | `{"action": "add", "name": "uart"}` (`add`, `remove`, `all`, `clear`, `list`) | `{}` or `{"devices": [...]}` |
| `trace-funcs` | `{"enabled": true}` or `{"action": "on"\|"off"\|"status"}` | `{"enabled": true}` |
| `trace-log` | `{"limit": 128}` | `{"events": [...]}` |
| `inject-fault` | `{"device": "uart*", "offset": "0x0..0x7", "direction": "read", "action": "force:0xff", "skip": 1, "count": 2}` or `{"op": "list"\|"clear"\|"remove", "id": 1}` | `{"id": 1, "ids": [1]}`, `{"rules": [...]}`, `{"removed": true}`, or `{}` |
| `inject-uart` | `{"serial": 0, "text": "help\n"}` or `{"serial": 0, "bytes": [104, 105]}` | `{}` |
| `inject-uart-at` | `{"tick": 5000, "serial": 0, "text": "go\n"}` | `{"id": 1}` |
| `inject-gpio` | `{"device": "gpio@10060000", "pin": 3, "level": 1}` | `{}` |
| `inject-gpio-at` | `{"tick": 8000, "device": "gpio@10060000", "pin": 3, "level": true}` | `{"id": 2}` |

### Rust Test Harness Helpers (`machina-mtest`)

`tests/mtest/src/lib.rs` exports convenience helpers for integration tests:

* Trace capture: `enable_device_trace_capture(&["uart"], 1024)`, `read_trace_events(64)`, `clear_trace_capture()`
* Timed stimulus: `schedule_uart_rx(&queue, tick, serial_idx, bytes)`, `schedule_gpio_pin(&queue, tick, device, pin, level)`
* Fault injection: `machine_fault_injector(&machine)`, `inject_read_fault(&inj, device, offset, value)`, `inject_drop_write_fault(&inj, device, offset)`

## 5. Multi Machine Interconnects and External Overlay Overrides

Sources: `hw/core/src/interconnect.rs`, `hw/virtio/src/net.rs`, `platform/src/session.rs`, `hw/misc/src/fault_stub.rs`, `hw/misc/src/dt.rs`

### Virtual Interconnect Primitives

All three virtual communication fabrics share `LinkFaultConfig` and timed virtual delivery via `TimedDeliverFn` (`Arc<dyn Fn(&str, &str, u128, Arc<dyn Fn() + Send + Sync>) + Send + Sync>`), passing `(src_endpoint, dst_endpoint, latency_ps, deliver)` so multi endpoint fabrics schedule each recipient on its own domain clock from the sender clock timestamp:

```rust
pub struct LinkFaultConfig {
    pub disconnected: bool, // Drop all traffic while true
    pub drop_next: u64,     // Drop the next N bytes or frames
    pub corrupt_xor: u8,    // XOR payload bytes with this mask when non zero
}
```

| Interconnect | Types | Capabilities |
|--------------|-------|--------------|
| Virtual UART link | `VirtualUartLink`, `VirtualUartEndpoint` | Cross wired bidirectional `Chardev` pair (`endpoint_a()`, `endpoint_b()`), directional fault configs (`set_fault_a_to_b`, `set_fault_b_to_a`), directional timed delivery (`set_timed_delivery_a_to_b`, `set_timed_delivery_b_to_a`), delivered byte counters (`bytes_a_to_b`, `bytes_b_to_a`) |
| Virtual CAN bus | `VirtualCanBus`, `CanEndpoint`, `CanFrame` | Broadcast classical CAN bus (up to 8 byte payloads, standard or extended ID), per node receive queues (`recv`, `pending`) and callbacks (`set_rx_callback`), bus fault injection (`set_fault`), timed delivery (`set_timed_delivery`), frame counter (`frames_sent`) |
| Virtual Ethernet hub | `VirtualEthernetHub`, `EthPort`, `HubNetBackend` | Multiport Layer 2 learning switch (`add_port`, `learned_port`, unicast forwarding and broadcast/multicast flooding), per port fault injection (`set_port_fault`), timed delivery (`set_timed_delivery`), and Unix wake pipe adapter `HubNetBackend` implementing `NetBackend` for VirtIO Net |

### Coordinating Multiple Machines (`MultiMachineSession`)

`MultiMachineSession` (`machina_platform::MultiMachineSession`) manages multiple named `Machine` instances in one process, wires virtual interconnects between them, and orchestrates deterministic virtual time through a unified `TimeDomainCoordinator`.

By default, each machine receives its own `TimeDomain` so machines linked with non zero `latency_ps` can execute in parallel up to the conservative latency bound while delivering UART bytes, CAN frames, and Ethernet frames through destination `EventQueue` schedules. Machines that require zero latency shared clock lockstep can be placed in a common domain via `group_machines_in_domain`.

```mermaid
flowchart LR
    subgraph Coord["MultiMachineSession (TimeDomainCoordinator)"]
        subgraph D0["TimeDomain 0 (VirtualClock + QuantumScheduler)"]
            M1["Machine A (node-a)"]
        end
        subgraph D1["TimeDomain 1 (VirtualClock + QuantumScheduler)"]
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

// Cross wire serial0 with 100 ns virtual propagation latency.
let uart_link = session.connect_uart_link_with_latency(
    "node-a",
    0,
    "node-b",
    0,
    100 * PS_PER_NS,
)?;

// Connect CAN and Ethernet fabrics with coordinated domain latencies.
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

// Obtain a thread safe handle to halt all machines from another thread.
let stop = session.stop_handle();

// Run all machines concurrently on scoped threads and collect results.
let results = session.run_all()?;

// Inspect the coordinator and per machine virtual clocks after execution.
let coordinator = session.coordinator();
let clock_a = session.machine_clock("node-a");
```

Custom `Chardev` backends can also be installed before or after machine construction via `MachineOptions::set_serial_chardev` or `Machine::attach_serial_chardev`.

### External `--overlay` Device Overrides (`machina,fault-stub`)

You can replace any board peripheral or inject a fault stub into an existing board without modifying built in catalog files or Rust code by passing a Devicetree overlay with `--overlay <file>` (repeatable; alias `-dt-overlay`).

The `machina,fault-stub` driver (`hw/misc/src/fault_stub.rs`, `hw/misc/src/dt.rs`) provides a configurable MMIO stub backed by a `RegisterBank` (16 32 bit registers `REG0`..`REG15` plus arbitrary offset overrides) with read/write counters and automatic `REG_DIAG` logging.

#### `machina,fault-stub` Devicetree Properties

| Property | Type | Default | Description |
|----------|------|---------|-------------|
| `reg` | `u32` list (required) | none | MMIO address window(s) |
| `machina,read-value` | `u32` | `0xffffffff` | Default 32 bit value returned on reads |
| `machina,sticky-read` | `bool` | `false` | Always return `machina,read-value` even after guest writes |
| `machina,ignore-writes` | `bool` | `false` | Ignore writes to register storage while still incrementing counters and logging |
| `machina,log-access` | `bool` | `true` | Emit `REG_DIAG` trace records (`reason=fault_stub`) on every MMIO access |

#### Overlay Example

Create an overlay file `watchdog-fault.overlay` that overrides an existing peripheral node (or adds a new stub node under `/soc`):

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

Verify the merged Devicetree with `--dump-dts`, then run with tracing enabled:

```bash
# Inspect the merged DTS with the overlay applied
./target/release/machina -M riscv64-ref \
    --overlay watchdog-fault.overlay --dump-dts

# Boot with the fault stub active and capture REG_DIAG records
./target/release/machina -M riscv64-ref -nographic -bios none \
    -kernel firmware.elf \
    --overlay watchdog-fault.overlay \
    --trace-log fault-stub.log
```

To replace an existing board peripheral node in place, target that node in the overlay and override its `compatible` property to `"machina,fault-stub"` while keeping its original `reg` window.
