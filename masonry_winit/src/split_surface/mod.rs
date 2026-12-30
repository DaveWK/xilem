// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Drawing a large Wayland window into two surfaces, each small enough for
//! the GPU to keep it compressed.

mod caps;
#[cfg(feature = "split_surface_faults")]
mod faults;
mod layout;
mod pair;

pub(crate) use pair::{KeptMode, Splits};
