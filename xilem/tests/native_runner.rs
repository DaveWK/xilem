// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the Xilem runner on an isolated Wayland compositor.

#![cfg(all(target_os = "linux", feature = "cpu"))]

use std::cell::Cell;
use std::rc::Rc;

use imaging_vello::VelloRenderer;
use xilem::ClipboardKind::{Primary, Regular};
use xilem::core::views::fork;
use xilem::views::{label, task};
use xilem::winit::platform::wayland::EventLoopBuilderExtWayland;
use xilem::winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use xilem::{Clipboard, InMemoryClipboard};
use xilem::{EventLoop, RendererPolicy, WindowId, XilemApp, XilemAppParams, window};

struct State {
    running: bool,
    started: Rc<Cell<bool>>,
    clipboard: Option<Clipboard>,
}

#[test]
#[ignore = "requires an isolated Wayland compositor"]
fn custom_renderer_preserves_startup_and_async_shutdown() {
    let socket = std::env::var("XILEM_TEST_WAYLAND_DISPLAY").unwrap();
    assert_eq!(
        std::env::var("WAYLAND_DISPLAY").as_deref(),
        Ok(socket.as_str())
    );
    let mut builder = EventLoop::with_user_event();
    builder.with_wayland().with_any_thread(true);
    let id = WindowId::next();
    let started = Rc::new(Cell::new(false));
    let state = State {
        running: true,
        started: started.clone(),
        clipboard: None,
    };
    let shared = Rc::new(Cell::new(None));
    let after_run = shared.clone();
    let params = XilemAppParams::new_with_windows(state, move |state: &mut State| {
        let root = fork(
            label("Test"),
            task(
                |proxy, _| async move {
                    proxy.message(()).unwrap();
                },
                |state: &mut State, ()| {
                    assert!(state.started.get(), "message ran before startup");
                    let clipboard = state.clipboard.as_ref().unwrap();
                    clipboard
                        .write(Primary, "async message".to_string())
                        .unwrap();
                    assert_eq!(
                        clipboard.read(Regular).unwrap(),
                        "startup",
                        "app and widgets have different providers"
                    );
                    state.running = false;
                },
            ),
        );
        state.running.then(|| window(id, "Test", root)).into_iter()
    })
    .with_clipboard_factory(|display| {
        assert!(
            matches!(
                display.display_handle().unwrap().as_raw(),
                RawDisplayHandle::Wayland(_)
            ),
            "wrong display"
        );
        Ok(Box::new(InMemoryClipboard::default()))
    })
    .with_on_wgpu_ready(|_| panic!("CPU presentation created a GPU device"))
    .with_masonry_params(|params| params.with_renderer_policy(RendererPolicy::Cpu))
    .with_keep_running(|state| state.running)
    .with_on_start(move |windows, ctx| {
        assert!(!started.replace(true), "duplicate startup");
        assert_eq!(windows, [id]);
        ctx.window(id);
        let clipboard = ctx.clipboard();
        clipboard.write(Regular, "startup".to_string()).unwrap();
        shared.set(Some(clipboard));
    })
    .with_on_clipboard_ready(|state, clipboard| {
        assert_eq!(
            clipboard.read(Regular).unwrap(),
            "startup",
            "app and widgets have different providers"
        );
        assert!(
            state.clipboard.replace(clipboard).is_none(),
            "duplicate initial clipboard"
        );
    });
    XilemApp::run_with::<VelloRenderer>(params, builder).unwrap();
    assert_eq!(
        after_run.take().unwrap().read(Primary).unwrap(),
        "async message"
    );
}
