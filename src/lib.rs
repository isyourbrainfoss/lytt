// SPDX-License-Identifier: GPL-3.0-or-later
//! Lytt library: library database, feeds, queue and playback rules.
//! The GTK shell lives behind the `ui` feature.

pub mod art;
pub mod chapters;
pub mod feed;
pub mod itunes;
pub mod model;
pub mod net;
pub mod opml;
pub mod paths;
pub mod playback;
mod secret;
pub mod store;
pub mod sync;

#[cfg(feature = "ui")]
pub mod inhibit;
#[cfg(feature = "ui")]
pub mod mpris;
#[cfg(feature = "ui")]
pub mod player;
