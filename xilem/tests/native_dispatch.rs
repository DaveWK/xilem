// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Exercise a Xilem driver inside an external event loop on a private compositor.

#![cfg(all(target_os = "linux", feature = "cpu"))]

use std::cell::RefCell;
use std::rc::Rc;

use imaging_vello::VelloRenderer;
use masonry::core::{ErasedAction, Handled, WidgetId};
use masonry_winit::{AppDriver, DriverCtx, MasonryApp, MasonryUserEvent};
use xilem::kurbo::Rect;
use xilem::views::label;
use xilem::winit::application::ApplicationHandler;
use xilem::winit::dpi::PhysicalPosition;
use xilem::winit::event::{DeviceId, Ime, WindowEvent};
use xilem::winit::event_loop::ActiveEventLoop;
use xilem::winit::keyboard::ModifiersState;
use xilem::winit::platform::wayland::EventLoopBuilderExtWayland;
use xilem::winit::window::WindowId as HandleId;
use xilem::{ClipboardError, ClipboardKind};
use xilem::{
    EventLoop, InputDisposition, RendererPolicy, WindowId, XilemApp, XilemAppParams, window,
};

struct State {
    open: bool,
    seen: Vec<WindowEvent>,
    builds: usize,
}

/// Keeps access to the driver while the app owns it.
struct Shared<D>(Rc<RefCell<D>>);

impl<D: AppDriver> AppDriver for Shared<D> {
    fn on_action(
        &mut self,
        id: WindowId,
        ctx: &mut DriverCtx<'_>,
        widget: WidgetId,
        action: ErasedAction,
    ) {
        self.0.borrow_mut().on_action(id, ctx, widget, action);
    }

    fn on_native_input(
        &mut self,
        id: WindowId,
        ctx: &mut DriverCtx<'_>,
        event: &WindowEvent,
        scale: f64,
    ) -> Handled {
        self.0.borrow_mut().on_native_input(id, ctx, event, scale)
    }

    fn ime_cursor_area(&self, id: WindowId) -> Option<Rect> {
        self.0.borrow().ime_cursor_area(id)
    }

    fn on_first_windows_created(&mut self, ids: Vec<WindowId>, ctx: &mut DriverCtx<'_>) {
        self.0.borrow_mut().on_first_windows_created(ids, ctx);
    }
}

struct Host<D> {
    app: MasonryApp,
    driver: Rc<RefCell<D>>,
    target: WindowId,
    other: WindowId,
    completed: bool,
}

fn inputs() -> [WindowEvent; 4] {
    [
        WindowEvent::Focused(true),
        WindowEvent::ModifiersChanged(ModifiersState::SHIFT.into()),
        WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(15.5, 20.25),
        },
        WindowEvent::Ime(Ime::Preedit("example".into(), Some((2, 4)))),
    ]
}

impl<D: AppDriver> ApplicationHandler<MasonryUserEvent> for Host<D> {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        self.app.resumed(el);
        self.app.suspended(el);
        self.app.resumed(el);
        let clipboard = self.app.clipboard();
        assert!(
            matches!(
                clipboard.read(ClipboardKind::Regular),
                Err(ClipboardError::Backend(_))
            ),
            "failed factory allowed a read"
        );
        assert!(
            matches!(
                clipboard.write(ClipboardKind::Primary, String::new()),
                Err(ClipboardError::Backend(_))
            ),
            "failed factory allowed a write"
        );
    }

    fn window_event(&mut self, el: &ActiveEventLoop, handle: HandleId, _: WindowEvent) {
        let Some((id, _)) = self.app.window_for_handle(handle) else {
            return;
        };
        if id != self.target {
            return;
        }
        let mut send = |event| {
            self.app.window_event(el, handle, event);
        };
        send(WindowEvent::RedrawRequested);
        for event in inputs() {
            send(event);
        }
        assert_eq!(
            self.driver.borrow().ime_cursor_area(id),
            Some(Rect::new(4., 1., 8., 9.)),
            "stale caret after input"
        );
        assert_eq!(
            self.driver.borrow().ime_cursor_area(self.other),
            Some(Rect::ZERO),
            "caret moved in another window"
        );
        self.app
            .window_event(el, handle, WindowEvent::Focused(false));
        assert!(
            self.app.window_for_handle(handle).is_none(),
            "closed window survived input"
        );
        self.app
            .window_event(el, handle, WindowEvent::Focused(true));
        assert!(el.exiting(), "closing the last window did not exit");
        self.completed = true;
    }
}

#[test]
#[ignore = "requires an isolated Wayland compositor"]
fn input_can_rebuild_or_remove_the_receiving_window() {
    let socket = std::env::var("XILEM_TEST_WAYLAND_DISPLAY").unwrap();
    assert_eq!(
        std::env::var("WAYLAND_DISPLAY").as_deref(),
        Ok(socket.as_str())
    );
    let mut builder = EventLoop::with_user_event();
    builder.with_wayland().with_any_thread(true);
    let event_loop = builder.build().unwrap();
    let id = WindowId::next();
    let other = WindowId::next();
    let state = State {
        open: true,
        seen: vec![],
        builds: 0,
    };
    let params = XilemAppParams::new_with_windows(state, move |state: &mut State| {
        state.builds += 1;
        state
            .open
            .then(|| {
                window(id, "Test", label("Test"))
                    .on_native_input(move |app: &mut State, target, event, scale| {
                        assert_eq!(id, target);
                        assert!(scale > 0., "invalid scale");
                        if *event == WindowEvent::Focused(false) {
                            assert_eq!(app.seen, inputs());
                            assert_eq!(app.builds, 3, "only two inputs requested a rebuild");
                            app.open = false;
                            return InputDisposition::Rebuild;
                        }
                        app.seen.push(event.clone());
                        match event {
                            WindowEvent::Focused(_) => InputDisposition::Pass,
                            WindowEvent::ModifiersChanged(_) => InputDisposition::Consume,
                            WindowEvent::CursorMoved { .. } => InputDisposition::Rebuild,
                            WindowEvent::Ime(_) => InputDisposition::RebuildAndConsume,
                            _ => panic!("unexpected input {event:?}"),
                        }
                    })
                    .with_ime_cursor_area(|app| Some(Rect::new(app.seen.len() as f64, 1., 8., 9.)))
            })
            .into_iter()
            .chain(state.open.then(|| {
                window(other, "Other", label("Other"))
                    .on_native_input(|_, _, _, _| panic!("input reached the wrong window"))
                    .with_ime_cursor_area(|_| Some(Rect::ZERO))
            }))
    })
    .with_clipboard_factory(|_| Err(ClipboardError::backend("no connection")))
    .with_masonry_params(|params| params.with_renderer_policy(RendererPolicy::Cpu))
    .with_keep_running(|state| state.open);
    let proxy = event_loop.create_proxy();
    let (driver, windows, params) = XilemApp::prepare::<MasonryUserEvent>(params, proxy.clone());
    let driver = Rc::new(RefCell::new(driver));
    let mut host = Host {
        app: MasonryApp::new::<VelloRenderer, _>(
            params,
            proxy,
            event_loop.owned_display_handle(),
            windows,
            masonry::theme::default_property_set(),
            Shared(driver.clone()),
        ),
        driver,
        target: id,
        other,
        completed: false,
    };
    event_loop.run_app(&mut host).unwrap();
    assert!(host.completed, "no input reached the driver");
}
