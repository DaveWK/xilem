// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Backend lifetime and recovery, independent of the native event loop.

use imaging::RenderSource;

use super::{Backend, RendererPolicy};
#[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
use crate::cpu::CpuBackend;
use crate::render_error::{Failure, Frame, RenderError, RenderStage};
use crate::window::WindowId;

type FrameResult = Result<Frame, Failure>;

impl<G> Backend<G> {
    pub(super) fn start(
        &mut self,
        policy: RendererPolicy,
        window_id: WindowId,
        setup: impl FnOnce() -> Result<G, Failure>,
        notify: impl FnOnce(&RenderError),
    ) {
        if !matches!(self, Self::Pending) {
            return;
        }
        #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
        if policy == RendererPolicy::Cpu {
            tracing::info!("Presenting windows with Vello CPU");
            *self = Self::Cpu(Box::new(CpuBackend::new()));
            return;
        }
        match setup() {
            Ok(gpu) => {
                tracing::info!("Initialized WGPU renderer");
                *self = Self::Gpu(Box::new(gpu));
            }
            Err(failure) => self.recover(policy, failure.at(window_id), notify),
        }
    }

    pub(super) fn recover(
        &mut self,
        policy: RendererPolicy,
        error: RenderError,
        notify: impl FnOnce(&RenderError),
    ) {
        if !policy.recover() {
            panic!("WGPU setup failed: {error}");
        }
        #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
        {
            tracing::warn!("Falling back to Vello CPU: {error}");
            // Release every swapchain and the shared device before notifying
            // clients or acquiring a software surface.
            *self = Self::Cpu(Box::new(CpuBackend::new()));
            notify(&error);
        }
        #[cfg(not(all(feature = "cpu", not(target_arch = "wasm32"))))]
        {
            let _ = notify;
            unreachable!("software policy requires native CPU support");
        }
    }

    pub(super) fn present(
        &mut self,
        policy: RendererPolicy,
        window_id: WindowId,
        source: &mut dyn RenderSource,
        gpu_frame: impl FnOnce(&mut G, &mut Option<&mut dyn RenderSource>) -> FrameResult,
        #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))] cpu_frame: impl FnOnce(
            &mut CpuBackend,
            &mut dyn RenderSource,
        )
            -> FrameResult,
        notify: impl FnOnce(&RenderError),
    ) -> Result<Frame, RenderError> {
        // A surface can fail before or after the frame is painted. Only a
        // source that the renderer never took can be used again.
        let mut source = Some(source);
        if let Self::Gpu(gpu) = self {
            match gpu_frame(gpu, &mut source) {
                Ok(frame) => return Ok(frame),
                // A failed paint or poll may have consumed or presented the
                // source. Never replay it after either operation.
                Err(failure)
                    if matches!(failure.stage, RenderStage::Paint | RenderStage::Poll)
                        || !policy.recover() =>
                {
                    return Err(failure.at(window_id));
                }
                Err(failure) => {
                    // Loss can be reported at any point, including after submission.
                    // Only retry a source inline if we failed before painting it.
                    let retry = matches!(
                        failure.stage,
                        RenderStage::Surface
                            | RenderStage::Format
                            | RenderStage::Blitter
                            | RenderStage::Configure
                            | RenderStage::Target
                            | RenderStage::Acquire
                    );
                    self.recover(policy, failure.at(window_id), notify);
                    if !retry {
                        return Ok(Frame::Skipped);
                    }
                }
            }
        }
        #[cfg(all(feature = "cpu", not(target_arch = "wasm32")))]
        if let Self::Cpu(cpu) = self
            && let Some(source) = source
        {
            return cpu_frame(cpu, source).map_err(|failure| failure.at(window_id));
        }
        Ok(Frame::Skipped)
    }
}

