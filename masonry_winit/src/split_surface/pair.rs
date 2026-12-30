// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Draws one scene into the two surfaces of a window.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use imaging::RenderSource;
use imaging_wgpu::{TextureTile, TextureViewTarget};
use wgpu::PresentMode;
use winit::dpi::PhysicalSize;
use winit::platform::wayland::{ContentLayout, ContentTile, WindowExtWayland};
use winit::raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle as RawHandle,
};
use winit::window::{Window as WindowHandle, WindowId as HandleId};

use super::caps::compressed_extents;
#[cfg(feature = "split_surface_faults")]
use super::faults::{self, Step};
use super::layout::{Conditions, Tiles, choose, fit};
use crate::SplitSurface;
use crate::masonry_app::{AcquiredImage, DynRenderer, GpuBackend, Repair, drawable};
use crate::render_error::{Failure, Frame, RenderStage as Stage};
use crate::vello_util::{DeviceHandle, RenderContext, RenderSurface};
use crate::window::Window;

/// The outcome of acquiring an image from one surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Got {
    Ready,
    /// The image is usable, but its surface should be reconfigured.
    Suboptimal,
    /// No image is available for now.
    Skip,
    /// The surface has to be configured again.
    Resize,
    /// The surface was lost.
    Recreate,
}

/// What to do after trying to acquire both images, with the parent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairStep {
    Paint,
    /// Drop the frame, and later reconfigure the surfaces that lose an image.
    Skip {
        reconfigure: [bool; 2],
    },
    /// Repair both surfaces and try once more.
    Repair([Repair; 2]),
    /// Return to one surface for good.
    GiveUp,
}

/// Decide how to go on with a frame. `repaired` tells whether this is the
/// second attempt.
fn next_step(parent: Got, child: Got, repaired: bool) -> PairStep {
    let got = [parent, child];
    if got
        .iter()
        .any(|got| matches!(got, Got::Resize | Got::Recreate))
    {
        if repaired {
            return PairStep::GiveUp;
        }
        PairStep::Repair(got.map(|got| match got {
            Got::Recreate => Repair::Recreate,
            _ => Repair::Resize,
        }))
    } else if got.contains(&Got::Skip) {
        // WGPU does not return an unused image to a Vulkan swapchain.
        PairStep::Skip {
            reconfigure: got.map(|got| got != Got::Skip),
        }
    } else {
        PairStep::Paint
    }
}

/// Whether another frame should follow, because a surface was suboptimal and has
/// not been repaired yet.
///
/// As with one surface, a replacement that is suboptimal too has to wait.
fn needs_repair_frame(suboptimal: [bool; 2], repaired: [bool; 2]) -> bool {
    suboptimal
        .into_iter()
        .zip(repaired)
        .any(|(suboptimal, repaired)| suboptimal && !repaired)
}

/// How far a window is in using a second surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    /// The window has one surface.
    Whole,
    /// The window is drawn into two surfaces.
    Split,
    /// The window should return to one surface, but stays split until the input
    /// that is held on the second one ends.
    StopWaiting,
    /// The window is drawn into one surface. The second one was detached, but
    /// may still be on screen.
    Retiring,
}

/// Decide on the phase for the next frame.
///
/// `held` tells whether a stop has to wait, and can.
///
/// [`Splits::settle`] ends [`Phase::Retiring`]. Do not call this in that phase
/// before the second surface can go.
pub(super) fn advance(now: Phase, wants_split: bool, held: bool, failed: bool) -> Phase {
    match now {
        Phase::Whole if wants_split && !failed => Phase::Split,
        Phase::Whole | Phase::Retiring => Phase::Whole,
        Phase::Split | Phase::StopWaiting if failed => Phase::Retiring,
        Phase::Split | Phase::StopWaiting if wants_split => Phase::Split,
        Phase::Split | Phase::StopWaiting if held => Phase::StopWaiting,
        Phase::Split | Phase::StopWaiting => Phase::Retiring,
    }
}

/// Whether winit had another size or scale than Masonry at the last frame.
///
/// Winit positions the surfaces for its own size, so tiles of another size would
/// leave a gap or be stretched. Usually the event with the new size is already on
/// its way, and skipping one frame keeps the last good one on screen. But after a
/// size request from the application there may be no event. The window then has to
/// use one surface, which shows the old size stretched as a whole.
#[derive(Debug, Default)]
struct Mismatch(bool);

