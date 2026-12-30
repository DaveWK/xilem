// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

use std::fmt::Debug;
use std::hash::Hash;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;

use accesskit_winit::Adapter;
use masonry_core::app::{RenderRoot, RenderRootOptions, RenderRootSignal, WindowSizePolicy};
use masonry_core::core::{DefaultProperties, NewWidget, Widget};
use masonry_core::peniko::Color;
use tracing::field::DisplayValue;
use ui_events_winit::WindowEventReducer;
use winit::dpi::{LogicalPosition, PhysicalSize};
use winit::window::{
    Fullscreen, ResizeDirection, UserAttentionType, Window as WindowHandle, WindowAttributes,
};

use crate::native_input::ImeState;

/// A one-shot request to the native window manager.
///
/// Use [`Window::command`] on the target window. Support varies by platform,
/// and the window manager can defer or ignore requests. In particular, a
/// toggle uses the current native state, which may still reflect an earlier
/// request. Prefer explicit setters when the desired state is known.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum WindowCommand {
    /// Enter borderless fullscreen on the current monitor, or exit fullscreen.
    SetFullscreen(bool),
    /// Leave fullscreen if active, otherwise enter borderless fullscreen.
    ToggleFullscreen,
    /// Request keyboard focus for a visible, unminimized window.
    Focus,
    /// Request attention, or pass `None` to cancel a previous request.
    RequestUserAttention(Option<UserAttentionType>),
    /// Show or hide the window.
    SetVisible(bool),
    /// Minimize or restore the window.
    SetMinimized(bool),
    /// Maximize or restore the window.
    SetMaximized(bool),
    /// Toggle the native maximized state.
    ToggleMaximized,
    /// Begin a native move during a pointer press.
    DragWindow,
    /// Begin a native resize during a pointer press on the given edge or corner.
    DragResizeWindow(ResizeDirection),
    /// Show the system menu at a window-relative position in logical pixels.
    ShowWindowMenu(LogicalPosition<f64>),
    /// Request background blur. This does not enable transparency.
    SetBlur(bool),
}

impl WindowCommand {
    fn apply(self, handle: &WindowHandle) {
        match self {
            Self::SetFullscreen(enabled) => {
                handle.set_fullscreen(enabled.then_some(Fullscreen::Borderless(None)));
            }
            Self::ToggleFullscreen => {
                Self::SetFullscreen(handle.fullscreen().is_none()).apply(handle);
            }
            Self::Focus => handle.focus_window(),
            Self::RequestUserAttention(kind) => handle.request_user_attention(kind),
            Self::SetVisible(visible) => handle.set_visible(visible),
            Self::SetMinimized(minimized) => handle.set_minimized(minimized),
            Self::SetMaximized(maximized) => handle.set_maximized(maximized),
            Self::ToggleMaximized => Self::SetMaximized(!handle.is_maximized()).apply(handle),
            Self::DragWindow => {
                if let Err(error) = handle.drag_window() {
                    tracing::debug!(%error, "Window drag request failed");
                }
            }
            Self::DragResizeWindow(direction) => {
                if let Err(error) = handle.drag_resize_window(direction) {
                    tracing::debug!(%error, "Window resize drag request failed");
                }
            }
            Self::ShowWindowMenu(position) => handle.show_window_menu(position),
            Self::SetBlur(blur) => handle.set_blur(blur),
        }
    }
}

// A window scheduled for its first frame starts hidden. Show it before
// requests like focus unless the app explicitly controls visibility.
fn first_frame_commands(commands: Vec<WindowCommand>) -> impl Iterator<Item = WindowCommand> {
    let explicit = commands
        .iter()
        .any(|cmd| matches!(cmd, WindowCommand::SetVisible(_)));
    (!explicit)
        .then_some(WindowCommand::SetVisible(true))
        .into_iter()
        .chain(commands)
}

/// Per-Window state
pub struct Window {
    pub(crate) id: WindowId,
    pub(crate) handle: Arc<WindowHandle>,
    pub(crate) accesskit_adapter: Adapter,
    pub(crate) event_reducer: WindowEventReducer,
    pub(crate) ime: ImeState,
    pub(crate) render_root: RenderRoot,
    pub(crate) base_color: Color,
    // Winit consumes this attribute and has no corresponding getter. Keep
    // the request across resizes, suspend/resume and surface recreation.
    pub(crate) transparent: bool,
    /// Drawing this window into two surfaces has failed, so don't try again.
    #[cfg(target_os = "linux")]
    pub(crate) split_failed: std::cell::Cell<bool>,
    first_frame: Option<Vec<WindowCommand>>,
}

/// A container for a window yet to be created.
///
/// This is stored inside [`MasonryApp`] and will be created during the `resumed` event.
///
/// [`MasonryApp`]: crate::MasonryApp
#[derive(Debug)]
pub struct NewWindow {
    /// The id is set by the App, and can be created using the [`WindowId::next()`] method.
    ///
    /// Once the window is created, it can be accessed using this `id` through the
    /// [`DriverCtx::window()`] method.
    ///
    /// [`DriverCtx::window()`]: crate::app_driver::DriverCtx::window
    pub id: WindowId,
    /// Window attributes for the winit's [`Window`].
    ///
    /// A default attribute can be created using [`Window::default_attributes()`].
    ///
    /// [`Window`]: crate::winit::window::Window
    /// [`Window::default_attributes()`]: crate::winit::window::Window::default_attributes()
    pub attributes: WindowAttributes,
    /// The widget which will take up the entire contents of the new window.
    pub root_widget: NewWidget<dyn Widget>,
    /// The base color of the window.
    pub base_color: Color,
}

