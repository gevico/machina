//! Canonical keyboard and pointer input events and [`InputDeviceBase`]
//! parent class (`TYPE_INPUT_DEVICE`) shared by native window frontends,
//! USB HID, PS/2, and VirtIO-Input devices.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Pointer button identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Host to guest HID input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Linux evdev key code (`KEY_*`) press or release.
    Key { code: u16, pressed: bool },
    /// Relative pointer delta.
    MouseRel { dx: i32, dy: i32 },
    /// Absolute pointer coordinates normalized to `0..=32767`.
    MouseAbs { x: u32, y: u32 },
    /// Pointer button press or release.
    Button { button: MouseButton, pressed: bool },
    /// Vertical scroll wheel delta.
    Wheel { delta_y: i32 },
}

type InputNotifyCb = Arc<dyn Fn() + Send + Sync>;

struct InputQueueState {
    queue: VecDeque<InputEvent>,
    max_len: usize,
    notify: Option<InputNotifyCb>,
}

/// Reusable parent base class (`TYPE_INPUT_DEVICE`) for keyboard/mouse/tablet
/// peripherals.
pub struct InputDeviceBase {
    name: String,
    state: Mutex<InputQueueState>,
}

impl InputDeviceBase {
    /// Construct an input base with bounded queue capacity `max_len`.
    #[must_use]
    pub fn new(name: impl Into<String>, max_len: usize) -> Self {
        Self {
            name: name.into(),
            state: Mutex::new(InputQueueState {
                queue: VecDeque::new(),
                max_len: max_len.max(1),
                notify: None,
            }),
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Install a callback invoked whenever a new input event is enqueued.
    pub fn set_notify_callback<F>(&self, cb: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.state.lock().unwrap().notify = Some(Arc::new(cb));
    }

    /// Push one [`InputEvent`] from the host window or test harness.
    pub fn push_event(&self, event: InputEvent) {
        let notify = {
            let mut st = self.state.lock().unwrap();
            if st.queue.len() >= st.max_len {
                st.queue.pop_front();
            }
            st.queue.push_back(event);
            st.notify.clone()
        };
        if let Some(cb) = notify {
            cb();
        }
    }

    /// Pop the oldest queued [`InputEvent`].
    #[must_use]
    pub fn pop_event(&self) -> Option<InputEvent> {
        self.state.lock().unwrap().queue.pop_front()
    }

    /// Number of pending events waiting for guest consumption.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.state.lock().unwrap().queue.len()
    }

    /// Clear all queued input events on hardware reset.
    pub fn reset(&self) {
        self.state.lock().unwrap().queue.clear();
    }
}
