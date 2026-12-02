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

/// Episode fields a list row needs. Descriptions stay out of this so opening
/// a long show does not read every show-notes page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpisodeRef {
    pub id: i64,
    pub show_id: i64,
    pub title: String,
    pub audio_url: String,
    pub duration_ms: Option<i64>,
    pub published: i64,
    pub image_url: String,
    pub played: bool,
    pub position_ms: i64,
    pub local_path: Option<String>,
    pub show_title: String,
    pub show_image_url: String,
}

impl EpisodeRef {
    pub fn from_episode(episode: &Episode) -> Self {
        Self {
            id: episode.id,
            show_id: episode.show_id,
            title: episode.title.clone(),
            audio_url: episode.audio_url.clone(),
            duration_ms: episode.duration_ms,
            published: episode.published,
            image_url: episode.image_url.clone(),
            played: episode.played,
            position_ms: episode.position_ms,
            local_path: episode.local_path.clone(),
            show_title: episode.show_title.clone(),
            show_image_url: episode.show_image_url.clone(),
        }
    }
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

/// Show notes as Pango markup for a wrapping label: paragraphs and line
/// breaks kept, list items bulleted, bold/italic kept, links clickable
/// (http, https and mailto only), every other tag dropped. Bare URLs in the
/// text become links too.
pub fn notes_markup(html: &str) -> String {
    let mut out = String::new();
    let mut text = String::new();
    let mut open_link = false;
    let mut skip = false;
    let mut rest = html;
    let flush = |text: &mut String, out: &mut String, in_link: bool| {
        if text.is_empty() {
            return;
        }
        let decoded = decode_entities(text);
        let collapsed = collapse_spaces(&decoded);
        if in_link {
            out.push_str(&escape_markup(&collapsed));
        } else {
            out.push_str(&linkify(&collapsed));
        }
        text.clear();
    };
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            text.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let tag = &rest[start + 1..start + end];
        rest = &rest[start + end + 1..];
        if skip {
            text.clear();
        }
        flush(&mut text, &mut out, open_link);
        let lower = tag.trim().to_ascii_lowercase();
        let closing = lower.starts_with('/');
        let name: String = lower
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        match (name.as_str(), closing) {
            ("script" | "style", false) => skip = true,
            ("script" | "style", true) => skip = false,
            ("br", _) => out.push('\n'),
            (
                "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "ul" | "ol" | "blockquote",
                _,
            ) => push_break(&mut out, 2),
            ("li", false) => {
                push_break(&mut out, 1);
                out.push_str("• ");
            }
            ("b" | "strong", false) => out.push_str("<b>"),
            ("b" | "strong", true) => out.push_str("</b>"),
            ("i" | "em", false) => out.push_str("<i>"),
            ("i" | "em", true) => out.push_str("</i>"),
            ("a", false) => {
                if let Some(href) = attr_value(tag, "href").filter(|h| safe_link(h)) {
                    if open_link {
                        out.push_str("</a>");
                    }
                    out.push_str(&format!(
                        "<a href=\"{}\">",
                        escape_markup(&decode_entities(&href))
                    ));
                    open_link = true;
                }
            }
            ("a", true) if open_link => {
                out.push_str("</a>");
                open_link = false;
            }
            _ => {}
        }
    }
    if !skip {
        text.push_str(rest);
    }
    flush(&mut text, &mut out, open_link);
    if open_link {
        out.push_str("</a>");
    }
    balance_tags(&tidy_breaks(&out))
}

fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = true;
        } else {
            if space {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    if space {
        out.push(' ');
    }
    out
}

fn push_break(out: &mut String, count: usize) {
    let have = out.chars().rev().take_while(|c| *c == '\n').count();
    if out.trim().is_empty() {
        return;
    }
    for _ in have..count {
        out.push('\n');
    }
}

fn tidy_breaks(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').map(str::trim).collect();
    let mut out = String::new();
    let mut blank = 0;
    for line in lines {
        if line.is_empty() {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        out.push_str(line);
    }
    out
}

/// Drop unmatched <b>/<i> so Pango never rejects the whole string.
fn balance_tags(markup: &str) -> String {
    let mut out = markup.to_string();
    for tag in ["b", "i"] {
        let open = out.matches(&format!("<{tag}>")).count();
        let close = out.matches(&format!("</{tag}>")).count();
        if open != close {
            out = out
                .replace(&format!("<{tag}>"), "")
                .replace(&format!("</{tag}>"), "");
        }
    }
    out
}

fn attr_value(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut search = 0;
    while let Some(pos) = lower[search..].find(name) {
        let at = search + pos;
        let before_ok = at == 0 || lower.as_bytes()[at - 1].is_ascii_whitespace();
        let after = lower[at + name.len()..].trim_start();
        if before_ok && after.starts_with('=') {
            let raw_after = tag[at + name.len()..].trim_start()[1..].trim_start();
            let value = match raw_after.chars().next() {
                Some(q @ ('"' | '\'')) => raw_after[1..].split(q).next().unwrap_or(""),
                _ => raw_after.split_whitespace().next().unwrap_or(""),
            };
            return Some(value.trim().to_string());
        }
        search = at + name.len();
    }
    None
}

fn safe_link(href: &str) -> bool {
    let lower = href.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// Escape `&`, `<`, `>`, `"` and `'` for Pango markup.
pub fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Escape plain text and turn bare http(s) URLs into links.
fn linkify(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let next = ["https://", "http://"]
            .iter()
            .filter_map(|p| rest.find(p))
            .min();
        let Some(start) = next else {
            out.push_str(&escape_markup(rest));
            break;
        };
        out.push_str(&escape_markup(&rest[..start]));
        let tail = &rest[start..];
        let mut end = tail
            .find(|c: char| c.is_whitespace() || c == '<' || c == '"')
            .unwrap_or(tail.len());
        while end > 0 && tail[..end].ends_with(['.', ',', ')', ';', ':', '!', '?']) {
            end -= 1;
        }
        let url = &tail[..end];
        let escaped = escape_markup(url);
        out.push_str(&format!("<a href=\"{escaped}\">{escaped}</a>"));
        rest = &tail[end..];
    }
    out
}

/// "18 Nov 2026" for a Unix time, in UTC (a feed date is a day, not a moment).
pub fn format_date(unix: i64) -> String {
    format_date_in(unix, None)
}

/// Like [`format_date`] but without the year when it is `current_unix`'s
/// year, so a list row on a phone keeps room for the show name.
pub fn format_date_short(unix: i64, current_unix: i64) -> String {
    format_date_in(unix, Some(current_unix))
}

fn format_date_in(unix: i64, current: Option<i64>) -> String {
    if unix <= 0 {
        return String::new();
    }
    let year_of = |unix: i64| civil(unix).0;
    let hide_year = current.is_some_and(|now| year_of(now) == year_of(unix));
    let (y, m, d) = civil(unix);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if hide_year {
        format!("{d} {}", MONTHS[(m - 1) as usize])
    } else {
        format!("{d} {} {y}", MONTHS[(m - 1) as usize])
    }
}

/// (year, month 1-12, day) of a unix time, UTC.
fn civil(unix: i64) -> (i64, i64, i64) {
    let days = unix.div_euclid(86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// Time left as "1 h 5 min left" / "12 min left", or the length when unstarted.
pub fn time_left(position_ms: i64, duration_ms: Option<i64>) -> Option<String> {
    let duration = duration_ms.filter(|d| *d > 0)?;
    let left = if position_ms > 0 {
        (duration - position_ms).max(0)
    } else {
        duration
    };
    let minutes = (left + 59_999) / 60_000;
    let text = if minutes >= 60 {
        let (h, m) = (minutes / 60, minutes % 60);
        if m == 0 {
            format!("{h} h")
        } else {
            format!("{h} h {m} min")
        }
    } else {
        format!("{minutes} min")
    };
    Some(if position_ms > 0 {
        format!("{text} left")
    } else {
        text
    })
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
    fn notes_markup_keeps_structure_and_links() {
        let html = "<p dir=\"ltr\"><strong>&laquo;Hei&raquo;</strong> Tips: <a href=\"https://wtv.no/x?a=1&amp;b=2\">her</a></p><ul><li>En</li><li>To &amp; tre</li></ul><script>bad()</script><p>Se https://omny.fm/listener.</p>";
        let m = notes_markup(html);
        assert!(
            m.starts_with("<b>«Hei»</b> Tips: <a href=\"https://wtv.no/x?a=1&amp;b=2\">her</a>"),
            "{m}"
        );
        assert!(m.contains("\n\n• En\n• To &amp; tre"), "{m}");
        assert!(
            m.contains("<a href=\"https://omny.fm/listener\">https://omny.fm/listener</a>."),
            "{m}"
        );
        assert!(!m.contains("script"));
        // Unsafe schemes are dropped, the text is kept.
        assert_eq!(notes_markup("<a href=\"javascript:x()\">x</a>"), "x");
        // Unbalanced tags never reach Pango.
        assert_eq!(notes_markup("<b>open"), "open");
        assert_eq!(notes_markup("1 < 2 & 3"), "1 &lt; 2 &amp; 3");
    }

    #[test]
    fn dates_and_time_left() {
        assert_eq!(format_date(1_795_572_000), "25 Nov 2026");
        assert_eq!(format_date(0), "");
        assert_eq!(format_date_short(1_795_572_000, 1_796_000_000), "25 Nov");
        assert_eq!(
            format_date_short(1_795_572_000, 1_900_000_000),
            "25 Nov 2026"
        );
        assert_eq!(format_date(951_782_400), "29 Feb 2000");
        assert_eq!(time_left(0, Some(5_844_000)).unwrap(), "1 h 38 min");
        assert_eq!(
            time_left(5_000_000, Some(5_844_000)).unwrap(),
            "15 min left"
        );
        assert_eq!(time_left(0, None), None);
    }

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
