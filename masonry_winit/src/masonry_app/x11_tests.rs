// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Native presentation and recovery, on an isolated X server with Lavapipe.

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
    PresentMode,
    Submit,
    LossDuringFrame,
    DestroyAfterAcquire,
    DestroyBeforePresent,
    LossSuspended,
    DeviceLost,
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
    pending_loss: Option<(MasonryApp, Driver, Case, WindowId)>,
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
            Case::Default
                | Case::ZeroSize
                | Case::SecondWindow
                | Case::Resize
                | Case::PresentMode
                | Case::Submit
                | Case::LossDuringFrame
                | Case::DestroyAfterAcquire
                | Case::DestroyBeforePresent
                | Case::LossSuspended
                | Case::DeviceLost
        );
        assert_eq!(driver.ready.get(), usize::from(ready), "{case:?}");

        if ready {
            assert!(
                matches!(&app.inner.backend, Backend::Gpu(gpu) if gpu.render_cx.loss.is_some() == (case != Case::Default)),
                "device loss handling must be opt-in for {case:?}"
            );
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
        let mut queued_loss = None;
        if matches!(case, Case::DestroyAfterAcquire | Case::DestroyBeforePresent) {
            let Backend::Gpu(gpu) = &app.inner.backend else {
                panic!("expected GPU before teardown");
            };
            let mut cleanup = AcquiredImage::default();
            let frame = gpu.surfaces[&handle].surface.get_current_texture();
            cleanup.track(&frame);
            assert!(
                cleanup.0.is_some(),
                "test requires a live swapchain texture"
            );
            gpu.device.device.destroy();
            if case == Case::DestroyBeforePresent {
                use wgpu::CurrentSurfaceTexture as Current;
                let (Current::Success(frame) | Current::Suboptimal(frame)) = frame else {
                    panic!("expected an acquired frame");
                };
                gpu.device.queue.present(frame);
            } else {
                drop(frame);
            }
            drop(cleanup);
            drop(app);
            assert!(
                driver.fallback.get().is_none(),
                "unexpected teardown notification"
            );
            return;
        }
        if matches!(case, Case::DeviceLost | Case::LossSuspended) {
            // X11 readback is undefined for pixels covered by another window.
            for y in [0, 128] {
                let mut other = window(192);
                other.attributes = other
                    .attributes
                    .with_position(winit::dpi::PhysicalPosition::new(288, y));
                app.inner.create_window(event_loop, other);
            }
            app.inner.process_signals(event_loop, &mut *app.app_driver);
            let Backend::Gpu(gpu) = &app.inner.backend else {
                panic!("expected GPU before loss");
            };
            assert_eq!(gpu.surfaces.len(), 3, "all three windows must start on GPU");
            // Inject at the callback boundary. Device::destroy would report
            // intentional teardown, not a driver reset.
            let proxy = self.proxy.clone();
            let report = gpu
                .render_cx
                .loss
                .as_ref()
                .unwrap()
                .callback(id, move |event| {
                    proxy.send_event(event).unwrap();
                });
            if case == Case::LossSuspended {
                app.suspended(event_loop);
                app.inner.create_window(event_loop, window(192));
            } else {
                for window in app.inner.windows.values() {
                    window.handle.pre_present_notify();
                }
            }
            report(wgpu::DeviceLostReason::Unknown, "injected reset".into());
            app.inner.close_window(id);
            assert!(
                driver.fallback.get().is_none(),
                "fallback ran outside user_event"
            );
            self.pending_loss = Some((app, driver, case, id));
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + std::time::Duration::from_secs(10),
            ));
            return;
        } else if matches!(case, Case::Submit | Case::LossDuringFrame) {
            let Backend::Gpu(gpu) = &app.inner.backend else {
                panic!("expected GPU before submission");
            };
            if case == Case::Submit {
                // Trigger a real validation error during renderer submission.
                gpu.surfaces[&handle]
                    .intermediate
                    .as_ref()
                    .unwrap()
                    .view
                    .texture()
                    .destroy();
            } else {
                // Drain prior work on the healthy test device so the next
                // submission deterministically fires the injected callback.
                gpu.device
                    .device
                    .poll(wgpu::PollType::wait_indefinitely())
                    .unwrap();
                // Hold the wakeup until the new backend has presented a frame.
                let (tx, rx) = mpsc::channel();
                let report = gpu
                    .render_cx
                    .loss
                    .as_ref()
                    .unwrap()
                    .callback(id, move |event| tx.send(event).unwrap());
                gpu.device.queue.on_submitted_work_done(move || {
                    report(wgpu::DeviceLostReason::Unknown, "in-flight reset".into());
                });
                queued_loss = Some(rx);
            }
            assert_eq!(
                app.inner.try_redraw(handle).unwrap(),
                Frame::Skipped,
                "failed submission must discard the frame"
            );
            assert!(
                matches!(&app.inner.backend, Backend::Cpu(cpu) if !cpu.has_surface(handle)),
                "replayed a consumed frame"
            );
        } else if case == Case::SecondWindow {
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
        } else if matches!(case, Case::Resize | Case::PresentMode) {
            // Trigger actual wgpu validation inside Surface::configure.
            let Backend::Gpu(gpu) = &mut app.inner.backend else {
                panic!("expected a GPU");
            };
            gpu.surfaces.get_mut(&handle).unwrap().config.view_formats =
                vec![wgpu::TextureFormat::R32Float];
            if case == Case::PresentMode {
                app.set_present_mode(id, wgpu::PresentMode::AutoVsync);
                assert!(
                    matches!(app.inner.backend, Backend::Cpu(_)),
                    "present mode failure did not switch"
                );
            }
        }

        // A resize error has to present this source exactly once on CPU,
        // without another layout or waiting for the next event.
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
        if let Some(rx) = queued_loss {
            app.user_event(event_loop, rx.try_recv().unwrap());
        }
        let expected = match case {
            Case::NoDriver => Some(Stage::Surface),
            Case::Hardware | Case::Adapter => Some(Stage::Adapter),
            Case::Device => Some(Stage::Device),
            Case::Renderer => Some(Stage::Renderer),
            Case::Submit => Some(Stage::Submit),
            Case::LossDuringFrame => Some(Stage::DeviceLost),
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
                Case::PresentMode,
                Case::Submit,
                Case::LossDuringFrame,
                Case::DestroyAfterAcquire,
                Case::DestroyBeforePresent,
            ] {
                self.exercise(event_loop, case);
            }
            self.exercise(event_loop, Case::DeviceLost);
            return;
        }
        self.completed = true;
        event_loop.exit();
    }

    fn new_events(&mut self, _: &ActiveEventLoop, cause: StartCause) {
        assert!(
            !matches!(cause, StartCause::ResumeTimeReached { .. }),
            "timed out waiting for recovery"
        );
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: MasonryUserEvent) {
        let Some((app, driver, case, origin)) = &mut self.pending_loss else {
            return;
        };
        let case = *case;
        let MasonryUserEvent::Recovery(RecoveryEvent(recovery)) = &event else {
            return;
        };
        let &Recovery::FirstCpuFrame(id, handle) = recovery else {
            app.user_event(event_loop, event);
            assert_eq!(
                driver.fallback.get(),
                Some((*origin, Stage::DeviceLost)),
                "lost the originating window or failure stage"
            );
            let Backend::Cpu(cpu) = &app.inner.backend else {
                panic!("device loss did not switch all windows");
            };
            assert_eq!(
                app.inner.windows.len(),
                2,
                "surviving windows must stay open"
            );
            for (handle, window) in &mut app.inner.windows {
                assert!(!cpu.has_surface(*handle), "painted before a fresh frame");
                *window.base_color() = Color::from_rgb8(0x12, 0x34, 0x56);
            }
            if case == Case::LossSuspended {
                assert!(app.is_suspended(), "loss resumed the application");
                app.resumed(event_loop);
                assert_eq!(app.inner.windows.len(), 3, "missing queued window");
            }
            return;
        };
        // Earlier cases shared the event loop and have already closed.
        if app.inner.window_id_to_handle_id.get(&id) != Some(&handle) {
            return;
        }
        app.user_event(event_loop, event);
        // If a native redraw or an earlier wakeup already committed this
        // window, another private event must not paint it again.
        *app.inner.window_mut(id).base_color() = Color::from_rgb8(0xff, 0, 0);
        app.user_event(event_loop, Recovery::FirstCpuFrame(id, handle).into());
        let Backend::Cpu(cpu) = &mut app.inner.backend else {
            panic!("retried GPU");
        };
        assert_eq!(
            cpu.fetch_pixels(handle).last().unwrap() & 0xffffff,
            0x123456,
            "missing or repeated software paint in {handle:?}"
        );
        if app.inner.windows.keys().all(|id| cpu.has_surface(*id)) {
            assert_eq!(driver.ready.get(), 1, "published a second device");
            if case == Case::DeviceLost {
                self.pending_loss = None;
                self.exercise(event_loop, Case::LossSuspended);
            } else {
                self.completed = true;
                event_loop.exit();
            }
        }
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
        pending_loss: None,
    };
    event_loop.run_app(&mut probe).unwrap();
    assert!(probe.completed, "probe did not run");
}
