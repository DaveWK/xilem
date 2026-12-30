// Copyright 2025 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

// After you edit the crate's doc comment, run this command, then check README.md for any missing links
// cargo rdme --workspace-project=masonry_winit

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/linebender/xilem/main/docs/assets/masonry-logo.svg"
)]

//! This is the [Winit][winit] backend for the [Masonry][] GUI framework.
//!
//! See [Masonry's documentation][] for more details, examples and resources.
//!
//! # Example
//!
//! ```rust
//! use masonry::core::{ErasedAction, Widget, WidgetId, WidgetPod};
//! use masonry::dpi::LogicalSize;
//! use masonry::theme::default_property_set;
//! use masonry_winit::{AppDriver, DriverCtx, NewWindow, WindowId};
//! use masonry_winit::winit::window::Window;
//!
//! struct Driver {
//!     // ...
//! }
//!
//! impl AppDriver for Driver {
//!     fn on_action(
//!         &mut self,
//!         window_id: WindowId,
//!         ctx: &mut DriverCtx<'_>,
//!         widget_id: WidgetId,
//!         action: ErasedAction,
//!     ) {
//!         // ...
//!     }
//! }
//!
//! fn main() {
//!     let main_widget = {
//!         // ...
//!         # masonry::widgets::Label::new("hello")
//!     };
//!
//!     let window_size = LogicalSize::new(400.0, 400.0);
//!     let window_attributes = Window::default_attributes()
//!         .with_title("My Masonry App")
//!         .with_resizable(true)
//!         .with_min_inner_size(window_size);
//!
//!     let driver = Driver {
//!         // ...
//!     };
//!     # return;
//!     # #[cfg(feature = "imaging_vello")]
//!     masonry_winit::run(
//!         vec![NewWindow::new(
//!             window_attributes,
//!             main_widget.prepare().erased(),
//!         )],
//!         driver,
//!         default_property_set(),
//!     )
//!     .unwrap();
//! }
//! ```
//!
//! (See the Masonry documentation for more detailed examples.)
//!
//! # Native presentation
//!
//! The default policy uses the texture renderer supplied to `MasonryApp::new` or `run_with`.
//! The optional `cpu` feature adds native software presentation without changing that default.
//! Set `MasonryAppParams::with_renderer_policy` to choose a policy.
//!
//! * `RendererPolicy::GpuOrCpu` permits any compatible WGPU adapter, including software adapters.
//! * `RendererPolicy::HardwareOrCpu` permits only compatible integrated or discrete GPUs.
//! * `RendererPolicy::Cpu` skips WGPU initialization. With the feature enabled, `MASONRY_FORCE_CPU=1` also forces this path for diagnostics.
//!
//! With either fallback policy, `on_wgpu_ready` waits for a working renderer and a drawable surface.
//! An initial setup failure skips this callback.
//! A surface failure, a scoped WGPU submission or presentation error, or unexpected device loss switches every window to CPU.
//! Use `MasonryAppParams::with_on_cpu_fallback` to release application GPU resources before the first software frame.
//! Masonry keeps the software backend across suspend and resume.
//!
//! Masonry owns the device-loss callback under both fallback policies.
//! External event loops must forward all `MasonryUserEvent` values to `MasonryApp::user_event`, even for closed windows.
//! The callback wakes the event loop, which ignores stale reports and requests fresh frames after recovery.
//! A frame interrupted by device loss or failed submission is discarded without replaying its paint source.
//! Masonry ignores the loss callback for explicit device destruction.
//! A later operation such as surface acquisition can still fail and trigger fallback.
//! A private user event lets the first CPU frame commit even if a failed Wayland presentation blocks normal redraws.
//! Windows suspended during recovery get a fresh frame on resume.
//!
//! Recovery policies skip the blocking device wait and normally render offscreen before acquiring a swapchain image.
//! Renderers that only require a color attachment can opt into `MasonryAppParams::with_direct_surface_rendering`.
//! They acquire before painting and bypass the intermediate texture and blit on compatible surfaces.
//! Masonry explicitly destroys the acquired texture after presentation or discard to release Vulkan semaphore references left behind by WGPU 30 on an invalid device.
//! This mitigation depends on WGPU's texture cleanup behavior.
//! Recovery requires WGPU to report the failure and return control to Masonry.
//! It cannot cover silent presentation failures, driver hangs, or panics inside WGPU or the driver.
//!
//! Both backends stream the same paint source.
//! Software windows composite over opaque black.
//! External GPU images, backdrop filters and some filter graphs are unsupported by the CPU renderer.
//! A software presentation error is logged and schedules at most one automatic redraw until a successful frame.
//!
//! [Masonry's documentation]: https://docs.rs/masonry
//! [Masonry]: https://crates.io/crates/masonry

// LINEBENDER LINT SET - lib.rs - v5
// See https://linebender.org/wiki/canonical-lints/
// These lints shouldn't apply to examples.
#![warn(clippy::print_stdout, clippy::print_stderr)]
// Targeting e.g. 32-bit means structs containing usize can give false positives for 64-bit.
#![cfg_attr(target_pointer_width = "64", warn(clippy::trivially_copy_pass_by_ref))]
// END LINEBENDER LINT SET
#![cfg_attr(docsrs, feature(doc_cfg))]

mod app_driver;
mod clipboard;
mod convert_winit_event;
#[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
mod cpu;
mod device_loss;
mod masonry_app;
mod native_input;
mod render_error;
#[cfg(target_os = "linux")]
mod split_surface;
mod vello_util;
mod window;
mod winit_types;

pub use crate::app_driver::*;
pub use crate::clipboard::{
    Clipboard, ClipboardError, ClipboardKind, ClipboardProvider, InMemoryClipboard,
};
pub use crate::masonry_app::*;
pub use crate::render_error::{RenderError, RenderStage};
pub use crate::window::*;
pub use crate::winit_types::*;

pub(crate) use crate::convert_winit_event::*;

pub use winit;