impl Mismatch {
    /// Whether to skip this frame. Never returns true twice in a row.
    fn skip(&mut self, matches: bool) -> bool {
        let before = std::mem::replace(&mut self.0, !matches);
        !matches && !before
    }
}

/// Whether the last frame that should have removed a detached child was not
/// presented.
#[derive(Debug, Default)]
struct Retry(bool);

impl Retry {
    /// Whether to request a redraw after such a frame.
    ///
    /// Winit does not tell when the child can go. But after a present it holds
    /// the redraw until then, even if the window is hidden. Without a present the
    /// child is still on screen, and nothing holds the redraw. Then this asks only
    /// once, because a surface that keeps failing would make it spin.
    fn redraw(&mut self, presented: bool) -> bool {
        let before = std::mem::replace(&mut self.0, !presented);
        presented || !before
    }
}

/// Whether the log says already that a window lacks `Mailbox`, which a split needs.
#[derive(Debug, Default)]
struct MailboxNotice(bool);

impl MailboxNotice {
    /// Whether to log it now. `wanted` tells if the window would split otherwise.
    fn due(&mut self, wanted: bool) -> bool {
        wanted && !std::mem::replace(&mut self.0, true)
    }

    fn log(&mut self, wanted: bool) {
        if self.due(wanted) {
            tracing::info!("Windows without the Mailbox present mode cannot use two surfaces");
        }
    }
}

/// The present mode that a window had before it was split.
///
/// Split surfaces use `Mailbox`, because `Fifo` can block on a half that is
/// hidden. In all methods, `current` is the mode in the surface configuration.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct KeptMode(Option<PresentMode>);

impl KeptMode {
    /// Use the mode for split surfaces. Returns whether `current` changed.
    fn begin(&mut self, current: &mut PresentMode) -> bool {
        self.0.get_or_insert(*current);
        std::mem::replace(current, PresentMode::Mailbox) != PresentMode::Mailbox
    }

    /// Return to the mode of the window. Returns whether it was split.
    fn end(&mut self, current: &mut PresentMode) -> bool {
        let kept = self.0.take();
        *current = kept.unwrap_or(*current);
        kept.is_some()
    }

    /// Change the mode that the window returns to.
    ///
    /// Returns false if the window is not split, so that the caller has to
    /// change its surface.
    pub(crate) fn replace(&mut self, mode: PresentMode) -> bool {
        self.0.as_mut().map(|kept| *kept = mode).is_some()
    }

    /// The mode that the window has while it is not split.
    fn of_window(self, current: PresentMode) -> PresentMode {
        self.0.unwrap_or(current)
    }
}

/// The child surface, together with the window that has to outlive it.
struct Tile {
    content: ContentTile,
    window: Arc<WindowHandle>,
}

impl HasWindowHandle for Tile {
    fn window_handle(&self) -> Result<RawHandle<'_>, HandleError> {
        self.content.window_handle()
    }
}

impl HasDisplayHandle for Tile {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        self.content.display_handle()
    }
}

/// The second surface of a window that is split, or was until recently.
///
/// The first one is the ordinary surface of the window. It holds the first tile
/// until the phase is [`Phase::Retiring`], and the whole window from then on.
struct Pair {
    /// This is only missing while it is being created or replaced.
    child: Option<RenderSurface>,
    /// WGPU shares this, so that a lost surface can be replaced without removing
    /// its half of the window from the screen.
    tile: Arc<Tile>,
    tiles: Tiles,
    /// Never [`Phase::Whole`], which is the absence of a pair.
    phase: Phase,
    mismatch: Mismatch,
    retry: Retry,
    /// Whether the start was logged. A child that was never created has none.
    started: bool,
    /// Whether a frame was presented to both surfaces.
    #[cfg(feature = "split_surface_faults")]
    shown: bool,
}

impl Pair {
    /// Give the whole window back to its ordinary surface, with its next present.
    ///
    /// This is done only once, because detaching again would restart the wait
    /// for the child to disappear.
    fn detach(&mut self) {
        if self.phase != Phase::Retiring {
            self.phase = Phase::Retiring;
            self.tile.content.detach();
            // Returning to one surface cannot fail.
            let _ = self.tile.window.set_content_layout(ContentLayout::Whole);
        }
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        self.detach();
        // The swapchain has to go before the tile that it presents to.
        self.child = None;
    }
}

