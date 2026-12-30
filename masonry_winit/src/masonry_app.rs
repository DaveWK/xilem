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
#[cfg(target_os = "linux")]
use crate::split_surface::Splits;
use crate::vello_util::{BlitTarget, DeviceHandle, RenderContext, RenderSurface};
use crate::window::{NewWindow, Window, WindowCommand, WindowId};
use crate::winit_types::{Recovery, RecoveryEvent, WakeUpEvent};
use crate::{
    AppDriver, Clipboard, ClipboardError, ClipboardKind, ClipboardProvider, DriverCtx, EventLoop,
    EventLoopProxy, MasonryUserEvent, RenderError, WgpuContext, WgpuLimits,
    masonry_resize_direction_to_winit,
};

pub(crate) type DynRenderer = Box<dyn TextureRenderer<TextureTarget = TextureViewTarget>>;

mod lifecycle;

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
type FallbackCallback = Box<dyn FnOnce(&RenderError)>;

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

    /// How to choose between WGPU and software presentation.
    pub renderer_policy: RendererPolicy,

    /// The alpha encoding written by the texture renderer.
    pub renderer_alpha_type: ImageAlphaType,

    /// Whether the texture renderer may draw directly into surface images.
    pub direct_surface_rendering: bool,

    /// When windows may draw into two surfaces.
    pub split_surface: SplitSurface,

    clipboard_factory: Option<ClipboardFactory>,
    on_cpu_fallback: Option<FallbackCallback>,
}

/// Chooses a renderer for all native windows in a [`MasonryApp`].
///
/// Enabling the `cpu` Cargo feature makes software presentation available.
/// Applications still use their original texture renderer unless they explicitly
/// choose another policy or run with `MASONRY_FORCE_CPU=1` for diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RendererPolicy {
    /// Use the configured WGPU texture renderer, including software adapters.
    #[default]
    Gpu,
    /// Try the configured texture renderer, including software WGPU adapters.
    /// Permanently switch all windows to CPU if setup, surface recovery or
    /// GPU submission fails, or WGPU reports unexpected device loss.
    /// Requires the `cpu` feature on a native platform.
    GpuOrCpu,
    /// Use only a compatible integrated or discrete GPU. If none is available,
    /// start on CPU. Otherwise use the same recovery as [`Self::GpuOrCpu`].
    /// Requires the `cpu` feature on a native platform.
    HardwareOrCpu,
    /// Never initialize WGPU, and present opaque windows drawn by Vello CPU.
    /// Requires the `cpu` feature on a native platform.
    Cpu,
}

impl RendererPolicy {
    fn recover(self) -> bool {
        matches!(self, Self::GpuOrCpu | Self::HardwareOrCpu)
    }

    fn can_start(self, size: PhysicalSize<u32>) -> bool {
        !self.recover() || drawable(size)
    }

    /// Whether this build can follow the policy.
    ///
    /// All policies other than [`Self::Gpu`] require the `cpu` feature on a
    /// native platform.
    pub fn is_supported(self) -> bool {
        self == Self::Gpu || cfg!(all(feature = "cpu", not(target_arch = "wasm32")))
    }

    fn effective(self, force_cpu: Option<&std::ffi::OsStr>) -> Self {
        if Self::Cpu.is_supported() && force_cpu == Some(std::ffi::OsStr::new("1")) {
            Self::Cpu
        } else {
            self
        }
    }
}

/// Chooses when a window may draw into two surfaces instead of one.
///
/// Some GPUs stop compressing surfaces above a certain size. Two smaller
/// surfaces stay compressed, which makes large windows cheaper to draw. The
/// window still looks and behaves like a single one.
///
/// While a window has two surfaces, they always use [`wgpu::PresentMode::Mailbox`].
/// A mode from [`MasonryApp::set_present_mode`] applies once it returns to one.
///
/// This only has an effect on Linux with Wayland, and only together with
/// [`MasonryAppParams::with_direct_surface_rendering`]. Everywhere else, windows
/// always use one surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SplitSurface {
    /// Always use one surface.
    #[default]
    Off,
    /// Use two surfaces if that lets the GPU compress a window that is too
    /// large to be compressed as a whole.
    Auto,
    /// Use two surfaces at any window size, even if the GPU gains nothing.
    ///
    /// This is meant for tests. Fullscreen windows and windows that cannot be
    /// split, for example because they are blurred, still use one surface.
    Force,
}

