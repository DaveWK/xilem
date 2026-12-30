// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Text clipboards shared by all windows on the event loop thread.

use std::cell::RefCell;
use std::error::Error;
use std::fmt;
use std::rc::Rc;

use winit::event_loop::OwnedDisplayHandle;

/// The selection targeted by an explicit clipboard operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardKind {
    /// The ordinary copy and paste clipboard.
    Regular,
    /// The primary selection, traditionally pasted with the middle button.
    Primary,
}

/// Failure to initialize or access a clipboard.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ClipboardError {
    /// The platform does not support this selection.
    Unsupported(ClipboardKind),
    /// No text is available.
    Empty,
    /// A provider attempted to access itself during another operation.
    Busy,
    /// A connection or transfer failed.
    Backend(Rc<dyn Error>),
}

impl ClipboardError {
    /// Preserve the original error from a platform provider.
    pub fn backend(error: impl Into<Box<dyn Error>>) -> Self {
        Self::Backend(Rc::from(error.into()))
    }
}

impl fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(kind) => write!(f, "{kind:?} clipboard is unsupported"),
            Self::Empty => f.write_str("clipboard contains no text"),
            Self::Busy => f.write_str("clipboard is already in use"),
            Self::Backend(error) => write!(f, "clipboard error: {error}"),
        }
    }
}

impl Error for ClipboardError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Backend(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// An event-loop-local text clipboard. Unsupported selections should return
/// [`ClipboardError::Unsupported`] without touching the other selection.
pub trait ClipboardProvider {
    /// Read text from a selection.
    fn read(&mut self, kind: ClipboardKind) -> Result<String, ClipboardError>;

    /// Replace the text in a selection.
    fn write(&mut self, kind: ClipboardKind, text: String) -> Result<(), ClipboardError>;
}

/// A shared handle to the application's clipboard.
///
/// Clones refer to the same provider. Keep a clone in app state to access it
/// when processing messages from background tasks on the event loop thread.
/// A failed factory produces a handle returning the connection error.
#[derive(Clone)]
pub struct Clipboard(Rc<Inner>);

struct Inner {
    provider: Result<RefCell<Box<dyn ClipboardProvider>>, ClipboardError>,
    // Field order keeps the display alive until after provider shutdown, even
    // if a clone of the clipboard outlives the event loop.
    _display: Option<OwnedDisplayHandle>,
}

impl fmt::Debug for Clipboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clipboard").finish_non_exhaustive()
    }
}

impl Clipboard {
    /// Wrap a custom provider for use on this thread.
    pub fn new(provider: impl ClipboardProvider + 'static) -> Self {
        Self(Rc::new(Inner {
            provider: Ok(RefCell::new(Box::new(provider))),
            _display: None,
        }))
    }

    /// Create two initially empty selections without opening a display.
    pub fn in_memory() -> Self {
        Self::new(InMemoryClipboard::default())
    }

    pub(crate) fn connect(
        display: OwnedDisplayHandle,
        factory: impl FnOnce(OwnedDisplayHandle) -> Result<Box<dyn ClipboardProvider>, ClipboardError>,
    ) -> Self {
        Self(Rc::new(Inner {
            provider: factory(display.clone()).map(RefCell::new),
            _display: Some(display),
        }))
    }

    fn provider(
        &self,
    ) -> Result<std::cell::RefMut<'_, Box<dyn ClipboardProvider>>, ClipboardError> {
        self.0
            .provider
            .as_ref()
            .map_err(Clone::clone)?
            .try_borrow_mut()
            .map_err(|_| ClipboardError::Busy)
    }

    /// Read text from the requested selection.
    pub fn read(&self, kind: ClipboardKind) -> Result<String, ClipboardError> {
        self.provider()?.read(kind)
    }

    /// Replace the text in the requested selection.
    pub fn write(&self, kind: ClipboardKind, text: String) -> Result<(), ClipboardError> {
        self.provider()?.write(kind, text)
    }
}

/// A display-independent provider for tests. Each selection starts empty.
#[derive(Default)]
pub struct InMemoryClipboard {
    regular: Option<String>,
    primary: Option<String>,
}

impl fmt::Debug for InMemoryClipboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryClipboard").finish_non_exhaustive()
    }
}

impl InMemoryClipboard {
    fn selection(&mut self, kind: ClipboardKind) -> &mut Option<String> {
        match kind {
            ClipboardKind::Regular => &mut self.regular,
            ClipboardKind::Primary => &mut self.primary,
        }
    }
}

impl ClipboardProvider for InMemoryClipboard {
    fn read(&mut self, kind: ClipboardKind) -> Result<String, ClipboardError> {
        self.selection(kind).clone().ok_or(ClipboardError::Empty)
    }

    fn write(&mut self, kind: ClipboardKind, text: String) -> Result<(), ClipboardError> {
        *self.selection(kind) = Some(text);
        Ok(())
    }
}

type Selection = Box<dyn copypasta::ClipboardProvider>;

