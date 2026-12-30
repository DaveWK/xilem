// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Makes one step of drawing or ending a split fail on request, to test the
//! recovery.
//!
//! `MASONRY_SPLIT_FAULT` names the step. It fails once in the process.

use std::sync::{LazyLock, Mutex, PoisonError};

use crate::render_error::{Failure, RenderStage as Stage};
use crate::vello_util::{DeviceHandle, RenderContext};

/// The steps that can fail. Those with two surfaces fail for the second one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Create,
    Configure,
    Acquire,
    Paint,
    Present,
    /// This has no effect without a policy that recovers from device loss.
    Device,
    /// The window gets no image for the frame that removes the second surface.
    Stop,
}

impl Step {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "create" => Self::Create,
            "configure" => Self::Configure,
            "acquire" => Self::Acquire,
            "paint" => Self::Paint,
            "present" => Self::Present,
            "device" => Self::Device,
            "stop" => Self::Stop,
            _ => return None,
        })
    }
}

/// The step that still has to fail.
struct Armed(Option<Step>);

impl Armed {
    /// Whether `step` has to fail now.
    ///
    /// All steps but the creation wait until the window was `shown` with two
    /// surfaces, so that there is something to recover from.
    fn take(&mut self, step: Step, shown: bool) -> bool {
        let fails = self.0 == Some(step) && (shown || step == Step::Create);
        if fails {
            self.0 = None;
        }
        fails
    }
}

static ARMED: LazyLock<Mutex<Armed>> = LazyLock::new(|| {
    let name = std::env::var("MASONRY_SPLIT_FAULT").unwrap_or_default();
    let step = Step::parse(&name);
    if step.is_none() && !matches!(&*name, "" | "off") {
        tracing::warn!(name, "Unknown step in MASONRY_SPLIT_FAULT");
    }
    Mutex::new(Armed(step))
});

/// Whether `step` has to fail now. This is true only once.
pub(super) fn take(step: Step, shown: bool) -> bool {
    let mut armed = ARMED.lock().unwrap_or_else(PoisonError::into_inner);
    armed.take(step, shown)
}

/// Return an error in `stage` if `step` has to fail now.
pub(super) fn fail(step: Step, stage: Stage, shown: bool) -> Result<(), Failure> {
    if take(step, shown) {
        return Err(stage.failed("injected"));
    }
    Ok(())
}

/// Lose the device if that is the step that has to fail now.
///
/// WGPU cannot do this on request. Destroying the device invalidates it in the
/// same way, but does not count as a loss, so that has to be recorded here.
pub(super) fn lose_device(cx: &RenderContext, device: &DeviceHandle, shown: bool) {
    if let Some(loss) = &cx.loss
        && take(Step::Device, shown)
    {
        loss.inject("injected");
        device.device.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::{Armed, Step};

    #[test]
    fn a_fault_fires_once_after_a_good_frame() {
        for step in [
            Step::Configure,
            Step::Acquire,
            Step::Paint,
            Step::Present,
            Step::Device,
            Step::Stop,
        ] {
            let mut armed = Armed(Some(step));
            assert!(!armed.take(step, false), "{step:?} without a good frame");
            assert!(!armed.take(Step::Create, true), "another step");
            assert!(armed.take(step, true));
            assert!(!armed.take(step, true), "{step:?} twice");
        }
    }

    #[test]
    fn the_first_child_fails_to_be_created() {
        let mut armed = Armed(Some(Step::Create));
        assert!(armed.take(Step::Create, false));
        assert!(!armed.take(Step::Create, false));
        assert!(!Armed(None).take(Step::Create, false));
    }

    #[test]
    fn every_step_has_a_name() {
        for (name, step) in [
            ("create", Step::Create),
            ("configure", Step::Configure),
            ("acquire", Step::Acquire),
            ("paint", Step::Paint),
            ("present", Step::Present),
            ("device", Step::Device),
            ("stop", Step::Stop),
        ] {
            assert_eq!(Step::parse(name), Some(step));
        }
        assert_eq!(Step::parse("off"), None);
        assert_eq!(Step::parse(""), None);
    }
}
