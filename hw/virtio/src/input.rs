//! VirtIO Input device (`VIRTIO_ID_INPUT = 18`) for keyboard and tablet/mouse
//! event delivery over VirtIO 1.0 PCI or MMIO.
//!
//! Backed by `machina_hw_core::input::InputDeviceBase` so host window backends
//! (`machina-ui`) push canonical [`InputEvent`] values without depending on
//! VirtIO wire details.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use machina_core::address::GPA;
use machina_hw_core::input::{InputDeviceBase, InputEvent, MouseButton};
use machina_memory::address_space::AddressSpace;

use crate::mmio::VirtioMmioState;
use crate::queue::{VirtQueue, VRING_DESC_F_WRITE};
use crate::VirtioDevice;

/// VirtIO Input device ID (VirtIO 1.2 spec section 5.8).
pub const VIRTIO_ID_INPUT: u32 = 18;

// VirtIO Input config selectors.
pub const VIRTIO_INPUT_CFG_UNSET: u8 = 0x00;
pub const VIRTIO_INPUT_CFG_ID_NAME: u8 = 0x01;
pub const VIRTIO_INPUT_CFG_ID_SERIAL: u8 = 0x02;
pub const VIRTIO_INPUT_CFG_ID_DEVIDS: u8 = 0x03;
pub const VIRTIO_INPUT_CFG_PROP_BITS: u8 = 0x10;
pub const VIRTIO_INPUT_CFG_EV_BITS: u8 = 0x11;
pub const VIRTIO_INPUT_CFG_ABS_INFO: u8 = 0x12;

// Linux evdev event types and codes.
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0x00;
pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_WHEEL: u16 = 0x08;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

/// Wire-format 8-byte `virtio_input_event` packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioInputEvent {
    pub ev_type: u16,
    pub code: u16,
    pub value: u32,
}

impl VirtioInputEvent {
    #[must_use]
    pub const fn new(ev_type: u16, code: u16, value: u32) -> Self {
        Self {
            ev_type,
            code,
            value,
        }
    }

    #[must_use]
    pub fn to_bytes(self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[0..2].copy_from_slice(&self.ev_type.to_le_bytes());
        out[2..4].copy_from_slice(&self.code.to_le_bytes());
        out[4..8].copy_from_slice(&self.value.to_le_bytes());
        out
    }
}

/// VirtIO Input controller supporting keyboard, scroll wheel, and absolute
/// tablet coordinates in a unified composite HID profile.
pub struct VirtioInput {
    name: String,
    serial: String,
    base: Arc<InputDeviceBase>,
    select: u8,
    subsel: u8,
    acked_features: u64,
    pending_wire: Arc<Mutex<VecDeque<VirtioInputEvent>>>,
}

