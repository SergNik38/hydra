//! macOS web-profile backend.
//!
//! The web-profile layout is unsupported on macOS for now: there is no
//! WKWebView/Wry backend, so every operation here is a no-op. `web_profile`
//! is disabled on macOS (`configured()`/`enabled()` return false), which
//! routes the Profile page to the standard native GPUI layout instead of the
//! embedded webview used on Windows and Linux. These stubs exist only so the
//! platform-independent `web_profile` module still compiles on macOS.

use gpui::{App, Bounds, CursorStyle, Keystroke, Modifiers, MouseButton, Pixels, ScrollDelta, Window};

pub fn prepare() {}

pub fn open(_url: &str, _script: &str, _cx: &mut App) {}

pub fn evaluate(_script: &str) {}

pub fn show(_cx: &mut App) {}

pub fn hide(_cx: &mut App) {}

pub fn set_frame(_frame: Bounds<Pixels>, _window: &mut Window) {}

pub fn paint(_bounds: Bounds<Pixels>, _window: &mut Window) {}

pub fn cursor() -> CursorStyle {
    CursorStyle::Arrow
}

pub fn mouse_move(_position: (f32, f32), _modifiers: &Modifiers) {}

pub fn leave() {}

pub fn mouse_button(
    _position: (f32, f32),
    _button: MouseButton,
    _down: bool,
    _modifiers: &Modifiers,
) {
}
pub fn scroll(_position: (f32, f32), _delta: ScrollDelta, _modifiers: &Modifiers) {}

pub fn focus(_focused: bool) {}

pub fn key(_keystroke: &Keystroke, _down: bool) {}
