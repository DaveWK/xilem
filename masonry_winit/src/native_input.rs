// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

use masonry_core::core::keyboard::{Key, KeyState};
use masonry_core::core::{Handled, KeyboardEvent, TextEvent};
use masonry_core::kurbo::Rect;
use ui_events_winit::WindowEventTranslation;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{Ime, WindowEvent};
use winit::window::Window as WindowHandle;

use crate::{
    AppDriver, Clipboard, ClipboardError, ClipboardKind, Window, WindowId, winit_ime_to_masonry,
};

pub(crate) fn is_input(event: &WindowEvent) -> bool {
    matches!(
        event,
        WindowEvent::KeyboardInput { .. }
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::Ime(_)
            | WindowEvent::Focused(_)
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::CursorEntered { .. }
            | WindowEvent::CursorLeft { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::Touch(_)
            | WindowEvent::PinchGesture { .. }
            | WindowEvent::PanGesture { .. }
            | WindowEvent::DoubleTapGesture { .. }
            | WindowEvent::RotationGesture { .. }
            | WindowEvent::TouchpadPressure { .. }
            | WindowEvent::AxisMotion { .. }
    )
}

impl Window {
    pub(crate) fn dispatch_input(
        &mut self,
        event: WindowEvent,
        scale: f64,
        handled: Handled,
        clipboard: &Clipboard,
    ) {
        self.ime.observe(&event);
        // The driver sees synthetic keys, but widgets never have.
        if let WindowEvent::KeyboardInput { is_synthetic, .. } = &event
            && (*is_synthetic || handled.is_handled())
        {
            return;
        }

        // Track modifiers, pointer positions and button releases even on
        // consumed input. A later widget event may depend on them.
        let translated = self.event_reducer.reduce(scale, &event);
        if handled.is_handled() {
            return;
        }

        match translated {
            Some(WindowEventTranslation::Keyboard(key)) => match widget_key(key, clipboard) {
                Ok(event) => {
                    self.render_root.handle_text_event(event);
                }
                Err(error) => tracing::warn!(?error, "Unable to read clipboard contents"),
            },
            Some(WindowEventTranslation::Pointer(pointer)) => {
                self.render_root.handle_pointer_event(pointer);
            }
            None => match event {
                WindowEvent::Ime(ime) => {
                    self.render_root
                        .handle_text_event(TextEvent::Ime(winit_ime_to_masonry(ime)));
                }
                WindowEvent::Focused(active) => {
                    self.render_root
                        .handle_text_event(TextEvent::WindowFocusChange(active));
                }
                _ => {}
            },
        }
    }
}

// TODO - Detect paste in Masonry code instead.
fn widget_key(key: KeyboardEvent, clipboard: &Clipboard) -> Result<TextEvent, ClipboardError> {
    let action_mod = if cfg!(target_os = "macos") {
        key.modifiers.meta()
    } else {
        key.modifiers.ctrl()
    };
    if let Key::Character(c) = &key.key
        && c.as_str().eq_ignore_ascii_case("v")
        && action_mod
        && key.state == KeyState::Down
    {
        clipboard
            .read(ClipboardKind::Regular)
            .map(TextEvent::ClipboardPaste)
    } else {
        Ok(TextEvent::Keyboard(key))
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ImeRequest {
    pub(crate) enabled: bool,
    pub(crate) area: Option<Rect>,
}

// Preserve the widget's IME request while an app manages the native caret.
#[derive(Default)]
pub(crate) struct ImeState {
    focused: bool,
    pub(crate) widget: ImeRequest,
    applied: ImeRequest,
}

impl ImeState {
    pub(crate) fn new(focused: bool) -> Self {
        Self {
            focused,
            ..Self::default()
        }
    }

    fn observe(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::Focused(active) => self.focused = *active,
            // A new IME session can reset cursor geometry even when the
            // app consumes the activation and the caret has not moved.
            WindowEvent::Ime(Ime::Enabled) => self.applied.area = None,
            _ => {}
        }
    }

    pub(crate) fn rescale(&mut self) {
        // Winit converts logical IME coordinates to physical on some platforms.
        self.applied.area = None;
    }

    fn request(&self, native: impl FnOnce() -> Option<Rect>) -> ImeRequest {
        if self.focused
            && let Some(rect) = native()
        {
            ImeRequest {
                enabled: true,
                area: Some(rect),
            }
        } else {
            self.widget
        }
    }

    pub(crate) fn sync(&mut self, driver: &dyn AppDriver, id: WindowId, window: &WindowHandle) {
        let request = self.request(|| driver.ime_cursor_area(id));
        if request.enabled != self.applied.enabled {
            window.set_ime_allowed(request.enabled);
        }
        if request.enabled
            && (!self.applied.enabled || self.applied.area != request.area)
            && let Some(rect) = request.area
        {
            window.set_ime_cursor_area(
                LogicalPosition::new(rect.x0, rect.y0),
                LogicalSize::new(rect.width(), rect.height()),
            );
        }
        self.applied = request;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use masonry_core::core::Modifiers;

    #[test]
    fn lifecycle_bypasses_input() {
        assert!(
            is_input(&WindowEvent::Ime(Ime::Disabled)),
            "missing IME event"
        );
        assert!(
            is_input(&WindowEvent::Focused(false)),
            "missing focus event"
        );
        for event in [
            WindowEvent::CloseRequested,
            WindowEvent::RedrawRequested,
            WindowEvent::Destroyed,
        ] {
            assert!(
                !is_input(&event),
                "lifecycle event reached the interceptor: {event:?}"
            );
        }
    }

    #[test]
    fn reactivating_ime_resends_a_stationary_caret() {
        let mut ime = ImeState::new(true);
        let caret = Rect::new(1., 2., 3., 4.);
        ime.applied = ime.request(|| Some(caret));
        ime.observe(&WindowEvent::Ime(Ime::Preedit(String::new(), None)));
        assert_eq!(ime.applied.area, Some(caret));
        ime.observe(&WindowEvent::Ime(Ime::Enabled));
        assert!(ime.applied.enabled, "activation toggled IME");
        assert_ne!(ime.applied.area, ime.request(|| Some(caret)).area);
    }

    #[test]
    fn app_caret_tracks_focus_and_restores_the_widget_request() {
        let mut ime = ImeState::new(false);
        let app = Rect::new(1., 2., 3., 4.);
        assert!(
            !ime.request(|| Some(app)).enabled,
            "unfocused app enabled IME"
        );
        ime.focused = true;
        assert_eq!(
            ime.request(|| Some(app)).area,
            Some(app),
            "missing app caret"
        );
        ime.widget = ImeRequest {
            enabled: true,
            area: Some(Rect::ZERO),
        };
        assert_eq!(
            ime.request(|| Some(app)).area,
            Some(app),
            "widget overrode app caret"
        );
        assert_eq!(
            ime.request(|| None).area,
            Some(Rect::ZERO),
            "lost widget caret"
        );
        ime.widget = ImeRequest::default();
        ime.focused = false;
        assert!(
            !ime.request(|| Some(app)).enabled,
            "app kept IME after focus loss"
        );
    }

    #[test]
    fn ordinary_widget_paste_uses_regular_selection_only_on_key_down() {
        let clipboard = Clipboard::in_memory();
        clipboard
            .write(ClipboardKind::Primary, "primary".into())
            .unwrap();
        let mut key = KeyboardEvent {
            state: KeyState::Down,
            key: Key::Character("V".into()),
            modifiers: if cfg!(target_os = "macos") {
                Modifiers::META
            } else {
                Modifiers::CONTROL
            },
            ..Default::default()
        };
        assert!(
            matches!(
                widget_key(key.clone(), &clipboard),
                Err(ClipboardError::Empty)
            ),
            "read primary as regular"
        );
        clipboard
            .write(ClipboardKind::Regular, "regular".into())
            .unwrap();
        assert!(
            matches!(widget_key(key.clone(), &clipboard), Ok(TextEvent::ClipboardPaste(text)) if text == "regular"),
            "missing paste"
        );
        key.state = KeyState::Up;
        assert!(
            matches!(widget_key(key, &clipboard), Ok(TextEvent::Keyboard(_))),
            "pasted on key release"
        );
    }
}
