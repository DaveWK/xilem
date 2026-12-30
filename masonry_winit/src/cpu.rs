// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Native software presentation for Masonry's streamed paint source.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::Arc;

use imaging::{ImageBufferTarget, ImageRenderer, RenderSource, RgbaImage};
use imaging_vello_cpu::VelloCpuRenderer;
use softbuffer::{Context, Surface};
use winit::dpi::PhysicalSize;
use winit::event_loop::OwnedDisplayHandle;
use winit::window::{Window, WindowId};

use crate::render_error::{Failure, Frame, RenderStage as Stage};

pub(crate) struct CpuBackend {
    retrying: HashSet<WindowId>,
    context: Option<Context<OwnedDisplayHandle>>,
    surfaces: HashMap<WindowId, Surface<OwnedDisplayHandle, Arc<Window>>>,
    // Only one window paints at a time. Reuse its working storage across windows.
    renderer: VelloCpuRenderer,
    rgba: RgbaImage,
}

impl CpuBackend {
    pub(crate) fn new() -> Self {
        Self {
            context: None,
            retrying: HashSet::new(),
            surfaces: HashMap::new(),
            renderer: VelloCpuRenderer::default(),
            rgba: RgbaImage::new(0, 0),
        }
    }

    pub(crate) fn has_surface(&self, id: WindowId) -> bool {
        self.surfaces.contains_key(&id)
    }

    #[cfg(all(test, feature = "imaging_vello", target_os = "linux"))]
    pub(crate) fn fetch_pixels(&mut self, id: WindowId) -> Vec<u32> {
        self.surfaces.get_mut(&id).unwrap().fetch().unwrap()
    }

    pub(crate) fn remove_surface(&mut self, id: WindowId) {
        self.surfaces.remove(&id);
        self.retrying.remove(&id);
    }

    pub(crate) fn suspend(&mut self) {
        self.surfaces.clear();
        self.retrying.clear();
        self.context = None;
    }

    pub(crate) fn render(
        &mut self,
        display: &OwnedDisplayHandle,
        window: &Arc<Window>,
        size: PhysicalSize<u32>,
        source: &mut dyn RenderSource,
    ) -> Result<Frame, Failure> {
        let result = self.present(display, window, size, source);
        if self.needs_retry(window.id(), &result) {
            window.request_redraw();
        }
        result
    }

    fn needs_retry(&mut self, id: WindowId, result: &Result<Frame, Failure>) -> bool {
        // Recreate a broken surface on one fresh redraw. Never enqueue a
        // redraw indefinitely for unsupported content or a failing display.
        if result.is_err() {
            self.surfaces.remove(&id);
            self.retrying.insert(id)
        } else {
            self.retrying.remove(&id);
            false
        }
    }

    fn present(
        &mut self,
        display: &OwnedDisplayHandle,
        window: &Arc<Window>,
        size: PhysicalSize<u32>,
        source: &mut dyn RenderSource,
    ) -> Result<Frame, Failure> {
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            self.remove_surface(window.id());
            return Ok(Frame::Skipped);
        };
        check_size(size).map_err(|e| Stage::Configure.failed(e))?;

        let surface = match self.surfaces.entry(window.id()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let context = match &self.context {
                    Some(context) => context,
                    None => self.context.insert(
                        Context::new(display.clone()).map_err(|e| Stage::Surface.failed(e))?,
                    ),
                };
                entry.insert(
                    Surface::new(context, window.clone()).map_err(|e| Stage::Surface.failed(e))?,
                )
            }
        };
        surface
            .resize(width, height)
            .map_err(|e| Stage::Configure.failed(e))?;
        // Acquire the presentation buffer before replaying any retained layers.
        let mut buffer = surface.buffer_mut().map_err(|e| Stage::Acquire.failed(e))?;
        rasterize(
            &mut self.renderer,
            &mut self.rgba,
            source,
            size,
            &mut buffer,
        )?;
        window.pre_present_notify();
        buffer.present().map_err(|e| Stage::Present.failed(e))?;
        tracing::trace!(?size, "Presented Vello CPU frame via softbuffer");
        Ok(Frame::Presented)
    }
}