// TODO - Move to masonry_core?
/// A unique and persistent identifier for a window.
///
/// [`MasonryApp`] internally maps these to winit window ids ([`winit::window::WindowId`]).
/// Applications should only use this struct and not be concerned with the winit window ids.
/// When the application is suspended and resumed this id will stay the same, while the
/// winit window id will change.
///
/// [`MasonryApp`]: crate::MasonryApp
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct WindowId(pub(crate) NonZeroU64);

// ---

impl Window {
    pub(crate) fn new(
        window_id: WindowId,
        handle: Arc<WindowHandle>,
        accesskit_adapter: Adapter,
        root_widget: NewWidget<dyn Widget>,
        signal_sender: Sender<(WindowId, RenderRootSignal)>,
        default_properties: Arc<DefaultProperties>,
        base_color: Color,
        transparent: bool,
        visible: bool,
        size: PhysicalSize<u32>,
        scale_factor: f64,
    ) -> Self {
        Self {
            id: window_id,
            ime: ImeState::new(handle.has_focus()),
            handle,
            accesskit_adapter,
            event_reducer: WindowEventReducer::default(),
            render_root: RenderRoot::new(
                root_widget,
                move |signal| {
                    signal_sender.clone().send((window_id, signal)).unwrap();
                },
                RenderRootOptions {
                    default_properties,
                    use_system_fonts: true,
                    size_policy: WindowSizePolicy::User,
                    size,
                    scale_factor,
                    test_font: None,
                },
            ),
            base_color,
            transparent,
            #[cfg(target_os = "linux")]
            split_failed: std::cell::Cell::new(false),
            first_frame: visible.then(Vec::new),
        }
    }

    /// Send a [`WindowCommand`] to this window.
    ///
    /// For initially visible windows, requests before the first frame are
    /// applied in order after drawing it, to avoid showing an unpainted window.
    pub fn command(&mut self, command: WindowCommand) {
        if let Some(pending) = &mut self.first_frame {
            pending.push(command);
        } else {
            command.apply(&self.handle);
        }
    }

    pub(crate) fn show_after_first_frame(&mut self) {
        if let Some(pending) = self.first_frame.take() {
            for command in first_frame_commands(pending) {
                command.apply(&self.handle);
            }
        }
    }

    /// Sets the title of this window, also for assistive technologies.
    ///
    /// They keep the old title if it is only set on the [handle](Self::handle).
    pub fn set_title(&mut self, title: &str) {
        self.handle.set_title(title);
        self.render_root.set_title(title);
    }

    /// Access the underlying [Winit window](WindowHandle) of this window.
    pub fn handle(&self) -> &winit::window::Window {
        &self.handle
    }

    /// Access the [`RenderRoot`] of this window.
    pub fn render_root(&mut self) -> &mut RenderRoot {
        &mut self.render_root
    }

    /// Access base color of this window.
    pub fn base_color(&mut self) -> &mut Color {
        &mut self.base_color
    }
}

impl Debug for Window {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Window")
            .field("id", &self.id)
            .field("handle", &self.handle)
            .field("event_reducer", &self.event_reducer)
            .field("render_root", &self.render_root)
            .field("base_color", &self.base_color)
            .field("transparent", &self.transparent)
            .finish_non_exhaustive()
    }
}

impl NewWindow {
    /// Creates a new window with an automatically assigned [`WindowId`].
    ///
    /// See the documentation on the fields of this type for details of the parameters.
    pub fn new(attributes: WindowAttributes, root_widget: NewWidget<dyn Widget + 'static>) -> Self {
        Self::new_with_id(WindowId::next(), attributes, root_widget)
    }

    /// Creates a new window with a custom assigned [`WindowId`].
    ///
    /// Use this when you need to specify a unique ID for the window, for example,
    /// for external tracking or state management.
    ///
    /// Every window you create should have a unique id.
    /// You should never recycle ids from previous windows, even after deleting them.
    pub fn new_with_id(
        id: WindowId,
        attributes: WindowAttributes,
        root_widget: NewWidget<dyn Widget + 'static>,
    ) -> Self {
        Self {
            id,
            attributes,
            root_widget,
            base_color: Color::BLACK,
        }
    }

    /// Sets the base color of the new window.
    ///
    /// The base color is the color of the background which all widgets in the window draw on top of.
    /// Masonry's current default theme assumes that this will be a very dark color for sufficient contrast.
    /// This is most useful for apps which want to for example support light mode.
    ///
    /// For translucency, also request [`WindowAttributes::with_transparent`]
    /// at creation. A GPU surface can expose straight or premultiplied alpha,
    /// or inherit native compositing. Support depends on the platform.
    /// Software presentation always composites over opaque black.
    pub fn with_base_color(mut self, base_color: Color) -> Self {
        self.base_color = base_color;
        self
    }
}

impl WindowId {
    /// Allocate a new, unique `WindowId`.
    pub fn next() -> Self {
        static WINDOW_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = WINDOW_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        Self(id.try_into().unwrap())
    }

    /// A serialized representation of the `WindowId` for debugging purposes.
    pub fn trace(self) -> DisplayValue<NonZeroU64> {
        tracing::field::display(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use WindowCommand::*;

    #[test]
    fn first_frame_respects_explicit_visibility_and_preserves_order() {
        let startup = |commands| first_frame_commands(commands).collect::<Vec<_>>();
        assert_eq!(startup(vec![]), [SetVisible(true)]);
        assert_eq!(startup(vec![Focus]), [SetVisible(true), Focus]);
        assert_eq!(
            startup(vec![SetFullscreen(true), SetVisible(false)]),
            [SetFullscreen(true), SetVisible(false)]
        );
        assert_eq!(
            startup(vec![SetVisible(true), SetMaximized(true), Focus]),
            [SetVisible(true), SetMaximized(true), Focus]
        );
    }
}