/// How an attempt to draw both surfaces ended.
enum Drawn {
    /// The frame is over. An error concerns the window, not the split.
    Frame(Result<Frame, Failure>),
    /// Repair the surfaces and try again. Nothing was painted.
    Repair([Repair; 2]),
    /// The child cannot use the present mode that a split needs.
    NoMailbox,
}

/// The split windows of one device.
#[derive(Default)]
pub(crate) struct Splits {
    pairs: HashMap<HandleId, Pair>,
    /// The largest compressed surfaces for each format that was needed.
    extents: Vec<(wgpu::TextureFormat, Vec<(u32, u32)>)>,
    mailbox_notice: MailboxNotice,
}

impl Splits {
    /// Drop the second surface of a window. Do this before dropping its first.
    pub(crate) fn remove(&mut self, id: HandleId) {
        self.pairs.remove(&id);
    }

    /// Drop all second surfaces. Do this before dropping any first one.
    pub(crate) fn clear(&mut self) {
        self.pairs.clear();
    }

    /// Whether the window can now return to one surface, because the input that it
    /// waited for has ended. It needs a redraw for that.
    pub(crate) fn input_released(&self, id: HandleId) -> bool {
        self.pairs
            .get(&id)
            .is_some_and(|pair| pair.phase == Phase::StopWaiting && !pair.tile.content.input_held())
    }

    /// Follow up on a frame that was meant for one surface, after [`Self::render`]
    /// returned `None`.
    pub(crate) fn drawn_whole(&mut self, window: &Window, result: &Result<Frame, Failure>) {
        // Only a detached child can be left.
        let Some(pair) = self.pairs.get_mut(&window.handle.id()) else {
            return;
        };
        if pair.retry.redraw(matches!(result, Ok(Frame::Presented))) {
            window.handle.request_redraw();
        }
    }

    /// Whether to act as if the window had no image for the frame that removes
    /// the child.
    #[cfg(feature = "split_surface_faults")]
    pub(crate) fn stop_fails(&self, id: HandleId) -> bool {
        self.pairs.get(&id).is_some_and(|pair| {
            pair.phase == Phase::Retiring && faults::take(Step::Stop, pair.shown)
        })
    }

    /// The phase of the window, after dropping a child that is off the screen.
    fn settle(&mut self, id: HandleId) -> Phase {
        match self.pairs.get(&id) {
            None => Phase::Whole,
            Some(pair) if pair.phase == Phase::Retiring && pair.tile.content.is_retired() => {
                tracing::debug!("Dropping the second surface");
                self.pairs.remove(&id);
                Phase::Whole
            }
            Some(pair) => pair.phase,
        }
    }

