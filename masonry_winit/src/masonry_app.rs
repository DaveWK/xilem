// Copyright 2024 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::sync::mpsc::Sender;
use std::sync::{Arc, mpsc};

use accesskit_winit::Adapter;
use imaging::peniko::Blob;
use imaging_wgpu::{TextureRenderer, TextureViewTarget};
use masonry_core::app::RenderRootSignal;
use masonry_core::core::{DefaultProperties, WindowEvent};
use masonry_core::kurbo::{Affine, Rect};
use masonry_core::peniko::ImageAlphaType;
use masonry_core::util::Instant;
use tracing::{info, info_span, trace};
use wgpu::Features;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::error::EventLoopError;
use winit::event::{
    DeviceEvent as WinitDeviceEvent, DeviceId, StartCause, WindowEvent as WinitWindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, OwnedDisplayHandle};
use winit::window::{Window as WindowHandle, WindowId as HandleId};

use crate::clipboard::SystemClipboard;
use crate::native_input::{ImeRequest, is_input};
use crate::render_error::{Failure, Frame, RenderStage as Stage};
use crate::vello_util::{BlitTarget, DeviceHandle, RenderContext, RenderSurface};
use crate::window::{NewWindow, Window, WindowCommand, WindowId};
use crate::winit_types::WakeUpEvent;
use crate::{
    AppDriver, Clipboard, ClipboardError, ClipboardKind, ClipboardProvider, DriverCtx, EventLoop,
    EventLoopProxy, MasonryUserEvent, RenderError, WgpuContext, WgpuLimits,
    masonry_resize_direction_to_winit,
};

pub(crate) type DynRenderer = Box<dyn TextureRenderer<TextureTarget = TextureViewTarget>>;

/// The state of the Masonry application.
///
/// If you run Masonry from an external Winit event loop, create a
/// `MasonryApp` via [`MasonryApp::new`] and forward events to it via the appropriate trait method (e.g.,
/// calling [`window_event`](ApplicationHandler::window_event) from your own implementation of `window_event`).
pub struct MasonryApp {
    inner: MasonryAppInner,
    app_driver: Box<dyn AppDriver>,
}

type ClipboardFactory =
    Box<dyn FnOnce(OwnedDisplayHandle) -> Result<Box<dyn ClipboardProvider>, ClipboardError>>;

// TODO - Move default_properties to this struct.
// TODO - Move new_windows to this struct.
/// Parameters for creating a Masonry app.
pub struct MasonryAppParams {
    /// Fonts which will be registered for every window.
    pub fonts: Vec<Blob<u8>>,

    /// WGPU features to request when creating the device.
    pub requested_features: Features,

    /// WGPU limits strategy used when creating the device.
    pub requested_limits: WgpuLimits,

    /// Memory allocation strategy of the WGPU device.
    pub memory_hints: wgpu::MemoryHints,

    /// The alpha encoding written by the texture renderer.
    pub renderer_alpha_type: ImageAlphaType,

    clipboard_factory: Option<ClipboardFactory>,
}

pub(crate) struct GpuBackend {
    render_cx: RenderContext,
    device: DeviceHandle,
    renderer: DynRenderer,
    surfaces: HashMap<HandleId, RenderSurface>,
    #[cfg(target_os = "macos")]
    resized_window: Option<HandleId>,
}

pub(crate) struct MasonryAppInner {
    init_params: MasonryAppParams,

    /// The event loop is suspended when the app is e.g. in the background on Android.
    /// We aren't allowed to have any `Surface`s, and we also don't expect to receive any events.
    /// See [`ApplicationHandler::suspended()`] for details.
    is_suspended: bool,
    display: OwnedDisplayHandle,
    gpu: Option<GpuBackend>,
    renderer_factory: fn(DeviceHandle) -> Result<DynRenderer, Failure>,
    // TODO: Winit doesn't seem to let us create these proxies from within the loop
    // The reasons for this are unclear
    event_loop_proxy: EventLoopProxy,
    #[cfg(feature = "tracy")]
    frame: Option<tracing_tracy::client::Frame>,

    window_id_to_handle_id: HashMap<WindowId, HandleId>,

    windows: HashMap<HandleId, Window>,

    pub(crate) clipboard: Clipboard,

    // Is `Some` if the most recently displayed frame was an animation frame.
    last_anim: Option<Instant>,
    signal_receiver: mpsc::Receiver<(WindowId, RenderRootSignal)>,

    signal_sender: Sender<(WindowId, RenderRootSignal)>,
    default_properties: Arc<DefaultProperties>,
    pub(crate) exit: bool,
    /// Windows that are scheduled to be created in the next resumed event.
    new_windows: Vec<NewWindow>,
    need_first_frame: Vec<HandleId>,
    /// Whether [`AppDriver::on_first_windows_created`] has run.
    started: bool,
    /// Whether to wake up the driver once native windows are available again.
    suspended_wake_up: bool,
}

// --- MARK: RUN

impl MasonryApp {
    /// Runs the app to completion.
    ///
    /// This is usually one of the last functions called in your main function.
    #[cfg(feature = "imaging_vello")]
    pub fn run(
        new_windows: Vec<NewWindow>,
        app_driver: impl AppDriver + 'static,
        default_properties: DefaultProperties,
    ) -> Result<(), EventLoopError> {
        let event_loop = EventLoop::with_user_event().build()?;

        run_with::<imaging_vello::VelloRenderer, _>(
            MasonryAppParams::default(),
            event_loop,
            new_windows,
            app_driver,
            default_properties,
        )
    }

