// Copyright 2025 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

use std::iter::Once;
use std::sync::Arc;

use masonry::core::DefaultProperties;
use masonry::peniko::{Blob, Color};
use masonry::theme::BACKGROUND_COLOR;
use masonry_winit::{
    Clipboard, ClipboardError, ClipboardProvider, DriverCtx, MasonryAppParams, WgpuContext,
    WindowId,
};
use tokio::runtime::Runtime as TokioRuntime;
use winit::event_loop::OwnedDisplayHandle;

use crate::window_options::WindowCallbacks;
use crate::xilem_app::Callbacks;
use crate::{WidgetView, WindowOptions, WindowView};

/// Parameters for making a Xilem app.
#[must_use]
pub struct XilemAppParams<State, Logic> {
    pub(crate) state: State,
    pub(crate) logic: Logic,
    pub(crate) runtime: Arc<TokioRuntime>,
    pub(crate) default_properties: Option<DefaultProperties>,
    pub(crate) default_base_color: Color,
    pub(crate) masonry_params: MasonryAppParams,
    pub(crate) callbacks: Callbacks<State>,
}

impl<State> XilemAppParams<State, Box<dyn FnMut(&mut State) -> Once<WindowView<State>>>> {
    /// Create an app params for a single-window app with fixed window attributes
    /// that exits once the window is closed.
    ///
    /// If you want to have multiple windows or change e.g. the window title depending
    /// on the state you should instead use [`Self::new_with`] (which this function wraps).
    pub fn new<View>(
        state: State,
        logic: impl FnMut(&mut State) -> View + 'static,
        window_options: WindowOptions<State>,
    ) -> Self
    where
        View: WidgetView<State>,
    {
        Self::new_with_runtime(
            state,
            logic,
            window_options,
            Arc::new(TokioRuntime::new().unwrap()),
        )
    }

    /// Same as [`Self::new`] but allows passing an existing tokio runtime.
    pub fn new_with_runtime<View>(
        state: State,
        mut logic: impl FnMut(&mut State) -> View + 'static,
        window_options: WindowOptions<State>,
        tokio_rt: Arc<TokioRuntime>,
    ) -> Self
    where
        View: WidgetView<State>,
    {
        let window_id = WindowId::next();
        let callbacks = Arc::new(window_options.callbacks);
        XilemAppParams::new_with(
            state,
            Box::new(move |state| {
                let callbacks = callbacks.clone();
                // TODO - This is ridiculously verbose.
                let on_close = move |state: &mut State| {
                    if let Some(on_close) = &callbacks.on_close {
                        on_close(state);
                    }
                };
                std::iter::once(
                    crate::window(window_id, String::new(), logic(state))
                        .with_options(|_| WindowOptions {
                            reactive: window_options.reactive.clone(),
                            initial: window_options.initial.clone(),
                            callbacks: WindowCallbacks {
                                on_close: Some(Box::new(on_close)),
                            },
                        })
                        .with_exit_on_close(true),
                )
            }),
            tokio_rt,
        )
    }
}