    /// Draw the window into two surfaces if it should be split.
    ///
    /// Returns `None` if the window has to be drawn into one surface instead,
    /// which is then ready for that. The source is still available in that case.
    /// Call [`Self::drawn_whole`] afterwards.
    pub(crate) fn render(
        &mut self,
        cx: &RenderContext,
        device: &DeviceHandle,
        renderer: &mut DynRenderer,
        surfaces: &mut HashMap<HandleId, RenderSurface>,
        window: &Window,
        source: &mut Option<&mut dyn RenderSource>,
    ) -> Result<Option<Frame>, Failure> {
        let id = window.handle.id();
        let now = self.settle(id);
        if now == Phase::Retiring {
            return Ok(None);
        }
        let mut size = window.render_root.size();
        let matches = window.handle.inner_size() == size
            && window.handle.scale_factor() == window.render_root.scale_factor();
        if let Some(pair) = self.pairs.get_mut(&id)
            && pair.mismatch.skip(matches)
        {
            window.handle.request_redraw();
            return Ok(Some(Frame::Skipped));
        }
        let mut mode = PresentMode::AutoVsync;
        let mut repairs: Option<[Repair; 2]> = None;
        loop {
            if let Some([parent, _]) = repairs {
                size = window.handle.inner_size();
                if !drawable(size) {
                    self.remove(id);
                    surfaces.remove(&id);
                    return Ok(Some(Frame::Skipped));
                }
                // The child can stay. It belongs to the Wayland surface of the
                // window, which outlives this swapchain. Nothing commits that
                // surface before the new swapchain presents to it, so the last
                // frame stays on screen with both halves.
                if parent == Repair::Recreate
                    && let Some(previous) = surfaces.remove(&id)
                {
                    mode = previous.kept_mode.of_window(previous.config.present_mode);
                }
            }
            // Whether a window can split depends on its ordinary surface.
            let parent = match surfaces.entry(id) {
                Entry::Vacant(entry) => entry.insert(cx.create_surface(
                    device,
                    window.handle.clone(),
                    size.width,
                    size.height,
                    mode,
                    window.transparent,
                )?),
                Entry::Occupied(entry) => entry.into_mut(),
            };
            let (wanted, waiting) = if matches {
                let conditions = Conditions {
                    direct: parent.intermediate.is_none(),
                    tiles: renderer.supports_tiles(),
                    mailbox: parent.mailbox,
                    fullscreen: window.handle.fullscreen().is_some(),
                    can_split: window.handle.can_split_content(),
                    failed: window.split_failed.get(),
                };
                if !conditions.mailbox && !self.mailbox_notice.0 {
                    let otherwise = Conditions {
                        mailbox: true,
                        ..conditions
                    };
                    let tiles = self.choose(cx, device, parent, window, size, &otherwise);
                    self.mailbox_notice.log(tiles.is_some());
                }
                (
                    self.choose(cx, device, parent, window, size, &conditions),
                    self.waiting_tiles(window, size, &conditions),
                )
            } else {
                (None, None)
            };
            let failed = window.split_failed.get();
            let next = advance(now, wanted.is_some(), waiting.is_some(), failed);
            let tiles = match next {
                Phase::Split => wanted,
                Phase::StopWaiting => waiting,
                Phase::Whole | Phase::Retiring => None,
            };
            let Some(tiles) = tiles else {
                self.stop(id, parent);
                return Ok(None);
            };
            match self.draw(
                cx, device, renderer, parent, window, size, next, tiles, repairs, source,
            ) {
                Ok(Drawn::Frame(result)) => return result.map(Some),
                Ok(Drawn::Repair(needed)) => repairs = Some(needed),
                Ok(Drawn::NoMailbox) => {
                    // Both surfaces need it, so don't ask again.
                    parent.mailbox = false;
                    self.mailbox_notice.log(true);
                    self.stop(id, parent);
                    return Ok(None);
                }
                // One surface would not work either.
                Err(failure) if failure.stage == Stage::DeviceLost => return Err(failure),
                Err(failure) => {
                    window.split_failed.set(true);
                    // Do this now even if the next frame has to do the rest. Winit
                    // may wait for a callback of a frame that was not presented,
                    // and would hold back the redraw.
                    self.stop(id, parent);
                    tracing::warn!("Window stays on one surface: {}", failure.at(window.id));
                    if source.is_some() {
                        return Ok(None);
                    }
                    window.handle.request_redraw();
                    return Ok(Some(Frame::Skipped));
                }
            }
        }
    }

    /// Decide whether to split the window now, and where.
    fn choose(
        &mut self,
        cx: &RenderContext,
        device: &DeviceHandle,
        parent: &RenderSurface,
        window: &Window,
        size: PhysicalSize<u32>,
        conditions: &Conditions,
    ) -> Option<Tiles> {
        if !conditions.met() {
            return None;
        }
        let mode = cx.split_surface();
        let extents = match mode {
            // This does not depend on what the GPU and compositor support.
            SplitSurface::Off | SplitSurface::Force => &[],
            SplitSurface::Auto => self.extents(device, window, parent.config.format),
        };
        let scale = window.handle.scale_factor();
        choose(mode, size.into(), scale, extents, conditions)
    }

    /// The tiles for a window that would stop now if no input was held.
    ///
    /// Returns `None` if none is held, or if the window cannot stay split anyway.
    fn waiting_tiles(
        &self,
        window: &Window,
        size: PhysicalSize<u32>,
        conditions: &Conditions,
    ) -> Option<Tiles> {
        let pair = self.pairs.get(&window.handle.id())?;
        if !conditions.possible() || !pair.tile.content.input_held() {
            return None;
        }
        let Tiles { axis, at, .. } = pair.tiles;
        fit(axis, at, size.into(), window.handle.scale_factor())
    }

