// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Drives a [`MasonryApp`] from an external event loop on a private X server.

#![cfg(all(target_os = "linux", feature = "imaging_vello"))]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use imaging_vello::VelloRenderer;
use masonry::core::{ErasedAction, TimerKey, Widget as _, WidgetId};
use masonry::util::Duration;
use masonry::widgets::Label;
use masonry_winit::{
    AppDriver, DriverCtx, EventLoop, MasonryApp, MasonryAppParams, MasonryUserEvent, NewWindow,
    WakeUpEvent, WindowId,
};
use winit::application::ApplicationHandler;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::platform::x11::EventLoopBuilderExtX11;
use winit::window::{Window, WindowId as HandleId};

type Step = Box<dyn FnOnce(&mut DriverCtx<'_>)>;

/// Runs one step of the test for each wake up.
#[derive(Default)]
struct Driver {
    step: Rc<RefCell<Option<Step>>>,
    first_windows: Rc<RefCell<Vec<WindowId>>>,
}

impl AppDriver for Driver {
    fn on_action(&mut self, _: WindowId, _: &mut DriverCtx<'_>, _: WidgetId, _: ErasedAction) {}

    fn on_wake_up(&mut self, ctx: &mut DriverCtx<'_>) {
        let step = self.step.take().expect("unexpected wake up");
        step(ctx);
    }

    fn on_first_windows_created(&mut self, ids: Vec<WindowId>, ctx: &mut DriverCtx<'_>) {
        for &id in &ids {
            assert_ne!(
                ctx.window(id).handle().is_visible(),
                Some(true),
                "shown too early"
            );
        }
        self.first_windows.borrow_mut().extend(ids);
    }
}

struct Probe {
    app: MasonryApp,
    step: Rc<RefCell<Option<Step>>>,
    first_windows: Rc<RefCell<Vec<WindowId>>>,
    completed: bool,
}

impl Probe {
    fn wake_up(
        &mut self,
        event_loop: &ActiveEventLoop,
        step: impl FnOnce(&mut DriverCtx<'_>) + 'static,
    ) {
        self.step.replace(Some(Box::new(step)));
        self.app.user_event(event_loop, WakeUpEvent.into());
    }
}

impl ApplicationHandler<MasonryUserEvent> for Probe {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // The application starts without a window, and opens its first one later.
        self.app.resumed(event_loop);
        assert!(self.first_windows.borrow().is_empty(), "no window yet");
        let window = new_window();
        let id = window.id;
        self.wake_up(event_loop, move |ctx| ctx.create_window(window));
        assert_eq!(*self.first_windows.borrow(), [id], "first window");

        self.wake_up(event_loop, move |ctx| {
            ctx.render_root(id).edit_main_subwindow(|mut root| {
                root.ctx.set_timer(TimerKey::new(0), Duration::ZERO);
            });
        });
        assert!(self.app.next_timer_wakeup().is_some(), "missing timer");
        self.app.suspended(event_loop);
        assert_eq!(self.app.next_timer_wakeup(), None, "timer while suspended");
        self.app.new_events(event_loop, StartCause::Poll);
        self.app.resumed(event_loop);
        assert!(self.app.next_timer_wakeup().is_some(), "lost the timer");
        self.app.new_events(event_loop, StartCause::Poll);
        assert_eq!(self.app.next_timer_wakeup(), None, "timer did not fire");

        self.app.suspended(event_loop);
        self.wake_up(event_loop, |_| {});
        assert!(self.step.borrow().is_some(), "wake up while suspended");
        self.app.resumed(event_loop);
        assert!(self.step.borrow().is_none(), "lost the wake up");

        let handle = Rc::new(Cell::new(None));
        let seen = handle.clone();
        self.wake_up(event_loop, move |ctx| {
            seen.set(Some(ctx.window(id).handle().id()));
        });
        let handle = handle.get().unwrap();
        let (found, window) = self.app.window_for_handle(handle).unwrap();
        assert_eq!((found, window.id()), (id, handle), "wrong window");
        self.wake_up(event_loop, move |ctx| ctx.close_window(id));
        assert!(
            self.app.window_for_handle(handle).is_none(),
            "closed window"
        );

        // Neither the first frame nor the redraws of this window are still due.
        self.wake_up(event_loop, |ctx| {
            let window = new_window();
            let id = window.id;
            ctx.create_window(window);
            ctx.render_root(id)
                .edit_main_subwindow(|mut root| root.ctx.request_render());
            ctx.close_window(id);
        });
        assert_eq!(self.first_windows.borrow().len(), 1, "later windows");

        self.wake_up(event_loop, |ctx| ctx.exit());
        assert!(event_loop.exiting(), "exit waited for a window event");
        self.completed = true;
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: HandleId, _: WindowEvent) {}
}

fn new_window() -> NewWindow {
    NewWindow::new(
        Window::default_attributes(),
        Label::new("External loop").prepare().erased(),
    )
}

// A process can only create one event loop, so all checks share this test.
#[test]
#[ignore = "requires a private X server and a working wgpu adapter"]
fn external_event_loop() {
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
    let driver = Driver::default();
    let step = driver.step.clone();
    let first_windows = driver.first_windows.clone();
    let mut probe = Probe {
        app: MasonryApp::new::<VelloRenderer, _>(
            MasonryAppParams::default(),
            event_loop.create_proxy(),
            event_loop.owned_display_handle(),
            Vec::new(),
            masonry::theme::default_property_set(),
            driver,
        ),
        step,
        first_windows,
        completed: false,
    };
    event_loop.run_app(&mut probe).unwrap();
    assert!(probe.completed, "probe did not run");
}
