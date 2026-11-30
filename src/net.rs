// SPDX-License-Identifier: GPL-3.0-or-later
//! Blocking HTTP used from worker threads. The GTK loop never calls these.

use crate::chapters::chapters_from_podcast_json;
use crate::feed;
use crate::itunes::{self, parse_search};
use crate::model::{ItunesHit, ParsedFeed};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Sent with every request, also by GStreamer when it streams an episode.
pub const USER_AGENT: &str = concat!(
    "Lytt/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/isyourbrainfoss/lytt)"
);
/// Big shows publish every episode in one file. Wolfgang Wee Uncut is about
/// 6 MB with 900+ items; a few long-running shows pass 20 MB.
const MAX_FEED_BYTES: u64 = 48 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Per read, not for the whole body, so a large feed on a slow phone
/// connection is not cut off part way.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

pub fn fetch_text(url: &str) -> Result<String, String> {
    let response = agent()
        .get(url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(describe_error)?;
    let bytes = read_capped(response, MAX_FEED_BYTES)?;
    text_from_bytes(bytes)
}

/// UTF-8 is what nearly every feed uses. Anything else is decoded lossily
/// rather than failing the whole refresh.
pub fn text_from_bytes(bytes: Vec<u8>) -> Result<String, String> {
    let bytes = match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(rest) => rest.to_vec(),
        None => bytes,
    };
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(err) => Ok(String::from_utf8_lossy(err.as_bytes()).into_owned()),
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .redirects(8)
        .build()
}

/// Turn a ureq error into something a person can act on in a toast.
pub fn describe_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, response) => {
            let reason = response.status_text().to_string();
            format!("The server answered {code} {reason}")
        }
        ureq::Error::Transport(transport) => {
            let detail = transport
                .message()
                .map(str::to_string)
                .unwrap_or_else(|| transport.kind().to_string());
            format!("Could not reach the server ({detail})")
        }
    }
}

/// Read at most `max_bytes`. One extra byte is pulled so a response that is
/// over the cap can be told apart from one that is exactly the cap.
pub fn fetch_bytes(url: &str, max_bytes: u64, timeout: Duration) -> Result<Vec<u8>, String> {
    let response = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
        .get(url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(describe_error)?;
    read_capped(response, max_bytes)
}

fn read_capped(response: ureq::Response, max_bytes: u64) -> Result<Vec<u8>, String> {
    let mut reader = response.into_reader().take(max_bytes.saturating_add(1));
    let mut body = Vec::new();
    reader.read_to_end(&mut body).map_err(|e| e.to_string())?;
    if body.len() as u64 > max_bytes {
        return Err(format!("response is larger than {max_bytes} bytes"));
    }
    Ok(body)
}

/// Fetch and parse one feed. Remote chapter files are not fetched here:
/// with one request per episode a Podcasting 2.0 feed took over a minute
/// before any episode was stored. They are fetched when an episode plays.
pub fn fetch_feed(url: &str) -> Result<ParsedFeed, String> {
    let body = fetch_text(url)?;
    feed::parse(&body).map_err(|err| format!("Could not read the feed ({err})"))
}

/// Remote Podcasting 2.0 chapters for one episode.
pub fn fetch_chapters(url: &str) -> Result<Vec<crate::model::Chapter>, String> {
    let json = fetch_text(url)?;
    chapters_from_podcast_json(&json)
}

pub fn search_itunes(term: &str) -> Result<Vec<ItunesHit>, String> {
    let body = fetch_text(&itunes::search_url(term))?;
    parse_search(&body)
}

/// Downloads for episodes. No overall deadline (an episode can take minutes
/// on a phone); instead connecting and each read have their own timeout.
fn download_agent() -> ureq::Agent {
    agent()
}

/// The temporary name a download is written to before it is complete.
pub fn partial_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".into());
    dest.with_file_name(format!("{name}.part"))
}

/// Download `url` to `dest` atomically: the body goes to `dest.part`, is
/// checked against Content-Length when the server sent one, synced, and only
/// then renamed to `dest`. On any error the partial file is removed, so
/// `dest` either does not exist or is complete.
pub fn download_to(url: &str, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = partial_path(dest);
    let result = download_body(url, &tmp);
    match result {
        Ok(()) => std::fs::rename(&tmp, dest).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        }),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