    /// The result of the capability check, which runs once for each format.
    fn extents(
        &mut self,
        device: &DeviceHandle,
        window: &Window,
        format: wgpu::TextureFormat,
    ) -> &[(u32, u32)] {
        let known = self.extents.iter().position(|(known, _)| *known == format);
        let index = known.unwrap_or_else(|| {
            let extents = compressed_extents(&device.adapter, &window.handle, format);
            self.extents.push((format, extents));
            self.extents.len() - 1
        });
        &self.extents[index].1
    }

    /// Return the window to one surface, which has to be drawn next.
    ///
    /// The child stays until that frame is on screen. All images of both surfaces
    /// must be gone.
    fn stop(&mut self, id: HandleId, parent: &mut RenderSurface) {
        if let Some(pair) = self.pairs.get_mut(&id) {
            if pair.started {
                tracing::debug!(tiles = ?pair.tiles, "Window returns to one surface");
            }
            pair.detach();
        }
        // The size, the mode or an unused image can require this.
        if parent.kept_mode.end(&mut parent.config.present_mode) {
            parent.reconfigure = true;
        }
    }

    /// Get the second surface of the window, creating what is missing.
    ///
    /// Returns `None` if the surface does not offer `Mailbox`.
    fn prepare(
        &mut self,
        cx: &RenderContext,
        device: &DeviceHandle,
        window: &Window,
        phase: Phase,
        tiles: Tiles,
        recreate: bool,
    ) -> Result<Option<&mut Pair>, Failure> {
        let pair = match self.pairs.entry(window.handle.id()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let content = window
                    .handle
                    .create_content_tile()
                    .map_err(|e| Stage::Surface.failed(e))?;
                let window = window.handle.clone();
                entry.insert(Pair {
                    child: None,
                    tile: Arc::new(Tile { content, window }),
                    tiles,
                    phase,
                    mismatch: Mismatch::default(),
                    retry: Retry::default(),
                    started: false,
                    #[cfg(feature = "split_surface_faults")]
                    shown: false,
                })
            }
        };
        pair.phase = phase;
        pair.tiles = tiles;
        if recreate {
            // A Wayland surface can have only one swapchain at a time.
            pair.child = None;
        }
        if pair.child.is_none() {
            #[cfg(feature = "split_surface_faults")]
            faults::fail(Step::Create, Stage::Surface, pair.shown)?;
            pair.child = create_child(cx, device, &pair.tile, tiles.sizes[1], window.transparent)?;
            // A replacement for a lost child is not another start.
            if pair.child.is_some() && !pair.started {
                pair.started = true;
                tracing::debug!(?tiles, "Window uses two surfaces");
            }
        }
        Ok(pair.child.is_some().then_some(pair))
    }

    /// Draw one frame into both surfaces, and show it.
    ///
    /// All images are gone when this returns. An error means that the window
    /// has to return to one surface.
    fn draw(
        &mut self,
        cx: &RenderContext,
        device: &DeviceHandle,
        renderer: &mut DynRenderer,
        parent: &mut RenderSurface,
        window: &Window,
        size: PhysicalSize<u32>,
        phase: Phase,
        tiles: Tiles,
        repairs: Option<[Repair; 2]>,
        source: &mut Option<&mut dyn RenderSource>,
    ) -> Result<Drawn, Failure> {
        let recreate = matches!(repairs, Some([_, Repair::Recreate]));
        let Some(pair) = self.prepare(cx, device, window, phase, tiles, recreate)? else {
            return Ok(Drawn::NoMailbox);
        };
        #[cfg(feature = "split_surface_faults")]
        let shown = &mut pair.shown;
        let child = pair.child.as_mut().expect("prepared above");

        let repaired = [parent.reconfigure, child.reconfigure];
        if parent.kept_mode.begin(&mut parent.config.present_mode) {
            parent.reconfigure = true;
        }
        configure(cx, device, parent, tiles.sizes[0])?;
        #[cfg(feature = "split_surface_faults")]
        faults::fail(Step::Configure, Stage::Configure, *shown)?;
        configure(cx, device, child, tiles.sizes[1])?;

        // These have to outlive the images.
        let mut cleanup = [AcquiredImage::default(), AcquiredImage::default()];
        let [parent_cleanup, child_cleanup] = &mut cleanup;
        let (parent_got, parent_image) = acquire(cx, device, parent, parent_cleanup, window)?;
        #[cfg(feature = "split_surface_faults")]
        faults::fail(Step::Acquire, Stage::Acquire, *shown)?;
        let (child_got, child_image) = acquire(cx, device, child, child_cleanup, window)?;
        match next_step(parent_got, child_got, repairs.is_some()) {
            PairStep::Paint => {}
            PairStep::Skip { reconfigure } => {
                parent.reconfigure |= reconfigure[0];
                child.reconfigure |= reconfigure[1];
                return Ok(Drawn::Frame(Ok(Frame::Skipped)));
            }
            PairStep::Repair(repairs) => {
                parent.reconfigure = true;
                child.reconfigure = true;
                return Ok(Drawn::Repair(repairs));
            }
            PairStep::GiveUp => {
                return Err(Stage::Acquire.failed(format!(
                    "surfaces still need a repair after one attempt: \
                     {parent_got:?} and {child_got:?}"
                )));
            }
        }
        let (Some(parent_image), Some(child_image)) = (parent_image, child_image) else {
            unreachable!("painting needs both images");
        };
        let suboptimal = [parent_got, child_got].map(|got| got == Got::Suboptimal);
        for (surface, suboptimal) in [&mut *parent, &mut *child].into_iter().zip(suboptimal) {
            surface.retrying_timeout = false;
            surface.reconfigure = suboptimal;
        }

        let targets = cx.caught(&device.device, Stage::Target, || {
            [(&parent_image, (0, 0)), (&child_image, tiles.origin)].map(|(image, origin)| {
                let texture = &image.texture;
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let target = TextureViewTarget::new(&view, texture.width(), texture.height());
                TextureTile::new(target, origin)
            })
        })?;
        let source = source
            .take()
            .ok_or_else(|| Stage::Paint.failed("frame source already consumed"))?;
        #[cfg(feature = "split_surface_faults")]
        faults::fail(Step::Paint, Stage::Paint, *shown)?;
        {
            let _render_span = tracing::info_span!("Rendering Masonry window").entered();
            cx.caught(&device.device, Stage::Submit, || {
                let painted =
                    renderer.render_source_into_tiles(source, size.width, size.height, &targets);
                #[cfg(feature = "split_surface_faults")]
                faults::lose_device(cx, device, *shown);
                painted
            })?
            .map_err(|e| Stage::Paint.failed(e))?;
        }

        // Nothing here is visible until the parent is presented. Its commit
        // shows both images and the layout together.
        window
            .handle
            .set_content_layout(ContentLayout::Split {
                axis: tiles.axis,
                at: tiles.at,
            })
            .map_err(|e| Stage::Present.failed(e))?;
        // The child needs its frame callback before its present.
        window.handle.pre_present_notify();
        #[cfg(feature = "split_surface_faults")]
        faults::fail(Step::Present, Stage::Present, *shown)?;
        cx.caught(&device.device, Stage::Present, || {
            device.queue.present(child_image);
        })?;
        // This notifies winit again, which has no effect the second time.
        let presented = GpuBackend::present_surface(cx, device, parent_image, &window.handle);
        if presented.is_ok() && needs_repair_frame(suboptimal, repaired) {
            window.handle.request_redraw();
        }
        #[cfg(feature = "split_surface_faults")]
        {
            *shown |= presented.is_ok();
        }
        Ok(Drawn::Frame(presented.map(|()| Frame::Presented)))
    }
}

