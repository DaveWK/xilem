// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Exercise the public harness with the same app logic used by a multi-window editor.

#![cfg(feature = "testing")]

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use xilem::core::MessageProxy;
use xilem::core::views::fork;
use xilem::dpi::{LogicalSize, PhysicalSize};
use xilem::masonry::accesskit::Role;
use xilem::masonry::core::{PointerButton, Widget, WidgetTag, WindowEvent};
use xilem::masonry::testing::TestHarness;
use xilem::masonry::widgets::{Button, TextArea};
use xilem::peniko::Color;
use xilem::testing::AppHarness;
use xilem::views::{flex_col, task, text_button, text_input};
use xilem::{WindowId, WindowView, tokio, window};

struct Editor {
    main: WindowId,
    preview: Option<WindowId>,
    draft: String,
    saved: String,
    replies: Vec<u32>,
    proxy: Option<MessageProxy<u32>>,
    completion: Option<tokio::sync::oneshot::Receiver<()>>,
    quit: bool,
}

impl Editor {
    fn new() -> Self {
        Self {
            main: WindowId::next(),
            preview: None,
            draft: String::new(),
            saved: String::new(),
            replies: Vec::new(),
            proxy: None,
            completion: None,
            quit: false,
        }
    }
}

fn harness(
    state: Editor,
) -> AppHarness<Editor, impl FnMut(&mut Editor) -> Box<dyn Iterator<Item = WindowView<Editor>>>> {
    AppHarness::with_params(
        state,
        |state: &mut Editor| Box::new(editor(state)) as Box<dyn Iterator<Item = _>>,
        |params| params.with_keep_running(|state| !state.quit),
    )
}

fn editor(state: &mut Editor) -> impl Iterator<Item = WindowView<Editor>> + use<> {
    let main = window(
        state.main,
        format!("Saved {}", state.saved),
        flex_col((
            text_input(state.draft.clone(), |s: &mut Editor, text| s.draft = text),
            text_button("Preview", |s: &mut Editor| {
                s.preview = Some(WindowId::next());
            }),
        )),
    )
    .with_options(|opts| {
        opts.with_initial_inner_size(LogicalSize::new(320, 180))
            .on_close(|s| s.quit = true)
    })
    .with_base_color(if state.saved.is_empty() {
        Color::BLACK
    } else {
        Color::WHITE
    });

    let preview = state.preview.map(|id| {
        window(
            id,
            "Preview",
            fork(
                flex_col((
                    text_input(state.saved.clone(), |s: &mut Editor, text| s.saved = text),
                    text_button("Save", |s: &mut Editor| s.saved = s.draft.clone()),
                )),
                task(
                    |proxy, s: &mut Editor| {
                        s.proxy = Some(proxy.clone());
                        async move {
                            tokio::task::yield_now().await;
                            proxy.message(0).unwrap();
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            proxy.message(1).unwrap();
                        }
                    },
                    |s, reply| s.replies.push(reply),
                ),
            ),
        )
        .with_options(|opts| opts.on_close(|s| s.preview = None))
    });
    std::iter::once(main).chain(preview)
}

fn find<W: Widget>(window: &mut TestHarness<dyn Widget>) -> WidgetTag<W> {
    let mut id = None;
    window.inspect_widgets(|widget| {
        if widget.downcast::<W>().is_some() {
            assert!(
                id.replace(widget.id()).is_none(),
                "expected a unique widget"
            );
        }
    });
    window.make_tag_for_widget(id.expect("missing widget"))
}

fn open_preview(window: &mut TestHarness<dyn Widget>) {
    let button = find::<Button>(window);
    window.mouse_click_on(button, Some(PointerButton::Primary));
}