    /// Runs the app with the provided event loop to completion.
    pub fn run_with<
        Renderer: TextureRenderer<TextureTarget = TextureViewTarget> + 'static,
        Driver: AppDriver + 'static,
    >(
        params: MasonryAppParams,
        // This is passed in mostly to allow configuring the Android app
        event_loop: EventLoop,
        new_windows: Vec<NewWindow>,
        app_driver: Driver,
        default_properties: DefaultProperties,
    ) -> Result<(), EventLoopError> {
        // If no tracing subscriber has been set before, we set our own. If one has
        // already been set, we get an error which we swallow.
        // By now, we're about to take control of the event loop. The user is unlikely
        // to try to set their own subscriber once the event loop has started.
        let _ = masonry_core::app::try_init_tracing();

        let mut app = Self::new::<Renderer, _>(
            params,
            event_loop.create_proxy(),
            event_loop.owned_display_handle(),
            new_windows,
            default_properties,
            app_driver,
        );

        event_loop.run_app(&mut app)
    }

    /// Creates the Masonry application's composition root.
    ///
    /// - `event_loop_proxy`: a queue provided by [`EventLoop::create_proxy`](winit::event_loop::EventLoop::create_proxy) to send custom events (mostly accessibility) to your event loop.
    /// - `display`: the display of your event loop, provided by [`EventLoop::owned_display_handle`](winit::event_loop::EventLoop::owned_display_handle).
    /// - `new_windows`: the initial list of windows.
    /// - `default_properties`: the default properties for all the widgets of the app.
    pub fn new<Renderer, Driver>(
        params: MasonryAppParams,
        event_loop_proxy: EventLoopProxy,
        display: OwnedDisplayHandle,
        new_windows: Vec<NewWindow>,
        default_properties: DefaultProperties,
        app_driver: Driver,
    ) -> Self
    where
        Renderer: TextureRenderer<TextureTarget = TextureViewTarget> + 'static,
        Driver: AppDriver + 'static,
    {
        let (signal_sender, signal_receiver) = mpsc::channel::<(WindowId, RenderRootSignal)>();

        let inner = MasonryAppInner {
            init_params: params,
            is_suspended: true,
            display,
            gpu: None,
            renderer_factory: |handle| {
                let renderer = Renderer::create(handle.adapter, handle.device, handle.queue)
                    .map_err(|e| Stage::Renderer.failed(e))?;
                Ok(Box::new(renderer))
            },
            event_loop_proxy,
            #[cfg(feature = "tracy")]
            frame: None,
            signal_receiver,

            last_anim: None,
            window_id_to_handle_id: HashMap::new(),
            windows: HashMap::new(),
            clipboard: Clipboard::new(SystemClipboard::default()),

            signal_sender,
            default_properties: Arc::new(default_properties),
            exit: false,
            new_windows,
            need_first_frame: Vec::new(),
            started: false,
            suspended_wake_up: false,
        };
        Self {
            inner,
            app_driver: Box::new(app_driver),
        }
    }
}

impl MasonryAppParams {
    /// The WGPU features to request when creating the device.
    ///
    /// `features` is best-effort: Masonry intersects it with `adapter.features()`, so unsupported
    /// feature bits are ignored.
    ///
    pub fn with_wgpu_features(mut self, features: Features) -> Self {
        self.requested_features = features;
        self
    }

    /// The WGPU limits strategy used when creating the device.
    pub fn with_wgpu_limits(mut self, limits: WgpuLimits) -> Self {
        self.requested_limits = limits;
        self
    }

    /// The fonts which will be registered for every window.
    pub fn with_fonts(mut self, fonts: Vec<Blob<u8>>) -> Self {
        self.fonts = fonts;
        self
    }

    /// The memory allocation strategy of the WGPU device.
    ///
    /// The hint applies to all windows sharing the device and does not impose
    /// a hard memory limit. The default is [`wgpu::MemoryHints::default`].
    pub fn with_memory_hints(mut self, hints: wgpu::MemoryHints) -> Self {
        self.memory_hints = hints;
        self
    }

    /// Specify the alpha encoding written by the texture renderer.
    ///
    /// The default is [`ImageAlphaType::Alpha`] (straight RGBA), as written
    /// by classic Vello. Renderers writing premultiplied RGBA should select
    /// [`ImageAlphaType::AlphaPremultiplied`] to avoid multiplying RGB twice.
    /// This describes the shared renderer, independent of each window's
    /// transparency request.
    ///
    /// ```
    /// use masonry::peniko::ImageAlphaType;
    /// use masonry_winit::MasonryAppParams;
    ///
    /// let params = MasonryAppParams::default()
    ///     .with_renderer_alpha_type(ImageAlphaType::AlphaPremultiplied);
    /// ```
    pub fn with_renderer_alpha_type(mut self, alpha_type: ImageAlphaType) -> Self {
        self.renderer_alpha_type = alpha_type;
        self
    }

    /// Install a clipboard for all windows.
    ///
    /// The factory receives the event loop's owned display once the first
    /// windows exist. On failure, reads and writes return the factory error.
    ///
    /// By default, Masonry opens the system clipboard lazily using copypasta.
    /// On Unix desktops this uses X11 for both regular and primary selections.
    /// Install a provider here for native Wayland access.
    pub fn with_clipboard_factory(
        mut self,
        factory: impl FnOnce(OwnedDisplayHandle) -> Result<Box<dyn ClipboardProvider>, ClipboardError>
        + 'static,
    ) -> Self {
        self.clipboard_factory = Some(Box::new(factory));
        self
    }
}