/// Create the surface that presents to `tile`.
///
/// Returns `None` if it does not offer `Mailbox`.
fn create_child(
    cx: &RenderContext,
    device: &DeviceHandle,
    tile: &Arc<Tile>,
    (width, height): (u32, u32),
    transparent: bool,
) -> Result<Option<RenderSurface>, Failure> {
    let surface = cx
        .instance
        .create_surface(tile.clone())
        .map_err(|e| Stage::Surface.failed(e))?;
    let modes = surface.get_capabilities(&device.adapter).present_modes;
    if !modes.contains(&PresentMode::Mailbox) {
        return Ok(None);
    }
    let child = cx.caught(&device.device, Stage::Configure, || {
        let mode = PresentMode::Mailbox;
        cx.create_render_surface(device, surface, width, height, mode, transparent)
    })??;
    if child.intermediate.is_some() {
        return Err(Stage::Format.failed("the second surface needs an intermediate texture"));
    }
    Ok(Some(child))
}

/// Give the surface its new size and any repair that it needs.
///
/// None of its images may exist.
fn configure(
    cx: &RenderContext,
    device: &DeviceHandle,
    surface: &mut RenderSurface,
    (width, height): (u32, u32),
) -> Result<(), Failure> {
    if surface.reconfigure || (surface.config.width, surface.config.height) != (width, height) {
        cx.caught(&device.device, Stage::Configure, || {
            cx.resize_surface(device, surface, width, height)
        })??;
        surface.reconfigure = false;
    }
    Ok(())
}

