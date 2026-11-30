// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared data the database, the feed parser and the UI all use.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Show {
    pub id: i64,
    pub title: String,
    pub feed_url: String,
    pub site_url: String,
    pub description: String,
    pub image_url: String,
    pub author: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Episode {
    pub id: i64,
    pub show_id: i64,
    pub guid: String,
    pub title: String,
    pub description: String,
    pub audio_url: String,
    pub mime: String,
    /// Known length in milliseconds. Empty when the feed did not say.
    pub duration_ms: Option<i64>,
    /// Unix seconds. Zero when the feed had no date.
    pub published: i64,
    pub image_url: String,
    pub played: bool,
    pub position_ms: i64,
    pub local_path: Option<String>,
    pub show_title: String,
    pub chapters_url: String,
    /// Show artwork, used when this episode has none of its own.
    pub show_image_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chapter {
    pub start_ms: i64,
    pub title: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NowPlaying {
    pub episode_id: Option<i64>,
    pub position_ms: i64,
    pub speed: f64,
    pub from_queue: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedEpisode {
    pub guid: String,
    pub title: String,
    pub description: String,
    pub audio_url: String,
    pub mime: String,
    pub duration_ms: Option<i64>,
    pub published: i64,
    pub image_url: String,
    pub chapters_url: String,
    pub chapters: Vec<Chapter>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedFeed {
    pub title: String,
    pub description: String,
    pub site_url: String,
    pub image_url: String,
    pub author: String,
    pub episodes: Vec<ParsedEpisode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItunesHit {
    pub name: String,
    pub author: String,
    pub feed_url: String,
    pub artwork: String,
}

/// Collapse whitespace and drop tags so a feed description can sit in a row.
pub fn plain_text(input: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in input.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    let decoded = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn format_clock(ms: i64) -> String {
    let total = (ms.max(0) / 1000) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `file://` URI for an absolute path. Relative paths are resolved from the
/// process current directory.
pub fn file_uri(path: &std::path::Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(path)
    };
    let mut out = String::from("file://");
    for b in abs.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn media_uri(episode: &Episode) -> String {
    if let Some(path) = &episode.local_path {
        let p = std::path::Path::new(path);
        if p.is_file() {
            return file_uri(p);
        }
    }
    episode.audio_url.clone()
}

/// What a show page shows instead of, or above, its episode list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShowPageState {
    /// Episodes are listed.
    Episodes,
    /// No episodes yet and a fetch is running.
    Fetching,
    /// No episodes and the last fetch failed, with the reason.
    Failed(String),
    /// No episodes and nothing went wrong.
    Empty,
}

/// Stored episodes always win: a failed refresh of a show that already has
/// episodes is reported with a toast, not by hiding the list.
pub fn show_page_state(episodes: usize, refreshing: bool, error: Option<&str>) -> ShowPageState {
    if episodes > 0 {
        ShowPageState::Episodes
    } else if refreshing {
        ShowPageState::Fetching
    } else if let Some(err) = error {
        ShowPageState::Failed(err.to_string())
    } else {
        ShowPageState::Empty
    }
}

#[cfg(test)]
mod show_page_tests {
    use super::*;

    #[test]
    fn show_page_state_prefers_episodes_then_progress_then_errors() {
        assert_eq!(show_page_state(3, true, Some("x")), ShowPageState::Episodes);
        assert_eq!(show_page_state(0, true, Some("x")), ShowPageState::Fetching);
        assert_eq!(
            show_page_state(0, false, Some("The server answered 404 Not Found")),
            ShowPageState::Failed("The server answered 404 Not Found".into())
        );
        assert_eq!(show_page_state(0, false, None), ShowPageState::Empty);
    }
}
