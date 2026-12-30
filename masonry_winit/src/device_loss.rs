// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Bridge WGPU's callback to the event loop without retaining the device.

use std::sync::{Arc, OnceLock, Weak};

use wgpu::DeviceLostReason;

use crate::render_error::{Failure, RenderStage};
use crate::winit_types::Recovery;
use crate::{MasonryUserEvent, WindowId};

/// One allocation per device. Its identity is the generation, even if another
/// device is subsequently created for the same window and event loop.
#[derive(Debug, Default)]
pub(crate) struct DeviceLoss(Arc<OnceLock<String>>);

/// A private wakeup. Neither queued events nor the callback keep a generation alive.
#[derive(Debug)]
pub(crate) struct DeviceLost(Weak<OnceLock<String>>);

impl DeviceLoss {
    pub(crate) fn callback<F>(
        &self,
        window: WindowId,
        send: F,
    ) -> impl Fn(DeviceLostReason, String) + Send + use<F>
    where
        F: Fn(MasonryUserEvent) + Send + 'static,
    {
        let generation = Arc::downgrade(&self.0);
        move |reason, message| {
            // This can run on a driver thread or synchronously inside a
            // submission. Only publish the first unexpected loss here.
            if reason != DeviceLostReason::Destroyed
                && let Some(loss) = generation.upgrade()
                && loss.set(message).is_ok()
            {
                send(Recovery::DeviceLost(window, DeviceLost(generation.clone())).into());
            }
        }
    }

    pub(crate) fn matches(&self, event: &DeviceLost) -> bool {
        Weak::ptr_eq(&event.0, &Arc::downgrade(&self.0))
    }

    /// Record a loss that WGPU does not report, to test the recovery.
    #[cfg(all(target_os = "linux", feature = "split_surface_faults"))]
    pub(crate) fn inject(&self, message: &str) {
        let _ = self.0.set(message.to_owned());
    }

    pub(crate) fn check(&self) -> Result<(), Failure> {
        match self.0.get() {
            Some(message) => Err(RenderStage::DeviceLost.failed(message.clone())),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RecoveryEvent;
    use std::sync::mpsc;

    #[test]
    fn only_first_unexpected_loss_wakes_the_loop() {
        let id = WindowId::next();
        let (tx, rx) = mpsc::channel();
        let loss = DeviceLoss::default();
        let callback = loss.callback(id, move |event| tx.send(event).unwrap());
        callback(DeviceLostReason::Destroyed, String::new());
        loss.check().unwrap();
        assert!(rx.try_recv().is_err());
        std::thread::spawn(move || {
            callback(DeviceLostReason::Unknown, "driver reset".into());
            callback(DeviceLostReason::Unknown, "duplicate".into());
        })
        .join()
        .unwrap();

        let MasonryUserEvent::Recovery(RecoveryEvent(Recovery::DeviceLost(window, event))) =
            rx.try_recv().unwrap()
        else {
            panic!("expected a loss event");
        };
        assert_eq!(window, id);
        assert!(rx.try_recv().is_err());
        assert!(loss.matches(&event));
        let error = loss.check().unwrap_err().at(id);
        assert_eq!(error.stage, RenderStage::DeviceLost);
        assert_eq!(
            std::error::Error::source(&error).unwrap().to_string(),
            "driver reset"
        );

        let next = DeviceLoss::default();
        assert!(!next.matches(&event));
        drop(loss);
        assert!(!next.matches(&event));
        next.check().unwrap();
    }

    #[test]
    fn retired_device_cannot_wake_the_loop() {
        let loss = DeviceLoss::default();
        let callback = loss.callback(WindowId::next(), |_| panic!("stale wakeup"));
        drop(loss);
        callback(DeviceLostReason::Unknown, "late".into());
    }
}
