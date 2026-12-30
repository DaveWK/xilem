// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Test Xilem applications without a display, system clipboard or GPU.
//!
//! Enable the `testing` feature in your development dependencies. Supply the
//! same state and logic as [`XilemAppParams::new_with_windows`]. Each [`AppHarness::window`]
//! call is a batch of Masonry interactions. Its actions reach the app before
//! the call returns, so use separate calls when the second interaction depends
//! on a view created by the first.
//!
//! [`TestHarness::clipboard_contents`] reads the text clipboard shared by
//! this app's windows. To simulate a paste, pass the contents to
//! [`TextEvent::ClipboardPaste`] with [`TestHarness::process_text_event`].
//! Snapshots use the same CPU renderer as [`TestHarness::render`].
//!
//! ```
//! use xilem::{WindowId, testing::AppHarness, views::text_input, window};
//!
//! struct Note(String);
//!
//! let id = WindowId::next();
//! let mut app = AppHarness::new(Note(String::new()), move |note| {
//!     let input = text_input(note.0.clone(), |note: &mut Note, text| note.0 = text);
//!     std::iter::once(window(id, "Note", input))
//! });
//! app.window(id, |w| {
//!     w.press_tab_key(false);
//!     w.keyboard_type_chars("Hello");
//! });
//! assert_eq!(app.state().0, "Hello");
//! ```

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use masonry::app::RenderRoot;
use masonry::core::{Handled, TextEvent, Widget};
use masonry::testing::{TestHarness, TestHarnessParams};
use masonry::theme::default_property_set;
use masonry_winit::NewWindow;
use tokio::runtime::Builder;
use tokio::sync::Notify;
use winit::event::WindowEvent;

use crate::xilem_app::DriverHost;
use crate::{
    Clipboard, ClipboardError, ClipboardKind, ClipboardProvider, InMemoryClipboard, WindowId,
    WindowView, XilemApp, XilemAppParams,
};

/// A synchronous host for a Xilem app and its simulated windows.
///
/// Run in an ordinary `#[test]`, outside any async runtime. View tasks use
/// a single-threaded Tokio runtime with a paused clock. They must yield
/// control and eventually wait for a timer or input. External threads,
/// blocking work and system clocks are outside the harness's control.
///
/// Windows use Masonry's test font, default theme and a scale factor of 1.
/// Initial sizes, title and base color are honored. Native window manager
/// behavior and startup hooks requiring a real event loop are not simulated.
pub struct AppHarness<State: 'static, Logic> {
    driver: XilemApp<State, Logic>,
    host: TestHost,
    idle: Arc<Notify>,
}

