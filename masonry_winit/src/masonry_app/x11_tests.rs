// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Native presentation and fallback, on an isolated X server with Lavapipe.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use masonry::core::{ErasedAction, Widget as _, WidgetId};
use masonry::peniko::Color;
use masonry::widgets::Label;
use winit::platform::x11::EventLoopBuilderExtX11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Default,
    Cpu,
    ForceCpu,
    NoDriver,
    Adapter,
    Hardware,
    Device,
    Renderer,
    InitialSurface,
    SecondWindow,
    Resize,
    ZeroSize,
}

#[derive(Clone, Default)]
struct Driver {
    /// Whether the first window has no size when the app starts.
    deferred: bool,
    ready: Rc<Cell<usize>>,
    started: Rc<Cell<usize>>,
    fallback: Rc<Cell<Option<(WindowId, Stage)>>>,
}

impl AppDriver for Driver {
    fn on_action(&mut self, _: WindowId, _: &mut DriverCtx<'_>, _: WidgetId, _: ErasedAction) {}

    fn on_wgpu_ready(&mut self, _: &WgpuContext<'_>) {
        assert!(
            self.deferred || self.started.get() == 0,
            "started before the renderer"
        );
        self.ready.set(self.ready.get() + 1);
    }

    fn on_first_windows_created(&mut self, ids: Vec<WindowId>, ctx: &mut DriverCtx<'_>) {
        assert_eq!(ids.len(), 1, "unexpected window count");
        ctx.window(ids[0]);
        self.started.set(self.started.get() + 1);
    }
}

fn params(case: Case, driver: &Driver) -> MasonryAppParams {
    let policy = match case {
        Case::Default => return MasonryAppParams::default(),
        Case::Cpu => RendererPolicy::Cpu,
        Case::Hardware => RendererPolicy::HardwareOrCpu,
        _ => RendererPolicy::GpuOrCpu,
    };
    let fallback = driver.fallback.clone();
    let params = MasonryAppParams::default()
        .with_renderer_policy(policy)
        .with_memory_hints(wgpu::MemoryHints::MemoryUsage)
        .with_on_cpu_fallback(move |error| {
            assert!(std::error::Error::source(error).is_some(), "missing cause");
            assert!(
                fallback
                    .replace(Some((error.window_id, error.stage)))
                    .is_none(),
                "duplicate notification"
            );
        });
    if case == Case::Device {
        params.with_wgpu_limits(WgpuLimits::Custom(Box::new(wgpu::Limits {
            max_bind_groups: u32::MAX,
            ..wgpu::Limits::default()
        })))
    } else {
        params
    }
}

// Observe only event-loop warnings, without changing global logging.
#[derive(Clone, Default)]
struct Warnings(Arc<AtomicUsize>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
            && metadata.target() == "masonry_winit::masonry_app"
    }