#[test]
fn user_actions_reconcile_windows_and_keep_surviving_widgets() {
    let mut app = harness(Editor::new());
    let main = app.state().main;
    assert_eq!(app.window_ids().collect::<Vec<_>>(), [main]);
    let field = app.window(main, |w| {
        let field = find::<TextArea<true>>(w);
        w.focus_on(field);
        w.keyboard_type_chars("draft");
        field
    });
    assert_eq!(app.state().draft, "draft");
    app.window(main, open_preview);
    let preview = app.state().preview.unwrap();
    assert_eq!(app.window_ids().collect::<Vec<_>>(), [main, preview]);
    app.window(preview, |w| {
        let save = find::<Button>(w);
        assert_eq!(w.access_node(save).unwrap().role(), Role::Button);
        w.accessibility_click_on(save);
    });
    assert_eq!(app.state().saved, "draft");
    app.window(main, |w| {
        assert_eq!(w.title(), "Saved draft");
        assert_eq!(w.get_widget(field).text().to_string(), "draft");
    });
    app.window(preview, |w| {
        let input = find::<TextArea<true>>(w);
        assert_eq!(
            w.access_node(input).unwrap().value().as_deref(),
            Some("draft")
        );
    });
    app.request_close(preview);
    assert_eq!(app.window_ids().collect::<Vec<_>>(), [main]);
    assert!(app.state().preview.is_none(), "expected close callback");
    app.request_close(main);
    assert!(app.exited(), "main window should request app exit");
}