impl<State, Logic, WindowIter> AppHarness<State, Logic>
where
    State: 'static,
    Logic: FnMut(&mut State) -> WindowIter + 'static,
    WindowIter: Iterator<Item = WindowView<State>>,
{
    /// Builds all initial windows and runs any immediately ready tasks.
    pub fn new(state: State, logic: Logic) -> Self {
        Self::with_params(state, logic, |params| params)
    }

    /// Like [`Self::new`], with the parameters used by the real app.
    ///
    /// Share a function that installs hooks such as
    /// [`XilemAppParams::with_keep_running`] and
    /// [`XilemAppParams::with_on_clipboard_ready`] between the app and its
    /// tests. Other parameters are ignored, except for the default base color.
    pub fn with_params(
        state: State,
        logic: Logic,
        f: impl FnOnce(XilemAppParams<State, Logic>) -> XilemAppParams<State, Logic>,
    ) -> Self {
        // Wake block_on as soon as the executor runs out of ready tasks.
        // Letting it park would auto-advance paused time to the next timer.
        let idle = Arc::new(Notify::new());
        let notify = idle.clone();
        let runtime = Arc::new(
            Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .on_thread_park(move || notify.notify_one())
                .build()
                .unwrap(),
        );
        let _entered = runtime.enter();
        let params = f(XilemAppParams::new_with(state, logic, runtime.clone()));
        // The harness runs until the message queue is empty instead of waiting for wake ups.
        let (mut driver, windows, _) = XilemApp::new(params, Arc::new(|| Ok(())));
        let mut host = TestHost::default();
        for window in windows {
            host.create_window(window);
        }
        driver.initial_commands(|id, command| host.command(id, command));
        driver.clipboard_ready(Clipboard::new(TestClipboard {
            regular: host.clipboard.clone(),
            selections: InMemoryClipboard::default(),
        }));
        let mut app = Self { driver, host, idle };
        app.pump();
        app
    }

    /// The application state after the last batch of messages.
    pub fn state(&self) -> &State {
        &self.driver.state
    }

    /// Applies an external state change and reconciles the windows as for a user action.
    pub fn edit_state<R>(&mut self, f: impl FnOnce(&mut State) -> R) -> R {
        let runtime = self.driver.runtime.clone();
        let _entered = runtime.enter();
        let result = f(&mut self.driver.state);
        self.driver.state_changed(&mut self.host);
        self.pump();
        result
    }

    /// Whether the app has asked to exit.
    pub fn exited(&self) -> bool {
        self.host.exited
    }

    /// Send input through the application's [native hook](WindowView::on_native_input).
    ///
    /// Returns whether the app consumed the event. This only exercises the
    /// native hook and reconciliation. Use [`Self::window`] for widget input.
    pub fn native_input(
        &mut self,
        id: WindowId,
        event: &WindowEvent,
        scale_factor: f64,
    ) -> Handled {
        let runtime = self.driver.runtime.clone();
        let _entered = runtime.enter();
        let handled = self
            .driver
            .dispatch_native_input(id, &mut self.host, event, scale_factor);
        self.pump();
        handled
    }

    /// Drain the native window commands issued by the app, in dispatch order.
    /// The harness records requests without simulating the system window manager.
    pub fn take_window_commands(&mut self) -> Vec<(WindowId, crate::WindowCommand)> {
        std::mem::take(&mut self.host.commands)
    }

    /// Live window IDs in creation order.
    pub fn window_ids(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.host.windows.iter().map(|(id, _)| *id)
    }

    /// Interacts with one window, then routes its actions and reconciles all windows.
    ///
    /// Use [`TestHarness::render`] for a CPU snapshot, [`TestHarness::access_tree`]
    /// for accessibility and [`TestHarness::process_window_event`] for resize.
    /// Use [`Self::advance_time`] to keep the window and task clocks in sync.
    /// Leave queued actions for the driver to consume.
    ///
    /// # Panics
    ///
    /// Panics if the window is not open.
    #[track_caller]
    pub fn window<R>(
        &mut self,
        id: WindowId,
        f: impl FnOnce(&mut TestHarness<dyn Widget>) -> R,
    ) -> R {
        let result = f(self.host.window(id));
        self.pump();
        result
    }

    /// Transfers window focus, or clears it when given `None`.
    ///
    /// The first window starts focused. Subsequent windows do not steal focus.
    /// Closing a focused window leaves the remaining windows unfocused.
    /// Each change goes to the native input hook first. Consuming it keeps
    /// the event from widgets without changing which window owns native focus.
    /// To focus a widget in a window use [`TestHarness::focus_on`].
    ///
    /// # Panics
    ///
    /// Panics if the requested window is not open.
    #[track_caller]
    pub fn focus_window(&mut self, target: Option<WindowId>) {
        if let Some(id) = target {
            assert!(
                self.window_ids().any(|key| key == id),
                "no open window with id {id:?}"
            );
        }
        if self.host.focused == target {
            return;
        }
        let runtime = self.driver.runtime.clone();
        let _entered = runtime.enter();
        if let Some(id) = self.host.focused.take() {
            self.dispatch_focus(id, false);
        }
        // Losing focus can cause the application to close either window.
        if let Some(id) = target
            && self.window_ids().any(|key| key == id)
        {
            self.host.focused = Some(id);
            self.dispatch_focus(id, true);
        }
        self.pump();
    }

    fn dispatch_focus(&mut self, id: WindowId, focused: bool) {
        let scale = self.host.window(id).render_root().scale_factor();
        let handled = self.driver.dispatch_native_input(
            id,
            &mut self.host,
            &WindowEvent::Focused(focused),
            scale,
        );
        if !handled.is_handled() && self.window_ids().any(|key| key == id) {
            self.host
                .window(id)
                .process_text_event(TextEvent::WindowFocusChange(focused));
        }
    }

    /// Simulates a close request. The application decides which windows to keep.
    ///
    /// # Panics
    ///
    /// Panics if the window is not open.
    #[track_caller]
    pub fn request_close(&mut self, id: WindowId) {
        assert!(
            self.window_ids().any(|key| key == id),
            "no open window with id {id:?}"
        );
        let runtime = self.driver.runtime.clone();
        let _entered = runtime.enter();
        self.driver.request_close(id, &mut self.host);
        self.pump();
    }

    /// Wakes the application from outside, as an event loop proxy does.
    ///
    /// This runs the [`XilemAppParams::with_on_wake_up`] callback, also without
    /// any window.
    pub fn wake_up(&mut self) {
        let runtime = self.driver.runtime.clone();
        let _entered = runtime.enter();
        self.driver.wake_up(&mut self.host);
        self.pump();
    }

    /// Advances the paused Tokio clock and delivers one animation frame and
    /// due Masonry timers to every window, then processes their messages.
    pub fn advance_time(&mut self, elapsed: Duration) {
        self.driver.runtime.block_on(tokio::time::advance(elapsed));
        for (_, window) in &mut self.host.windows {
            window.advance_time(elapsed);
        }
        self.pump();
    }

    /// Drives ready tasks and dispatches queued messages without advancing time.
    ///
    /// Called automatically after interactions. Call explicitly after sending
    /// a message from outside the harness, e.g. through a [`MessageProxy`](crate::core::MessageProxy).
    /// Widget actions are serviced first, in window creation order. Async
    /// messages are then dispatched in the order received.
    ///
    /// # Panics
    ///
    /// Panics if the app fails to settle after 10,000 messages.
    pub fn pump(&mut self) {
        let runtime = self.driver.runtime.clone();
        let _entered = runtime.enter();
        for _ in 0..10_000 {
            if self.exited() {
                return;
            }
            if let Some((id, action, widget)) = self.host.windows.iter_mut().find_map(|(id, w)| {
                w.process_signals();
                w.pop_action_erased()
                    .map(|(action, widget)| (*id, action, widget))
            }) {
                self.driver
                    .dispatch_action(id, &mut self.host, widget, action);
                continue;
            }

            runtime.block_on(self.idle.notified());
            if !self.driver.dispatch_async_action(&mut self.host) {
                for (_, window) in &mut self.host.windows {
                    if window.render_root().needs_accessibility() {
                        window.redraw();
                    }
                }
                return;
            }
        }
        panic!("Xilem app did not settle after 10000 messages");
    }
}