impl Debug for MasonryAppParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasonryAppParams")
            .field("fonts", &self.fonts)
            .field("requested_features", &self.requested_features)
            .field("requested_limits", &self.requested_limits)
            .field("memory_hints", &self.memory_hints)
            .field("renderer_alpha_type", &self.renderer_alpha_type)
            .finish_non_exhaustive()
    }
}

impl Default for MasonryAppParams {
    fn default() -> Self {
        Self {
            fonts: Vec::default(),
            requested_features: Features::empty(),
            requested_limits: WgpuLimits::Default,
            memory_hints: wgpu::MemoryHints::default(),
            renderer_alpha_type: ImageAlphaType::Alpha,
            clipboard_factory: None,
        }
    }
}

impl ApplicationHandler<MasonryUserEvent> for MasonryApp {
    // --- MARK: NEW EVENTS
    /// Delegate method for [`ApplicationHandler::new_events()`].
    fn new_events(&mut self, event_loop: &ActiveEventLoop, _: StartCause) {
        // Winit delivers NewEvents(Init) before the first Resumed event.
        // Timers and queued signals must wait until windows are active.
        if !self.inner.is_suspended {
            self.inner.handle_timers();
            self.finish_event(event_loop);
        }
    }

    // --- MARK: RESUMED
    /// Delegate method for [`ApplicationHandler::resumed()`].
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if !self.inner.is_suspended {
            // Short-circuiting since we have already
            // handled the resumed event before this.
            return;
        }

        self.inner.is_suspended = false;

        // Existing surfaces were released on suspend. Queued windows get their
        // own first frame below, independently of these redraws.
        for window in self.inner.windows.values() {
            window.handle.request_redraw();
        }

        // Create new windows.
        for new_window in std::mem::take(&mut self.inner.new_windows) {
            self.inner.create_window(event_loop, new_window);
        }

        if let Some(factory) = self.inner.init_params.clipboard_factory.take() {
            self.inner.clipboard = Clipboard::connect(self.inner.display.clone(), factory);
        }

        self.inner.init_renderer(&mut *self.app_driver);

        if !self.inner.started && !self.inner.windows.is_empty() {
            self.inner.started = true;
            let window_ids = self.inner.windows.values().map(|w| w.id).collect();
            self.app_driver.on_first_windows_created(
                window_ids,
                &mut DriverCtx::new(&mut self.inner, event_loop),
            );
        }

        self.finish_event(event_loop);
        if std::mem::take(&mut self.inner.suspended_wake_up) && !self.inner.exit {
            self.user_event(event_loop, WakeUpEvent.into());
        }
    }

    // --- MARK: SUSPENDED
    /// Delegate method for [`ApplicationHandler::suspended()`].
    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        if self.inner.is_suspended {
            // Short-circuiting since we have already
            // handled the suspended event before this.
            return;
        }

        self.inner.is_suspended = true;

        // All surfaces needs to be cleared when suspended.
        // They will be recreated when resumed.
        if let Some(gpu) = &mut self.inner.gpu {
            gpu.surfaces.clear();
        }
    }

    // --- MARK: WINDOW_EVENT
    /// Delegate method for [`ApplicationHandler::window_event()`].
    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        handle_id: HandleId,
        event: WinitWindowEvent,
    ) {
        if self.inner.is_suspended {
            // Suspended input can include text from the user's IME.
            tracing::warn!(
                ?handle_id,
                "Got window event whilst suspended or before window created"
            );
            return;
        };

        #[cfg(target_os = "macos")]
        if let Some(gpu) = &mut self.inner.gpu
            && let Err((id, failure)) = gpu.handle_resize_event(handle_id, &event)
        {
            panic!("{}", failure.at(self.inner.windows[&id].id));
        }

        let Some(window) = self.inner.windows.get_mut(&handle_id) else {
            // Queued input, redraws and Destroyed can arrive after close_window.
            // Never send stale input to the app or log its contents.
            if is_input(&event)
                || matches!(
                    event,
                    WinitWindowEvent::Destroyed | WinitWindowEvent::RedrawRequested
                )
            {
                return;
            }
            tracing::warn!(
                ?event,
                "Got window event for unknown window {:?}",
                handle_id
            );
            return;
        };

        let _span = info_span!("window_event", window_id = window.id.trace()).entered();
        #[cfg(feature = "tracy")]
        if self.inner.frame.is_none() {
            self.inner.frame = Some(tracing_tracy::client::non_continuous_frame!("Masonry"));
        }
        window
            .accesskit_adapter
            .process_event(&window.handle, &event);

        match event {
            event if is_input(&event) => {
                let id = window.id;
                let scale = window.handle.scale_factor();
                let handled = self.app_driver.on_native_input(
                    id,
                    &mut DriverCtx::new(&mut self.inner, event_loop),
                    &event,
                    scale,
                );
                // A rebuild may have closed or replaced this window. Always
                // flush pending signals and honor exit requests below.
                if let Some(window) = self.inner.windows.get_mut(&handle_id)
                    && window.id == id
                {
                    window.dispatch_input(event, scale, handled, &self.inner.clipboard);
                }
            }
            WinitWindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                window.ime.rescale();
                window
                    .render_root
                    .handle_window_event(WindowEvent::Rescale(scale_factor));
            }
            WinitWindowEvent::RedrawRequested => {
                self.inner.init_renderer(&mut *self.app_driver);
                self.inner.redraw_window(handle_id);
            }
            WinitWindowEvent::CloseRequested => {
                self.app_driver.on_close_window_requested(
                    window.id,
                    &mut DriverCtx::new(&mut self.inner, event_loop),
                );
            }
            WinitWindowEvent::Resized(size) => {
                window
                    .render_root
                    .handle_window_event(WindowEvent::Resize(size));
                if !drawable(size) {
                    self.inner.remove_surface(handle_id);
                }
            }
            _ => (),
        }

        self.finish_event(event_loop);
    }

    // --- MARK: DEVICE_EVENT
    /// Delegate method for [`ApplicationHandler::device_event()`].
    fn device_event(&mut self, _: &ActiveEventLoop, _: DeviceId, _: WinitDeviceEvent) {}

    // --- MARK: USER_EVENT
    /// Delegate method for [`ApplicationHandler::user_event()`].
    ///
    /// A wake up received while suspended reaches the driver on resume, once
    /// its native windows are available.
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: MasonryUserEvent) {
        match event {
            MasonryUserEvent::AccessKit(handle_id, event) => {
                let Some(window) = self.inner.windows.get_mut(&handle_id) else {
                    tracing::warn!(handle = ?handle_id, "Got accesskit user event for unknown window");
                    return;
                };

                match event {
                    // Note that this event can be called at any time, even multiple times if
                    // the user restarts their screen reader.
                    accesskit_winit::WindowEvent::InitialTreeRequested => {
                        window
                            .render_root
                            .handle_window_event(WindowEvent::EnableAccessTree);
                    }
                    accesskit_winit::WindowEvent::ActionRequested(action_request) => {
                        window.render_root.handle_access_event(action_request);
                    }
                    accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                        window
                            .render_root
                            .handle_window_event(WindowEvent::DisableAccessTree);
                    }
                }
            }
            MasonryUserEvent::WakeUp(WakeUpEvent) => {
                // The driver can create windows and immediately issue commands
                // to them. Wait until native creation is available.
                if self.inner.is_suspended {
                    self.inner.suspended_wake_up = true;
                    return;
                }
                self.app_driver
                    .on_wake_up(&mut DriverCtx::new(&mut self.inner, event_loop));
            }
        }

        self.finish_event(event_loop);
    }

    // --- MARK: OTHER WINIT HANDLERS
    /// Delegate method for [`ApplicationHandler::about_to_wait()`].
    ///
    /// Returns a `ControlFlow` which represents the closest expiring timer.
    /// By default, hosts should pass them to [`ActiveEventLoop::set_control_flow()`].
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let wakeup = self.next_timer_wakeup();
        let next_control_flow = wakeup.map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
        event_loop.set_control_flow(next_control_flow);
    }

    /// Delegate method for [`ApplicationHandler::exiting()`].
    fn exiting(&mut self, _: &ActiveEventLoop) {}

    /// Delegate method for [`ApplicationHandler::memory_warning()`].
    fn memory_warning(&mut self, _: &ActiveEventLoop) {}
}

