// SPDX-License-Identifier: GPL-3.0-or-later
//! Where Lytt keeps its database and downloaded audio.
//! `LYTT_DATA_DIR` overrides the XDG data directory so tests and
//! screenshots never touch a real library.

use std::path::PathBuf;

pub const APP_DIR_NAME: &str = "lytt";
pub const DB_FILE: &str = "lytt.db";
/// Development name. A host install still using this directory is moved on startup.
pub const LEGACY_APP_DIR_NAME: &str = "podcast-gtk";
pub const LEGACY_DB_FILE: &str = "podcast-gtk.db";

/// `LYTT_DATA_DIR` is set and non-empty, so startup must not touch the XDG library.
pub fn data_override_set() -> bool {
    std::env::var("LYTT_DATA_DIR")
        .ok()
        .is_some_and(|dir| !dir.is_empty())
}

pub fn data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("LYTT_DATA_DIR") {
        if !override_dir.is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    data_base().join(APP_DIR_NAME)
}

/// `$XDG_DATA_HOME/podcast-gtk`, or `~/.local/share/podcast-gtk`.
pub fn legacy_data_dir() -> PathBuf {
    data_base().join(LEGACY_APP_DIR_NAME)
}

fn data_base() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            home.join(".local").join("share")
        })
}

pub fn db_path() -> PathBuf {
    data_dir().join(DB_FILE)
}

pub fn downloads_dir() -> PathBuf {
    data_dir().join("downloads")
}