// Share the widget harness's regular clipboard with the application. The
// primary selection is independent, even across focus and window changes.
struct TestClipboard {
    regular: Rc<RefCell<String>>,
    selections: InMemoryClipboard,
}

impl ClipboardProvider for TestClipboard {
    fn read(&mut self, kind: ClipboardKind) -> Result<String, ClipboardError> {
        match kind {
            ClipboardKind::Regular => Ok(self.regular.borrow().clone()),
            ClipboardKind::Primary => self.selections.read(kind),
        }
    }

    fn write(&mut self, kind: ClipboardKind, text: String) -> Result<(), ClipboardError> {
        match kind {
            ClipboardKind::Regular => {
                self.regular.replace(text);
                Ok(())
            }
            ClipboardKind::Primary => self.selections.write(kind, text),
        }
    }
}

#[derive(Default)]
struct TestHost {
    focused: Option<WindowId>,
    windows: Vec<(WindowId, TestHarness<dyn Widget>)>,
    clipboard: Rc<RefCell<String>>,
    commands: Vec<(WindowId, crate::WindowCommand)>,
    exited: bool,
}

impl TestHost {
    #[track_caller]
    fn window(&mut self, id: WindowId) -> &mut TestHarness<dyn Widget> {
        &mut self
            .windows
            .iter_mut()
            .find(|(key, _)| *key == id)
            .unwrap_or_else(|| panic!("no open window with id {id:?}"))
            .1
    }
}

impl DriverHost for TestHost {
    fn render_root(&mut self, id: WindowId) -> &mut RenderRoot {
        self.window(id).render_root()
    }

    fn create_window(&mut self, window: NewWindow) {
        assert!(
            !self.windows.iter().any(|(id, _)| *id == window.id),
            "duplicate window id {:?}",
            window.id,
        );
        let mut params = TestHarnessParams::default().with_background(window.base_color);
        if let Some(size) = window.attributes.inner_size {
            params.window_size = size.to_logical(params.scale_factor);
        }
        let mut harness =
            TestHarness::create_with(default_property_set(), window.root_widget, params);
        harness.set_title(window.attributes.title);
        harness.set_clipboard(self.clipboard.clone());
        if self.windows.is_empty() {
            self.focused = Some(window.id);
        } else {
            harness.process_text_event(TextEvent::WindowFocusChange(false));
        }
        self.windows.push((window.id, harness));
    }