fn download_body(url: &str, tmp: &Path) -> Result<(), String> {
    let response = download_agent()
        .get(url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(describe_error)?;
    let expected = response
        .header("Content-Length")
        .and_then(|value| value.trim().parse::<u64>().ok());
    let mut reader = response.into_reader();
    let mut file = std::fs::File::create(tmp).map_err(|e| e.to_string())?;
    let mut buf = [0_u8; 64 * 1024];
    let mut written: u64 = 0;
    loop {
        let read = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        file.write_all(&buf[..read]).map_err(|e| e.to_string())?;
        written += read as u64;
    }
    check_complete(written, expected)?;
    if written == 0 {
        return Err("The server sent an empty file".into());
    }
    file.flush().map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    Ok(())
}

/// A body shorter (or longer) than the announced Content-Length is partial.
pub fn check_complete(written: u64, expected: Option<u64>) -> Result<(), String> {
    match expected {
        Some(len) if len != written => {
            Err(format!("Download incomplete: got {written} of {len} bytes"))
        }
        _ => Ok(()),
    }
}

/// Remove `*.part` files left behind by a download that was killed.
pub fn remove_partials(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("part")
            && std::fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Delete plain files in `dir` that no episode points at. Returns how many.
pub fn remove_orphans(dir: &Path, keep: &std::collections::HashSet<std::path::PathBuf>) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        if is_file && !keep.contains(&path) && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Whether a stream that is starting should also be kept on disk.
pub fn should_keep_stream(enabled: bool, uri: &str, has_local_file: bool, in_flight: bool) -> bool {
    enabled
        && !has_local_file
        && !in_flight
        && (uri.starts_with("http://") || uri.starts_with("https://"))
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

    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    /// Serve one HTTP response on a local port. `announce` is the
    /// Content-Length header; `body` is what is actually sent before close.
    fn serve_once(announce: usize, body: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok() {
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    line.clear();
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {announce}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });
        format!("http://{addr}/episode.mp3")
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lytt-net-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn complete_download_is_renamed_into_place() {
        let dir = scratch("ok");
        let dest = dir.join("7.mp3");
        let url = serve_once(11, b"hello audio");
        download_to(&url, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello audio");
        assert!(!partial_path(&dest).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_download_leaves_nothing_behind() {
        let dir = scratch("short");
        let dest = dir.join("8.mp3");
        let url = serve_once(1000, b"only a little");
        assert!(download_to(&url, &dest).is_err());
        assert!(!dest.exists());
        assert!(!partial_path(&dest).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn length_check_and_partial_cleanup() {
        assert!(check_complete(10, Some(10)).is_ok());
        assert!(check_complete(10, None).is_ok());
        assert!(check_complete(9, Some(10)).is_err());
        assert_eq!(
            partial_path(Path::new("/x/12.mp3")),
            PathBuf::from("/x/12.mp3.part")
        );
        let dir = scratch("partials");
        std::fs::write(dir.join("1.mp3.part"), b"x").unwrap();
        std::fs::write(dir.join("2.mp3"), b"x").unwrap();
        assert_eq!(remove_partials(&dir), 1);
        assert!(dir.join("2.mp3").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keep_stream_only_once_and_only_for_remote_streams() {
        let url = "https://example.com/a.mp3";
        assert!(should_keep_stream(true, url, false, false));
        assert!(!should_keep_stream(false, url, false, false));
        assert!(!should_keep_stream(true, url, true, false));
        assert!(!should_keep_stream(true, url, false, true));
        assert!(!should_keep_stream(true, "file:///tmp/a.mp3", false, false));
    }

    #[test]
    fn orphans_go_and_kept_files_stay() {
        let dir = std::env::temp_dir().join(format!("lytt-orphans-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let kept = dir.join("1.mp3");
        let orphan = dir.join("2.mp3");
        std::fs::write(&kept, b"a").unwrap();
        std::fs::write(&orphan, b"b").unwrap();
        let keep = std::collections::HashSet::from([kept.clone()]);
        assert_eq!(remove_orphans(&dir, &keep), 1);
        assert!(kept.exists());
        assert!(!orphan.exists());
        assert!(dir.join("sub").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
