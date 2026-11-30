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
    let decoded = decode_entities(&out);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Named entities seen in podcast show notes (HTML 4 Latin-1 plus common
/// punctuation). Anything else is left as written.
const ENTITIES: &[(&str, &str)] = &[
    ("amp", "&"),
    ("lt", "<"),
    ("gt", ">"),
    ("quot", "\""),
    ("apos", "'"),
    ("nbsp", " "),
    ("laquo", "«"),
    ("raquo", "»"),
    ("ndash", "–"),
    ("mdash", "—"),
    ("hellip", "…"),
    ("lsquo", "‘"),
    ("rsquo", "’"),
    ("ldquo", "“"),
    ("rdquo", "”"),
    ("bdquo", "„"),
    ("sbquo", "‚"),
    ("bull", "•"),
    ("middot", "·"),
    ("copy", "©"),
    ("reg", "®"),
    ("trade", "™"),
    ("deg", "°"),
    ("euro", "€"),
    ("pound", "£"),
    ("times", "×"),
    ("divide", "÷"),
    ("iexcl", "¡"),
    ("iquest", "¿"),
    ("sect", "§"),
    ("para", "¶"),
    ("shy", ""),
    ("zwnj", ""),
    ("zwj", ""),
    ("aring", "å"),
    ("Aring", "Å"),
    ("aelig", "æ"),
    ("AElig", "Æ"),
    ("oslash", "ø"),
    ("Oslash", "Ø"),
    ("auml", "ä"),
    ("Auml", "Ä"),
    ("ouml", "ö"),
    ("Ouml", "Ö"),
    ("uuml", "ü"),
    ("Uuml", "Ü"),
    ("euml", "ë"),
    ("iuml", "ï"),
    ("szlig", "ß"),
    ("eacute", "é"),
    ("Eacute", "É"),
    ("egrave", "è"),
    ("Egrave", "È"),
    ("ecirc", "ê"),
    ("aacute", "á"),
    ("Aacute", "Á"),
    ("agrave", "à"),
    ("acirc", "â"),
    ("atilde", "ã"),
    ("iacute", "í"),
    ("igrave", "ì"),
    ("icirc", "î"),
    ("oacute", "ó"),
    ("Oacute", "Ó"),
    ("ograve", "ò"),
    ("ocirc", "ô"),
    ("otilde", "õ"),
    ("uacute", "ú"),
    ("ugrave", "ù"),
    ("ucirc", "û"),
    ("ccedil", "ç"),
    ("Ccedil", "Ç"),
    ("ntilde", "ñ"),
    ("Ntilde", "Ñ"),
    ("yacute", "ý"),
    ("yuml", "ÿ"),
    ("thorn", "þ"),
    ("eth", "ð"),
];

/// Decode `&name;`, `&#123;` and `&#x1F600;`. Unknown or broken references
/// stay as they are.
pub fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 1..];
        let end = tail
            .char_indices()
            .take(12)
            .find(|(_, c)| *c == ';')
            .map(|(i, _)| i);
        let decoded = end.and_then(|end| {
            let name = &tail[..end];
            let value = if let Some(num) = name.strip_prefix('#') {
                let code = match num.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok(),
                    None => num.parse::<u32>().ok(),
                };
                code.and_then(char::from_u32).map(|c| {
                    if c == '\u{a0}' {
                        " ".to_string()
                    } else {
                        c.to_string()
                    }
                })
            } else {
                ENTITIES
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            };
            value.map(|v| (v, end))
        });
        match decoded {
            Some((value, end)) => {
                out.push_str(&value);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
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
    fn plain_text_decodes_norwegian_and_numeric_entities() {
        assert_eq!(
            plain_text(
                "<p>&laquo;F&aring;r &oslash;l&raquo; &ndash; &#229;&#xE6; &amp; Co&nbsp;AS</p>"
            ),
            "«Får øl» – åæ & Co AS"
        );
        assert_eq!(plain_text("AT&T &bogus; &#xZZ;"), "AT&T &bogus; &#xZZ;");
    }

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
