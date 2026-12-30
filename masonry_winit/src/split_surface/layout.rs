// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Decides whether a window benefits from two surfaces and where they meet.

use winit::platform::wayland::SplitAxis;

use crate::SplitSurface;

/// How a window is divided between its two surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Tiles {
    pub axis: SplitAxis,
    /// The position of the seam in logical units.
    pub at: u32,
    /// The physical size of each tile. Together they cover the window exactly.
    pub sizes: [(u32, u32); 2],
    /// The physical position of the second tile. The first one starts at zero.
    pub origin: (u32, u32),
}

/// What has to be true of a window before it can split, apart from its size.
#[derive(Debug)]
pub(super) struct Conditions {
    /// The window renders directly into its surface images.
    pub direct: bool,
    /// The renderer can draw one scene into several textures.
    pub tiles: bool,
    /// Both surfaces can use the `Mailbox` present mode.
    pub mailbox: bool,
    pub fullscreen: bool,
    /// Winit can divide the window's content. This is false for blurred
    /// windows, for borders drawn by winit and without the needed protocols.
    pub can_split: bool,
    /// Splitting this window has failed before.
    pub failed: bool,
}

impl Conditions {
    /// Whether the window can split if its size calls for it.
    pub(super) fn met(&self) -> bool {
        self.possible() && !self.fullscreen
    }

    /// Whether a window that is split already can be drawn that way once more.
    pub(super) fn possible(&self) -> bool {
        self.direct && self.tiles && self.mailbox && self.can_split && !self.failed
    }
}

/// Decide whether a window should split now, and where.
///
/// `size` is the physical size of the window. `extents` holds the largest size
/// of each compressed modifier that the driver and compositor share. Only
/// [`SplitSurface::Auto`] needs them.
pub(super) fn choose(
    mode: SplitSurface,
    size: (u32, u32),
    scale: f64,
    extents: &[(u32, u32)],
    c: &Conditions,
) -> Option<Tiles> {
    if !c.met() {
        return None;
    }
    let axes = if size.0 >= size.1 {
        [SplitAxis::Horizontal, SplitAxis::Vertical]
    } else {
        [SplitAxis::Vertical, SplitAxis::Horizontal]
    };
    match mode {
        SplitSurface::Off => None,
        SplitSurface::Auto if extents.iter().any(|&extent| within(size, extent)) => None,
        // A tile keeps the window's length on the other axis. So if both tiles
        // fit an extent that the window does not, only the split axis was too long.
        SplitSurface::Auto => axes
            .into_iter()
            .filter_map(|axis| middle(axis, size, scale))
            .find(|tiles| {
                let fits = |&extent| tiles.sizes.iter().all(|&tile| within(tile, extent));
                extents.iter().any(fits)
            }),
        SplitSurface::Force => middle(axes[0], size, scale),
    }
}

/// The tiles for a given seam, or `None` if the seam is not on a whole physical
/// pixel or leaves a tile empty.
///
/// This ignores the limits, so that a window can stay split while it waits to
/// return to one surface.
pub(super) fn fit(axis: SplitAxis, at: u32, size: (u32, u32), scale: f64) -> Option<Tiles> {
    let physical = u64::from(at) * u64::from(scale_120ths(scale));
    if !physical.is_multiple_of(120) {
        return None;
    }
    let first = u32::try_from(physical / 120).ok()?;
    let (width, height) = size;
    let (sizes, origin) = match axis {
        SplitAxis::Horizontal => (
            [(first, height), (width.checked_sub(first)?, height)],
            (first, 0),
        ),
        SplitAxis::Vertical => (
            [(width, first), (width, height.checked_sub(first)?)],
            (0, first),
        ),
    };
    sizes.iter().all(|&(w, h)| w > 0 && h > 0).then_some(Tiles {
        axis,
        at,
        sizes,
        origin,
    })
}

/// The tiles for the valid seam closest to the middle of the window.
///
/// No other seam has a smaller largest tile. If these tiles exceed a limit,
/// all others do too.
fn middle(axis: SplitAxis, size: (u32, u32), scale: f64) -> Option<Tiles> {
    let length = match axis {
        SplitAxis::Horizontal => size.0,
        SplitAxis::Vertical => size.1,
    };
    let n = scale_120ths(scale);
    if n == 0 {
        return None;
    }
    // Valid seams are multiples of `step` logical units or `pixels` pixels.
    let divisor = gcd(n, 120);
    let step = 120 / divisor;
    let pixels = u64::from(n / divisor);
    let count = (u64::from(length) + pixels) / (2 * pixels);
    let at = u32::try_from(count * u64::from(step)).ok()?;
    fit(axis, at, size, scale)
}