enum Backend<G = GpuBackend> {
    Pending,
    Gpu(Box<G>),
    #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
    Cpu(Box<crate::cpu::CpuBackend>),
}

impl Backend {
    fn remove_surface(&mut self, id: HandleId) {
        match self {
            Self::Pending => {}
            Self::Gpu(gpu) => gpu.remove_surface(id),
            #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
            Self::Cpu(cpu) => cpu.remove_surface(id),
        }
    }
}

pub(crate) struct GpuBackend {
    render_cx: RenderContext,
    device: DeviceHandle,
    renderer: DynRenderer,
    // Fields drop in order. A second surface has to go before the first one.
    #[cfg(target_os = "linux")]
    splits: Splits,
    surfaces: HashMap<HandleId, RenderSurface>,
    #[cfg(target_os = "macos")]
    resized_window: Option<HandleId>,
}

fn request_cpu_frame(proxy: &EventLoopProxy, window: &Window) {
    // On Wayland, a failed present after pre_present_notify can leave Winit
    // waiting for a frame callback that was never committed. Give the software
    // surface one chance to commit, even if RedrawRequested never arrives.
    let _ = proxy.send_event(Recovery::FirstCpuFrame(window.id, window.handle.id()).into());
}

fn notify_fallback(
    proxy: Option<&EventLoopProxy>,
    callback: &mut Option<FallbackCallback>,
    windows: &HashMap<HandleId, Window>,
    error: &RenderError,
) {
    if let Some(callback) = callback.take() {
        callback(error);
    }
    // Suspend forbids surface use. Resume will issue both wakeups.
    if let Some(proxy) = proxy {
        for window in windows.values() {
            window.handle.request_redraw();
            request_cpu_frame(proxy, window);
        }
    }
}

pub(crate) struct MasonryAppInner {
    init_params: MasonryAppParams,

    /// The event loop is suspended when the app is e.g. in the background on Android.
    /// We aren't allowed to have any `Surface`s, and we also don't expect to receive any events.
    /// See [`ApplicationHandler::suspended()`] for details.
    is_suspended: bool,
    display: OwnedDisplayHandle,
    backend: Backend,
    renderer_factory: fn(DeviceHandle) -> Result<DynRenderer, Failure>,
    on_cpu_fallback: Option<FallbackCallback>,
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
        mut params: MasonryAppParams,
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
        assert!(
            params.renderer_policy.is_supported(),
            "{:?} requires the `cpu` feature on a native platform",
            params.renderer_policy
        );

        let (signal_sender, signal_receiver) = mpsc::channel::<(WindowId, RenderRootSignal)>();

