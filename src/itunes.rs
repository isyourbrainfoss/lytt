// SPDX-License-Identifier: GPL-3.0-or-later
//! Apple Podcasts / iTunes Search API.
//! The live call is optional. Parsing the JSON is what the tests cover.

use crate::model::ItunesHit;

pub fn search_url(term: &str) -> String {
    format!(
        "https://itunes.apple.com/search?term={}&media=podcast&entity=podcast&limit=25",
        form_encode(term)
    )
}

pub fn parse_search(json: &str) -> Result<Vec<ItunesHit>, String> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let Some(results) = value.get("results").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut hits = Vec::new();
    for result in results {
        let kind = result.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        // The search endpoint also returns episodes (`podcast-episode`). Keep shows.
        if kind != "podcast" {
            continue;
        }
        let feed_url = result
            .get("feedUrl")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if feed_url.is_empty() {
            continue;
        }
        let name = result
            .get("collectionName")
            .and_then(|v| v.as_str())
            .unwrap_or("Untitled")
            .trim()
            .to_string();
        let author = result
            .get("artistName")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let artwork = result
            .get("artworkUrl600")
            .or_else(|| result.get("artworkUrl100"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        hits.push(ItunesHit {
            name,
            author,
            feed_url,
            artwork,
        });
    }
    Ok(hits)
}

fn form_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_search_fixture_and_skips_non_podcasts() {
        let json = include_str!("../tests/fixtures/itunes-search.json");
        let hits = parse_search(json).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].name, "Example Radio");
        assert_eq!(hits[0].feed_url, "https://example.com/news.xml");
        assert_eq!(hits[0].author, "Ada Lovelace");
        assert!(hits[0].artwork.contains("600"));
        assert_eq!(hits[1].name, "Atom Cast");
        assert!(search_url("news cast").contains("term=news+cast"));
        assert!(search_url("news cast").contains("media=podcast"));
    }
}