    fn event(&self, _: &tracing::Event<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::Id {
        tracing::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::Id, _: &tracing::Id) {}
    fn enter(&self, _: &tracing::Id) {}
    fn exit(&self, _: &tracing::Id) {}
}

struct Probe {
    proxy: EventLoopProxy,
    completed: bool,
}

fn window(width: u32) -> NewWindow {
    NewWindow::new(
        WindowHandle::default_attributes().with_inner_size(PhysicalSize::new(width, 80)),
        Label::new("CPU fallback").prepare().erased(),
    )
}

impl Probe {
    fn exercise(&mut self, event_loop: &ActiveEventLoop, case: Case) {
        let wide = wgpu::Limits::default().max_texture_dimension_2d + 1;
        let first = window(if case == Case::InitialSurface {
            wide
        } else {
            256
        });
        let id = first.id;
        let driver = Driver {
            deferred: case == Case::ZeroSize,
            ..Driver::default()
        };
        // Suspended applications queue their windows until they resume.
        let mut app = MasonryApp::new::<imaging_vello::VelloRenderer, _>(
            params(case, &driver),
            self.proxy.clone(),
            event_loop.owned_display_handle(),
            vec![first],
            masonry::theme::default_property_set(),
            driver.clone(),
        );
        if case == Case::Renderer {
            app.inner.renderer_factory = |_| Err(Stage::Renderer.failed("test factory failure"));
        }
        let warnings = Warnings::default();
        tracing::subscriber::with_default(warnings.clone(), || {
            app.new_events(event_loop, StartCause::Init);
        });
        if case == Case::ZeroSize {
            // Create the window early to change its size before the renderer starts.
            app.inner.is_suspended = false;
            for window in std::mem::take(&mut app.inner.new_windows) {
                app.inner.create_window(event_loop, window);
            }
            app.inner
                .window_mut(id)
                .render_root()
                .handle_window_event(WindowEvent::Resize(PhysicalSize::new(0, 0)));
            app.inner.is_suspended = true;
        }
        app.resumed(event_loop);
        assert_eq!(driver.started.get(), 1, "missing startup for {case:?}");
        let handle = app.inner.get_handle_id(id);
        let size = PhysicalSize::new(192, 64);
        if case == Case::ZeroSize {
            assert_eq!(driver.ready.get(), 0, "premature ready callback");
            assert!(
                matches!(app.inner.backend, Backend::Pending),
                "zero size must defer setup"
            );
            assert_eq!(
                app.inner.try_redraw(handle).unwrap(),
                Frame::Skipped,
                "zero size must skip rendering"
            );
            app.window_event(event_loop, handle, WinitWindowEvent::Resized(size));
        }
        let ready = matches!(
            case,
            Case::Default | Case::ZeroSize | Case::SecondWindow | Case::Resize
        );
        assert_eq!(driver.ready.get(), usize::from(ready), "{case:?}");

        if ready {
            assert_eq!(
                app.inner.try_redraw(handle).unwrap(),
                Frame::Presented,
                "first GPU frame for {case:?}"
            );
            assert!(
                driver.fallback.get().is_none(),
                "premature switch for {case:?}"
            );
            if matches!(case, Case::Default | Case::ZeroSize) {
                app.suspended(event_loop);
                tracing::subscriber::with_default(warnings.clone(), || {
                    app.new_events(event_loop, StartCause::Poll);
                });
                assert_eq!(
                    app.next_timer_wakeup(),
                    None,
                    "suspended timers should sleep"
                );
                assert!(
                    matches!(&app.inner.backend, Backend::Gpu(gpu) if gpu.surfaces.is_empty()),
                    "suspension retained surfaces"
                );
                app.resumed(event_loop);
                assert_eq!(
                    app.inner.try_redraw(handle).unwrap(),
                    Frame::Presented,
                    "GPU resume for {case:?}"
                );
                assert_eq!(driver.ready.get(), 1, "duplicate ready callback");
                assert!(
                    matches!(app.inner.backend, Backend::Gpu(_)),
                    "GPU lost on resume"
                );
                // Winit can deliver destruction and queued redraws after
                // Masonry has released the native window.
                app.inner.close_window(id);
                tracing::subscriber::with_default(warnings.clone(), || {
                    for signal in [
                        RenderRootSignal::RequestRedraw,
                        RenderRootSignal::RequestAnimFrame,
                    ] {
                        app.inner.signal_sender.send((id, signal)).unwrap();
                    }
                    app.inner.process_signals(event_loop, &mut *app.app_driver);
                    for event in [
                        WinitWindowEvent::RedrawRequested,
                        WinitWindowEvent::Destroyed,
                        WinitWindowEvent::Focused(true),
                        WinitWindowEvent::Ime(winit::event::Ime::Commit("stale input".into())),
                    ] {
                        app.window_event(event_loop, handle, event);
                    }
                    assert_eq!(
                        warnings.0.load(Ordering::Relaxed),
                        0,
                        "normal startup and close should be quiet"
                    );
                    app.window_event(event_loop, handle, WinitWindowEvent::Occluded(true));
                    assert_eq!(
                        warnings.0.load(Ordering::Relaxed),
                        1,
                        "unexpected events must still warn"
                    );
                });
                return;
            }
        }
        let mut affected = id;
        if case == Case::SecondWindow {
            let second = window(wide);
            affected = second.id;
            app.inner.create_window(event_loop, second);
            app.inner.process_signals(event_loop, &mut *app.app_driver);
            let second_handle = app.inner.get_handle_id(affected);
            assert!(
                matches!(&app.inner.backend, Backend::Cpu(cpu) if cpu.has_surface(second_handle)),
                "missing second CPU surface"
            );
            app.inner.close_window(affected);
            assert!(
                matches!(&app.inner.backend, Backend::Cpu(cpu) if !cpu.has_surface(second_handle)),
                "closed surface retained"
            );
        } else if case == Case::Resize {
            // A resize error has to present this source on CPU, without
            // another layout or waiting for the next event.
            app.inner
                .window_mut(id)
                .render_root()
                .handle_window_event(WindowEvent::Resize(PhysicalSize::new(wide, 64)));
            assert_eq!(
                app.inner.try_redraw(handle).unwrap(),
                Frame::Presented,
                "resize error in the frame"
            );
        }

        let window = app.inner.window_mut(id);
        *window.base_color() = Color::from_rgb8(0x12, 0x34, 0x56);
        window
            .render_root()
            .handle_window_event(WindowEvent::Resize(size));
        assert_eq!(
            app.inner.try_redraw(handle).unwrap(),
            Frame::Presented,
            "recovered frame for {case:?}"
        );
        let expected = match case {
            Case::NoDriver => Some(Stage::Surface),
            Case::Hardware | Case::Adapter => Some(Stage::Adapter),
            Case::Device => Some(Stage::Device),
            Case::Renderer => Some(Stage::Renderer),
            Case::Cpu | Case::ForceCpu => None,
            _ => Some(Stage::Configure),
        };
        assert_eq!(
            driver.fallback.get(),
            expected.map(|stage| (affected, stage)),
            "{case:?}"
        );
        let Backend::Cpu(cpu) = &mut app.inner.backend else {
            panic!("expected CPU after {case:?}");
        };
        let pixels = cpu.fetch_pixels(handle);
        assert_eq!(pixels.len(), 192 * 64, "recovered size for {case:?}");
        assert_eq!(pixels.last().unwrap() & 0xffffff, 0x123456, "{case:?}");
        app.suspended(event_loop);
        assert!(
            matches!(&app.inner.backend, Backend::Cpu(cpu) if !cpu.has_surface(handle)),
            "suspension retained CPU surface"
        );
        app.resumed(event_loop);
        assert_eq!(
            app.inner.try_redraw(handle).unwrap(),
            Frame::Presented,
            "CPU resume for {case:?}"
        );
        let Backend::Cpu(cpu) = &mut app.inner.backend else {
            panic!("resume retried GPU");
        };
        assert_eq!(cpu.fetch_pixels(handle), pixels, "{case:?}");
        assert_eq!(
            driver.ready.get(),
            usize::from(ready),
            "ready count after resume for {case:?}"
        );
    }
}

impl ApplicationHandler<MasonryUserEvent> for Probe {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if std::env::var("MASONRY_FORCE_CPU").as_deref() == Ok("1") {
            self.exercise(event_loop, Case::ForceCpu);
        } else if std::env::var_os("MASONRY_TEST_NO_ADAPTER").is_some() {
            let case = if std::env::var_os("WGPU_ADAPTER_NAME").is_some() {
                Case::Adapter
            } else {
                Case::NoDriver
            };
            self.exercise(event_loop, case);
        } else {
            for case in [
                Case::Default,
                Case::Cpu,
                Case::Hardware,
                Case::ZeroSize,
                Case::Device,
                Case::Renderer,
                Case::InitialSurface,
                Case::SecondWindow,
                Case::Resize,
            ] {
                self.exercise(event_loop, case);
            }
        }
        self.completed = true;
        event_loop.exit();
    }

    // Simulate Wayland withholding RedrawRequested after a failed present.
    fn window_event(&mut self, _: &ActiveEventLoop, _: HandleId, _: WinitWindowEvent) {}
}

#[test]
#[ignore = "requires an isolated X server and Lavapipe"]
fn gpu_fallback_x11() {
    assert_eq!(
        std::env::var("MASONRY_TEST_XVFB").as_deref(),
        Ok("1"),
        "use a private X server"
    );
    let event_loop = EventLoop::with_user_event()
        .with_x11()
        .with_any_thread(true)
        .build()
        .unwrap();
    let mut probe = Probe {
        proxy: event_loop.create_proxy(),
        completed: false,
    };
    event_loop.run_app(&mut probe).unwrap();
    assert!(probe.completed, "probe did not run");
}
