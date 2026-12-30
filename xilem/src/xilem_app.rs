// Copyright 2024 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::sync::Arc;

use imaging_vello::VelloRenderer;
use imaging_wgpu::{TextureRenderer, TextureViewTarget};
use masonry::app::RenderRoot;
use masonry::core::{ErasedAction, Handled, WidgetId};
use masonry::kurbo::Rect;
use masonry::peniko::Color;
use masonry::theme::default_property_set;
use masonry_winit::{
    AppDriver, Clipboard, DriverCtx, EventLoopBuilder, MasonryAppParams, NewWindow, WakeUpEvent,
    WgpuContext, WindowCommand, WindowId,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use winit::error::EventLoopError;
use winit::event::WindowEvent;
use winit::event_loop::{EventLoopClosed, EventLoopProxy};

use crate::core::{
    DynMessage, MessageCtx, MessageResult, SendMessage, View, ViewId, ViewPathTracker,
};
use crate::proxy::{ProxyFn, WindowProxy};
use crate::window_view::{WindowView, WindowViewState};
use crate::{InputDisposition, ViewCtx, XilemAppParams};

// Keep window-system operations separate from view reconciliation and message
// routing. A headless host needs only a RenderRoot for each live window.
pub(crate) trait DriverHost {
    fn render_root(&mut self, id: WindowId) -> &mut RenderRoot;
    fn create_window(&mut self, window: NewWindow);
    fn update_window<State>(
        &mut self,
        view: &WindowView<State>,
        prev: &WindowView<State>,
    ) -> &mut RenderRoot;
    fn command(&mut self, id: WindowId, command: WindowCommand);
    fn close_window(&mut self, id: WindowId);
    fn exit(&mut self);
}

impl DriverHost for DriverCtx<'_> {
    fn render_root(&mut self, id: WindowId) -> &mut RenderRoot {
        self.render_root(id)
    }

    fn create_window(&mut self, window: NewWindow) {
        self.create_window(window);
    }

    fn update_window<State>(
        &mut self,
        view: &WindowView<State>,
        prev: &WindowView<State>,
    ) -> &mut RenderRoot {
        let window = self.window(view.id);
        view.update_window(prev, window);
        window.render_root()
    }

    fn command(&mut self, id: WindowId, command: WindowCommand) {
        self.window(id).command(command);
    }

    fn close_window(&mut self, id: WindowId) {
        self.close_window(id);
    }

    fn exit(&mut self) {
        self.exit();
    }
}

/// The composition root of Xilem's Masonry backend.
///
/// Owns the root state, the root view (kind of), the window state, the event loop proxy,
/// the tokio runtime, etc.
pub struct XilemApp<State: 'static, Logic> {
    pub(crate) state: State,
    logic: Logic,
    windows: HashMap<WindowId, Window<State>>,
    wake_up_proxy: Arc<ProxyFn>,
    snd_async_action: UnboundedSender<AsyncAction>,
    rcv_async_action: UnboundedReceiver<AsyncAction>,
    pub(crate) runtime: Arc<tokio::runtime::Runtime>,
    default_base_color: Color,
    callbacks: Callbacks<State>,
}

/// Optional hooks from [`XilemAppParams`].
pub(crate) struct Callbacks<State> {
    // Invoked once on startup, after windows creation.
    pub(crate) on_start: Option<Box<StartCallback>>,
    pub(crate) on_clipboard_ready: Option<Box<ClipboardCallback<State>>>,
    pub(crate) on_wgpu_ready: Option<Box<dyn FnMut(&WgpuContext<'_>)>>,
    pub(crate) keep_running: Option<Box<dyn Fn(&State) -> bool>>,
    // Returns whether the state changed.
    pub(crate) on_wake_up: Option<Box<dyn FnMut(&mut State) -> bool>>,
}

impl<State> Default for Callbacks<State> {
    fn default() -> Self {
        Self {
            on_start: None,
            on_clipboard_ready: None,
            on_wgpu_ready: None,
            keep_running: None,
            on_wake_up: None,
        }
    }
}

struct Window<State: 'static> {
    // Teardown follows the previous logic iteration, independent of hash order.
    order: usize,
    view: WindowView<State>,
    view_ctx: ViewCtx,
    view_state: WindowViewState,
}

/// The type used to send a message for async events.
#[derive(Debug)]
pub(crate) struct AsyncAction(
    pub(crate) WindowId,
    pub(crate) Arc<[ViewId]>,
    pub(crate) SendMessage,
);

