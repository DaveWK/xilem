// Copyright 2025 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use masonry::app::RenderRoot;
use masonry::core::DefaultProperties;
use masonry::kurbo::Rect;
use masonry::peniko::Color;
use masonry::theme::BACKGROUND_COLOR;
use masonry::util::debug_panic;
use masonry_winit::{NewWindow, Window, WindowCommand, WindowId};
use winit::event::WindowEvent;

use crate::core::{MessageCtx, Mut, View, ViewElement, ViewMarker};
use crate::{AnyWidgetView, InitialRootWidget, MasonryRoot, ViewCtx, WidgetView, WindowOptions};

/// How a [`WindowView::on_native_input`] callback affects widget dispatch and app logic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputDisposition {
    /// Preserve ordinary widget input, including paste shortcuts.
    #[default]
    Pass,
    /// Skip widget input without rebuilding.
    Consume,
    /// Rerun app logic before ordinary widget input.
    Rebuild,
    /// Rerun app logic and suppress widget input.
    RebuildAndConsume,
}

type InputHandler<State> = dyn Fn(&mut State, WindowId, &WindowEvent, f64) -> InputDisposition;
type ImeCursorArea<State> = dyn Fn(&State) -> Option<Rect>;

/// A view representing a window.
pub struct WindowView<State: 'static> {
    pub(crate) id: WindowId,
    pub(crate) options: WindowOptions<State>,
    pub(crate) native_input: Option<Box<InputHandler<State>>>,
    pub(crate) ime_cursor_area: Option<Box<ImeCursorArea<State>>>,
    commands: Vec<WindowCommand>,
    pub(crate) masonry_root: MasonryRoot<State>,
    /// The base color of the window.
    pub(crate) base_color: Option<Color>,
    /// Tree-wide default properties, applied on `Arc` identity change.
    pub(crate) default_properties: Option<Arc<DefaultProperties>>,
    pub(crate) exit_on_close: bool,
}

pub(crate) type WindowViewState = <Box<AnyWidgetView<(), ()>> as View<(), (), ViewCtx>>::ViewState;

/// A view representing a window.
///
/// `id` can be created using the [`WindowId::next()`] method and _must_ be the
/// same each frame for the same window. Usually it should be stored in app
/// state somewhere.
///
/// `title` initializes [`WindowOptions`].
pub fn window<V: WidgetView<State>, State: 'static>(
    id: WindowId,
    title: impl Into<String>,
    root_view: V,
) -> WindowView<State> {
    WindowView {
        id,
        options: WindowOptions::new(title),
        native_input: None,
        ime_cursor_area: None,
        commands: Vec::new(),
        masonry_root: MasonryRoot::new(root_view),
        base_color: None,
        default_properties: None,
        exit_on_close: false,
    }
}

impl<State> WindowView<State> {
    /// Intercept this window's original Winit input before widget dispatch.
    ///
    /// The callback receives app state, the stable window id, a borrowed event
    /// and the window scale factor. It sees key releases, repeats, synthetic
    /// keys, modifiers, IME, focus and pointer events. Lifecycle events always
    /// go through Masonry. Request a rebuild when changing visible state or
    /// creating or closing windows. A closed window receives no further input.
    ///
    /// ```
    /// use xilem::{InputDisposition, WindowId, views::label, window, winit::event::WindowEvent};
    /// let view = window(WindowId::next(), "Example", label("Editor"))
    ///     .on_native_input(|focused: &mut bool, _id, event, _scale| match event {
    ///         WindowEvent::Focused(active) => {
    ///             *focused = *active;
    ///             InputDisposition::Rebuild
    ///         }
    ///         _ => InputDisposition::Pass,
    ///     });
    /// ```
    pub fn on_native_input(
        mut self,
        callback: impl Fn(&mut State, WindowId, &WindowEvent, f64) -> InputDisposition + 'static,
    ) -> Self {
        self.native_input = Some(Box::new(callback));
        self
    }

