// Copyright 2024 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

use std::fmt::Debug;

use masonry_core::app::RenderRoot;
use masonry_core::core::{ErasedAction, Handled, TextEvent, WidgetId};
use masonry_core::kurbo::Rect;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;

use crate::window::{NewWindow, Window, WindowId};
use crate::{Clipboard, MasonryAppInner};

/// Context for the [`AppDriver`] trait.
#[derive(Debug)]
pub struct DriverCtx<'a> {
    state: &'a mut MasonryAppInner,
    event_loop: &'a ActiveEventLoop,
}

impl<'a> DriverCtx<'a> {
    pub(crate) fn new(state: &'a mut MasonryAppInner, event_loop: &'a ActiveEventLoop) -> Self {
        Self { state, event_loop }
    }
}

// TODO - Inline into AppDriver::on_wgpu_ready
/// Access to Masonry's WGPU device state.
///
/// This is provided via [`AppDriver::on_wgpu_ready`] so applications can create GPU resources
/// (textures, pipelines, etc.) using the same `Device`/`Queue` as Masonry.
#[derive(Debug)]
pub struct WgpuContext<'a> {
    /// The WGPU instance used by Masonry.
    pub instance: &'a wgpu::Instance,
    /// The WGPU adapter used to create the device.
    pub adapter: &'a wgpu::Adapter,
    /// The shared WGPU device.
    pub device: &'a wgpu::Device,
    /// The shared WGPU queue.
    pub queue: &'a wgpu::Queue,
}

// TODO - Move to other file or remove.
/// Strategy for selecting `wgpu::Limits` when requesting the WGPU device.
#[derive(Clone, Debug, Default)]
pub enum WgpuLimits {
    /// Use `wgpu::Limits::default()`.
    #[default]
    Default,
    /// Use `adapter.limits()` (maximum supported by the selected adapter).
    Adapter,
    /// Use the provided limits.
    Custom(Box<wgpu::Limits>),
}

/// A trait for defining how your app interacts with the Masonry widget tree.
///
/// When launching your app with [`crate::run_with`], you need to provide
/// a type that implements this trait.
#[expect(unused_variables, reason = "Default impls doesn't use arguments")]
pub trait AppDriver {
    /// A hook which will be executed when a widget emits an `action`.
    ///
    /// This action is type-erased, and the type of action emitted will depend on.
    /// Each widget should document which types of action it might emit.
    fn on_action(
        &mut self,
        window_id: WindowId,
        ctx: &mut DriverCtx<'_>,
        widget_id: WidgetId,
        action: ErasedAction,
    );

    /// A hook which will be executed after a wake up is requested by a proxy.
    ///
    /// This is called when the winit event loop gets a
    /// [`MasonryUserEvent::WakeUp`](crate::MasonryUserEvent::WakeUp) event.
    fn on_wake_up(&mut self, ctx: &mut DriverCtx<'_>) {}

    /// Inspect keyboard (including synthetic keys), IME, focus, modifier and
    /// pointer events before widget dispatch and clipboard shortcuts.
    ///
    /// The event is borrowed directly from Winit. Positions are physical and
    /// `scale_factor` is the receiving window's current scale. Returning
    /// [`Handled::Yes`] suppresses widget dispatch for this event. The driver
    /// may close the receiving window. Lifecycle events bypass this hook.
    fn on_native_input(
        &mut self,
        window_id: WindowId,
        ctx: &mut DriverCtx<'_>,
        event: &WindowEvent,
        scale_factor: f64,
    ) -> Handled {
        Handled::No
    }

    /// Request native IME for an application-managed caret in logical window
    /// coordinates. Return `None` to leave IME management to the widget tree.
    /// Masonry refreshes the area after processing events and rendering.
    fn ime_cursor_area(&self, window_id: WindowId) -> Option<Rect> {
        None
    }

    /// A hook which will be executed for text events that aren't handled by a widget.
    fn on_root_text_event(
        &mut self,
        window_id: WindowId,
        ctx: &mut DriverCtx<'_>,
        event: TextEvent,
    ) {
    }

    /// Called before renderer creation by default, once the WGPU device exists.
    ///
    /// With CPU fallback enabled by policy, this is called after the renderer
    /// and first drawable surface are ready. Zero-sized windows defer setup.
    /// Explicit CPU selection and initial setup failures skip this callback.
    /// Use [`MasonryAppParams::with_on_cpu_fallback`] to retire GPU resources if a
    /// subsequent operation switches all windows to software presentation.
    /// Under either fallback policy, leave the device-loss callback installed
    /// by Masonry in place so that it can recover from an unexpected loss.
    ///
    /// [`MasonryAppParams::with_on_cpu_fallback`]: crate::MasonryAppParams::with_on_cpu_fallback
    fn on_wgpu_ready(&mut self, _wgpu: &WgpuContext<'_>) {}

    /// A hook called the first time at least one window is opened by Winit.
    ///
    /// It runs before the first frame, and after [`Self::on_wgpu_ready()`] unless
    /// that waits for a drawable window or software presentation skips it.
    fn on_first_windows_created(&mut self, window_ids: Vec<WindowId>, ctx: &mut DriverCtx<'_>) {}

    // TODO - Add on_window_created

    /// A hook called when a user has requested to close a window.
    fn on_close_window_requested(&mut self, window_id: WindowId, ctx: &mut DriverCtx<'_>) {
        ctx.exit();
    }
}

impl DriverCtx<'_> {
    /// Get a shared handle to the application's clipboard.
    pub fn clipboard(&self) -> Clipboard {
        self.state.clipboard.clone()
    }

    // TODO - Add method to create timer

    /// Access the [`RenderRoot`] of the given window.
    ///
    /// # Panics
    ///
    /// Panics if the window cannot be found.
    pub fn render_root(&mut self, window_id: WindowId) -> &mut RenderRoot {
        &mut self.window(window_id).render_root
    }

    /// Access the [`Window`] state of the given window.
    ///
    /// # Panics
    ///
    /// Panics if the window cannot be found.
    pub fn window(&mut self, window_id: WindowId) -> &mut Window {
        self.state.window_mut(window_id)
    }

    /// Creates a new window.
    ///
    /// # Panics
    ///
    /// Panics if the window id is already used by another window.
    pub fn create_window(&mut self, new_window: NewWindow) {
        // TODO - Defer calling this method.
        self.state.create_window(self.event_loop, new_window);
    }

    /// Closes the given window.
    ///
    /// # Panics
    ///
    /// Panics if the window cannot be found.
    pub fn close_window(&mut self, window_id: WindowId) {
        self.state.close_window(window_id);
    }

    /// Exits the application (stops the event loop).
    pub fn exit(&mut self) {
        self.state.exit = true;
    }
}