impl MasonryApp {
    /// Handles the signals sent during an event, and exits if the driver asked for it.
    fn finish_event(&mut self, event_loop: &ActiveEventLoop) {
        self.inner
            .process_signals(event_loop, &mut *self.app_driver);
        if self.inner.exit {
            event_loop.exit();
        }
    }

    /// Returns true if app is currently suspended.
    ///
    /// See [`ApplicationHandler::suspended()`] for details.
    ///
    /// Short version: "suspended" is a notion that mostly applies to web and mobile apps,
    /// usually when the app is about to be put in cache.
    /// Suspended apps have no surfaces and receive no events.
    pub fn is_suspended(&self) -> bool {
        self.inner.is_suspended
    }

    /// Get a shared handle to the provider used for widget copy and paste.
    ///
    /// The provider from [`MasonryAppParams::with_clipboard_factory`] replaces
    /// the default one when the first windows are created.
    pub fn clipboard(&self) -> Clipboard {
        self.inner.clipboard.clone()
    }

    /// Returns the stable Masonry id and native window for a Winit window event.
    ///
    /// External event loops can use this before forwarding a raw event to
    /// [`window_event`](ApplicationHandler::window_event). Unknown and closed
    /// windows return `None`.
    pub fn window_for_handle(&self, handle_id: HandleId) -> Option<(WindowId, &WindowHandle)> {
        self.inner
            .windows
            .get(&handle_id)
            .map(|win| (win.id, win.handle()))
    }

    /// Sets how frames are presented to the user.
    ///
    /// This affects what users commonly know as "VSync". Ignored while
    /// the window has no surface.
    ///
    /// # Panics
    ///
    /// If the window doesn't exist.
    pub fn set_present_mode(&mut self, window_id: WindowId, present_mode: wgpu::PresentMode) {
        let handle_id = self.inner.get_handle_id(window_id);
        let Some(gpu) = &mut self.inner.gpu else {
            return;
        };
        let Some(surface) = gpu.surfaces.get_mut(&handle_id) else {
            return;
        };
        if let Err(failure) = gpu
            .render_cx
            .set_present_mode(&gpu.device, surface, present_mode)
        {
            panic!("{}", failure.at(window_id));
        }
    }

    /// Returns the earliest wakeup needed by a pending widget timer.
    ///
    /// Hosts with their own event loop can combine this with their other wakeup
    /// deadlines when choosing control flow in `about_to_wait`.
    /// Suspended applications have no timer wakeup until they resume.
    pub fn next_timer_wakeup(&self) -> Option<Instant> {
        if self.inner.is_suspended {
            return None;
        }
        self.inner
            .windows
            .values()
            .filter_map(|window| window.render_root.next_timer_deadline())
            .min()
    }
}