        let on_cpu_fallback = params.on_cpu_fallback.take();
        // An injected factory must never cause a connection to an unrelated system clipboard. It
        // replaces this clipboard once the first windows exist.
        let clipboard = if params.clipboard_factory.is_some() {
            Clipboard::in_memory()
        } else {
            Clipboard::new(SystemClipboard::new(display.clone()))
        };
        let inner = MasonryAppInner {
            init_params: params,
            is_suspended: true,
            display,
            backend: Backend::Pending,
            renderer_factory: |handle| {
                let renderer = Renderer::create(handle.adapter, handle.device, handle.queue)
                    .map_err(|e| Stage::Renderer.failed(e))?;
                Ok(Box::new(renderer))
            },
            on_cpu_fallback,
            event_loop_proxy,
            #[cfg(feature = "tracy")]
            frame: None,
            signal_receiver,

            last_anim: None,
            window_id_to_handle_id: HashMap::new(),
            windows: HashMap::new(),
            clipboard,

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
    /// The hint applies to all windows sharing the device. It has no effect
    /// on the CPU renderer and does not impose a hard memory limit.
    /// The default is [`wgpu::MemoryHints::default`].
    pub fn with_memory_hints(mut self, hints: wgpu::MemoryHints) -> Self {
        self.memory_hints = hints;
        self
    }

    /// Select the renderer for all windows.
    ///
    /// # Panics
    ///
    /// [`MasonryApp::new`] panics if this build doesn't support the policy.
    /// See [`RendererPolicy::is_supported`].
    pub fn with_renderer_policy(mut self, policy: RendererPolicy) -> Self {
        self.renderer_policy = policy;
        self
    }

    /// Specify the alpha encoding written by the GPU texture renderer.
    ///
    /// The default is [`ImageAlphaType::Alpha`] (straight RGBA), as written
    /// by classic Vello. Renderers writing premultiplied RGBA should select
    /// [`ImageAlphaType::AlphaPremultiplied`] to avoid multiplying RGB twice.
    /// This describes the shared renderer, independent of each window's
    /// transparency request. Software presentation is unaffected.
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

    /// Allow rendering directly into compatible surface images.
    ///
    /// By default Masonry supplies an intermediate texture. Enable this only
    /// for renderers that can overwrite an entire single-sample
    /// [`wgpu::TextureFormat::Rgba8Unorm`] view with only
    /// [`wgpu::TextureUsages::RENDER_ATTACHMENT`] usage. They must submit
    /// their work before returning and must not retain the view. Classic
    /// Vello needs a storage texture and must leave this disabled.
    ///
    /// Opting in moves surface acquisition before rendering, including
    /// under the recovery policies. Masonry still uses an intermediate
    /// texture if the surface requires format or alpha conversion. Set
    /// [`Self::with_renderer_alpha_type`] to match the renderer's output.
    /// Software rendering is unaffected.
    pub fn with_direct_surface_rendering(mut self, enabled: bool) -> Self {
        self.direct_surface_rendering = enabled;
        self
    }

    /// Allow large windows to draw into two surfaces.
    ///
    /// The default is [`SplitSurface::Off`]. Other modes only have an effect
    /// on Linux with Wayland. They also need a renderer that can draw one
    /// scene into several textures, and direct rendering enabled with
    /// [`Self::with_direct_surface_rendering`]. Software rendering is
    /// unaffected.
    pub fn with_split_surface(mut self, mode: SplitSurface) -> Self {
        self.split_surface = mode;
        self
    }

    /// Install a clipboard for all windows.
    ///
    /// The factory receives the event loop's owned display once the first
    /// windows exist. On failure, reads and writes return the factory error.
    ///
    /// By default, Masonry uses the system clipboard, and the primary selection
    /// on X11 and Wayland.
    pub fn with_clipboard_factory(
        mut self,
        factory: impl FnOnce(OwnedDisplayHandle) -> Result<Box<dyn ClipboardProvider>, ClipboardError>
        + 'static,
    ) -> Self {
        self.clipboard_factory = Some(Box::new(factory));
        self
    }

    /// Register a one-shot notification for an automatic switch to CPU.
    ///
    /// The callback runs synchronously after Masonry releases the GPU backend
    /// and before the first CPU paint. It can retire resources created in
    /// [`AppDriver::on_wgpu_ready`]. It also runs for startup failures, but
    /// never for an explicit CPU selection.
    pub fn with_on_cpu_fallback(mut self, callback: impl FnOnce(&RenderError) + 'static) -> Self {
        self.on_cpu_fallback = Some(Box::new(callback));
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
            .field("renderer_policy", &self.renderer_policy)
            .field("renderer_alpha_type", &self.renderer_alpha_type)
            .field("direct_surface_rendering", &self.direct_surface_rendering)
            .field("split_surface", &self.split_surface)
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
            renderer_policy: RendererPolicy::default(),
            renderer_alpha_type: ImageAlphaType::Alpha,
            direct_surface_rendering: false,
            split_surface: SplitSurface::default(),
            clipboard_factory: None,
            on_cpu_fallback: None,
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
            #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
            if matches!(self.inner.backend, Backend::Cpu(_)) {
                request_cpu_frame(&self.inner.event_loop_proxy, window);
            }
        }

        // Create new windows.
        for new_window in std::mem::take(&mut self.inner.new_windows) {
            self.inner.create_window(event_loop, new_window);
        }

        if let Some(factory) = self.inner.init_params.clipboard_factory.take() {
            self.inner.clipboard = Clipboard::connect(self.inner.display.clone(), factory);
        }

        self.inner.init_renderer(&mut *self.app_driver);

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
        match &mut self.inner.backend {
            Backend::Pending => {}
            Backend::Gpu(gpu) => gpu.clear_surfaces(),
            #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
            Backend::Cpu(cpu) => cpu.suspend(),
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
        if let Backend::Gpu(gpu) = &mut self.inner.backend
            && let Err((id, failure)) = gpu.handle_resize_event(handle_id, &event)
        {
            self.inner
                .gpu_failed(failure.at(self.inner.windows[&id].id));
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
                // A split window may have waited for this input to end. Nothing
                // else has to draw it, so it needs a redraw to stop.
                #[cfg(target_os = "linux")]
                if let Backend::Gpu(gpu) = &self.inner.backend
                    && gpu.splits.input_released(handle_id)
                    && let Some(window) = self.inner.windows.get(&handle_id)
                {
                    window.handle.request_redraw();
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
                    self.inner.backend.remove_surface(handle_id);
                } else {
                    self.inner.init_renderer(&mut *self.app_driver);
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
            // Recovery must run even during suspension.
            MasonryUserEvent::Recovery(RecoveryEvent(event)) => {
                if !self.inner.recover(event) {
                    return;
                }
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
        // An application can start without a window and open its first one at any time.
        if !self.inner.started && !self.inner.is_suspended && !self.inner.windows.is_empty() {
            self.inner.started = true;
            self.inner.init_renderer(&mut *self.app_driver);
            let window_ids = self.inner.windows.values().map(|w| w.id).collect();
            self.app_driver.on_first_windows_created(
                window_ids,
                &mut DriverCtx::new(&mut self.inner, event_loop),
            );
        }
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
    /// With [`MasonryAppParams::with_clipboard_factory`], the clipboard is
    /// empty until the first windows are created.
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
    /// This affects what users commonly know as "VSync". Ignored in CPU mode
    /// and while the window has no surface.
    ///
    /// A window that is split into two surfaces always uses
    /// [`wgpu::PresentMode::Mailbox`]. A mode that is set meanwhile takes effect
    /// when the window returns to one surface. See [`SplitSurface`].
    ///
    /// # Panics
    ///
    /// If the window doesn't exist.
    pub fn set_present_mode(&mut self, window_id: WindowId, present_mode: wgpu::PresentMode) {
        let handle_id = self.inner.get_handle_id(window_id);
        let Backend::Gpu(gpu) = &mut self.inner.backend else {
            return;
        };
        let Some(surface) = gpu.surfaces.get_mut(&handle_id) else {
            return;
        };
        // A split window uses its own mode, and returns to this one later.
        #[cfg(target_os = "linux")]
        if surface.kept_mode.replace(present_mode) {
            return;
        }
        if let Err(failure) = gpu
            .render_cx
            .set_present_mode(&gpu.device, surface, present_mode)
        {
            self.inner.gpu_failed(failure.at(window_id));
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
        if !matches!(self.backend, Backend::Pending) {
            return;
        }
        let policy = self
            .init_params
            .renderer_policy
            .effective(std::env::var_os("MASONRY_FORCE_CPU").as_deref());
        // With recovery enabled, a device isn't ready until a real surface has
        // been configured. A zero-sized first window must wait for a resize.
        let Some(window) = self
            .windows
            .values()
            .find(|window| policy.can_start(window.render_root.size()))
        else {
            return;
        };
        self.backend.start(
            policy,
            window.id,
            || {
                GpuBackend::new(
                    self.display.clone(),
                    &self.init_params,
                    policy,
                    window,
                    self.renderer_factory,
                    &self.event_loop_proxy,
                    app_driver,
                )
            },
            |error| {
                notify_fallback(
                    Some(&self.event_loop_proxy),
                    &mut self.on_cpu_fallback,
                    &self.windows,
                    error,
                );
            },
        );
    }

    fn gpu_failed(&mut self, error: RenderError) {
        self.backend
            .recover(self.init_params.renderer_policy, error, |error| {
                notify_fallback(
                    (!self.is_suspended).then_some(&self.event_loop_proxy),
                    &mut self.on_cpu_fallback,
                    &self.windows,
                    error,
                );
            });
    }

    /// Handle a private wakeup. Returns whether a frame was drawn.
    fn recover(&mut self, event: Recovery) -> bool {
        match event {
            Recovery::FirstCpuFrame(window_id, handle) => {
                if self.is_suspended || self.window_id_to_handle_id.get(&window_id) != Some(&handle)
                {
                    return false;
                }
                #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
                if let Backend::Cpu(cpu) = &self.backend
                    && !cpu.has_surface(handle)
                {
                    self.redraw_window(handle);
                    return true;
                }
            }
            // This device is shared. Its original window may have closed
            // while the wakeup was in flight.
            Recovery::DeviceLost(window_id, event) => {
                if let Backend::Gpu(gpu) = &self.backend
                    && let Some(loss) = &gpu.render_cx.loss
                    && loss.matches(&event)
                    && let Err(failure) = loss.check()
                {
                    self.gpu_failed(failure.at(window_id));
                }
            }
        }
        false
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
        let title = new_window.attributes.title.clone();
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

        window.render_root.set_title(&title);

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
        self.backend.remove_surface(window_id);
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
                    window.set_title(&title);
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
            self.backend.remove_surface(handle_id);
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
        let result = self.backend.present(
            self.init_params.renderer_policy,
            window.id,
            &mut paint,
            |gpu, source| gpu.render(window, source),
            #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
            |cpu, source| cpu.render(&self.display, &window.handle, size, source),
            |error| {
                notify_fallback(
                    Some(&self.event_loop_proxy),
                    &mut self.on_cpu_fallback,
                    &self.windows,
                    error,
                );
            },
        );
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

// By default the application sees the device before its renderer is created.
// A policy that can fall back only publishes a device that is known to work.
fn finish_setup<R, S>(
    policy: RendererPolicy,
    ready: impl FnOnce(),
    renderer: impl FnOnce() -> Result<R, Failure>,
    configure: impl FnOnce() -> Result<S, Failure>,
) -> Result<(R, Option<S>), Failure> {
    if policy.recover() {
        let renderer = renderer()?;
        let surface = configure()?;
        ready();
        Ok((renderer, Some(surface)))
    } else {
        // The surface was only needed to select an adapter. Release it before
        // exposing the device to application code.
        drop(configure);
        ready();
        Ok((renderer()?, None))
    }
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

// On an invalid device wgpu-core 30 can reject discard before clearing
// the acquired texture. Keep a texture handle (never a second SurfaceTexture)
// until discard or present has run. Texture::destroy then detaches any
// remaining native image and Vulkan semaphore references before unconfigure.
// Even present can silently reject an invalid device. On a normal present
// or discard the native image has already been taken and destroy is a no-op.
#[derive(Default)]
pub(crate) struct AcquiredImage(Option<wgpu::Texture>);

impl AcquiredImage {
    pub(crate) fn track(&mut self, current: &wgpu::CurrentSurfaceTexture) {
        use wgpu::CurrentSurfaceTexture as Current;
        if let Current::Success(frame) | Current::Suboptimal(frame) = current {
            self.0 = Some(frame.texture.clone());
        }
    }
}

impl Drop for AcquiredImage {
    fn drop(&mut self) {
        if let Some(texture) = &self.0 {
            texture.destroy();
        }
    }
}

impl GpuBackend {
    fn new(
        display: OwnedDisplayHandle,
        params: &MasonryAppParams,
        policy: RendererPolicy,
        window: &Window,
        factory: fn(DeviceHandle) -> Result<DynRenderer, Failure>,
        proxy: &EventLoopProxy,
        app_driver: &mut dyn AppDriver,
    ) -> Result<Self, Failure> {
        if wgpu::Instance::enabled_backend_features().is_empty() {
            return Err(Stage::Instance.failed("no WGPU backend compiled for this platform"));
        }
        let render_cx = RenderContext::new(display, params, policy.recover());
        let (device, surface) = pollster::block_on(render_cx.create_device(
            window.handle.clone(),
            policy == RendererPolicy::HardwareOrCpu,
        ))?;
        if let Some(loss) = &render_cx.loss {
            let proxy = proxy.clone();
            device
                .device
                .set_device_lost_callback(loss.callback(window.id, move |event| {
                    // Shutdown may have closed the event loop already.
                    let _ = proxy.send_event(event);
                }));
        }
        let size = window.render_root.size();
        let (renderer, initial) = finish_setup(
            policy,
            || {
                app_driver.on_wgpu_ready(&WgpuContext {
                    instance: &render_cx.instance,
                    adapter: &device.adapter,
                    device: &device.device,
                    queue: &device.queue,
                });
            },
            || render_cx.checked(&device.device, Stage::Renderer, || factory(device.clone()))?,
            || {
                render_cx.create_render_surface(
                    &device,
                    surface,
                    size.width,
                    size.height,
                    wgpu::PresentMode::AutoVsync,
                    window.transparent,
                )
            },
        )?;
        let mut surfaces = HashMap::new();
        if let Some(surface) = initial {
            surfaces.insert(window.handle.id(), surface);
        }
        Ok(Self {
            render_cx,
            device,
            renderer,
            #[cfg(target_os = "linux")]
            splits: Splits::default(),
            surfaces,
            #[cfg(target_os = "macos")]
            resized_window: None,
        })
    }

    fn remove_surface(&mut self, id: HandleId) {
        #[cfg(target_os = "linux")]
        self.splits.remove(id);
        self.surfaces.remove(&id);
    }

    fn clear_surfaces(&mut self) {
        #[cfg(target_os = "linux")]
        self.splits.clear();
        self.surfaces.clear();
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
        source: &mut Option<&mut dyn imaging::RenderSource>,
    ) -> Result<Frame, Failure> {
        #[cfg(target_os = "linux")]
        if self.render_cx.split_surface() != SplitSurface::Off {
            if let Some(frame) = self.splits.render(
                &self.render_cx,
                &self.device,
                &mut self.renderer,
                &mut self.surfaces,
                window,
                source,
            )? {
                return Ok(frame);
            }
            let result = self.render_whole(window, source);
            self.splits.drawn_whole(window, &result);
            return result;
        }
        self.render_whole(window, source)
    }

    /// Draw the window into its ordinary surface.
    fn render_whole(
        &mut self,
        window: &Window,
        source: &mut Option<&mut dyn imaging::RenderSource>,
    ) -> Result<Frame, Failure> {
        let id = window.handle.id();
        let cx = &self.render_cx;
        let device = &self.device;
        let mut size = window.render_root.size();
        let mut reconfigured = false;
        let mut cleanup = AcquiredImage::default();
        let mut rendered = None;
        let mut paint = |view: &wgpu::TextureView| -> Result<(), Failure> {
            let texture = view.texture();
            let target = TextureViewTarget::new(view, texture.width(), texture.height());
            let source = source
                .take()
                .ok_or_else(|| Stage::Paint.failed("frame source already consumed"))?;
            let _render_span = tracing::info_span!("Rendering Masonry window").entered();
            cx.checked(&device.device, Stage::Submit, || {
                self.renderer.render_source_into_texture(source, target)
            })?
            .map_err(|e| Stage::Paint.failed(e))
        };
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
            // A bounded repair can replace the surface and its intermediate
            // texture. Retain a prepainted view rather than replaying the source.
            if cx.paint_before_acquire() && rendered.is_none() {
                let target = surface.intermediate.as_ref().expect("offscreen renderer");
                paint(&target.view)?;
                rendered = Some(target.view.clone());
            }
            #[cfg(all(target_os = "linux", feature = "split_surface_faults"))]
            if self.splits.stop_fails(id) {
                return Ok(Acquisition::Skip);
            }
            use wgpu::CurrentSurfaceTexture as Current;
            let texture = cx.checked(&device.device, Stage::Acquire, || {
                let current = surface.surface.get_current_texture();
                if cx.loss.is_some() {
                    cleanup.track(&current);
                }
                current
            })?;
            Ok(match texture {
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
        if let Some(target) = &surface.intermediate {
            let view = if let Some(view) = &rendered {
                view
            } else {
                paint(&target.view)?;
                &target.view
            };
            Self::blit(cx, device, target, view, &texture.texture)?;
        } else {
            let view = cx.checked(&device.device, Stage::Target, || {
                texture
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default())
            })?;
            paint(&view)?;
        }
        Self::present_surface(cx, device, texture, &window.handle)?;
        // Request one follow-up for a usable but suboptimal texture. If the
        // replacement is also suboptimal, wait for a normal redraw.
        if suboptimal && !reconfigured {
            window.handle.request_redraw();
        }
        Ok(Frame::Presented)
    }

    fn blit(
        cx: &RenderContext,
        handle: &DeviceHandle,
        target: &BlitTarget,
        view: &wgpu::TextureView,
        surface_texture: &wgpu::Texture,
    ) -> Result<(), Failure> {
        let device = &handle.device;
        cx.checked(device, Stage::Submit, || {
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Surface Blit"),
            });
            // Surface repair can replace the pipeline and its implicit bind group
            // layout after painting. Bind the saved frame to the new pipeline only
            // in that case, keeping the usual frame allocation-free.
            let repaired;
            let binding = if view == &target.view {
                &target.binding
            } else {
                repaired = target.blitter.bind(device, view);
                &repaired
            };
            target.blitter.copy(
                &mut encoder,
                binding,
                &surface_texture.create_view(&wgpu::TextureViewDescriptor::default()),
            );
            handle.queue.submit([encoder.finish()]);
        })
    }

    pub(crate) fn present_surface(
        cx: &RenderContext,
        handle: &DeviceHandle,
        surface_texture: wgpu::SurfaceTexture,
        window: &WindowHandle,
    ) -> Result<(), Failure> {
        let device = &handle.device;
        cx.checked(device, Stage::Present, || {
            window.pre_present_notify();
            handle.queue.present(surface_texture);
        })?;
        // WGPU can make a device error fatal inside poll. Recovery relies
        // on submission and the loss callback instead of an explicit wait.
        if cx.loss.is_none() {
            let _render_poll_span =
                tracing::info_span!("Waiting for GPU to finish rendering").entered();
            device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(|e| Stage::Poll.failed(e))?;
        }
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
            .field("policy", &self.init_params.renderer_policy)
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
    use super::{RendererPolicy, Stage, finish_setup};
    use std::cell::RefCell;

    #[test]
    fn publication_order_and_failed_setup() {
        for (policy, failure, expected) in [
            (RendererPolicy::Gpu, None, "ready renderer "),
            (RendererPolicy::GpuOrCpu, None, "renderer configure ready "),
            (RendererPolicy::GpuOrCpu, Some(Stage::Renderer), "renderer "),
            (
                RendererPolicy::GpuOrCpu,
                Some(Stage::Configure),
                "renderer configure ",
            ),
        ] {
            let calls = RefCell::new(String::new());
            let step = |name, stage: Stage| {
                calls.borrow_mut().push_str(name);
                if failure == Some(stage) {
                    Err(stage.failed("injected"))
                } else {
                    Ok(())
                }
            };
            let result = finish_setup(
                policy,
                || calls.borrow_mut().push_str("ready "),
                || step("renderer ", Stage::Renderer),
                || step("configure ", Stage::Configure),
            );
            assert_eq!(result.err().map(|error| error.stage), failure);
            assert_eq!(calls.into_inner(), expected);
        }
    }

    #[test]
    fn acquisition_retries_once_before_paint() {
        use super::{Acquisition, Repair, acquire};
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

    #[test]
    fn only_recovery_waits_for_a_drawable_surface() {
        for size in [(0, 0), (1, 0), (0, 1)] {
            assert!(RendererPolicy::Gpu.can_start(size.into()));
            assert!(RendererPolicy::Cpu.can_start(size.into()));
            for policy in [RendererPolicy::GpuOrCpu, RendererPolicy::HardwareOrCpu] {
                assert!(!policy.can_start(size.into()));
                assert!(policy.can_start((1, 1).into()));
            }
        }
    }

    #[test]
    fn software_presentation_is_explicit() {
        let policy = RendererPolicy::default();
        assert_eq!(policy.effective(None), RendererPolicy::Gpu);
        assert_eq!(policy.effective(Some("0".as_ref())), RendererPolicy::Gpu);
        let forced = policy.effective(Some("1".as_ref()));
        assert_eq!(
            forced == RendererPolicy::Cpu,
            RendererPolicy::Cpu.is_supported()
        );
    }
}

#[cfg(all(test, feature = "cpu", feature = "imaging_vello", target_os = "linux"))]
mod x11_tests;
