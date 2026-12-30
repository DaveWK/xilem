// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

use std::error::Error;
use std::fmt;

use crate::window::WindowId;

/// Operation that failed while preparing or presenting a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RenderStage {
    /// Creating the WGPU instance.
    Instance,
    /// Selecting a compatible adapter.
    Adapter,
    /// Requesting a logical device.
    Device,
    /// WGPU reported the loss of the shared device.
    DeviceLost,
    /// Constructing the texture renderer.
    Renderer,
    /// Creating a native surface.
    Surface,
    /// Selecting a supported surface format.
    Format,
    /// Creating a surface blitter.
    Blitter,
    /// Configuring or reconfiguring the surface.
    Configure,
    /// Allocating intermediate textures.
    Target,
    /// Obtaining a frame buffer.
    Acquire,
    /// Painting the frame.
    Paint,
    /// Encoding or submitting GPU commands.
    Submit,
    /// Presenting a GPU or software frame.
    Present,
    /// Waiting for GPU work to finish.
    Poll,
}

/// A rendering failure, including the stable id of the affected window.
///
/// [`Error::source`] preserves the backend error when available.
#[derive(Debug)]
#[non_exhaustive]
pub struct RenderError {
    /// The window whose operation failed. For an asynchronous device loss
    /// this identifies the window used to select the device, which may have
    /// already closed. All windows share the device.
    pub window_id: WindowId,
    /// The failed operation.
    pub stage: RenderStage,
    cause: Box<dyn Error>,
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} failed for {:?}: {}",
            self.stage, self.window_id, self.cause
        )
    }
}

impl Error for RenderError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.cause)
    }
}

// Device and surface helpers have no dependency on the window registry.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) stage: RenderStage,
    cause: Box<dyn Error>,
}

impl RenderStage {
    pub(crate) fn failed(self, cause: impl Into<Box<dyn Error>>) -> Failure {
        Failure {
            stage: self,
            cause: cause.into(),
        }
    }
}

impl Failure {
    pub(crate) fn at(self, window_id: WindowId) -> RenderError {
        RenderError {
            window_id,
            stage: self.stage,
            cause: self.cause,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Frame {
    Presented,
    Skipped,
}