impl MasonryAppInner {
    // --- MARK: LIFECYCLE
    fn init_renderer(&mut self, app_driver: &mut dyn AppDriver) {
        if self.gpu.is_some() {
            return;
        }
        let Some(window) = self.windows.values().next() else {
            return;
        };
        let gpu = GpuBackend::new(
            self.display.clone(),
            &self.init_params,
            window,
            self.renderer_factory,
            app_driver,
        );
        self.gpu = Some(gpu.unwrap_or_else(|e| panic!("WGPU setup failed: {}", e.at(window.id))));
    }

    fn remove_surface(&mut self, id: HandleId) {
        if let Some(gpu) = &mut self.gpu {
            gpu.surfaces.remove(&id);
        }
    }

    pub(crate) fn create_window(&mut self, event_loop: &ActiveEventLoop, new_window: NewWindow) {
        if self.window_id_to_handle_id.contains_key(&new_window.id) {
            let id = new_window.id;
            panic!("Cannot create window with id {id:?} - id is already taken");
        }

        if self.is_suspended {
            // Wait until resumed before creating the windows.
            self.new_windows.push(new_window);

            return;
        }

        let transparent = new_window.attributes.transparent;
        if !transparent && new_window.base_color.components[3] != 1. {
            tracing::warn!(
                window_id = ?new_window.id,
                "New window with non-opaque base color doesn't support transparency - \
                you should call `.with_transparent(true)` on the new window's `WindowAttributes`."
            );
        }

        let visible = new_window.attributes.visible;
        // We always create the window as invisible so that we can
        // render the first frame before showing it to avoid flashing.
        let handle = event_loop
            .create_window(new_window.attributes.with_visible(false))
            .unwrap();
        if visible {
            // We defer the rendering of the first frame to the handle_signals method because
            // we want to handle any signals caused by the initial layout before we render.
            self.need_first_frame.push(handle.id());
        }

        // TODO - Use Adapter::with_direct_handlers() instead.
        let adapter =
            Adapter::with_event_loop_proxy(event_loop, &handle, self.event_loop_proxy.clone());
        let handle = Arc::new(handle);

        let handle_id = handle.id();
        let scale_factor = handle.scale_factor();

        // https://github.com/rust-windowing/winit/issues/2308
        #[cfg(target_os = "ios")]
        let size = handle.outer_size();
        #[cfg(not(target_os = "ios"))]
        let size = handle.inner_size();

        let mut window = Window::new(
            new_window.id,
            handle,
            adapter,
            new_window.root_widget,
            self.signal_sender.clone(),
            self.default_properties.clone(),
            new_window.base_color,
            transparent,
            visible,
            size,
            scale_factor,
        );

        // Register all provided fonts
        for font in &self.init_params.fonts {
            // We currently don't do anything with the resulting family information,
            // because we don't have an easy way to return this to the application.
            drop(window.render_root.register_fonts(font.clone()));
        }

        tracing::debug!(window_id = window.id.trace(), handle=?handle_id, "creating window");
        self.window_id_to_handle_id.insert(window.id, handle_id);
        self.windows.insert(handle_id, window);
    }

    pub(crate) fn close_window(&mut self, window_id: WindowId) {
        tracing::debug!(window_id = window_id.trace(), "closing window");
        let window_id = self
            .window_id_to_handle_id
            .remove(&window_id)
            .unwrap_or_else(|| panic!("could not find window for id {window_id:?}"));
        self.remove_surface(window_id);
        self.need_first_frame.retain(|id| *id != window_id);
        let window = self.windows.remove(&window_id).unwrap();

        // HACK: When we exit, on some systems (known to happen with Wayland on KDE),
        // the IME state gets preserved until the app next opens. We work around this by force-deleting
        // the IME state just before exiting.
        window.handle.set_ime_allowed(false);
    }

