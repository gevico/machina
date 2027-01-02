//! Headless [`DisplaySink`] capturing scanout snapshots, dirty rectangles,
//! frame counts, and PPM image exports for firmware-free testing and CI.

use std::sync::{Arc, Mutex};

use machina_hw_core::display::{DirtyRect, DisplaySink, DisplaySurface};

struct HeadlessState {
    latest: DisplaySurface,
    dirty_history: Vec<DirtyRect>,
    update_count: u64,
}

/// Thread safe headless display sink recording every flushed scanout update.
pub struct HeadlessDisplaySink {
    state: Mutex<HeadlessState>,
}

impl HeadlessDisplaySink {
    /// Create a fresh headless sink initialized with a 1x1 black surface.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HeadlessState {
                latest: DisplaySurface::new(1, 1),
                dirty_history: Vec::new(),
                update_count: 0,
            }),
        })
    }

    /// Return the most recently flushed [`DisplaySurface`].
    #[must_use]
    pub fn latest_surface(&self) -> DisplaySurface {
        self.state.lock().unwrap().latest.clone()
    }

    /// Return total number of scanout update notifications received.
    #[must_use]
    pub fn update_count(&self) -> u64 {
        self.state.lock().unwrap().update_count
    }

    /// Return all recorded dirty rectangles in arrival order.
    #[must_use]
    pub fn dirty_history(&self) -> Vec<DirtyRect> {
        self.state.lock().unwrap().dirty_history.clone()
    }

    /// Export the latest scanout surface as binary P6 PPM bytes.
    #[must_use]
    pub fn export_ppm(&self) -> Vec<u8> {
        self.state.lock().unwrap().latest.to_ppm_bytes()
    }
}

impl DisplaySink for HeadlessDisplaySink {
    fn on_surface_update(&self, surface: &DisplaySurface, dirty: DirtyRect) {
        let mut st = self.state.lock().unwrap();
        st.latest = surface.clone();
        st.dirty_history.push(dirty);
        st.update_count += 1;
    }
}
