// SPDX-License-Identifier: GPL-3.0-or-later
//! Where Podcast GTK keeps its database and downloaded audio.
//! `PODCAST_GTK_DATA_DIR` overrides the XDG data directory so tests and
//! screenshots never touch a real library.

use std::path::PathBuf;

pub const APP_DIR_NAME: &str = "podcast-gtk";
pub const DB_FILE: &str = "podcast-gtk.db";

pub fn data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("PODCAST_GTK_DATA_DIR") {
        if !override_dir.is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            home.join(".local").join("share")
        });
    base.join(APP_DIR_NAME)
}

pub fn db_path() -> PathBuf {
    data_dir().join(DB_FILE)
}

pub fn downloads_dir() -> PathBuf {
    data_dir().join("downloads")
}
