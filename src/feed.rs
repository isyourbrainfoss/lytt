// SPDX-License-Identifier: GPL-3.0-or-later
//! RSS 2.0 and Atom parser for podcast feeds.
//! Local names are matched, so `itunes:` and `podcast:` prefixes are fine.
//! This is a small purpose-built reader, not a general XML library.

use crate::chapters::parse_start_ms;
use crate::model::{Chapter, ParsedEpisode, ParsedFeed};
use quick_xml::Reader;
use quick_xml::events::Event;

pub fn parse(xml: &str) -> Result<ParsedFeed, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut feed = ParsedFeed {
        title: String::new(),
        description: String::new(),
        site_url: String::new(),
        image_url: String::new(),
        author: String::new(),
        episodes: Vec::new(),
    };
    let mut current: Option<ParsedEpisode> = None;
    let mut capture: Option<Capture> = None;

    loop {
        let event = reader
            .read_event_into(&mut buf)
            .map_err(|e| e.to_string())?;
        match event {
            Event::Start(e) => {
                let name = local_name(e.name().as_ref());
                let attrs = attributes(&e);
                if name == "item" || name == "entry" {
                    ensure_episode(&name, &mut current);
                }
                apply_attrs(&mut feed, current.as_mut(), &stack, &name, &attrs);
                maybe_begin_capture(&stack, &name, &mut capture);
                stack.push(name);
            }
            Event::Empty(e) => {
                let name = local_name(e.name().as_ref());
                let attrs = attributes(&e);
                apply_attrs(&mut feed, current.as_mut(), &stack, &name, &attrs);
            }
            Event::Text(t) => {
                if let Some(capture) = capture.as_mut() {
                    let text = t.unescape().map_err(|e| e.to_string())?;
                    capture.text.push_str(&text);
                }
            }
            Event::CData(t) => {
                if let Some(capture) = capture.as_mut() {
                    capture.text.push_str(&String::from_utf8_lossy(t.as_ref()));
                }
            }
            Event::End(e) => {
                let name = local_name(e.name().as_ref());
                if stack.last().map(String::as_str) == Some(name.as_str()) {
                    stack.pop();
                } else if let Some(pos) = stack.iter().rposition(|n| n == &name) {
                    stack.truncate(pos);
                }
                if let Some(active) = capture.as_ref() {
                    if active.name == name && stack.len() == active.depth {
                        let text = capture.take().map(|c| c.text).unwrap_or_default();
                        assign_text(&mut feed, current.as_mut(), &stack, &name, text.trim());
                    }
                }
                if name == "item" || name == "entry" {
                    if let Some(episode) = current.take() {
                        if !episode.title.is_empty() || !episode.audio_url.is_empty() {
                            feed.episodes.push(episode);
                        }
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    if feed.title.is_empty() {
        feed.title = "Untitled show".into();
    }
    Ok(feed)
}

struct Capture {
    name: String,
    depth: usize,
    text: String,
}

fn maybe_begin_capture(stack: &[String], name: &str, capture: &mut Option<Capture>) {
    if capture.is_some() {
        return;
    }
    let interesting = matches!(
        name,
        "title"
            | "description"
            | "encoded"
            | "summary"
            | "subtitle"
            | "guid"
            | "id"
            | "pubDate"
            | "published"
            | "updated"
            | "author"
            | "creator"
            | "duration"
            | "link"
            | "url"
    );
    if interesting {
        *capture = Some(Capture {
            name: name.to_string(),
            depth: stack.len(),
            text: String::new(),
        });
    }
}

fn assign_text(
    feed: &mut ParsedFeed,
    episode: Option<&mut ParsedEpisode>,
    stack: &[String],
    name: &str,
    text: &str,
) {
    if text.is_empty() {
        return;
    }
    if in_item(stack) {
        let Some(episode) = episode else {
            return;
        };
        match name {
            "title" if episode.title.is_empty() => episode.title = text.to_string(),
            "description" | "summary" | "subtitle" | "encoded" => {
                if text.len() > episode.description.len() {
                    episode.description = text.to_string();
                }
            }
            "guid" | "id" if episode.guid.is_empty() => episode.guid = text.to_string(),
            "pubDate" | "published" | "updated" => {
                if episode.published == 0 || name != "updated" {
                    if let Some(ts) = parse_date(text) {
                        episode.published = ts;
                    }
                }
            }
            "duration" => episode.duration_ms = parse_start_ms(text),
            _ => {}
        }
    } else {
        match name {
            "title" if feed.title.is_empty() => feed.title = text.to_string(),
            "description" | "subtitle" | "summary" if feed.description.is_empty() => {
                feed.description = text.to_string();
            }
            "author" | "creator" | "name" if feed.author.is_empty() => {
                feed.author = text.to_string()
            }
            "link" if feed.site_url.is_empty() && text.starts_with("http") => {
                feed.site_url = text.to_string();
            }
            "url" if feed.image_url.is_empty() && text.starts_with("http") && in_image(stack) => {
                feed.image_url = text.to_string();
            }
            _ => {}
        }
    }
}

fn apply_attrs(
    feed: &mut ParsedFeed,
    episode: Option<&mut ParsedEpisode>,
    stack: &[String],
    name: &str,
    attrs: &[(String, String)],
) {
    let attr = |key: &str| {
        attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    match name {
        "link" => {
            let href = attr("href").unwrap_or("");
            let rel = attr("rel").unwrap_or("");
            let mime = attr("type").unwrap_or("");
            if in_item(stack) {
                if let Some(episode) = episode {
                    if (rel == "enclosure"
                        || mime.starts_with("audio/")
                        || mime.starts_with("video/"))
                        && !href.is_empty()
                    {
                        episode.audio_url = href.to_string();
                        episode.mime = mime.to_string();
                    }
                }
            } else if (rel.is_empty() || rel == "alternate")
                && href.starts_with("http")
                && feed.site_url.is_empty()
            {
                feed.site_url = href.to_string();
            }
        }
        "enclosure" => {
            if let Some(episode) = episode {
                if let Some(url) = attr("url") {
                    episode.audio_url = url.to_string();
                }
                if let Some(mime) = attr("type") {
                    episode.mime = mime.to_string();
                }
            }
        }
        "image" => {
            if let Some(href) = attr("href") {
                if in_item(stack) {
                    if let Some(episode) = episode {
                        if episode.image_url.is_empty() {
                            episode.image_url = href.to_string();
                        }
                    }
                } else if feed.image_url.is_empty() {
                    feed.image_url = href.to_string();
                }
            }
        }
        "chapters" => {
            if let Some(episode) = episode {
                if let Some(url) = attr("url") {
                    episode.chapters_url = url.to_string();
                }
            }
        }
        "chapter" => {
            if let Some(episode) = episode {
                let title = attr("title").unwrap_or("Chapter");
                let start = attr("start")
                    .or_else(|| attr("startTime"))
                    .and_then(parse_start_ms)
                    .unwrap_or(0);
                let url = attr("href")
                    .or_else(|| attr("url"))
                    .unwrap_or("")
                    .to_string();
                episode.chapters.push(Chapter {
                    start_ms: start,
                    title: title.to_string(),
                    url,
                });
            }
        }
        "item" | "entry" => {
            // The caller creates the episode when the start tag is seen.
            // `episode` is still the previous one here. Creation is handled
            // by the wrapper below via a side channel: we use a sentinel by
            // checking the name in `parse`. This arm is intentionally empty.
            let _ = (feed, stack);
        }
        _ => {}
    }
}

fn in_item(stack: &[String]) -> bool {
    stack.iter().any(|n| n == "item" || n == "entry")
}

fn in_image(stack: &[String]) -> bool {
    stack.iter().any(|n| n == "image")
}

fn local_name(qname: &[u8]) -> String {
    let name = String::from_utf8_lossy(qname);
    name.rsplit(':').next().unwrap_or("").to_string()
}

fn attributes(e: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
    e.attributes()
        .flatten()
        .map(|a| {
            let key = local_name(a.key.local_name().as_ref());
            let value = a.unescape_value().unwrap_or_default().to_string();
            (key, value)
        })
        .collect()
}

fn parse_date(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Some(ts) = parse_iso(text) {
        return Some(ts);
    }
    let rest = text.split_once(',').map(|(_, r)| r.trim()).unwrap_or(text);
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month = month_num(parts[1])?;
    let year: i64 = parts[2].parse().ok()?;
    let hms: Vec<&str> = parts[3].split(':').collect();
    let hour: i64 = hms.first()?.parse().ok()?;
    let minute: i64 = hms.get(1)?.parse().ok()?;
    let second: i64 = hms.get(2).unwrap_or(&"0").parse().ok()?;
    Some(civil_unix(year, month, day, hour, minute, second))
}

fn parse_iso(text: &str) -> Option<i64> {
    let text = text.trim().trim_end_matches('Z');
    let (date, time) = text.split_once('T').or_else(|| text.split_once(' '))?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let time = time.split(['+', '-']).next().unwrap_or(time);
    let mut hms = time.split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let minute: i64 = hms.next().unwrap_or("0").parse().ok()?;
    let second: i64 = hms
        .next()
        .unwrap_or("0")
        .split('.')
        .next()
        .unwrap_or("0")
        .parse()
        .ok()?;
    Some(civil_unix(year, month, day, hour, minute, second))
}

fn month_num(name: &str) -> Option<i64> {
    Some(match &name[..3.min(name.len())] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

/// Howard Hinnant's `days_from_civil`, then seconds. Input is treated as UTC.
fn civil_unix(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days * 86400 + hour * 3600 + minute * 60 + second
}

/// The start-tag path has to open a new episode. `parse` above cannot see a
/// fresh episode inside `apply_attrs` before the tag is pushed, so item/entry
/// creation is done here by re-reading... wait, the loop in `parse` does not
/// call this. The real creation is patched in `on_start` below, which `parse`
/// should call. To keep one loop, `parse` is rewritten to call `on_start`.
fn ensure_episode(name: &str, current: &mut Option<ParsedEpisode>) {
    if name == "item" || name == "entry" {
        *current = Some(ParsedEpisode {
            guid: String::new(),
            title: String::new(),
            description: String::new(),
            audio_url: String::new(),
            mime: String::new(),
            duration_ms: None,
            published: 0,
            image_url: String::new(),
            chapters_url: String::new(),
            chapters: Vec::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss_fixture() {
        let xml = include_str!("../tests/fixtures/sample-rss.xml");
        let feed = parse(xml).unwrap();
        assert_eq!(feed.title, "Example Radio");
        assert_eq!(feed.author, "Ada Lovelace");
        assert!(feed.site_url.contains("example.com"));
        assert_eq!(feed.episodes.len(), 2);
        let first = &feed.episodes[0];
        assert_eq!(first.title, "Pilot");
        assert_eq!(first.guid, "pilot-1");
        assert_eq!(first.audio_url, "https://cdn.example.com/pilot.mp3");
        assert_eq!(first.mime, "audio/mpeg");
        assert_eq!(first.duration_ms, Some(1_800_000));
        assert!(first.published > 0);
        assert_eq!(first.chapters_url, "https://cdn.example.com/pilot.json");
        assert_eq!(first.chapters.len(), 2);
        assert_eq!(first.chapters[0].title, "Intro");
        assert_eq!(first.chapters[1].start_ms, 90_000);
        assert!(first.description.contains("first episode"));
    }

    #[test]
    fn parses_atom_fixture() {
        let xml = include_str!("../tests/fixtures/sample-atom.xml");
        let feed = parse(xml).unwrap();
        assert_eq!(feed.title, "Atom Cast");
        assert_eq!(feed.episodes.len(), 1);
        let episode = &feed.episodes[0];
        assert_eq!(episode.title, "Atoms");
        assert_eq!(episode.guid, "tag:example.org,2026:atoms");
        assert_eq!(episode.audio_url, "https://cdn.example.org/atoms.m4a");
        assert_eq!(episode.mime, "audio/mp4");
        assert_eq!(episode.duration_ms, Some(65_000));
    }

    #[test]
    fn parses_omny_fixture() {
        let xml = include_str!("../tests/fixtures/omny-wolfgang-wee.xml");
        let feed = parse(xml).unwrap();
        assert_eq!(feed.title, "Wolfgang Wee Uncut");
        assert!(!feed.image_url.is_empty());
        assert_eq!(feed.episodes.len(), 4);
        let first = &feed.episodes[0];
        assert_eq!(first.guid, "6d5a6bf8-0bd6-4fec-90af-b4fa0072719c");
        assert!(
            first.audio_url.contains("&in_playlist="),
            "{}",
            first.audio_url
        );
        assert_eq!(first.mime, "audio/mpeg");
        assert_eq!(first.duration_ms, Some(5_844_000));
        assert!(first.published > 0);
        assert!(first.description.contains("Intro") || first.description.contains("Shownotes"));
    }
}