impl VirtioInput {
    /// Construct a VirtIO Input device backed by a shared [`InputDeviceBase`].
    #[must_use]
    pub fn new(name: impl Into<String>, base: Arc<InputDeviceBase>) -> Self {
        Self {
            name: name.into(),
            serial: String::from("machina-hid-0"),
            base,
            select: 0,
            subsel: 0,
            acked_features: 0,
            pending_wire: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    /// Return the shared [`InputDeviceBase`] handle for host UI event pushing.
    #[must_use]
    pub fn input_base(&self) -> Arc<InputDeviceBase> {
        Arc::clone(&self.base)
    }

    /// Return whether any host input events await guest delivery on `eventq`.
    #[must_use]
    pub fn has_pending_events(&self) -> bool {
        self.base.pending_count() > 0
            || !self.pending_wire.lock().unwrap().is_empty()
    }

    fn build_config_payload(&self) -> Vec<u8> {
        match self.select {
            VIRTIO_INPUT_CFG_ID_NAME => self.name.as_bytes().to_vec(),
            VIRTIO_INPUT_CFG_ID_SERIAL => self.serial.as_bytes().to_vec(),
            VIRTIO_INPUT_CFG_ID_DEVIDS => {
                // bustype=0x06 (BUS_VIRTUAL), vendor=0x0627, product=0x0001,
                // version=1.
                let mut out = [0u8; 8];
                out[0..2].copy_from_slice(&0x0006u16.to_le_bytes());
                out[2..4].copy_from_slice(&0x0627u16.to_le_bytes());
                out[4..6].copy_from_slice(&0x0001u16.to_le_bytes());
                out[6..8].copy_from_slice(&0x0001u16.to_le_bytes());
                out.to_vec()
            }
            VIRTIO_INPUT_CFG_EV_BITS => match self.subsel {
                x if x == EV_KEY as u8 => {
                    // Advertise keyboard keys 1..=127 plus mouse buttons
                    // BTN_LEFT (272), BTN_RIGHT (273), BTN_MIDDLE (274).
                    let mut bits = vec![0u8; 35];
                    for k in 1..=127usize {
                        bits[k / 8] |= 1u8 << (k % 8);
                    }
                    for b in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                        let idx = b as usize;
                        bits[idx / 8] |= 1u8 << (idx % 8);
                    }
                    bits
                }
                x if x == EV_REL as u8 => {
                    // Advertise vertical scroll wheel (REL_WHEEL = 8).
                    vec![0u8, 1u8 << (REL_WHEEL - 8)]
                }
                x if x == EV_ABS as u8 => {
                    vec![(1u8 << ABS_X) | (1u8 << ABS_Y)]
                }
                _ => Vec::new(),
            },
            VIRTIO_INPUT_CFG_ABS_INFO
                if self.subsel == ABS_X as u8 || self.subsel == ABS_Y as u8 =>
            {
                // struct virtio_input_absinfo { min, max, fuzz, flat, res }
                let mut out = [0u8; 20];
                out[0..4].copy_from_slice(&0u32.to_le_bytes());
                out[4..8].copy_from_slice(&32767u32.to_le_bytes());
                out.to_vec()
            }
            _ => Vec::new(),
        }
    }
}

fn drain_base_events(
    base: &InputDeviceBase,
    pending_wire: &mut VecDeque<VirtioInputEvent>,
) {
    while let Some(ev) = base.pop_event() {
        match ev {
            InputEvent::Key { code, pressed } => {
                pending_wire.push_back(VirtioInputEvent::new(
                    EV_KEY,
                    code,
                    u32::from(pressed),
                ));
                pending_wire
                    .push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
            }
            InputEvent::MouseRel { dx, dy } => {
                if dx == 0 && dy == 0 {
                    continue;
                }
                if dx != 0 {
                    pending_wire.push_back(VirtioInputEvent::new(
                        EV_REL, REL_X, dx as u32,
                    ));
                }
                if dy != 0 {
                    pending_wire.push_back(VirtioInputEvent::new(
                        EV_REL, REL_Y, dy as u32,
                    ));
                }
                pending_wire
                    .push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
            }
            InputEvent::MouseAbs { x, y } => {
                pending_wire.push_back(VirtioInputEvent::new(
                    EV_ABS,
                    ABS_X,
                    x.min(32767),
                ));
                pending_wire.push_back(VirtioInputEvent::new(
                    EV_ABS,
                    ABS_Y,
                    y.min(32767),
                ));
                pending_wire
                    .push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
            }
            InputEvent::Button { button, pressed } => {
                let code = match button {
                    MouseButton::Left => BTN_LEFT,
                    MouseButton::Right => BTN_RIGHT,
                    MouseButton::Middle => BTN_MIDDLE,
                };
                pending_wire.push_back(VirtioInputEvent::new(
                    EV_KEY,
                    code,
                    u32::from(pressed),
                ));
                pending_wire
                    .push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
            }
            InputEvent::Wheel { delta_y } => {
                if delta_y == 0 {
                    continue;
                }
                pending_wire.push_back(VirtioInputEvent::new(
                    EV_REL,
                    REL_WHEEL,
                    delta_y as u32,
                ));
                pending_wire
                    .push_back(VirtioInputEvent::new(EV_SYN, SYN_REPORT, 0));
            }
        }
    }
}

fn deliver_eventq(
    base: &InputDeviceBase,
    pending_wire: &mut VecDeque<VirtioInputEvent>,
    queue: &mut VirtQueue,
    space: &AddressSpace,
) -> u32 {
    let Some(avail_idx) = queue.read_avail_idx_space(space) else {
        return 0;
    };
    let Some(mut used_idx) = queue.read_used_idx_space(space) else {
        return 0;
    };
    drain_base_events(base, pending_wire);
    let mut processed = 0u32;
    while !pending_wire.is_empty() && queue.last_avail_idx != avail_idx {
        let Some(head) =
            queue.read_avail_ring_space(queue.last_avail_idx, space)
        else {
            break;
        };
        let Some(chain) = queue.walk_chain_space(head, space) else {
            break;
        };
        let Some(ev) = pending_wire.pop_front() else {
            break;
        };
        let bytes = ev.to_bytes();
        let mut written = 0usize;
        for desc in chain {
            if (desc.flags & VRING_DESC_F_WRITE) != 0 && written < bytes.len() {
                let n = (desc.len as usize).min(bytes.len() - written);
                if space.write_bytes(
                    GPA::new(desc.addr),
                    &bytes[written..written + n],
                ) {
                    written += n;
                }
            }
        }
        let _ = queue.write_used_space(
            used_idx,
            u32::from(head),
            written as u32,
            space,
        );
        used_idx = used_idx.wrapping_add(1);
        queue.last_avail_idx = queue.last_avail_idx.wrapping_add(1);
        processed += 1;
    }
    if processed > 0 {
        let _ = queue.write_used_idx_space(used_idx, space);
    }
    processed
}

impl VirtioDevice for VirtioInput {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_INPUT
    }