/// Wayland scales are multiples of 1/120.
fn scale_120ths(scale: f64) -> u32 {
    (scale * 120.0).round() as u32
}

fn within(size: (u32, u32), extent: (u32, u32)) -> bool {
    size.0 <= extent.0 && size.1 <= extent.1
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests {
    use winit::platform::wayland::SplitAxis;

    use super::{Conditions, Tiles, choose, fit};
    use crate::SplitSurface::{self, Auto, Force, Off};

    const LIMIT: (u32, u32) = (2560, 2560);

    fn ready() -> Conditions {
        Conditions {
            direct: true,
            tiles: true,
            mailbox: true,
            fullscreen: false,
            can_split: true,
            failed: false,
        }
    }

    fn split(
        mode: SplitSurface,
        size: (u32, u32),
        scale: f64,
        extents: &[(u32, u32)],
    ) -> Option<Tiles> {
        choose(mode, size, scale, extents, &ready())
    }

    #[test]
    fn every_scale_has_a_whole_pixel_seam() {
        let height = 1992;
        // An odd width leaves tiles of different sizes, whatever the seam.
        for (width, n) in [3744, 3745]
            .into_iter()
            .flat_map(|width| (120..=360).map(move |n| (width, n)))
        {
            let scale = f64::from(n) / 120.0;
            let tiles = split(Auto, (width, height), scale, &[LIMIT]).unwrap();
            let [first, second] = tiles.sizes;
            assert_eq!(tiles.axis, SplitAxis::Horizontal, "{width} at {n}/120");
            assert_eq!(tiles.at * n % 120, 0, "{width} at {n}/120");
            assert_eq!(first, (tiles.at * n / 120, height), "{width} at {n}/120");
            assert_eq!(first.0 + second.0, width, "{width} at {n}/120");
            assert_eq!(second.1, height, "{width} at {n}/120");
            assert_eq!(tiles.origin, (first.0, 0), "{width} at {n}/120");

            let closest = (1..width)
                .filter(|at| at * n % 120 == 0 && at * n / 120 < width)
                .map(|at| (at * n / 120 * 2).abs_diff(width))
                .min();
            assert_eq!(
                Some((first.0 * 2).abs_diff(width)),
                closest,
                "{width} at {n}/120"
            );
        }
    }

    #[test]
    fn only_windows_over_the_limit_split() {
        assert_eq!(
            split(Auto, (3744, 1992), 2.0, &[LIMIT]),
            Some(Tiles {
                axis: SplitAxis::Horizontal,
                at: 936,
                sizes: [(1872, 1992), (1872, 1992)],
                origin: (1872, 0),
            })
        );
        assert_eq!(split(Auto, (2560, 1440), 2.0, &[LIMIT]), None);
        assert!(split(Auto, (2561, 1440), 1.0, &[LIMIT]).is_some());
    }

    #[test]
    fn tall_windows_split_vertically() {
        assert_eq!(
            split(Auto, (1440, 3440), 1.0, &[LIMIT]),
            Some(Tiles {
                axis: SplitAxis::Vertical,
                at: 1720,
                sizes: [(1440, 1720), (1440, 1720)],
                origin: (0, 1720),
            })
        );
    }

    #[test]
    fn no_split_when_both_dimensions_or_a_tile_exceed_the_limit() {
        assert_eq!(split(Auto, (3000, 3000), 1.0, &[LIMIT]), None);
        assert_eq!(split(Auto, (6000, 1000), 1.0, &[LIMIT]), None);
    }

    #[test]
    fn a_seam_away_from_the_middle_can_exceed_the_limit() {
        // Both halves of 5120 pixels fit exactly, but at 110% the seam must be
        // a multiple of 11 pixels.
        assert!(split(Auto, (5120, 1000), 1.0, &[LIMIT]).is_some());
        assert_eq!(split(Auto, (5120, 1000), 1.1, &[LIMIT]), None);
    }

    #[test]
    fn another_modifier_that_fits_prevents_a_split() {
        let extents = [LIMIT, (16384, 16384)];
        assert_eq!(split(Auto, (3744, 1992), 2.0, &extents), None);
    }

    #[test]
    fn one_modifier_must_fit_both_tiles() {
        assert_eq!(split(Auto, (3744, 1992), 2.0, &[]), None);
        // The first is too narrow for the tiles, and the second is too short.
        let extents = [(1000, 4096), (4096, 900)];
        assert_eq!(split(Auto, (3744, 1992), 2.0, &extents), None);
        // The window splits along the dimension over the limit, not the longer one.
        let tiles = split(Auto, (3000, 4000), 1.0, &[(2560, 8192)]).unwrap();
        assert_eq!(tiles.axis, SplitAxis::Horizontal);
    }

    #[test]
    fn each_condition_prevents_a_split() {
        let blocked = [
            Conditions {
                direct: false,
                ..ready()
            },
            Conditions {
                tiles: false,
                ..ready()
            },
            Conditions {
                mailbox: false,
                ..ready()
            },
            Conditions {
                fullscreen: true,
                ..ready()
            },
            Conditions {
                can_split: false,
                ..ready()
            },
            Conditions {
                failed: true,
                ..ready()
            },
        ];
        for mode in [Auto, Force] {
            assert!(split(mode, (3744, 1992), 2.0, &[LIMIT]).is_some());
            for conditions in &blocked {
                assert_eq!(
                    choose(mode, (3744, 1992), 2.0, &[LIMIT], conditions),
                    None,
                    "{mode:?} {conditions:?}"
                );
            }
        }
        assert_eq!(split(Off, (3744, 1992), 2.0, &[LIMIT]), None);
        assert_eq!(SplitSurface::default(), Off);
        // A window that waits to stop can still be drawn in fullscreen. Without
        // any of the others, that would fail.
        let can_wait = blocked.each_ref().map(Conditions::possible);
        assert_eq!(can_wait, [false, false, false, true, false, false]);
    }

    #[test]
    fn force_splits_a_small_window_without_limits() {
        let tiles = split(Force, (800, 600), 1.25, &[]).unwrap();
        assert_eq!((tiles.axis, tiles.at), (SplitAxis::Horizontal, 320));
        assert_eq!(tiles.sizes, [(400, 600), (400, 600)]);
    }

    #[test]
    fn force_splits_the_longer_dimension_at_any_size() {
        for (size, axis) in [
            ((600, 800), SplitAxis::Vertical),
            ((600, 600), SplitAxis::Horizontal),
            ((3000, 3001), SplitAxis::Vertical),
            ((6000, 1000), SplitAxis::Horizontal),
        ] {
            let tiles = split(Force, size, 1.0, &[LIMIT]).unwrap();
            assert_eq!(tiles.axis, axis, "{size:?}");
        }
        assert_eq!(split(Force, (1, 1), 1.0, &[]), None);
        assert_eq!(split(Force, (0, 0), 1.0, &[]), None);
        // The only valid seams are multiples of 121 pixels.
        assert_eq!(split(Force, (121, 1), 121.0 / 120.0, &[]), None);
    }

    #[test]
    fn an_old_seam_fits_while_both_tiles_have_pixels() {
        let horizontal = |at, size, scale| fit(SplitAxis::Horizontal, at, size, scale);
        // Neither the limit nor the distance to the middle matters.
        assert_eq!(
            horizontal(320, (3000, 600), 1.25),
            Some(Tiles {
                axis: SplitAxis::Horizontal,
                at: 320,
                sizes: [(400, 600), (2600, 600)],
                origin: (400, 0),
            })
        );
        assert!(horizontal(320, (401, 1), 1.25).is_some());
        assert_eq!(horizontal(320, (400, 1), 1.25), None);
        assert_eq!(horizontal(320, (401, 0), 1.25), None);
        assert_eq!(horizontal(0, (401, 1), 1.25), None);
        assert_eq!(
            fit(SplitAxis::Vertical, 320, (600, 401), 1.25),
            Some(Tiles {
                axis: SplitAxis::Vertical,
                at: 320,
                sizes: [(600, 400), (600, 1)],
                origin: (0, 400),
            })
        );
    }

    #[test]
    fn an_old_seam_must_be_a_whole_pixel_at_the_new_scale() {
        let seam = |scale| fit(SplitAxis::Horizontal, 322, (3000, 600), scale);
        assert!(seam(1.5).is_some());
        assert_eq!(seam(1.25), None);
        assert_eq!(seam(0.0), None);
    }
}
