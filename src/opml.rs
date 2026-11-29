// SPDX-License-Identifier: GPL-3.0-or-later
//! OPML import and export. Nested outlines are walked so a GNOME Podcasts
//! export (a folder outline with one outline per show) imports cleanly.

use quick_xml::events::{BytesEnd, BytesStart, Event};
use quick_xml::{Reader, Writer};
use std::io::Cursor;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outline {
    pub title: String,
    pub feed_url: String,
    pub site_url: String,
}

pub fn parse(xml: &str) -> Result<Vec<Outline>, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut outlines = Vec::new();
    loop {
        match reader
            .read_event_into(&mut buf)
            .map_err(|e| e.to_string())?
        {
            Event::Start(e) | Event::Empty(e) => {
                if local_name(e.name().as_ref()) == "outline" {
                    if let Some(outline) = outline_from(&e) {
                        outlines.push(outline);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(outlines)
}

/// `shows` is `(title, feed_url, site_url)`.
pub fn export(shows: &[(String, String, String)]) -> String {
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let _ = writer.write_event(Event::Decl(quick_xml::events::BytesDecl::new(
        "1.0",
        Some("UTF-8"),
        None,
    )));
    let mut opml = BytesStart::new("opml");
    opml.push_attribute(("version", "2.0"));
    let _ = writer.write_event(Event::Start(opml));
    let _ = writer.write_event(Event::Start(BytesStart::new("head")));
    let _ = writer.write_event(Event::Start(BytesStart::new("title")));
    let _ = writer.write_event(Event::Text(quick_xml::events::BytesText::new(
        "Podcast GTK",
    )));
    let _ = writer.write_event(Event::End(BytesEnd::new("title")));
    let _ = writer.write_event(Event::End(BytesEnd::new("head")));
    let _ = writer.write_event(Event::Start(BytesStart::new("body")));
    for (title, feed_url, site_url) in shows {
        let mut outline = BytesStart::new("outline");
        outline.push_attribute(("text", title.as_str()));
        outline.push_attribute(("title", title.as_str()));
        outline.push_attribute(("type", "rss"));
        outline.push_attribute(("xmlUrl", feed_url.as_str()));
        if !site_url.is_empty() {
            outline.push_attribute(("htmlUrl", site_url.as_str()));
        }
        let _ = writer.write_event(Event::Empty(outline));
    }
    let _ = writer.write_event(Event::End(BytesEnd::new("body")));
    let _ = writer.write_event(Event::End(BytesEnd::new("opml")));
    String::from_utf8(writer.into_inner().into_inner()).unwrap_or_default()
}

fn outline_from(e: &BytesStart<'_>) -> Option<Outline> {
    let mut title = String::new();
    let mut feed_url = String::new();
    let mut site_url = String::new();
    for attr in e.attributes().flatten() {
        let key = local_name(attr.key.local_name().as_ref());
        let value = attr.unescape_value().unwrap_or_default().to_string();
        match key.as_str() {
            "xmlUrl" | "xmlurl" => feed_url = value,
            "htmlUrl" | "htmlurl" => site_url = value,
            "text" | "title" if title.is_empty() => title = value,
            _ => {}
        }
    }
    // Attribute local-name comparison is case-sensitive in XML. OPML uses
    // xmlUrl. Match that, and the lowercase form some writers emit.
    if feed_url.is_empty() {
        return None;
    }
    if title.is_empty() {
        title = feed_url.clone();
    }
    Some(Outline {
        title,
        feed_url,
        site_url,
    })
}

fn local_name(qname: &[u8]) -> String {
    let name = String::from_utf8_lossy(qname);
    name.rsplit(':').next().unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_a_gnome_podcasts_style_opml_and_round_trips() {
        let xml = include_str!("../tests/fixtures/gnome-podcasts.opml");
        let outlines = parse(xml).unwrap();
        let urls: Vec<_> = outlines.iter().map(|o| o.feed_url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://example.com/news.xml",
                "https://example.org/stories.xml",
                "https://feeds.example.net/tech.xml",
            ]
        );
        assert_eq!(outlines[0].title, "Morning News");
        assert_eq!(outlines[0].site_url, "https://example.com/news");
        let exported = export(&[(
            "Morning News".into(),
            "https://example.com/news.xml".into(),
            "https://example.com/news".into(),
        )]);
        let again = parse(&exported).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].feed_url, "https://example.com/news.xml");
        assert_eq!(again[0].title, "Morning News");
    }
}
