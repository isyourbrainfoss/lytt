// SPDX-License-Identifier: GPL-3.0-or-later
//! Blocking HTTP used from worker threads. The GTK loop never calls these.

use crate::chapters::chapters_from_podcast_json;
use crate::feed;
use crate::itunes::{self, parse_search};
use crate::model::{ItunesHit, ParsedFeed};
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

const USER_AGENT: &str = "PodcastGTK/0.1.0";
const MAX_FEED_BYTES: u64 = 8 * 1024 * 1024;

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
}

pub fn fetch_text(url: &str) -> Result<String, String> {
    let bytes = fetch_bytes(url, MAX_FEED_BYTES, Duration::from_secs(30))?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

/// Read at most `max_bytes`. One extra byte is pulled so a response that is
/// over the cap can be told apart from one that is exactly the cap.
pub fn fetch_bytes(url: &str, max_bytes: u64, timeout: Duration) -> Result<Vec<u8>, String> {
    let response = ureq::AgentBuilder::new()
        .timeout(timeout)
        .build()
        .get(url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|e| e.to_string())?;
    let mut reader = response.into_reader().take(max_bytes.saturating_add(1));
    let mut body = Vec::new();
    reader.read_to_end(&mut body).map_err(|e| e.to_string())?;
    if body.len() as u64 > max_bytes {
        return Err(format!("response is larger than {max_bytes} bytes"));
    }
    Ok(body)
}

pub fn fetch_feed(url: &str) -> Result<ParsedFeed, String> {
    let body = fetch_text(url)?;
    let mut feed = feed::parse(&body)?;
    for episode in &mut feed.episodes {
        if episode.chapters.is_empty() && !episode.chapters_url.is_empty() {
            if let Ok(json) = fetch_text(&episode.chapters_url) {
                if let Ok(chapters) = chapters_from_podcast_json(&json) {
                    episode.chapters = chapters;
                }
            }
        }
    }
    Ok(feed)
}

pub fn search_itunes(term: &str) -> Result<Vec<ItunesHit>, String> {
    let body = fetch_text(&itunes::search_url(term))?;
    parse_search(&body)
}

pub fn download_to(url: &str, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let response = agent()
        .get(url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|e| e.to_string())?;
    let mut reader = response.into_reader();
    let mut file = std::fs::File::create(dest).map_err(|e| e.to_string())?;
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        file.write_all(&buf[..read]).map_err(|e| e.to_string())?;
    }
    file.flush().map_err(|e| e.to_string())?;
    Ok(())
}

pub fn download_filename(episode_id: i64, url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    let ext = path.rsplit('.').next().unwrap_or("bin");
    let ext = if ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()) && ext != path {
        ext
    } else {
        "bin"
    };
    format!("{episode_id}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "hits the network"]
    fn live_itunes_search() {
        let hits = search_itunes("radio").unwrap();
        assert!(!hits.is_empty());
    }
}