impl<State, Logic, WindowIter> XilemAppParams<State, Logic>
where
    State: 'static,
    Logic: FnMut(&mut State) -> WindowIter + 'static,
    WindowIter: Iterator<Item = WindowView<State>>,
{
    /// Initialize the params for your app with an app logic function that returns a window iterator.
    pub fn new_with_windows(state: State, logic: Logic) -> Self {
        Self::new_with(state, logic, Arc::new(TokioRuntime::new().unwrap()))
    }

    /// Initialize the params for your app with a custom runtime and an app logic function that returns a window iterator.
    pub fn new_with(state: State, logic: Logic, runtime: Arc<TokioRuntime>) -> Self {
        Self {
            state,
            logic,
            runtime,
            default_properties: None,
            default_base_color: BACKGROUND_COLOR,
            masonry_params: MasonryAppParams::default(),
            callbacks: Callbacks::default(),
        }
    }

    /// Load a font when this `Xilem` is run.
    ///
    /// This is an interim API whilst font lifecycles are determined.
    pub fn with_font(mut self, data: impl Into<Blob<u8>>) -> Self {
        self.masonry_params.fonts.push(data.into());
        self
    }

    /// Sets default properties of widget tree.
    pub fn with_default_properties(mut self, default_properties: DefaultProperties) -> Self {
        self.default_properties = Some(default_properties);
        self
    }

    /// Sets default base color of windows.
    pub fn with_default_base_color(mut self, default_base_color: Color) -> Self {
        self.default_base_color = default_base_color;
        self
    }

    /// Registers a callback to be called once the application has started
    pub fn with_on_start(
        mut self,
        callback: impl FnOnce(Vec<WindowId>, &mut DriverCtx<'_>) + 'static,
    ) -> Self {
        self.callbacks.on_start = Some(Box::new(callback));
        self
    }

    /// Change how Masonry creates its renderer and native resources.
    ///
    /// With the `cpu` feature on native platforms, a program can request a
    /// physical GPU with automatic fallback to opaque software windows.
    /// The default policy keeps the original WGPU renderer.
    ///
    /// ```no_run
    /// use xilem::{RendererPolicy, WindowOptions, XilemApp, XilemAppParams, views::label};
    ///
    /// let params = XilemAppParams::new((), |_| label("Hello"), WindowOptions::new("Example"))
    ///     .with_masonry_params(|params| {
    ///         params
    ///             .with_renderer_policy(RendererPolicy::HardwareOrCpu)
    ///             .with_on_cpu_fallback(|error| eprintln!("{error}"))
    ///     });
    /// XilemApp::run(params, xilem::EventLoop::with_user_event()).unwrap();
    /// ```
    pub fn with_masonry_params(
        mut self,
        f: impl FnOnce(MasonryAppParams) -> MasonryAppParams,
    ) -> Self {
        self.masonry_params = f(self.masonry_params);
        self
    }

    /// Provide a text clipboard shared by app state and all widget trees.
    ///
    /// The factory receives an owned handle to the event loop's display.
    /// A second handle keeps it alive through provider shutdown. Initialization
    /// failure leaves the app running and is reported by clipboard operations.
    /// The factory runs before [`Self::with_on_start`]. After that callback,
    /// [`Self::with_on_clipboard_ready`] receives the installed handle.
    ///
    /// On Unix desktops the default system provider uses X11. Install a
    /// provider here for native Wayland access to the event loop's display.
    ///
    /// ```
    /// use xilem::{InMemoryClipboard, WindowOptions, XilemAppParams, views::label};
    /// let params = XilemAppParams::new((), |_| label("Hello"), WindowOptions::new("Example"))
    ///     .with_clipboard_factory(|_display| Ok(Box::new(InMemoryClipboard::default())));
    /// ```
    pub fn with_clipboard_factory(
        self,
        factory: impl FnOnce(OwnedDisplayHandle) -> Result<Box<dyn ClipboardProvider>, ClipboardError>
        + 'static,
    ) -> Self {
        self.with_masonry_params(|params| params.with_clipboard_factory(factory))
    }

    /// Receive the same clipboard used by widgets after initial window creation.
    ///
    /// Store the handle to use it in callbacks, including async message handlers
    /// on the event loop thread. Factory errors are returned on access.
    ///
    /// ```
    /// use xilem::{Clipboard, WindowOptions, XilemAppParams, views::label};
    ///
    /// struct App { clipboard: Option<Clipboard> }
    ///
    /// let app = App { clipboard: None };
    /// let params = XilemAppParams::new(app, |_| label("Hello"), WindowOptions::new("Example"))
    ///     .with_on_clipboard_ready(|app: &mut App, clipboard| app.clipboard = Some(clipboard));
    /// ```
    pub fn with_on_clipboard_ready(
        mut self,
        callback: impl FnOnce(&mut State, Clipboard) + 'static,
    ) -> Self {
        self.callbacks.on_clipboard_ready = Some(Box::new(callback));
        self
    }

    /// Register a callback for each device made available by Masonry.
    ///
    /// Software presentation skips this callback. To retire device resources on
    /// fallback, register a handler with [`MasonryAppParams::with_on_cpu_fallback`]
    /// in [`Self::with_masonry_params`].
    pub fn with_on_wgpu_ready(mut self, callback: impl FnMut(&WgpuContext<'_>) + 'static) -> Self {
        self.callbacks.on_wgpu_ready = Some(Box::new(callback));
        self
    }

    /// Exit once the state no longer wants the app to run.
    ///
    /// Checked after every state mutation (actions, messages, close requests,
    /// etc.). Without this, the app exits when a window with
    /// [`exit_on_close`](WindowView::with_exit_on_close) closes.
    pub fn with_keep_running(mut self, callback: impl Fn(&State) -> bool + 'static) -> Self {
        self.callbacks.keep_running = Some(Box::new(callback));
        self
    }

    /// Let the event loop's proxy reach the state, also while there is no window.
    ///
    /// Tasks started by a view send their messages to its window. An application
    /// that stays in the background without one can have other threads send a
    /// [`WakeUpEvent`](masonry_winit::WakeUpEvent) instead, and look here for the
    /// work they left, such as a request to open a window. Return whether the
    /// state changed and the logic has to run again.
    ///
    /// Messages of views wake the event loop too, and their wake-ups can't be told
    /// from others, so the callback has to be quick when there is nothing to do.
    /// It runs after the messages were handled.
    ///
    /// Use [`Self::with_keep_running`] to keep the application running without a
    /// window. A background application may also start without any.
    pub fn with_on_wake_up(mut self, callback: impl FnMut(&mut State) -> bool + 'static) -> Self {
        self.callbacks.on_wake_up = Some(Box::new(callback));
        self
    }
}