pub(crate) type StartCallback = dyn FnOnce(Vec<WindowId>, &mut DriverCtx<'_>);
pub(crate) type ClipboardCallback<State> = dyn FnOnce(&mut State, Clipboard);

impl<State, Logic, WindowIter> XilemApp<State, Logic>
where
    State: 'static,
    Logic: FnMut(&mut State) -> WindowIter + 'static,
    WindowIter: Iterator<Item = WindowView<State>>,
{
    /// Run app in the given event loop with the default Vello renderer.
    pub fn run(
        params: XilemAppParams<State, Logic>,
        event_loop: EventLoopBuilder,
    ) -> Result<(), EventLoopError> {
        Self::run_with::<VelloRenderer>(params, event_loop)
    }

    /// Run app in the given event loop with a custom texture renderer.
    ///
    /// Xilem retains ownership of the event loop, including suspend, resume,
    /// timers and shutdown. The renderer type determines the GPU path only.
    ///
    /// ```no_run
    /// use xilem::{EventLoop, WindowOptions, XilemApp, XilemAppParams, views::label};
    /// let params = XilemAppParams::new((), |_| label("Hello"), WindowOptions::new("Example"));
    /// XilemApp::run_with::<imaging_vello::VelloRenderer>(params, EventLoop::with_user_event())?;
    /// # Ok::<(), xilem::winit::error::EventLoopError>(())
    /// ```
    pub fn run_with<Renderer>(
        mut params: XilemAppParams<State, Logic>,
        mut event_loop: EventLoopBuilder,
    ) -> Result<(), EventLoopError>
    where
        Renderer: TextureRenderer<TextureTarget = TextureViewTarget> + 'static,
    {
        let event_loop = event_loop.build()?;
        let proxy = event_loop.create_proxy();
        let default_properties = params
            .default_properties
            .take()
            .unwrap_or_else(default_property_set);
        let (driver, windows, params) = Self::prepare(params, proxy);

        masonry_winit::run_with::<Renderer, _>(
            params,
            event_loop,
            windows,
            driver,
            default_properties,
        )
    }

    /// Builds the [`XilemApp`] state, the initial windows, and [`MasonryAppParams`].
    ///
    /// The given event proxy sends stateless events to the winit event loop
    /// when a background thread requires a logic update.
    pub fn prepare<WinitEvent: From<WakeUpEvent> + Send + Sync>(
        params: XilemAppParams<State, Logic>,
        proxy: EventLoopProxy<WinitEvent>,
    ) -> (Self, Vec<NewWindow>, MasonryAppParams) {
        let wake_up_proxy = Arc::new(move || {
            proxy
                .send_event(WakeUpEvent.into())
                .map_err(|_| EventLoopClosed(WakeUpEvent))
        });
        Self::new(params, wake_up_proxy)
    }

    pub(crate) fn new(
        params: XilemAppParams<State, Logic>,
        wake_up_proxy: Arc<ProxyFn>,
    ) -> (Self, Vec<NewWindow>, MasonryAppParams) {
        let (snd_async_action, rcv_async_action) = tokio::sync::mpsc::unbounded_channel();
        let mut driver = Self {
            state: params.state,
            logic: params.logic,
            windows: HashMap::new(),
            wake_up_proxy,
            snd_async_action,
            rcv_async_action,
            runtime: params.runtime,
            default_base_color: params.default_base_color,
            callbacks: params.callbacks,
        };
        let windows: Vec<_> = (driver.logic)(&mut driver.state)
            .enumerate()
            .map(|(order, view)| driver.build_window(order, view))
            .collect();
        (driver, windows, params.masonry_params)
    }
}

impl<State, Logic, WindowIter> XilemApp<State, Logic>
where
    State: 'static,
    Logic: FnMut(&mut State) -> WindowIter,
    WindowIter: Iterator<Item = WindowView<State>>,
{
    fn build_window(&mut self, order: usize, mut window_view: WindowView<State>) -> NewWindow {
        window_view
            .base_color
            .get_or_insert(self.default_base_color);

        let proxy = WindowProxy {
            id: window_view.id,
            sender: self.snd_async_action.clone(),
            waker: self.wake_up_proxy.clone(),
        };
        let mut view_ctx = ViewCtx::new(Arc::new(proxy), self.runtime.clone());
        let (new_window, view_state) = window_view.build(&mut view_ctx, &mut self.state);
        self.windows.insert(
            window_view.id,
            Window {
                order,
                view: window_view,
                view_ctx,
                view_state,
            },
        );
        new_window.0
    }

    fn close_window(&mut self, window_id: WindowId, ctx: &mut impl DriverHost) {
        let window = self.windows.get_mut(&window_id).unwrap();
        window.view.masonry_root.teardown(
            &mut window.view_state,
            &mut window.view_ctx,
            ctx.render_root(window_id),
        );
        self.windows.remove(&window_id);
        ctx.close_window(window_id);
    }

    fn run_logic(&mut self, driver_ctx: &mut impl DriverHost) {
        let mut returned_ids = HashSet::new();
        for (order, mut next_view) in (self.logic)(&mut self.state).enumerate() {
            if !returned_ids.insert(next_view.id) {
                tracing::error!(
                    window_id = next_view.id.trace(),
                    "logic function returned two windows with the same id, ignoring the duplicate"
                );
                continue;
            }

            let id = next_view.id;
            let commands = next_view.take_commands();
            match self.windows.get_mut(&id) {
                Some(Window {
                    order: previous_order,
                    view,
                    view_ctx,
                    view_state,
                }) => {
                    next_view.base_color.get_or_insert(self.default_base_color);
                    *previous_order = order;
                    let root = driver_ctx.update_window(&next_view, view);
                    next_view.rebuild_root(view, view_state, view_ctx, root, &mut self.state);
                    *view = next_view;
                }
                None => driver_ctx.create_window(self.build_window(order, next_view)),
            }
            for command in commands {
                driver_ctx.command(id, command);
            }
        }

        let mut to_be_closed: Vec<_> = self
            .windows
            .keys()
            .copied()
            .filter(|id| !returned_ids.contains(id))
            .collect();
        to_be_closed.sort_unstable_by_key(|id| self.windows[id].order);
        for window_id in to_be_closed {
            self.close_window(window_id, driver_ctx);
        }
    }
}

impl<State, Logic, WindowIter> XilemApp<State, Logic>
where
    State: 'static,
    Logic: FnMut(&mut State) -> WindowIter,
    WindowIter: Iterator<Item = WindowView<State>>,
{
    fn dispatch_message(
        &mut self,
        window_id: WindowId,
        masonry_ctx: &mut impl DriverHost,
        id_path: Vec<ViewId>,
        message: DynMessage,
    ) -> MessageResult<()> {
        let Some(window) = self.windows.get_mut(&window_id) else {
            unreachable!("Already checked");
        };

        let mut message_context = MessageCtx::new(
            std::mem::take(window.view_ctx.environment()),
            id_path,
            message,
        );
        let res = window.view.masonry_root.message(
            &mut window.view_state,
            &mut message_context,
            masonry_ctx.render_root(window_id),
            &mut self.state,
        );
        // TODO: Handle `_message` somehow?
        let (env, _id_path, _message) = message_context.finish();
        *window.view_ctx.environment() = env;

        res
    }

    fn handle_message_result(
        &mut self,
        window_id: WindowId,
        masonry_ctx: &mut impl DriverHost,
        message_result: MessageResult<()>,
    ) {
        let Some(window) = self.windows.get_mut(&window_id) else {
            unreachable!("Already checked");
        };

        match message_result {
            // The semantics here haven't exactly been worked out.
            // This version of the implementation is based on the assumptions that:
            // 1) `MessageResult::Action` means that the app's state has changed (and so the logic needs to be reran)
            // 2) `MessageResult::RequestRebuild` requires that the app state is *not* rebuilt; this allows
            //     avoiding infinite loops.
            MessageResult::Action(()) => self.state_changed(masonry_ctx),
            MessageResult::RequestRebuild => {
                window.view.masonry_root.rebuild(
                    &window.view.masonry_root,
                    &mut window.view_state,
                    &mut window.view_ctx,
                    masonry_ctx.render_root(window_id),
                    &mut self.state,
                );
            }
            MessageResult::Nop => {}
            MessageResult::Stale => {
                tracing::info!("Discarding message");
            }
        };
    }

    pub(crate) fn dispatch_action(
        &mut self,
        window_id: WindowId,
        masonry_ctx: &mut impl DriverHost,
        widget_id: WidgetId,
        action: ErasedAction,
    ) {
        let Some(window) = self.windows.get_mut(&window_id) else {
            tracing::warn!(
                window_id = window_id.trace(),
                "called on_action for unknown window"
            );
            return;
        };

        let Some(widget_path) = window.view_ctx.get_id_path(widget_id) else {
            tracing::error!(
                "Got action {action:?} for unknown widget. Did you forget to use `with_action_widget`?"
            );
            return;
        };

        let id_path = widget_path.clone();
        let message = DynMessage(action);

        let message_result = self.dispatch_message(window_id, masonry_ctx, id_path, message);
        self.handle_message_result(window_id, masonry_ctx, message_result);
    }

    pub(crate) fn wake_up(&mut self, ctx: &mut impl DriverHost) {
        // Every message has its own wake up. Leave those sent from now on for
        // later, or a busy sender could keep the event loop from drawing.
        for _ in 0..self.rcv_async_action.len() {
            if !self.dispatch_async_action(ctx) || !self.keep_running() {
                break;
            }
        }
        if self.keep_running()
            && let Some(callback) = &mut self.callbacks.on_wake_up
            && callback(&mut self.state)
        {
            self.state_changed(ctx);
        }
    }

    /// Dispatch the oldest message sent from outside the widget tree, if any.
    pub(crate) fn dispatch_async_action(&mut self, masonry_ctx: &mut impl DriverHost) -> bool {
        let Ok(AsyncAction(window_id, id_path, message)) = self.rcv_async_action.try_recv() else {
            return false;
        };
        if self.windows.get_mut(&window_id).is_none() {
            tracing::warn!(
                window_id = window_id.trace(),
                "called on_async_action for unknown window"
            );
            return true;
        };

        // Dispatch this message using the path it contains.
        let id_path = Vec::from(&*id_path);
        let message = message.into();

        let message_result = self.dispatch_message(window_id, masonry_ctx, id_path, message);
        self.handle_message_result(window_id, masonry_ctx, message_result);
        true
    }

    pub(crate) fn dispatch_native_input(
        &mut self,
        window_id: WindowId,
        ctx: &mut impl DriverHost,
        event: &WindowEvent,
        scale_factor: f64,
    ) -> Handled {
        let Some(callback) = self
            .windows
            .get(&window_id)
            .and_then(|w| w.view.native_input.as_ref())
        else {
            return Handled::No;
        };
        let result = callback(&mut self.state, window_id, event, scale_factor);
        if matches!(
            result,
            InputDisposition::Rebuild | InputDisposition::RebuildAndConsume
        ) {
            self.run_logic(ctx);
        }
        if !self.keep_running() {
            ctx.exit();
        }
        matches!(
            result,
            InputDisposition::Consume | InputDisposition::RebuildAndConsume
        )
        .into()
    }

    pub(crate) fn initial_commands(&mut self, mut send: impl FnMut(WindowId, WindowCommand)) {
        for (&id, window) in &mut self.windows {
            for command in window.view.take_commands() {
                send(id, command);
            }
        }
    }

    pub(crate) fn clipboard_ready(&mut self, clipboard: Clipboard) {
        if let Some(callback) = self.callbacks.on_clipboard_ready.take() {
            callback(&mut self.state, clipboard);
        }
    }

    pub(crate) fn request_close(&mut self, window_id: WindowId, ctx: &mut impl DriverHost) {
        let view = &self.windows[&window_id].view;
        let should_exit = view.exit_on_close;
        view.on_close(&mut self.state);
        self.state_changed(ctx);

        if should_exit {
            ctx.exit();
        }
    }

    fn keep_running(&self) -> bool {
        self.callbacks
            .keep_running
            .as_ref()
            .is_none_or(|callback| callback(&self.state))
    }

    pub(crate) fn state_changed(&mut self, ctx: &mut impl DriverHost) {
        self.run_logic(ctx);

        if !self.keep_running() {
            // TODO: we should probably call teardown for all windows before exiting => introduce AppDriver::on_exit
            ctx.exit();
        }
    }
}

impl<State, Logic, WindowIter> AppDriver for XilemApp<State, Logic>
where
    State: 'static,
    Logic: FnMut(&mut State) -> WindowIter,
    WindowIter: Iterator<Item = WindowView<State>>,
{
    fn on_action(
        &mut self,
        window_id: WindowId,
        ctx: &mut DriverCtx<'_>,
        widget_id: WidgetId,
        action: ErasedAction,
    ) {
        self.dispatch_action(window_id, ctx, widget_id, action);
    }

    fn on_wake_up(&mut self, ctx: &mut DriverCtx<'_>) {
        self.wake_up(ctx);
    }

    fn on_close_window_requested(&mut self, window_id: WindowId, ctx: &mut DriverCtx<'_>) {
        self.request_close(window_id, ctx);
    }

    fn on_native_input(
        &mut self,
        window_id: WindowId,
        ctx: &mut DriverCtx<'_>,
        event: &WindowEvent,
        scale_factor: f64,
    ) -> Handled {
        self.dispatch_native_input(window_id, ctx, event, scale_factor)
    }

    fn ime_cursor_area(&self, window_id: WindowId) -> Option<Rect> {
        let callback = self
            .windows
            .get(&window_id)?
            .view
            .ime_cursor_area
            .as_ref()?;
        callback(&self.state)
    }

    fn on_first_windows_created(&mut self, window_ids: Vec<WindowId>, ctx: &mut DriverCtx<'_>) {
        // Initial views were built before their native windows existed.
        self.initial_commands(|id, command| ctx.window(id).command(command));

        // Calls callback functions after windows creation.
        if let Some(cb) = self.callbacks.on_start.take() {
            cb(window_ids, ctx);
        }
        self.clipboard_ready(ctx.clipboard());
    }

    fn on_wgpu_ready(&mut self, wgpu: &WgpuContext<'_>) {
        if let Some(callback) = &mut self.callbacks.on_wgpu_ready {
            callback(wgpu);
        }
    }
}
