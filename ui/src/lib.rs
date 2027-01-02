//! Machina host display frontend: native OS window rendering (macOS Cocoa,
//! Linux X11/Wayland, Windows Win32 via `winit` + `softbuffer` under feature
//! `native-window`) and headless framebuffer capture for automated MTest and
//! Functional tests.

#![forbid(unsafe_code)]

pub mod headless;
#[cfg(feature = "native-window")]
pub mod native;

pub use headless::HeadlessDisplaySink;
#[cfg(feature = "native-window")]
pub use native::{run_native_window, NativeWindowSink};