    fn features(&self) -> u64 {
        1u64 << 32 // VIRTIO_F_VERSION_1
    }

    fn ack_features(&mut self, features: u64) {
        self.acked_features = features & self.features();
    }

    fn num_queues(&self) -> usize {
        2 // 0 = eventq, 1 = statusq
    }

    fn config_read(&self, offset: u64, size: u32) -> u64 {
        let payload = self.build_config_payload();
        let read_byte = |off: u64| -> u8 {
            match off {
                0 => self.select,
                1 => self.subsel,
                2 => payload.len().min(128) as u8,
                8..=135 => {
                    payload.get((off - 8) as usize).copied().unwrap_or(0)
                }
                _ => 0,
            }
        };
        let mut val = 0u64;
        for i in 0..u64::from(size.min(8)) {
            val |= u64::from(read_byte(offset + i)) << (i * 8);
        }
        val
    }

    fn config_write(&mut self, offset: u64, size: u32, val: u64) {
        for i in 0..u64::from(size.min(8)) {
            let b = ((val >> (i * 8)) & 0xFF) as u8;
            match offset + i {
                0 => self.select = b,
                1 => self.subsel = b,
                _ => {}
            }
        }
    }

    fn reset(&mut self) {
        self.select = 0;
        self.subsel = 0;
        self.acked_features = 0;
        self.pending_wire.lock().unwrap().clear();
        self.base.reset();
    }

    fn start_io(&mut self, mmio: Arc<Mutex<VirtioMmioState>>) {
        let weak_mmio = Arc::downgrade(&mmio);
        let base = Arc::clone(&self.base);
        let pending_wire = Arc::clone(&self.pending_wire);
        self.base.set_notify_callback(move || {
            let Some(mmio) = weak_mmio.upgrade() else {
                return;
            };
            let mut st = mmio.lock().unwrap();
            if !st.is_driver_ok() {
                return;
            }
            let Some(space) = st.dma_space() else {
                return;
            };
            let delivered = {
                let Some(q) = st.queue_mut(0) else {
                    return;
                };
                if !q.ready {
                    return;
                }
                let mut wire = pending_wire.lock().unwrap();
                deliver_eventq(&base, &mut wire, q, &space)
            };
            if delivered > 0 {
                st.inject_rx(0, delivered);
            }
        });
    }

    fn handle_queue_space(
        &mut self,
        idx: u32,
        queue: &mut VirtQueue,
        space: &AddressSpace,
    ) -> u32 {
        if idx == 1 {
            // statusq (keyboard LEDs from guest): consume and ack cleanly.
            let Some(avail_idx) = queue.read_avail_idx_space(space) else {
                return 0;
            };
            let Some(mut used_idx) = queue.read_used_idx_space(space) else {
                return 0;
            };
            let mut processed = 0u32;
            while queue.last_avail_idx != avail_idx {
                let Some(head) =
                    queue.read_avail_ring_space(queue.last_avail_idx, space)
                else {
                    break;
                };
                let _ =
                    queue.write_used_space(used_idx, u32::from(head), 0, space);
                used_idx = used_idx.wrapping_add(1);
                queue.last_avail_idx = queue.last_avail_idx.wrapping_add(1);
                processed += 1;
            }
            if processed > 0 {
                let _ = queue.write_used_idx_space(used_idx, space);
            }
            return processed;
        }
        if idx != 0 {
            return 0;
        }
        let mut wire = self.pending_wire.lock().unwrap();
        deliver_eventq(&self.base, &mut wire, queue, space)
    }
}