/// The clipboard of the desktop that the event loop is connected to.
pub(crate) struct SystemClipboard {
    regular: Option<Selection>,
    primary: Option<Selection>,
    // Field order keeps the display alive until after both selections are closed.
    _display: OwnedDisplayHandle,
}

impl SystemClipboard {
    /// Connect to the selections of a Wayland display. Other platforms open each selection when it
    /// is first used.
    ///
    /// Wayland clients can only set a selection in response to an input event, so the clipboard has
    /// to see the events from before the first copy.
    pub(crate) fn new(display: OwnedDisplayHandle) -> Self {
        let (regular, primary) = wayland_selections(&display).unzip();
        Self {
            regular,
            primary,
            _display: display,
        }
    }

    fn selection(
        &mut self,
        kind: ClipboardKind,
    ) -> Result<&mut dyn copypasta::ClipboardProvider, ClipboardError> {
        let slot = match kind {
            ClipboardKind::Regular => &mut self.regular,
            ClipboardKind::Primary => &mut self.primary,
        };
        if let Some(provider) = slot {
            return Ok(provider.as_mut());
        }
        let provider: Selection = match kind {
            ClipboardKind::Regular
                if !cfg!(any(
                    target_os = "android",
                    target_os = "ios",
                    target_arch = "wasm32"
                )) =>
            {
                Box::new(copypasta::ClipboardContext::new().map_err(system_error)?)
            }
            #[cfg(all(
                unix,
                not(any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "android",
                    target_os = "emscripten"
                ))
            ))]
            ClipboardKind::Primary => {
                use copypasta::x11_clipboard::{Primary, X11ClipboardContext};
                Box::new(X11ClipboardContext::<Primary>::new().map_err(system_error)?)
            }
            _ => return Err(ClipboardError::Unsupported(kind)),
        };
        Ok(slot.insert(provider).as_mut())
    }
}

/// Open the regular and the primary selection of a Wayland display.
///
/// They must be dropped before the display.
#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "android",
        target_os = "emscripten"
    ))
))]
fn wayland_selections(display: &OwnedDisplayHandle) -> Option<(Selection, Selection)> {
    use copypasta::wayland_clipboard::create_clipboards_from_external;
    use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

    let RawDisplayHandle::Wayland(handle) = display.display_handle().ok()?.as_raw() else {
        return None;
    };
    #[expect(
        unsafe_code,
        reason = "The clipboard shares winit's Wayland connection"
    )]
    // SAFETY: The display is valid, and `SystemClipboard` keeps it until it has dropped both
    // selections.
    let (primary, regular) =
        unsafe { create_clipboards_from_external(handle.display.as_ptr().cast()) };
    Some((Box::new(regular), Box::new(primary)))
}

#[cfg(not(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "android",
        target_os = "emscripten"
    ))
)))]
fn wayland_selections(_: &OwnedDisplayHandle) -> Option<(Selection, Selection)> {
    None
}

fn system_error(error: Box<dyn Error + Send + Sync>) -> ClipboardError {
    ClipboardError::backend(error as Box<dyn Error>)
}

impl ClipboardProvider for SystemClipboard {
    fn read(&mut self, kind: ClipboardKind) -> Result<String, ClipboardError> {
        self.selection(kind)?.get_contents().map_err(system_error)
    }

    fn write(&mut self, kind: ClipboardKind, text: String) -> Result<(), ClipboardError> {
        self.selection(kind)?
            .set_contents(text)
            .map_err(system_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ClipboardKind::{Primary, Regular};

    #[test]
    fn independent_selections_shared_by_clones() {
        let clipboard = Clipboard::in_memory();
        let other = clipboard.clone();
        assert!(
            matches!(clipboard.read(Regular), Err(ClipboardError::Empty)),
            "expected empty clipboard"
        );
        other.write(Regular, "one".into()).unwrap();
        assert!(
            matches!(clipboard.read(Primary), Err(ClipboardError::Empty)),
            "regular selection leaked"
        );
        clipboard.write(Primary, "two".into()).unwrap();
        assert_eq!(clipboard.read(Regular).unwrap(), "one");
        assert_eq!(other.read(Primary).unwrap(), "two");
        other.write(Regular, String::new()).unwrap();
        assert_eq!(clipboard.read(Regular).unwrap(), "");
        assert_eq!(clipboard.read(Primary).unwrap(), "two");
    }

    #[test]
    fn reentrant_access_returns_an_error() {
        let clipboard = Clipboard::in_memory();
        let _guard = clipboard.provider().unwrap();
        assert!(
            matches!(clipboard.read(Regular), Err(ClipboardError::Busy)),
            "reentrant read succeeded"
        );
        assert!(
            matches!(
                clipboard.write(Primary, String::new()),
                Err(ClipboardError::Busy)
            ),
            "reentrant write succeeded"
        );
    }

    #[test]
    fn preserves_native_causes() {
        let cause: Box<dyn Error> = std::io::Error::other("transfer failed").into();
        let error = ClipboardError::backend(cause);
        assert_eq!(error.source().unwrap().to_string(), "transfer failed");
    }
}