#[cfg(all(test, feature = "cpu", not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use imaging::{PaintSink, record::Scene};
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn force_cpu_bypasses_setup_and_stays_on_cpu() {
        let mut backend = Backend::<()>::Pending;
        let id = WindowId::next();
        let force = RendererPolicy::HardwareOrCpu.effective(Some("1".as_ref()));
        for policy in [force, RendererPolicy::HardwareOrCpu] {
            backend.start(
                policy,
                id,
                || panic!("tried GPU"),
                |_| panic!("unexpected fallback"),
            );
            assert!(matches!(backend, Backend::Cpu(_)));
        }
    }

    #[test]
    fn startup_failures_keep_stage_cause_and_window() {
        let id = WindowId::next();
        for stage in [
            RenderStage::Instance,
            RenderStage::Adapter,
            RenderStage::Device,
            RenderStage::Renderer,
            RenderStage::Surface,
            RenderStage::Format,
            RenderStage::Blitter,
            RenderStage::Target,
            RenderStage::Configure,
        ] {
            let mut backend = Backend::<()>::Pending;
            let mut notified = false;
            backend.start(
                RendererPolicy::HardwareOrCpu,
                id,
                || Err(stage.failed(std::io::Error::other("injected"))),
                |error| {
                    notified = true;
                    assert_eq!((error.window_id, error.stage), (id, stage));
                    assert!(
                        std::error::Error::source(error)
                            .unwrap()
                            .is::<std::io::Error>()
                    );
                },
            );
            assert!(notified && matches!(backend, Backend::Cpu(_)));
        }
    }

    #[test]
    fn release_all_windows_before_notification_and_paint_once_per_frame() {
        let a = WindowId::next();
        let b = WindowId::next();
        for stage in [
            RenderStage::Surface,
            RenderStage::Configure,
            RenderStage::Acquire,
        ] {
            let resource = Rc::new(());
            let weak = Rc::downgrade(&resource);
            let mut backend = Backend::Pending;
            let policy = RendererPolicy::GpuOrCpu;
            backend.start(
                policy,
                a,
                || Ok([resource.clone(), resource]),
                |_| panic!("startup failed"),
            );
            let notifications = Cell::new(0);
            let paints = Cell::new(0);
            let mut paint = |_: &mut dyn PaintSink| paints.set(paints.get() + 1);
            for (index, id) in [b, a, b].into_iter().enumerate() {
                let frame = backend
                    .present(
                        policy,
                        id,
                        &mut paint,
                        |_, _| {
                            assert_eq!(index, 0);
                            Err(stage.failed("injected"))
                        },
                        |_, source| {
                            assert_eq!(notifications.get(), 1);
                            source.paint_into(&mut Scene::new());
                            Ok(Frame::Presented)
                        },
                        |error| {
                            assert_eq!(error.window_id, b);
                            assert!(weak.upgrade().is_none());
                            notifications.set(notifications.get() + 1);
                        },
                    )
                    .unwrap();
                assert_eq!(frame, Frame::Presented);
                assert_eq!(paints.get(), index + 1);
            }
        }
    }

    #[test]
    fn runtime_failure_discards_consumed_source_and_next_frame_uses_cpu() {
        let first = WindowId::next();
        let second = WindowId::next();
        for policy in [RendererPolicy::HardwareOrCpu, RendererPolicy::GpuOrCpu] {
            for stage in [
                RenderStage::Acquire,
                RenderStage::Configure,
                RenderStage::DeviceLost,
                RenderStage::Submit,
                RenderStage::Present,
            ] {
                let resource = Rc::new(());
                let retired = Rc::downgrade(&resource);
                let mut backend = Backend::Gpu(Box::new(resource));
                let paints = Cell::new(0);
                let mut notified = false;
                let frame = backend
                    .present(
                        policy,
                        first,
                        &mut |_: &mut dyn PaintSink| paints.set(paints.get() + 1),
                        |_, source| {
                            source.take().unwrap().paint_into(&mut Scene::new());
                            Err(stage.failed("lost after painting"))
                        },
                        |_, _| panic!("replayed consumed source"),
                        |error| {
                            assert!(retired.upgrade().is_none());
                            assert_eq!((error.window_id, error.stage), (first, stage));
                            notified = true;
                        },
                    )
                    .unwrap();
                assert_eq!(frame, Frame::Skipped);
                assert_eq!(paints.get(), 1);
                assert!(notified);

                let frame = backend
                    .present(
                        policy,
                        second,
                        &mut |_: &mut dyn PaintSink| paints.set(paints.get() + 1),
                        |_, _| panic!("retried GPU"),
                        |_, source| {
                            source.paint_into(&mut Scene::new());
                            Ok(Frame::Presented)
                        },
                        |_| panic!("duplicate fallback"),
                    )
                    .unwrap();
                assert_eq!(frame, Frame::Presented);
                assert_eq!(paints.get(), 2);
            }
        }
    }

    #[test]
    fn default_policy_does_not_switch_on_loss() {
        let mut backend = Backend::Gpu(Box::new(()));
        let error = backend
            .present(
                RendererPolicy::Gpu,
                WindowId::next(),
                &mut |_: &mut dyn PaintSink| {},
                |_, _| Err(RenderStage::DeviceLost.failed("lost")),
                |_, _| panic!("unexpected software paint"),
                |_| panic!("unexpected fallback"),
            )
            .unwrap_err();
        assert_eq!(error.stage, RenderStage::DeviceLost);
        assert!(matches!(backend, Backend::Gpu(_)));
    }

    #[test]
    fn skip_or_consumed_frame_never_replays_on_cpu() {
        let id = WindowId::next();
        let mut backend = Backend::Gpu(Box::new(()));
        let paints = Cell::new(0);
        for failure in [None, Some(RenderStage::Paint), Some(RenderStage::Poll)] {
            let result = backend.present(
                RendererPolicy::GpuOrCpu,
                id,
                &mut |_: &mut dyn PaintSink| paints.set(paints.get() + 1),
                |_, source| {
                    let Some(stage) = failure else {
                        return Ok(Frame::Skipped);
                    };
                    source.take().unwrap().paint_into(&mut Scene::new());
                    Err(stage.failed("injected"))
                },
                |_, _| panic!("replayed frame"),
                |_| panic!("unexpected switch"),
            );
            match failure {
                None => assert_eq!(result.unwrap(), Frame::Skipped),
                Some(stage) => assert_eq!(result.unwrap_err().stage, stage),
            }
        }
        assert_eq!(paints.get(), 2);
    }
}