    /// Provide the caret rectangle for an application-managed input method.
    ///
    /// Return logical window coordinates. The callback can query the latest
    /// layout, including after async updates. A focused window with a caret
    /// enables IME, while `None` leaves IME management to the widgets.
    pub fn with_ime_cursor_area(
        mut self,
        callback: impl Fn(&State) -> Option<Rect> + 'static,
    ) -> Self {
        self.ime_cursor_area = Some(Box::new(callback));
        self
    }

    // TODO - Use normal builder functions instead of this builder-callback
    // weirdness
    /// Modify window options in-place.
    pub fn with_options(
        mut self,
        f: impl FnOnce(WindowOptions<State>) -> WindowOptions<State>,
    ) -> Self {
        self.options = f(self.options);
        self
    }

    /// Append one-shot requests for this window in the order provided.
    ///
    /// Each batch runs once when the app logic returns this view, including
    /// on creation. Drain pending commands from your state so an unrelated
    /// rebuild does not issue them again. Repeated requests are allowed.
    /// The platform may ignore requests, e.g. focus or a drag without a press.
    ///
    /// ```
    /// use xilem::{WindowCommand, WindowId, WindowView, views::label, window};
    ///
    /// struct State {
    ///     id: WindowId,
    ///     pending: Vec<WindowCommand>,
    /// }
    ///
    /// fn app_logic(state: &mut State) -> impl Iterator<Item = WindowView<State>> + use<> {
    ///     std::iter::once(
    ///         window(state.id, "Example", label("Hello"))
    ///             .with_options(|o| o.with_transparent(true).with_blur(true))
    ///             .with_base_color(xilem::peniko::Color::from_rgba8(22, 26, 30, 200))
    ///             .with_commands(state.pending.drain(..)),
    ///     )
    /// }
    /// ```
    pub fn with_commands(mut self, commands: impl IntoIterator<Item = WindowCommand>) -> Self {
        self.commands.extend(commands);
        self
    }

    pub(crate) fn take_commands(&mut self) -> Vec<WindowCommand> {
        std::mem::take(&mut self.commands)
    }

    /// Set base color of the window.
    ///
    /// This is [`masonry::theme::BACKGROUND_COLOR`] by default.
    pub fn with_base_color(mut self, color: Color) -> Self {
        self.base_color = Some(color);
        self
    }

    /// Set tree-wide default properties for runtime theme swaps.
    ///
    /// Applied on `Arc` identity change; cache the value so a new identity
    /// only appears when the theme actually changes.
    pub fn with_default_properties(mut self, default_properties: Arc<DefaultProperties>) -> Self {
        self.default_properties = Some(default_properties);
        self
    }

    /// Set whether closing this window also closes the app.
    ///
    /// False by default.
    pub fn with_exit_on_close(mut self, exit_on_close: bool) -> Self {
        self.exit_on_close = exit_on_close;
        self
    }
}

/// A newtype wrapper around [`NewWindow`] for implementing [`ViewElement`].
pub struct PodWindow(pub NewWindow);

impl ViewElement for PodWindow {
    type Mut<'a> = &'a mut Window;
}

impl<State> ViewMarker for WindowView<State> where State: 'static {}

// TODO: Reconsider how this works.
// There are *reasonable* arguments for making this be `View<()>`, i.e. the root state is just another local.
impl<State> View<State, (), ViewCtx> for WindowView<State> {
    type Element = PodWindow;

    type ViewState = WindowViewState;

    fn build(&self, ctx: &mut ViewCtx, app_state: &mut State) -> (Self::Element, Self::ViewState) {
        let (InitialRootWidget(root_widget), view_state) = self.masonry_root.build(ctx, app_state);
        let initial_attributes = self.options.build_initial_attrs();
        let base_color = self.base_color.unwrap_or_else(|| {
            debug_panic!("base_color should be set already in `MasonryDriver::build_window`");
            BACKGROUND_COLOR
        });
        (
            PodWindow(
                NewWindow::new_with_id(
                    self.id,
                    initial_attributes,
                    root_widget.new_widget.erased(),
                )
                .with_base_color(base_color),
            ),
            view_state,
        )
    }