// Check Vello CPU's size limits before allocating either target. RgbaImage::resize
// panics if the packed byte length doesn't fit in a u32 or isize.
fn check_size(size: PhysicalSize<u32>) -> Result<(), &'static str> {
    let valid = u16::try_from(size.width).is_ok()
        && u16::try_from(size.height).is_ok()
        && size
            .width
            .checked_mul(size.height)
            .and_then(|n| n.checked_mul(4))
            .and_then(|n| isize::try_from(n).ok())
            .is_some();
    if !valid {
        return Err("window exceeds Vello CPU image limits");
    }
    Ok(())
}

fn rasterize(
    renderer: &mut VelloCpuRenderer,
    rgba: &mut RgbaImage,
    source: &mut dyn RenderSource,
    size: PhysicalSize<u32>,
    pixels: &mut [u32],
) -> Result<(), Failure> {
    rgba.resize(size.width, size.height);
    if pixels.len() != rgba.data.len() / 4 {
        return Err(Stage::Target.failed("softbuffer size differs from the requested frame size"));
    }
    renderer
        .render_source_into(source, ImageBufferTarget::from_rgba_image(rgba))
        .map_err(|e| Stage::Paint.failed(e))?;
    let (colors, _) = rgba.data.as_chunks::<4>();
    for (pixel, &[r, g, b, a]) in pixels.iter_mut().zip(colors) {
        *pixel = opaque_rgb(r, g, b, a);
    }
    Ok(())
}

// Imaging returns straight RGBA. Softbuffer needs 0x00RRGGBB, so flatten
// translucent windows against black, with a fast path for opaque pixels.
fn opaque_rgb(r: u8, g: u8, b: u8, a: u8) -> u32 {
    if a == 255 {
        return u32::from_be_bytes([0, r, g, b]);
    }
    let over_black = |c| (u32::from(c) * u32::from(a) + 127) / 255;
    (over_black(r) << 16) | (over_black(g) << 8) | over_black(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use imaging::kurbo::Rect;
    use imaging::peniko::Color;
    use imaging::{PaintSink, Painter};

    #[test]
    fn a_failed_present_requests_only_one_retry() {
        let mut backend = CpuBackend::new();
        let id = WindowId::dummy();
        let failed = Err(Stage::Present.failed("injected"));
        assert!(backend.needs_retry(id, &failed));
        assert!(!backend.needs_retry(id, &failed));
        assert!(!backend.needs_retry(id, &Ok(Frame::Presented)));
        assert!(backend.needs_retry(id, &failed));
        backend.suspend();
        assert!(backend.needs_retry(id, &failed));
        backend.remove_surface(id);
        assert!(backend.needs_retry(id, &failed));
    }

    #[test]
    fn softbuffer_packing_and_transparency() {
        assert_eq!(opaque_rgb(0x12, 0x34, 0x56, 255), 0x00123456);
        assert_eq!(opaque_rgb(255, 128, 0, 128), 0x00804000);
        assert_eq!(opaque_rgb(255, 255, 255, 0), 0);
    }

    #[test]
    fn oversized_frames_are_rejected_before_allocation() {
        assert!(check_size(PhysicalSize::new(3840, 2160)).is_ok());
        assert!(check_size(PhysicalSize::new(65536, 1)).is_err());
        assert!(check_size(PhysicalSize::new(32768, 32768)).is_err());
    }

    #[test]
    fn streamed_frames_replace_pixels_after_resize() {
        let mut renderer = VelloCpuRenderer::default();
        let mut rgba = RgbaImage::new(0, 0);
        let mut pixels = [0; 4];
        let mut paint = |sink: &mut dyn PaintSink| {
            let mut painter = Painter::new(sink);
            painter.fill_rect(Rect::new(0., 0., 2., 2.), Color::from_rgb8(0, 0, 255));
            painter.fill_rect(Rect::new(1., 0., 2., 1.), Color::from_rgb8(255, 0, 0));
        };
        rasterize(
            &mut renderer,
            &mut rgba,
            &mut paint,
            PhysicalSize::new(2, 2),
            &mut pixels,
        )
        .unwrap();
        assert_eq!(pixels, [255, 0xff0000, 255, 255]);

        let mut empty = |_: &mut dyn PaintSink| {};
        rasterize(
            &mut renderer,
            &mut rgba,
            &mut empty,
            PhysicalSize::new(1, 2),
            &mut pixels[..2],
        )
        .unwrap();
        assert_eq!(pixels[..2], [0, 0]);
    }
}