#[test]
fn task_and_proxy_messages_follow_their_window_and_virtual_time() {
    let mut app = harness(Editor::new());
    let main = app.state().main;
    app.window(main, open_preview);
    let preview = app.state().preview.unwrap();
    let proxy = app.state().proxy.clone().unwrap();
    assert_eq!(app.state().replies, [0]);
    app.advance_time(Duration::from_millis(99));
    assert_eq!(app.state().replies, [0], "timer fired early");
    app.advance_time(Duration::from_millis(1));
    assert_eq!(app.state().replies, [0, 1]);
    proxy.message(2).unwrap();
    proxy.message(3).unwrap();
    app.pump();
    assert_eq!(app.state().replies, [0, 1, 2, 3]);

    app.request_close(preview);
    app.window(main, open_preview);
    proxy.message(4).unwrap();
    app.pump();
    assert_eq!(app.state().replies, [0, 1, 2, 3, 0]);
    app.advance_time(Duration::from_millis(100));
    assert_eq!(app.state().replies, [0, 1, 2, 3, 0, 1]);
    drop(app);
    assert!(proxy.message(5).is_err(), "driver should have disconnected");
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
#[test]
fn copy_and_paste_across_windows_preserves_widget_focus() {
    use xilem::masonry::core::keyboard::{Key, KeyState};
    use xilem::masonry::core::{KeyboardEvent, Modifiers, TextEvent};

    let mut state = Editor::new();
    let main = state.main;
    let preview = WindowId::next();
    state.preview = Some(preview);
    let mut app = harness(state);
    assert_eq!(app.window_ids().collect::<Vec<_>>(), [main, preview]);
    app.window(preview, |w| {
        assert!(
            !w.root_widget().ctx().is_window_focused(),
            "preview took initial focus"
        );
    });
    app.window(main, |w| {
        let field = find::<TextArea<true>>(w);
        w.focus_on(field);
        w.keyboard_type_chars("shared");
        for key in ["a", "c"] {
            w.process_text_event(TextEvent::Keyboard(KeyboardEvent {
                state: KeyState::Down,
                key: Key::Character(key.into()),
                modifiers: if cfg!(target_os = "macos") {
                    Modifiers::META
                } else {
                    Modifiers::CONTROL
                },
                ..KeyboardEvent::default()
            }));
        }
    });
    app.focus_window(Some(preview));
    app.window(main, |w| {
        assert!(
            !w.root_widget().ctx().is_window_focused(),
            "main window retained focus"
        );
        assert!(
            w.access_tree().state().focus().is_none(),
            "unexpected accessibility focus"
        );
    });
    app.window(preview, |w| {
        w.press_tab_key(false);
        let field = find::<TextArea<true>>(w);
        assert_eq!(w.focused_widget_id(), Some(w.get_widget(field).id()));
        assert_eq!(w.clipboard_contents(), "shared");
        w.process_text_event(TextEvent::ClipboardPaste(w.clipboard_contents()));
    });
    assert_eq!(app.state().saved, "shared");
    app.window(preview, |w| {
        let field = find::<TextArea<true>>(w);
        assert!(
            w.access_node(field).unwrap().is_focused(),
            "missing accessibility focus"
        );
    });
    app.focus_window(None);
    app.window(preview, |w| {
        let field = find::<TextArea<true>>(w);
        assert!(
            !w.access_node(field).unwrap().is_focused(),
            "unexpected accessibility focus"
        );
        assert_eq!(w.focused_widget_id(), Some(w.get_widget(field).id()));
    });
}

#[test]
fn window_size_and_reactive_background_reach_cpu_snapshots() {
    if std::env::var("SKIP_RENDER_TESTS").is_ok_and(|it| !it.is_empty()) {
        return;
    }
    let mut app = harness(Editor::new());
    let main = app.state().main;
    app.window(main, |w| {
        assert_eq!(w.window_size(), PhysicalSize::new(320, 180));
        assert_eq!(w.render().dimensions(), (320, 180));
        w.process_window_event(WindowEvent::Resize(PhysicalSize::new(360, 200)));
        assert_eq!(w.window_size(), PhysicalSize::new(360, 200));
        let field = find::<TextArea<true>>(w);
        w.focus_on(field);
        w.keyboard_type_chars("save");
    });
    app.window(main, open_preview);
    let preview = app.state().preview.unwrap();
    let before = app.window(main, |w| w.render());
    app.window(preview, |w| {
        let button = find::<Button>(w);
        w.accessibility_click_on(button);
    });
    let after = app.window(main, |w| w.render());
    assert_eq!(after.dimensions(), (360, 200));
    assert_eq!(before.get_pixel(359, 199).0, [0, 0, 0, 255]);
    assert_eq!(after.get_pixel(359, 199).0, [255; 4]);
    assert!(
        after == app.window(main, |w| w.render()),
        "rendering changed the frame"
    );
}

#[test]
fn editing_state_builds_and_tears_down_a_pending_task() {
    use tokio::sync::oneshot::{self, error::TryRecvError};

    let mut app = AppHarness::new(Editor::new(), |s| {
        s.preview
            .map(|id| {
                window(
                    id,
                    "Pending",
                    fork(
                        text_button("Cancel", |s: &mut Editor| s.preview = None),
                        task(
                            |_: MessageProxy<()>, s: &mut Editor| {
                                let (sender, receiver) = oneshot::channel();
                                s.completion = Some(receiver);
                                async move {
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                    let _ = sender.send(());
                                }
                            },
                            |_, ()| {},
                        ),
                    ),
                )
            })
            .into_iter()
    });
    assert_eq!(app.window_ids().count(), 0);
    let id = WindowId::next();
    app.edit_state(|s| s.preview = Some(id));
    let mut completion = app.edit_state(|s| s.completion.take().unwrap());
    assert_eq!(completion.try_recv(), Err(TryRecvError::Empty));
    app.window(id, |w| {
        let cancel = find::<Button>(w);
        w.accessibility_click_on(cancel);
    });
    assert_eq!(app.window_ids().count(), 0);
    assert_eq!(completion.try_recv(), Err(TryRecvError::Closed));
}

#[test]
fn virtual_time_drives_widget_timers_without_advancing_on_render() {
    if std::env::var("SKIP_RENDER_TESTS").is_ok_and(|it| !it.is_empty()) {
        return;
    }
    let mut app = harness(Editor::new());
    let main = app.state().main;
    app.window(main, |w| w.press_tab_key(false));
    let visible = app.window(main, |w| w.render());
    app.advance_time(Duration::from_millis(499));
    assert!(
        visible == app.window(main, |w| w.render()),
        "caret blinked early"
    );
    app.advance_time(Duration::from_millis(1));
    assert!(
        visible != app.window(main, |w| w.render()),
        "caret did not blink"
    );
}

#[test]
fn local_rebuild_does_not_rerun_application_logic() {
    use xilem::core::MessageResult;
    use xilem::core::views::map_message_result;

    let builds = Rc::new(Cell::new(0));
    let count = builds.clone();
    let mut app = AppHarness::new(Editor::new(), move |s| {
        count.set(count.get() + 1);
        let button = text_button("Refresh", |s: &mut Editor| s.replies.push(1));
        let local = map_message_result(button, |_, _| MessageResult::RequestRebuild);
        std::iter::once(window(s.main, "Refresh", local))
    });
    let id = app.state().main;
    app.window(id, |w| {
        let button = find::<Button>(w);
        w.accessibility_click_on(button);
    });
    assert_eq!(app.state().replies, [1]);
    drop(app);
    assert_eq!(builds.get(), 1);
}

#[test]
fn native_input_reconciles_commands_and_shares_the_widget_clipboard() {
    use xilem::masonry::core::Handled;
    use xilem::winit::event::{Ime, WindowEvent};
    use xilem::{Clipboard, ClipboardKind, InputDisposition, WindowCommand};

    struct Model {
        clipboard: Option<Clipboard>,
        commands: Vec<WindowCommand>,
    }

    let id = WindowId::next();
    let mut app = AppHarness::with_params(
        Model {
            clipboard: None,
            commands: vec![WindowCommand::SetMaximized(true)],
        },
        move |state| {
            std::iter::once(
                window(id, "input", xilem::views::label("input"))
                    .with_commands(state.commands.drain(..))
                    .on_native_input(|state: &mut Model, _, event, _| {
                        if let WindowEvent::Ime(Ime::Commit(text)) = event {
                            let clipboard = state.clipboard.as_ref().unwrap();
                            clipboard
                                .write(ClipboardKind::Regular, text.clone())
                                .unwrap();
                            clipboard
                                .write(ClipboardKind::Primary, "selection".into())
                                .unwrap();
                            state.commands.push(WindowCommand::Focus);
                            InputDisposition::RebuildAndConsume
                        } else {
                            InputDisposition::Pass
                        }
                    }),
            )
        },
        |params| {
            params.with_on_clipboard_ready(|state, clipboard| state.clipboard = Some(clipboard))
        },
    );
    assert_eq!(
        app.take_window_commands(),
        [(id, WindowCommand::SetMaximized(true))]
    );
    let commit = WindowEvent::Ime(Ime::Commit("sample".into()));
    assert_eq!(app.native_input(id, &commit, 1.25), Handled::Yes);
    assert_eq!(app.take_window_commands(), [(id, WindowCommand::Focus)]);
    assert_eq!(app.window(id, |w| w.clipboard_contents()), "sample");
    assert_eq!(
        app.state()
            .clipboard
            .as_ref()
            .unwrap()
            .read(ClipboardKind::Primary)
            .unwrap(),
        "selection"
    );
    app.edit_state(|_| ());
    assert!(app.take_window_commands().is_empty());
}

#[test]
fn native_focus_changes_precede_widgets_and_survive_closing_a_window() {
    use xilem::InputDisposition;
    use xilem::views::label;
    use xilem::winit::event::WindowEvent as NativeEvent;

    let mut state = Editor::new();
    let main = state.main;
    let preview = WindowId::next();
    state.preview = Some(preview);
    let mut app = AppHarness::new(state, move |app| {
        [Some(main), app.preview]
            .into_iter()
            .flatten()
            .map(move |id| {
                window(id, "Test", label("Test")).on_native_input(
                    move |app: &mut Editor, target, event, scale| {
                        assert_eq!(id, target);
                        assert_eq!(scale, 1.);
                        match event {
                            NativeEvent::Focused(false) if id == main => {
                                app.draft.push('a');
                                InputDisposition::Pass
                            }
                            NativeEvent::Focused(true) if id == preview => {
                                app.draft.push('b');
                                InputDisposition::Consume
                            }
                            NativeEvent::Focused(false) if id == preview => {
                                app.draft.push('c');
                                app.preview = None;
                                InputDisposition::Rebuild
                            }
                            NativeEvent::Focused(true) if id == main => {
                                app.draft.push('d');
                                InputDisposition::Pass
                            }
                            _ => panic!("unexpected event {event:?}"),
                        }
                    },
                )
            })
    });
    app.focus_window(Some(preview));
    app.focus_window(Some(preview));
    assert_eq!(app.state().draft, "ab");
    for id in [main, preview] {
        app.window(id, |w| {
            assert!(
                !w.root_widget().ctx().is_window_focused(),
                "widget gained focus"
            );
        });
    }
    app.focus_window(Some(main));
    assert_eq!(app.state().draft, "abcd");
    assert_eq!(app.window_ids().collect::<Vec<_>>(), [main]);
    app.window(main, |w| {
        assert!(
            w.root_widget().ctx().is_window_focused(),
            "missing main focus"
        );
    });
}