    fn rebuild(
        &self,
        prev: &Self,
        root_widget_view_state: &mut Self::ViewState,
        ctx: &mut ViewCtx,
        window: Mut<'_, Self::Element>,
        app_state: &mut State,
    ) {
        self.update_window(prev, window);
        self.rebuild_root(
            prev,
            root_widget_view_state,
            ctx,
            window.render_root(),
            app_state,
        );
    }

    fn teardown(
        &self,
        view_state: &mut Self::ViewState,
        ctx: &mut ViewCtx,
        window: Mut<'_, Self::Element>,
    ) {
        self.masonry_root
            .teardown(view_state, ctx, window.render_root());
    }

    fn message(
        &self,
        view_state: &mut Self::ViewState,
        message: &mut MessageCtx,
        window: Mut<'_, Self::Element>,
        app_state: &mut State,
    ) -> xilem_core::MessageResult<()> {
        self.masonry_root
            .message(view_state, message, window.render_root(), app_state)
    }
}

impl<State> WindowView<State>
where
    State: 'static,
{
    pub(crate) fn update_window(&self, prev: &Self, window: &mut Window) {
        self.options.rebuild(&prev.options, window);
        if self.base_color != prev.base_color
            && let Some(base_color) = self.base_color
        {
            *window.base_color() = base_color;
            // An opacity change alone may leave the widget tree untouched.
            window.handle().request_redraw();
        }
    }

    pub(crate) fn rebuild_root(
        &self,
        prev: &Self,
        root_widget_view_state: &mut WindowViewState,
        ctx: &mut ViewCtx,
        root: &mut RenderRoot,
        app_state: &mut State,
    ) {
        if let Some(props) = &self.default_properties
            && prev
                .default_properties
                .as_ref()
                .is_none_or(|p| !Arc::ptr_eq(p, props))
        {
            root.set_default_properties(props.clone());
        }

        self.masonry_root.rebuild(
            &prev.masonry_root,
            root_widget_view_state,
            ctx,
            root,
            app_state,
        );
    }

    pub(crate) fn on_close(&self, state: &mut State) {
        if let Some(on_close) = &self.options.callbacks.on_close {
            on_close(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WindowCommand::*;
    use crate::views::label;
    use winit::window::{ResizeDirection, UserAttentionType};

    #[test]
    fn commands_are_ordered_one_shots_scoped_to_a_window() {
        let mut pending = vec![SetVisible(true), SetMinimized(false), Focus];
        let mut first = window::<_, ()>(WindowId::next(), "First", label("A"))
            .with_commands(pending.drain(..))
            .with_commands([RequestUserAttention(None), ToggleFullscreen]);
        let mut second = window::<_, ()>(WindowId::next(), "Second", label("B")).with_commands([
            RequestUserAttention(Some(UserAttentionType::Critical)),
            DragResizeWindow(ResizeDirection::SouthWest),
        ]);

        assert_eq!(
            first.take_commands(),
            [
                SetVisible(true),
                SetMinimized(false),
                Focus,
                RequestUserAttention(None),
                ToggleFullscreen
            ]
        );
        assert!(
            first.take_commands().is_empty(),
            "commands replayed on resume"
        );
        assert_eq!(
            second.take_commands(),
            [
                RequestUserAttention(Some(UserAttentionType::Critical)),
                DragResizeWindow(ResizeDirection::SouthWest)
            ]
        );
    }

    #[test]
    fn blur_and_transparency_are_independent() {
        for (transparent, blur) in [(false, false), (false, true), (true, false), (true, true)] {
            let attrs = WindowOptions::<()>::new("Effects")
                .with_transparent(transparent)
                .with_blur(blur)
                .build_initial_attrs();
            assert_eq!((attrs.transparent, attrs.blur), (transparent, blur));
        }
    }
}