    // --- MARK: SIGNALS
    fn process_signals(&mut self, event_loop: &ActiveEventLoop, app_driver: &mut dyn AppDriver) {
        if self.is_suspended {
            tracing::warn!("Tried to handle a signal whilst suspended");
            return;
        }

        let mut need_redraw = HashSet::<HandleId>::new();

        loop {
            let Some((window_id, signal)) = self.signal_receiver.try_iter().next() else {
                break;
            };

            let Some(handle_id) = self.window_id_to_handle_id.get(&window_id) else {
                // Closing a window can race its queued redraw requests.
                if matches!(
                    signal,
                    RenderRootSignal::RequestRedraw | RenderRootSignal::RequestAnimFrame
                ) {
                    continue;
                }
                tracing::warn!(id = ?window_id, signal = ?signal, "Got a signal for an unknown window");
                continue;
            };

            let window = self.windows.get_mut(handle_id).unwrap();
            let handle = &window.handle;

            match signal {
                RenderRootSignal::Action(action, widget_id) => {
                    let window_id = window.id;
                    trace!(
                        "Action {:?} on widget {:?}",
                        (*action).type_name(),
                        widget_id
                    );
                    app_driver.on_action(
                        window_id,
                        &mut DriverCtx::new(self, event_loop),
                        widget_id,
                        action,
                    );
                }
                RenderRootSignal::StartIme => {
                    window.ime.widget.enabled = true;
                }
                RenderRootSignal::EndIme => {
                    // Reset composition even when another widget immediately
                    // starts IME in this same batch of signals.
                    window.ime.widget = ImeRequest::default();
                    window.ime.sync(app_driver, window.id, handle);
                }
                RenderRootSignal::ImeMoved(position, size) => {
                    window.ime.widget.area = Some(Rect::from_origin_size(
                        (position.x, position.y),
                        (size.width, size.height),
                    ));
                }
                RenderRootSignal::ClipboardStore(text) => {
                    if let Err(error) = self.clipboard.write(ClipboardKind::Regular, text) {
                        tracing::warn!(?error, "Unable to write clipboard contents");
                    }
                }
                RenderRootSignal::UnhandledTextEvent(text_event) => {
                    app_driver.on_root_text_event(
                        window_id,
                        &mut DriverCtx::new(self, event_loop),
                        text_event,
                    );
                }
                RenderRootSignal::RequestRedraw => {
                    need_redraw.insert(*handle_id);
                }
                RenderRootSignal::RequestAnimFrame => {
                    // TODO
                    need_redraw.insert(*handle_id);
                }
                RenderRootSignal::TakeFocus => window.command(WindowCommand::Focus),
                RenderRootSignal::SetCursor(cursor) => {
                    if let Some(icon) = cursor {
                        handle.set_cursor(icon);
                        handle.set_cursor_visible(true);
                    } else {
                        handle.set_cursor_visible(false);
                    }
                }
                RenderRootSignal::SetSize(size) => {
                    // TODO - Handle return value?
                    let _ = handle.request_inner_size(size);
                }
                RenderRootSignal::SetTitle(title) => {
                    handle.set_title(&title);
                }
                RenderRootSignal::DragWindow => window.command(WindowCommand::DragWindow),
                RenderRootSignal::DragResizeWindow(direction) => {
                    window.command(WindowCommand::DragResizeWindow(
                        masonry_resize_direction_to_winit(direction),
                    ));
                }
                RenderRootSignal::ToggleMaximized => window.command(WindowCommand::ToggleMaximized),
                RenderRootSignal::Minimize => window.command(WindowCommand::SetMinimized(true)),
                RenderRootSignal::Exit => {
                    event_loop.exit();
                }
                RenderRootSignal::ShowWindowMenu(position) => {
                    window.command(WindowCommand::ShowWindowMenu(position));
                }
                RenderRootSignal::WidgetSelectedInInspector(widget_id) => {
                    let Some(widget) = window.render_root.get_widget(widget_id) else {
                        return;
                    };
                    let widget_name = widget.short_type_name();
                    let display_name = if let Some(debug_text) = widget.get_debug_text() {
                        format!("{widget_name}<{debug_text}>")
                    } else {
                        widget_name.into()
                    };
                    info!("Widget selected in inspector: {widget_id} - {display_name}");
                }
                RenderRootSignal::NewSubwindow(id, _type, root, pos) => {
                    window.render_root.add_subwindow(id, root, pos);
                }
                RenderRootSignal::RemoveSubwindow(id) => {
                    window.render_root.remove_subwindow(id);
                }
                RenderRootSignal::RepositionSubwindow(id, new_pos) => {
                    window.render_root.reposition_subwindow(id, new_pos);
                }
            }
        }

        // A newly opened window may be the first one with a drawable size.
        if !self.need_first_frame.is_empty() {
            self.init_renderer(app_driver);
        }

        // If an app creates a visible window, we firstly create it as invisible
        // and then render the first frame before making it visible to avoid flashing.
        for handle_id in std::mem::take(&mut self.need_first_frame) {
            self.redraw_window(handle_id);
            let window = self.windows.get_mut(&handle_id).unwrap();
            window.show_after_first_frame();
        }

        // App logic and layout can move a caret without a native input event.
        for window in self.windows.values_mut() {
            window.ime.sync(app_driver, window.id, &window.handle);
        }

        // If we're processing a lot of actions, we may have a lot of pending redraws.
        // We batch them up to avoid redundant requests.
        for handle_id in need_redraw {
            if let Some(window) = self.windows.get(&handle_id) {
                window.handle.request_redraw();
            }
        }
    }

    // --- MARK: REDRAW
    fn redraw_window(&mut self, handle_id: HandleId) {
        if let Err(error) = self.try_redraw(handle_id) {
            tracing::error!("Could not present Masonry frame: {error}");
        }
    }

    fn try_redraw(&mut self, handle_id: HandleId) -> Result<Frame, RenderError> {
        let _span = info_span!("redraw");

        let window = self.windows.get_mut(&handle_id).unwrap();
        let size = window.render_root.size();
        if !drawable(size) {
            // Surface can't have a dimension of zero, remove the stale surface to save memory.
            self.remove_surface(handle_id);
            return Ok(Frame::Skipped);
        }

        let now = Instant::now();
        // TODO: this calculation uses wall-clock time of the paint call, which
        // potentially has jitter.
        //
        // See https://github.com/linebender/druid/issues/85 for discussion.
        let last = self.last_anim.take();
        let elapsed = last.map(|t| now.duration_since(t)).unwrap_or_default();

        // Dispatching an event also schedules a redraw for any outstanding
        // paint work. The current frame will already consume that work.
        if window.render_root.needs_anim() {
            window
                .render_root
                .handle_window_event(WindowEvent::AnimFrame(elapsed));
        }

        // If this animation will continue, store the time.
        // If a new animation starts, then it will have zero reported elapsed time.
        let animation_continues = window.render_root.needs_anim();
        self.last_anim = animation_continues.then_some(now);

        let (visual_layers, tree_update) = window.render_root.redraw();
        let size = window.render_root.size();
        let scale = Affine::scale(window.handle.scale_factor());
        let background = window.base_color;
        let mut paint = |sink: &mut dyn imaging::PaintSink| {
            imaging::Painter::new(sink).fill_rect(
                Rect::new(0.0, 0.0, f64::from(size.width), f64::from(size.height)),
                background,
            );
            visual_layers.replay_transformed(sink, scale);
        };

        let window = &self.windows[&handle_id];
        let result = match &mut self.gpu {
            Some(gpu) => gpu.render(window, &mut paint).map_err(|e| e.at(window.id)),
            None => Ok(Frame::Skipped),
        };
        #[cfg(feature = "tracy")]
        drop(self.frame.take());
        if let Some(tree_update) = tree_update {
            self.windows
                .get_mut(&handle_id)
                .unwrap()
                .accesskit_adapter
                .update_if_active(|| tree_update);
        }
        result
    }

