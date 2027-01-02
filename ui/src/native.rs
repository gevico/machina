//! Native OS window display renderer using `winit` + `softbuffer` (no VNC).
//!
//! Blits canonical `0x00RRGGBB` [`DisplaySurface`] pixels straight into the
//! host window surface and forwards native keyboard and pointer events into
//! [`InputDeviceBase`].

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use machina_hw_core::display::{DirtyRect, DisplaySink, DisplaySurface};
use machina_hw_core::input::{InputDeviceBase, InputEvent, MouseButton};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{
    ElementState, MouseButton as WinitButton, MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

/// Idle frame polling interval (~60 FPS).
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Pixel scroll threshold corresponding to one discrete wheel detent.
const SCROLL_PIXELS_PER_STEP: f64 = 15.0;

/// Shared framebuffer sink bridging a display device thread and the native
/// OS window event loop.
pub struct NativeWindowSink {
    latest: Mutex<DisplaySurface>,
}

impl NativeWindowSink {
    /// Create a fresh native window sink.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Arc<Self> {
        Arc::new(Self {
            latest: Mutex::new(DisplaySurface::new(width, height)),
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> DisplaySurface {
        self.latest.lock().unwrap().clone()
    }

    /// Return the current surface generation counter without cloning pixels.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.latest.lock().unwrap().generation()
    }
}

impl DisplaySink for NativeWindowSink {
    fn on_surface_update(&self, surface: &DisplaySurface, _dirty: DirtyRect) {
        *self.latest.lock().unwrap() = surface.clone();
    }
}

struct MachinaWindowApp {
    title: String,
    sink: Arc<NativeWindowSink>,
    input: Option<Arc<InputDeviceBase>>,
    window: Option<Arc<Window>>,
    context: Option<softbuffer::Context<Arc<Window>>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    last_gen: u64,
    last_guest_size: (u32, u32),
    last_surface_size: (u32, u32),
    scroll_accum_y: f64,
}

impl MachinaWindowApp {
    fn present(&mut self) {
        let Some(surf) = self.surface.as_mut() else {
            return;
        };
        let snap = self.sink.snapshot();
        let sw = snap.width();
        let sh = snap.height();
        let (Some(w), Some(h)) = (NonZeroU32::new(sw), NonZeroU32::new(sh))
        else {
            return;
        };
        if (sw, sh) != self.last_guest_size {
            self.last_guest_size = (sw, sh);
            if let Some(win) = &self.window {
                let _ = win.request_inner_size(LogicalSize::new(
                    f64::from(sw.max(320)),
                    f64::from(sh.max(240)),
                ));
            }
        }
        if (sw, sh) != self.last_surface_size && surf.resize(w, h).is_ok() {
            self.last_surface_size = (sw, sh);
        }
        if let Ok(mut buf) = surf.buffer_mut() {
            let src = snap.pixels();
            let n = buf.len().min(src.len());
            buf[..n].copy_from_slice(&src[..n]);
            let _ = buf.present();
            self.last_gen = snap.generation();
        }
    }
}

impl ApplicationHandler for MachinaWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let snap = self.sink.snapshot();
        let sw = snap.width();
        let sh = snap.height();
        let attrs = Window::default_attributes()
            .with_title(self.title.clone())
            .with_inner_size(LogicalSize::new(
                f64::from(sw.max(320)),
                f64::from(sh.max(240)),
            ));
        if let Ok(win) = event_loop.create_window(attrs) {
            let win = Arc::new(win);
            if let Ok(ctx) = softbuffer::Context::new(Arc::clone(&win)) {
                if let Ok(surf) =
                    softbuffer::Surface::new(&ctx, Arc::clone(&win))
                {
                    self.context = Some(ctx);
                    self.surface = Some(surf);
                }
            }
            self.last_guest_size = (sw, sh);
            self.last_surface_size = (0, 0);
            self.window = Some(win);
            self.present();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.present(),
            WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. } => {
                self.last_surface_size = (0, 0);
                if let Some(win) = &self.window {
                    win.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let Some(input) = &self.input {
                    if let PhysicalKey::Code(code) = event.physical_key {
                        if let Some(linux_code) = map_keycode(code) {
                            input.push_event(InputEvent::Key {
                                code: linux_code,
                                pressed: event.state == ElementState::Pressed,
                            });
                        }
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let (Some(input), Some(win)) = (&self.input, &self.window) {
                    let sz = win.inner_size();
                    if sz.width > 0 && sz.height > 0 {
                        let nx = ((position.x / f64::from(sz.width))
                            .clamp(0.0, 1.0)
                            * 32767.0)
                            .round()
                            .clamp(0.0, 32767.0)
                            as u32;
                        let ny = ((position.y / f64::from(sz.height))
                            .clamp(0.0, 1.0)
                            * 32767.0)
                            .round()
                            .clamp(0.0, 32767.0)
                            as u32;
                        input.push_event(InputEvent::MouseAbs { x: nx, y: ny });
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(input) = &self.input {
                    let btn = match button {
                        WinitButton::Left => Some(MouseButton::Left),
                        WinitButton::Right => Some(MouseButton::Right),
                        WinitButton::Middle => Some(MouseButton::Middle),
                        _ => None,
                    };
                    if let Some(btn) = btn {
                        input.push_event(InputEvent::Button {
                            button: btn,
                            pressed: state == ElementState::Pressed,
                        });
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(input) = &self.input {
                    let steps = match delta {
                        MouseScrollDelta::LineDelta(_x, y) => {
                            let rounded = y.round() as i32;
                            if rounded == 0 && y != 0.0 {
                                if y > 0.0 {
                                    1
                                } else {
                                    -1
                                }
                            } else {
                                rounded
                            }
                        }
                        MouseScrollDelta::PixelDelta(pos) => {
                            self.scroll_accum_y += pos.y;
                            let s = (self.scroll_accum_y
                                / SCROLL_PIXELS_PER_STEP)
                                .trunc()
                                as i32;
                            self.scroll_accum_y -=
                                f64::from(s) * SCROLL_PIXELS_PER_STEP;
                            s
                        }
                    };
                    if steps != 0 {
                        input.push_event(InputEvent::Wheel { delta_y: steps });
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.sink.generation() != self.last_gen {
            if let Some(win) = &self.window {
                win.request_redraw();
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + FRAME_INTERVAL,
        ));
    }
}

/// Run the native host display window loop on the main thread, presenting
/// frames pushed into `sink` and routing input events into `input`.
///
/// # Errors
///
/// Returns an error string if the OS display event loop fails to initialize.
pub fn run_native_window(
    title: impl Into<String>,
    sink: Arc<NativeWindowSink>,
    input: Option<Arc<InputDeviceBase>>,
) -> Result<(), String> {
    let event_loop =
        EventLoop::new().map_err(|e| format!("event loop: {e}"))?;
    event_loop.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + FRAME_INTERVAL,
    ));
    let mut app = MachinaWindowApp {
        title: title.into(),
        sink,
        input,
        window: None,
        context: None,
        surface: None,
        last_gen: 0,
        last_guest_size: (0, 0),
        last_surface_size: (0, 0),
        scroll_accum_y: 0.0,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("window loop: {e}"))
}

/// Translate a physical `winit` [`KeyCode`] to its Linux
/// `input-event-codes.h` (`KEY_*`) scancode.
const fn map_keycode(code: KeyCode) -> Option<u16> {
    match code {
        KeyCode::Escape => Some(1),
        KeyCode::Digit1 => Some(2),
        KeyCode::Digit2 => Some(3),
        KeyCode::Digit3 => Some(4),
        KeyCode::Digit4 => Some(5),
        KeyCode::Digit5 => Some(6),
        KeyCode::Digit6 => Some(7),
        KeyCode::Digit7 => Some(8),
        KeyCode::Digit8 => Some(9),
        KeyCode::Digit9 => Some(10),
        KeyCode::Digit0 => Some(11),
        KeyCode::Minus => Some(12),
        KeyCode::Equal => Some(13),
        KeyCode::Backspace => Some(14),
        KeyCode::Tab => Some(15),
        KeyCode::KeyQ => Some(16),
        KeyCode::KeyW => Some(17),
        KeyCode::KeyE => Some(18),
        KeyCode::KeyR => Some(19),
        KeyCode::KeyT => Some(20),
        KeyCode::KeyY => Some(21),
        KeyCode::KeyU => Some(22),
        KeyCode::KeyI => Some(23),
        KeyCode::KeyO => Some(24),
        KeyCode::KeyP => Some(25),
        KeyCode::BracketLeft => Some(26),
        KeyCode::BracketRight => Some(27),
        KeyCode::Enter => Some(28),
        KeyCode::ControlLeft => Some(29),
        KeyCode::KeyA => Some(30),
        KeyCode::KeyS => Some(31),
        KeyCode::KeyD => Some(32),
        KeyCode::KeyF => Some(33),
        KeyCode::KeyG => Some(34),
        KeyCode::KeyH => Some(35),
        KeyCode::KeyJ => Some(36),
        KeyCode::KeyK => Some(37),
        KeyCode::KeyL => Some(38),
        KeyCode::Semicolon => Some(39),
        KeyCode::Quote => Some(40),
        KeyCode::Backquote => Some(41),
        KeyCode::ShiftLeft => Some(42),
        KeyCode::Backslash => Some(43),
        KeyCode::KeyZ => Some(44),
        KeyCode::KeyX => Some(45),
        KeyCode::KeyC => Some(46),
        KeyCode::KeyV => Some(47),
        KeyCode::KeyB => Some(48),
        KeyCode::KeyN => Some(49),
        KeyCode::KeyM => Some(50),
        KeyCode::Comma => Some(51),
        KeyCode::Period => Some(52),
        KeyCode::Slash => Some(53),
        KeyCode::ShiftRight => Some(54),
        KeyCode::NumpadMultiply => Some(55),
        KeyCode::AltLeft => Some(56),
        KeyCode::Space => Some(57),
        KeyCode::CapsLock => Some(58),
        KeyCode::F1 => Some(59),
        KeyCode::F2 => Some(60),
        KeyCode::F3 => Some(61),
        KeyCode::F4 => Some(62),
        KeyCode::F5 => Some(63),
        KeyCode::F6 => Some(64),
        KeyCode::F7 => Some(65),
        KeyCode::F8 => Some(66),
        KeyCode::F9 => Some(67),
        KeyCode::F10 => Some(68),
        KeyCode::NumLock => Some(69),
        KeyCode::ScrollLock => Some(70),
        KeyCode::Numpad7 => Some(71),
        KeyCode::Numpad8 => Some(72),
        KeyCode::Numpad9 => Some(73),
        KeyCode::NumpadSubtract => Some(74),
        KeyCode::Numpad4 => Some(75),
        KeyCode::Numpad5 => Some(76),
        KeyCode::Numpad6 => Some(77),
        KeyCode::NumpadAdd => Some(78),
        KeyCode::Numpad1 => Some(79),
        KeyCode::Numpad2 => Some(80),
        KeyCode::Numpad3 => Some(81),
        KeyCode::Numpad0 => Some(82),
        KeyCode::NumpadDecimal => Some(83),
        KeyCode::IntlBackslash => Some(86),
        KeyCode::F11 => Some(87),
        KeyCode::F12 => Some(88),
        KeyCode::NumpadEnter => Some(96),
        KeyCode::ControlRight => Some(97),
        KeyCode::NumpadDivide => Some(98),
        KeyCode::PrintScreen => Some(99),
        KeyCode::AltRight => Some(100),
        KeyCode::Home => Some(102),
        KeyCode::ArrowUp => Some(103),
        KeyCode::PageUp => Some(104),
        KeyCode::ArrowLeft => Some(105),
        KeyCode::ArrowRight => Some(106),
        KeyCode::End => Some(107),
        KeyCode::ArrowDown => Some(108),
        KeyCode::PageDown => Some(109),
        KeyCode::Insert => Some(110),
        KeyCode::Delete => Some(111),
        KeyCode::Pause => Some(119),
        KeyCode::SuperLeft => Some(125),
        KeyCode::SuperRight => Some(126),
        KeyCode::ContextMenu => Some(127),
        _ => None,
    }
}