    fn update_window<State>(
        &mut self,
        view: &WindowView<State>,
        prev: &WindowView<State>,
    ) -> &mut RenderRoot {
        let window = self.window(view.id);
        if view.options.reactive.title != prev.options.reactive.title {
            window.set_title(view.options.reactive.title.clone());
        }
        if view.base_color != prev.base_color
            && let Some(color) = view.base_color
        {
            window.set_background_color(color);
        }
        window.render_root()
    }

    fn command(&mut self, id: WindowId, command: crate::WindowCommand) {
        self.commands.push((id, command));
    }

    fn close_window(&mut self, id: WindowId) {
        if self.focused == Some(id) {
            self.focused = None;
        }
        self.windows.retain(|(key, _)| *key != id);
    }

    fn exit(&mut self) {
        self.exited = true;
    }
}

#[cfg(test)]
mod tests {
    use super::AppHarness;
    use crate::core::MessageProxy;
    use crate::core::views::fork;
    use crate::views::{label, task_raw};
    use crate::{WindowId, WindowView, window};

    #[derive(Default)]
    struct State {
        closed: bool,
        received: Vec<u32>,
        proxies: [Option<MessageProxy<u32>>; 2],
    }

    #[test]
    fn a_wake_up_only_handles_the_messages_sent_before_it() {
        let ids = [WindowId::next(), WindowId::next()];
        let mut app = AppHarness::new(State::default(), move |state: &mut State| {
            let count = if state.closed { 1 } else { 2 };
            (0..count).map(move |i| {
                let listen = task_raw(
                    move |proxy, state: &mut State| {
                        state.proxies[i] = Some(proxy);
                        async {}
                    },
                    |state: &mut State, message| {
                        state.received.push(message);
                        // A busy sender always has another message ready.
                        let proxy = state.proxies[0].as_ref().unwrap();
                        proxy.message(message + 10).unwrap();
                    },
                );
                window(ids[i], "Window", fork(label("Window"), listen))
            })
        });
        let [first, second] = app.state().proxies.clone().map(Option::unwrap);

        first.message(1).unwrap();
        first.message(2).unwrap();
        app.driver.wake_up(&mut app.host);
        assert_eq!(app.state().received, [1, 2]);

        // A message for a closed window does not hold up the ones behind it.
        second.message(3).unwrap();
        first.message(4).unwrap();
        app.driver.state.closed = true;
        app.driver.state_changed(&mut app.host);
        app.driver.wake_up(&mut app.host);
        assert_eq!(app.state().received, [1, 2, 11, 12, 4]);
    }

    #[derive(Default)]
    struct Background {
        requests: Vec<&'static str>,
        window: Option<(WindowId, &'static str)>,
        wake_ups: usize,
        quit: bool,
    }

    fn background(
        state: Background,
    ) -> AppHarness<
        Background,
        impl FnMut(&mut Background) -> std::vec::IntoIter<WindowView<Background>>,
    > {
        AppHarness::with_params(
            state,
            |state: &mut Background| {
                let view = state.window.map(|(id, title)| {
                    window(id, title, label(title))
                        .with_options(|o| o.on_close(|state: &mut Background| state.window = None))
                });
                Vec::from_iter(view).into_iter()
            },
            |params| {
                params
                    .with_keep_running(|state| !state.quit)
                    .with_on_wake_up(|state| {
                        state.wake_ups += 1;
                        let Some(title) = state.requests.pop() else {
                            return false;
                        };
                        state.quit = title == "quit";
                        state.window = (!state.quit).then(|| (WindowId::next(), title));
                        true
                    })
            },
        )
    }

    #[test]
    fn an_application_opens_windows_after_starting_without_any() {
        let mut app = background(Background::default());
        assert_eq!(app.window_ids().count(), 0);
        assert!(!app.exited());

        // Nothing is rebuilt unless the callback changed the state.
        app.wake_up();
        assert_eq!((app.state().wake_ups, app.window_ids().count()), (1, 0));

        for title in ["first", "second"] {
            app.edit_state(|state| state.requests.push(title));
            assert_eq!(app.window_ids().count(), 0);
            app.wake_up();
            let id = app.window_ids().next().expect("no window opened");
            assert_eq!(app.window(id, |w| w.title().to_owned()), title);
            let name = app.window(id, |w| w.access_tree().state().root().label());
            assert_eq!(name.as_deref(), Some(title));
            app.request_close(id);
            assert_eq!(app.window_ids().count(), 0);
            assert!(!app.exited());
        }

        app.edit_state(|state| state.requests.push("quit"));
        app.wake_up();
        assert!(app.exited());
    }
}