    // --- MARK: TIMERS
    fn handle_timers(&mut self) {
        for window in self.windows.values_mut() {
            window.render_root.handle_timers();
        }
    }

    // --- MARK: GETTERS
    fn get_handle_id(&self, window_id: WindowId) -> HandleId {
        *self
            .window_id_to_handle_id
            .get(&window_id)
            .unwrap_or_else(|| panic!("could not find window for id {window_id:?}"))
    }

    pub(crate) fn window_mut(&mut self, window_id: WindowId) -> &mut Window {
        let handle_id = self.get_handle_id(window_id);
        self.windows.get_mut(&handle_id).unwrap()
    }
}

pub(crate) fn drawable(size: PhysicalSize<u32>) -> bool {
    size.width != 0 && size.height != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Repair {
    Resize,
    Recreate,
}

enum Acquisition<T> {
    Ready(T, bool),
    Skip,
    Retry(Repair),
}

fn acquire<T>(
    mut attempt: impl FnMut(Option<Repair>) -> Result<Acquisition<T>, Failure>,
) -> Result<Option<(T, bool)>, Failure> {
    let mut repair = None;
    loop {
        match attempt(repair)? {
            Acquisition::Ready(texture, suboptimal) => return Ok(Some((texture, suboptimal))),
            Acquisition::Skip => return Ok(None),
            Acquisition::Retry(action) if repair.is_none() => repair = Some(action),
            Acquisition::Retry(action) => {
                return Err(Stage::Acquire.failed(format!(
                    "surface still requires {action:?} after {repair:?}"
                )));
            }
        }
    }
}

impl GpuBackend {
    fn new(
        display: OwnedDisplayHandle,
        params: &MasonryAppParams,
        window: &Window,
        factory: fn(DeviceHandle) -> Result<DynRenderer, Failure>,
        app_driver: &mut dyn AppDriver,
    ) -> Result<Self, Failure> {
        if wgpu::Instance::enabled_backend_features().is_empty() {
            return Err(Stage::Instance.failed("no WGPU backend compiled for this platform"));
        }
        let render_cx = RenderContext::new(display, params);
        let device = pollster::block_on(render_cx.create_device(window.handle.clone()))?;
        app_driver.on_wgpu_ready(&WgpuContext {
            instance: &render_cx.instance,
            adapter: &device.adapter,
            device: &device.device,
            queue: &device.queue,
        });
        let renderer = factory(device.clone())?;
        Ok(Self {
            render_cx,
            device,
            renderer,
            surfaces: HashMap::new(),
            #[cfg(target_os = "macos")]
            resized_window: None,
        })
    }

    #[cfg(target_os = "macos")]
    fn handle_resize_event(
        &mut self,
        id: HandleId,
        event: &WinitWindowEvent,
    ) -> Result<(), (HandleId, Failure)> {
        let (id, resizing) = match event {
            WinitWindowEvent::Resized(size) if drawable(*size) => {
                self.resized_window = Some(id);
                (id, true)
            }
            WinitWindowEvent::Resized(_)
            | WinitWindowEvent::RedrawRequested
            | WinitWindowEvent::Moved(_) => return Ok(()),
            _ => match self.resized_window.take() {
                Some(id) => (id, false),
                None => return Ok(()),
            },
        };
        if let Some(surface) = self.surfaces.get_mut(&id) {
            self.render_cx
                .on_window_resize_state_change(&self.device, surface, resizing)
                .map_err(|e| (id, e))?;
        }
        Ok(())
    }

    // --- MARK: RENDER
    fn render(
        &mut self,
        window: &Window,
        source: &mut dyn imaging::RenderSource,
    ) -> Result<Frame, Failure> {
        let id = window.handle.id();
        let cx = &self.render_cx;
        let device = &self.device;
        let mut size = window.render_root.size();
        let mut reconfigured = false;
        let acquired = acquire(|repair| {
            let mut mode = wgpu::PresentMode::AutoVsync;
            if let Some(repair) = repair {
                size = window.handle.inner_size();
                if !drawable(size) {
                    self.surfaces.remove(&id);
                    return Ok(Acquisition::Skip);
                }
                if repair == Repair::Recreate
                    && let Some(previous) = self.surfaces.remove(&id)
                {
                    mode = previous.config.present_mode;
                }
            }
            let surface = match self.surfaces.entry(id) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(cx.create_surface(
                        device,
                        window.handle.clone(),
                        size.width,
                        size.height,
                        mode,
                        window.transparent,
                    )?)
                }
                std::collections::hash_map::Entry::Occupied(entry) => {
                    let surface = entry.into_mut();
                    if surface.reconfigure
                        || repair == Some(Repair::Resize)
                        || surface.config.width != size.width
                        || surface.config.height != size.height
                    {
                        cx.resize_surface(device, surface, size.width, size.height)?;
                        reconfigured = surface.reconfigure;
                        surface.reconfigure = false;
                    }
                    surface
                }
            };
            #[cfg(target_os = "macos")]
            if self.resized_window == Some(id) {
                cx.on_window_resize_state_change(device, surface, true)?;
            }
            use wgpu::CurrentSurfaceTexture as Current;
            Ok(match surface.surface.get_current_texture() {
                Current::Success(texture) => Acquisition::Ready(texture, false),
                Current::Suboptimal(texture) => Acquisition::Ready(texture, true),
                Current::Timeout => {
                    // A quiet window may have no more input to trigger a paint.
                    // Give its last update one more chance, without spinning.
                    if !surface.retrying_timeout {
                        surface.retrying_timeout = true;
                        window.handle.request_redraw();
                    }
                    Acquisition::Skip
                }
                Current::Occluded => Acquisition::Skip,
                Current::Outdated => Acquisition::Retry(Repair::Resize),
                Current::Lost => Acquisition::Retry(Repair::Recreate),
                Current::Validation => {
                    return Err(Stage::Acquire.failed("surface validation failed"));
                }
            })
        })?;
        let Some((texture, suboptimal)) = acquired else {
            return Ok(Frame::Skipped);
        };
        let surface = self.surfaces.get_mut(&id).unwrap();
        // Reconfigure before the next acquisition, once this texture is gone.
        surface.retrying_timeout = false;
        surface.reconfigure = suboptimal;
        let target = &surface.intermediate;
        {
            let _render_span = tracing::info_span!("Rendering Masonry window").entered();
            let view = TextureViewTarget::new(&target.view, size.width, size.height);
            self.renderer
                .render_source_into_texture(source, view)
                .map_err(|e| Stage::Paint.failed(e))?;
        }
        Self::blit(device, target, &texture.texture);
        Self::present_surface(device, texture, &window.handle)?;
        // Request one follow-up for a usable but suboptimal texture. If the
        // replacement is also suboptimal, wait for a normal redraw.
        if suboptimal && !reconfigured {
            window.handle.request_redraw();
        }
        Ok(Frame::Presented)
    }

    fn blit(handle: &DeviceHandle, target: &BlitTarget, surface_texture: &wgpu::Texture) {
        let mut encoder = handle
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Surface Blit"),
            });
        target.blitter.copy(
            &mut encoder,
            &target.binding,
            &surface_texture.create_view(&wgpu::TextureViewDescriptor::default()),
        );
        handle.queue.submit([encoder.finish()]);
    }

    fn present_surface(
        handle: &DeviceHandle,
        surface_texture: wgpu::SurfaceTexture,
        window: &WindowHandle,
    ) -> Result<(), Failure> {
        window.pre_present_notify();
        handle.queue.present(surface_texture);
        let _render_poll_span =
            tracing::info_span!("Waiting for GPU to finish rendering").entered();
        handle
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| Stage::Poll.failed(e))?;
        Ok(())
    }
}

