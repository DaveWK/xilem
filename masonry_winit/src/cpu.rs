// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Native software presentation for Masonry's streamed paint source.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::Arc;

use imaging::RenderSource;
use imaging_vello_cpu::VelloCpuRenderer;
use softbutter::{Context, Pixel, Surface};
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
    rgba: Vec<u8>,
}

impl CpuBackend {
    pub(crate) fn new() -> Self {
        Self {
            context: None,
            retrying: HashSet::new(),
            surfaces: HashMap::new(),
            renderer: VelloCpuRenderer::default(),
            rgba: Vec::new(),
        }
    }

    pub(crate) fn has_surface(&self, id: WindowId) -> bool {
        self.surfaces.contains_key(&id)
    }

    #[cfg(all(test, feature = "imaging_vello", target_os = "linux"))]
    pub(crate) fn fetch_pixels(&mut self, id: WindowId) -> Vec<u32> {
        let pixels = self.surfaces.get_mut(&id).unwrap().fetch().unwrap();
        let rgb = |p: Pixel| u32::from_be_bytes([0, p.r, p.g, p.b]);
        pixels.into_iter().map(rgb).collect()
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
        let mut buffer = surface
            .next_buffer()
            .map_err(|e| Stage::Acquire.failed(e))?;
        // The dimensions and packed byte count were checked before acquiring the buffer.
        if (buffer.width(), buffer.height()) != (width, height) {
            return Err(
                Stage::Target.failed("softbutter size differs from the requested frame size")
            );
        }
        rasterize(
            &mut self.renderer,
            &mut self.rgba,
            source,
            size,
            buffer.pixel_rows(),
        )?;
        window.pre_present_notify();
        buffer.present().map_err(|e| Stage::Present.failed(e))?;
        tracing::trace!(?size, "Presented Vello CPU frame via softbutter");
        Ok(Frame::Presented)
    }
}

// Check Vello CPU's size limits and the packed byte length before allocating either target.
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

// Each row can be longer than the frame is wide. What follows the pixels is padding.
fn rasterize<'a>(
    renderer: &mut VelloCpuRenderer,
    rgba: &mut Vec<u8>,
    source: &mut dyn RenderSource,
    size: PhysicalSize<u32>,
    rows: impl Iterator<Item = &'a mut [Pixel]>,
) -> Result<(), Failure> {
    let row_len = size.width as usize * 4;
    rgba.resize(row_len * size.height as usize, 0);
    renderer
        .render_source_into_premultiplied_rgba8(source, size.width, size.height, rgba)
        .map_err(|e| Stage::Paint.failed(e))?;
    // Premultiplied RGB already represents the result of compositing over
    // black. Softbutter's opaque surfaces need an opaque alpha channel.
    for (row, rgba) in rows.zip(rgba.chunks_exact(row_len)) {
        for (pixel, &[r, g, b, _]) in row.iter_mut().zip(rgba.as_chunks::<4>().0) {
            *pixel = Pixel::new_rgb(r, g, b);
        }
    }
    Ok(())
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

    const PADDING: Pixel = Pixel::new_rgba(1, 2, 3, 4);

    #[test]
    fn packing_transparency_and_padding() {
        let mut renderer = VelloCpuRenderer::default();
        let mut rgba = Vec::new();
        let mut pixels = [PADDING; 10];
        let mut paint = |sink: &mut dyn PaintSink| {
            let mut painter = Painter::new(sink);
            painter.fill_rect(
                Rect::new(0., 0., 1., 1.),
                Color::from_rgb8(0x12, 0x34, 0x56),
            );
            painter.fill_rect(
                Rect::new(1., 0., 2., 1.),
                Color::from_rgba8(255, 128, 0, 128),
            );
        };
        rasterize(
            &mut renderer,
            &mut rgba,
            &mut paint,
            PhysicalSize::new(3, 2),
            pixels.chunks_mut(5),
        )
        .unwrap();
        let black = Pixel::new_rgb(0, 0, 0);
        assert_eq!(
            pixels[..5],
            [
                Pixel::new_rgb(0x12, 0x34, 0x56),
                Pixel::new_rgb(0x80, 0x40, 0),
                black,
                PADDING,
                PADDING,
            ]
        );
        assert_eq!(pixels[5..], [black, black, black, PADDING, PADDING]);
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
        let mut rgba = Vec::new();
        let mut pixels = [PADDING; 4];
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
            pixels.chunks_mut(2),
        )
        .unwrap();
        let blue = Pixel::new_rgb(0, 0, 255);
        assert_eq!(pixels, [blue, Pixel::new_rgb(255, 0, 0), blue, blue]);

        let mut empty = |_: &mut dyn PaintSink| {};
        rasterize(
            &mut renderer,
            &mut rgba,
            &mut empty,
            PhysicalSize::new(1, 2),
            pixels[..2].chunks_mut(1),
        )
        .unwrap();
        assert_eq!(pixels[..2], [Pixel::new_rgb(0, 0, 0); 2]);
    }
}