/// Try to get the next image of the surface.
fn acquire(
    cx: &RenderContext,
    device: &DeviceHandle,
    surface: &mut RenderSurface,
    cleanup: &mut AcquiredImage,
    window: &Window,
) -> Result<(Got, Option<wgpu::SurfaceTexture>), Failure> {
    use wgpu::CurrentSurfaceTexture as Current;
    let current = cx.caught(&device.device, Stage::Acquire, || {
        let current = surface.surface.get_current_texture();
        if cx.loss.is_some() {
            cleanup.track(&current);
        }
        current
    })?;
    Ok(match current {
        Current::Success(image) => (Got::Ready, Some(image)),
        Current::Suboptimal(image) => (Got::Suboptimal, Some(image)),
        Current::Timeout => {
            // As with one surface, a quiet window gets one more chance.
            if !surface.retrying_timeout {
                surface.retrying_timeout = true;
                window.handle.request_redraw();
            }
            (Got::Skip, None)
        }
        Current::Occluded => (Got::Skip, None),
        Current::Outdated => (Got::Resize, None),
        Current::Lost => (Got::Recreate, None),
        Current::Validation => {
            return Err(Stage::Acquire.failed("surface validation failed"));
        }
    })
}

#[cfg(test)]
mod tests {
    use wgpu::PresentMode::{AutoNoVsync, AutoVsync, Fifo, Mailbox};

    use super::Got::{Ready, Recreate, Resize, Skip, Suboptimal};
    use super::Phase::{Retiring, Split, StopWaiting, Whole};
    use super::{
        Got, KeptMode, MailboxNotice, Mismatch, PairStep, Retry, advance, needs_repair_frame,
        next_step,
    };
    use crate::masonry_app::Repair;

    const ALL: [Got; 5] = [Ready, Suboptimal, Skip, Resize, Recreate];

    #[test]
    fn a_window_splits_when_wanted() {
        for held in [false, true] {
            assert_eq!(advance(Whole, true, held, false), Split);
            assert_eq!(advance(Whole, false, held, false), Whole);
            assert_eq!(advance(Split, true, held, false), Split);
        }
    }

    #[test]
    fn a_planned_stop_waits_for_held_input() {
        assert_eq!(advance(Split, false, false, false), Retiring);
        assert_eq!(advance(Split, false, true, false), StopWaiting);
        assert_eq!(advance(StopWaiting, false, true, false), StopWaiting);
        assert_eq!(advance(StopWaiting, false, false, false), Retiring);
        for held in [false, true] {
            assert_eq!(advance(StopWaiting, true, held, false), Split);
        }
    }

    #[test]
    fn a_new_split_needs_the_old_child_to_be_gone() {
        for wants_split in [false, true] {
            for held in [false, true] {
                for failed in [false, true] {
                    assert_eq!(advance(Retiring, wants_split, held, failed), Whole);
                }
            }
        }
    }

    #[test]
    fn a_failure_stops_at_once_and_for_good() {
        for wants_split in [false, true] {
            for held in [false, true] {
                for now in [Split, StopWaiting] {
                    assert_eq!(advance(now, wants_split, held, true), Retiring);
                }
                assert_eq!(advance(Whole, wants_split, held, true), Whole);
            }
        }
    }

    #[test]
    fn a_lasting_mismatch_skips_only_one_frame() {
        let mut mismatch = Mismatch::default();
        assert!(!mismatch.skip(true));
        assert!(mismatch.skip(false));
        assert!(!mismatch.skip(false), "this frame has to be drawn");
        assert!(!mismatch.skip(false));
        // A later mismatch is a new one.
        assert!(!mismatch.skip(true));
        assert!(mismatch.skip(false));
    }

    #[test]
    fn a_missing_present_mode_is_logged_once_when_a_split_is_wanted() {
        let mut notice = MailboxNotice::default();
        assert!(!notice.due(false));
        assert!(notice.due(true));
        assert!(!notice.due(true));
    }