// TODO - Move to derived Debug impls
impl Debug for MasonryApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasonryApp")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl Debug for MasonryAppInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasonryAppInner")
            .field("is_suspended", &self.is_suspended)
            .field("event_loop_proxy", &self.event_loop_proxy)
            .field("window_id_to_handle_id", &self.window_id_to_handle_id)
            .field("windows", &self.windows)
            .field("last_anim", &self.last_anim)
            .field("signal_receiver", &self.signal_receiver)
            .field("signal_sender", &self.signal_sender)
            .field("default_properties", &self.default_properties)
            .field("exit", &self.exit)
            .field("new_windows", &self.new_windows)
            .field("need_first_frame", &self.need_first_frame)
            .finish_non_exhaustive()
    }
}

/// Runs the app to completion.
///
/// This is usually one of the last functions called in your main function.
#[cfg(feature = "imaging_vello")]
pub fn run(
    new_windows: Vec<NewWindow>,
    app_driver: impl AppDriver + 'static,
    default_properties: DefaultProperties,
) -> Result<(), EventLoopError> {
    MasonryApp::run(new_windows, app_driver, default_properties)
}

/// Runs the app with the provided event loop to completion.
pub fn run_with<
    Renderer: TextureRenderer<TextureTarget = TextureViewTarget> + 'static,
    Driver: AppDriver + 'static,
>(
    params: MasonryAppParams,
    // This is passed in mostly to allow configuring the Android app
    event_loop: EventLoop,
    new_windows: Vec<NewWindow>,
    app_driver: Driver,
    default_properties: DefaultProperties,
) -> Result<(), EventLoopError> {
    MasonryApp::run_with::<Renderer, Driver>(
        params,
        event_loop,
        new_windows,
        app_driver,
        default_properties,
    )
}

#[cfg(test)]
mod tests {
    use super::{Acquisition, Repair, Stage, acquire};

    #[test]
    fn acquisition_retries_once_before_paint() {
        for repair in [Repair::Resize, Repair::Recreate] {
            for succeed in [true, false] {
                let mut calls = Vec::new();
                let result = acquire(|action| {
                    calls.push(action);
                    Ok(if succeed && action.is_some() {
                        Acquisition::Ready(7, true)
                    } else {
                        Acquisition::Retry(repair)
                    })
                });
                assert_eq!(calls, [None, Some(repair)]);
                if succeed {
                    assert_eq!(result.unwrap(), Some((7, true)));
                } else {
                    assert_eq!(result.unwrap_err().stage, Stage::Acquire);
                }
            }
        }
        assert_eq!(acquire::<()>(|_| Ok(Acquisition::Skip)).unwrap(), None);
        assert_eq!(
            acquire::<()>(|_| Err(Stage::Acquire.failed("validation")))
                .unwrap_err()
                .stage,
            Stage::Acquire
        );
    }
}