    #[test]
    fn a_stopping_frame_is_tried_again_once() {
        let mut retry = Retry::default();
        assert!(retry.redraw(false));
        assert!(!retry.redraw(false), "this could go on forever");
        // Winit holds the redraw that drops the child.
        assert!(retry.redraw(true));
        assert!(retry.redraw(true));
        // A later failure is a new one.
        assert!(retry.redraw(false));
        assert!(!retry.redraw(false));
    }

    #[test]
    fn a_suboptimal_surface_gets_one_more_frame() {
        assert!(!needs_repair_frame([false; 2], [false; 2]));
        assert!(!needs_repair_frame([false; 2], [true; 2]));
        for repaired in [false, true] {
            // Only a repair of the same surface counts.
            assert_eq!(
                needs_repair_frame([true, false], [repaired, true]),
                !repaired
            );
            assert_eq!(
                needs_repair_frame([false, true], [true, repaired]),
                !repaired
            );
        }
        assert!(needs_repair_frame([true; 2], [true, false]));
        assert!(!needs_repair_frame([true; 2], [true; 2]));
    }

    #[test]
    fn two_images_are_painted() {
        for repaired in [false, true] {
            for parent in [Ready, Suboptimal] {
                for child in [Ready, Suboptimal] {
                    assert_eq!(next_step(parent, child, repaired), PairStep::Paint);
                }
            }
        }
    }

    #[test]
    fn a_skipped_image_skips_the_frame_and_drops_the_other() {
        for repaired in [false, true] {
            let skip = |parent, child| match next_step(parent, child, repaired) {
                PairStep::Skip { reconfigure } => reconfigure,
                step => panic!("{parent:?} {child:?}: {step:?}"),
            };
            assert_eq!(skip(Ready, Skip), [true, false]);
            assert_eq!(skip(Suboptimal, Skip), [true, false]);
            assert_eq!(skip(Skip, Ready), [false, true]);
            assert_eq!(skip(Skip, Suboptimal), [false, true]);
            assert_eq!(skip(Skip, Skip), [false, false]);
        }
    }

    #[test]
    fn both_surfaces_are_repaired_once() {
        for broken in [Resize, Recreate] {
            let own = match broken {
                Recreate => Repair::Recreate,
                _ => Repair::Resize,
            };
            for other in [Ready, Suboptimal, Skip, Resize] {
                assert_eq!(
                    next_step(broken, other, false),
                    PairStep::Repair([own, Repair::Resize]),
                    "{broken:?} {other:?}"
                );
                assert_eq!(
                    next_step(other, broken, false),
                    PairStep::Repair([Repair::Resize, own]),
                    "{other:?} {broken:?}"
                );
            }
            for other in ALL {
                assert_eq!(next_step(broken, other, true), PairStep::GiveUp);
                assert_eq!(next_step(other, broken, true), PairStep::GiveUp);
            }
        }
        assert_eq!(
            next_step(Recreate, Recreate, false),
            PairStep::Repair([Repair::Recreate; 2])
        );
    }

    #[test]
    fn a_window_returns_to_the_mode_it_had() {
        let (mut kept, mut current) = (KeptMode::default(), Fifo);
        assert!(!kept.end(&mut current), "nothing to end");
        assert_eq!(current, Fifo);

        assert!(kept.begin(&mut current));
        assert_eq!((current, kept.of_window(current)), (Mailbox, Fifo));
        // Every split frame repeats this.
        assert!(!kept.begin(&mut current));
        assert_eq!((current, kept.of_window(current)), (Mailbox, Fifo));

        assert!(kept.end(&mut current));
        assert_eq!((current, kept.of_window(current)), (Fifo, Fifo));
        assert!(!kept.end(&mut current));
    }

    #[test]
    fn a_mode_set_while_split_applies_afterwards() {
        let (mut kept, mut current) = (KeptMode::default(), AutoVsync);
        assert!(!kept.replace(AutoNoVsync), "the surface takes it directly");
        kept.begin(&mut current);
        assert!(kept.replace(AutoNoVsync));
        assert_eq!(current, Mailbox);
        assert!(kept.end(&mut current));
        assert_eq!(current, AutoNoVsync);

        // Asking for the mode that split surfaces use is remembered as well.
        kept.begin(&mut current);
        assert!(kept.replace(Mailbox));
        kept.end(&mut current);
        assert_eq!(current, Mailbox);
    }
}
