// SPDX-License-Identifier: GPL-3.0-or-later
//! Chapter lists from Podcasting 2.0 JSON and from an ID3v2 CHAP frame.
//! Both parsers are deliberately small. A file that does not match is ignored.

use crate::model::Chapter;

pub fn chapters_from_podcast_json(text: &str) -> Result<Vec<Chapter>, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let Some(items) = value.get("chapters").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut chapters = Vec::new();
    for item in items {
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Chapter")
            .trim()
            .to_string();
        let start = item
            .get("startTime")
            .ok_or_else(|| "chapter missing startTime".to_string())?;
        let start_ms = match start {
            serde_json::Value::Number(n) => n
                .as_f64()
                .map(|secs| (secs * 1000.0) as i64)
                .ok_or_else(|| "bad startTime".to_string())?,
            serde_json::Value::String(s) => {
                parse_start_ms(s).ok_or_else(|| format!("bad startTime {s}"))?
            }
            _ => return Err("bad startTime".into()),
        };
        let url = item
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if title.is_empty() {
            continue;
        }
        chapters.push(Chapter {
            start_ms,
            title,
            url,
        });
    }
    chapters.sort_by_key(|c| c.start_ms);
    Ok(chapters)
}

pub fn parse_start_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.contains(':') {
        return parse_clock_ms(text);
    }
    let secs: f64 = text.parse().ok()?;
    Some((secs * 1000.0) as i64)
}

pub fn parse_clock_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let parts: Vec<&str> = text.split(':').collect();
    let nums: Vec<f64> = parts
        .iter()
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let secs = match nums.as_slice() {
        [s] => *s,
        [m, s] => m * 60.0 + s,
        [h, m, s] => h * 3600.0 + m * 60.0 + s,
        _ => return None,
    };
    Some((secs * 1000.0) as i64)
}

/// Read ID3v2.3 / 2.4 CHAP frames from the start of a file.
/// Subframes we understand: TIT2 (title) and WXXX (url).
pub fn chapters_from_id3(data: &[u8]) -> Vec<Chapter> {
    if data.len() < 10 || &data[0..3] != b"ID3" {
        return Vec::new();
    }
    let version = data[3];
    if version != 3 && version != 4 {
        return Vec::new();
    }
    let tag_size = synchsafe(&data[6..10]);
    let end = (10 + tag_size).min(data.len());
    let mut offset = 10;
    let mut chapters = Vec::new();
    while offset + 10 <= end {
        let id = &data[offset..offset + 4];
        if id == b"\0\0\0\0" {
            break;
        }
        let frame_size = if version == 4 {
            synchsafe(&data[offset + 4..offset + 8])
        } else {
            u32_be(&data[offset + 4..offset + 8]) as usize
        };
        let body_at = offset + 10;
        let body_end = body_at.saturating_add(frame_size).min(end);
        if body_at > end || frame_size == 0 {
            break;
        }
        if id == b"CHAP" && body_end <= data.len() {
            if let Some(chapter) = parse_chap(&data[body_at..body_end]) {
                chapters.push(chapter);
            }
        }
        offset = body_end;
    }
    chapters.sort_by_key(|c| c.start_ms);
    chapters
}

fn parse_chap(body: &[u8]) -> Option<Chapter> {
    let id_end = body.iter().position(|b| *b == 0)?;
    let mut cursor = id_end + 1;
    if cursor + 16 > body.len() {
        return None;
    }
    let start_ms = u32_be(&body[cursor..cursor + 4]) as i64;
    cursor += 16; // start, end, start offset, end offset
    let mut title = String::new();
    let mut url = String::new();
    while cursor + 10 <= body.len() {
        let id = &body[cursor..cursor + 4];
        if id == b"\0\0\0\0" {
            break;
        }
        let size = u32_be(&body[cursor + 4..cursor + 8]) as usize;
        let sub_at = cursor + 10;
        let sub_end = sub_at.saturating_add(size).min(body.len());
        if sub_at >= body.len() {
            break;
        }
        let sub = &body[sub_at..sub_end];
        if id == b"TIT2" {
            title = decode_text(sub);
        } else if id == b"WXXX" {
            url = decode_text(sub);
        }
        cursor = sub_end;
    }
    if title.is_empty() {
        title = String::from_utf8_lossy(&body[..id_end]).trim().to_string();
    }
    if title.is_empty() {
        title = "Chapter".into();
    }
    Some(Chapter {
        start_ms,
        title,
        url,
    })
}

fn decode_text(frame: &[u8]) -> String {
    if frame.is_empty() {
        return String::new();
    }
    let encoding = frame[0];
    let bytes = &frame[1..];
    match encoding {
        0 | 3 => String::from_utf8_lossy(bytes)
            .trim_matches('\0')
            .trim()
            .to_string(),
        1 => utf16_text(bytes, true),
        2 => utf16_text(bytes, false),
        _ => String::from_utf8_lossy(bytes)
            .trim_matches('\0')
            .trim()
            .to_string(),
    }
}

fn utf16_text(bytes: &[u8], bom: bool) -> String {
    let (rest, be) = if bom {
        if bytes.starts_with(&[0xFE, 0xFF]) {
            (&bytes[2..], true)
        } else if bytes.starts_with(&[0xFF, 0xFE]) {
            (&bytes[2..], false)
        } else {
            (bytes, false)
        }
    } else {
        (bytes, true)
    };
    let units: Vec<u16> = rest
        .chunks_exact(2)
        .map(|c| {
            if be {
                u16::from_be_bytes([c[0], c[1]])
            } else {
                u16::from_le_bytes([c[0], c[1]])
            }
        })
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16_lossy(&units).trim().to_string()
}

fn synchsafe(bytes: &[u8]) -> usize {
    if bytes.len() < 4 {
        return 0;
    }
    ((bytes[0] as usize & 0x7f) << 21)
        | ((bytes[1] as usize & 0x7f) << 14)
        | ((bytes[2] as usize & 0x7f) << 7)
        | (bytes[3] as usize & 0x7f)
}

fn u32_be(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Chapters embedded at the start of a local audio file, if an ID3v2 tag is there.
pub fn chapters_in_file(path: &std::path::Path) -> Vec<Chapter> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    let mut buf = vec![0_u8; 512 * 1024];
    let Ok(read) = std::io::Read::read(&mut file, &mut buf) else {
        return Vec::new();
    };
    chapters_from_id3(&buf[..read])
}

/// Build a tiny ID3v2.3 tag containing one CHAP frame. Used by tests and as
/// a reference for the layout the parser expects.
pub fn sample_id3_chapter(element_id: &str, start_ms: u32, title: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(element_id.as_bytes());
    body.push(0);
    body.extend_from_slice(&start_ms.to_be_bytes());
    body.extend_from_slice(&start_ms.saturating_add(1_000).to_be_bytes());
    body.extend_from_slice(&u32::MAX.to_be_bytes());
    body.extend_from_slice(&u32::MAX.to_be_bytes());
    let mut tit2 = Vec::new();
    tit2.push(3); // UTF-8
    tit2.extend_from_slice(title.as_bytes());
    body.extend_from_slice(b"TIT2");
    body.extend_from_slice(&(tit2.len() as u32).to_be_bytes());
    body.extend_from_slice(&[0, 0]);
    body.extend_from_slice(&tit2);

    let mut tag = Vec::new();
    tag.extend_from_slice(b"ID3");
    tag.extend_from_slice(&[3, 0, 0]);
    let frame_len = 10 + body.len();
    let tag_size = frame_len;
    tag.extend_from_slice(&to_synchsafe(tag_size as u32));
    tag.extend_from_slice(b"CHAP");
    tag.extend_from_slice(&(body.len() as u32).to_be_bytes());
    tag.extend_from_slice(&[0, 0]);
    tag.extend_from_slice(&body);
    tag
}

fn to_synchsafe(size: u32) -> [u8; 4] {
    [
        ((size >> 21) & 0x7f) as u8,
        ((size >> 14) & 0x7f) as u8,
        ((size >> 7) & 0x7f) as u8,
        (size & 0x7f) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn podcast_index_json_and_clock_times() {
        let json = r#"{
            "version": "1.2.0",
            "chapters": [
                {"startTime": 0, "title": "Intro"},
                {"startTime": "00:03:30.5", "title": "Interview", "url": "https://example.com/a"},
                {"startTime": 900.0, "title": "Wrap"}
            ]
        }"#;
        let chapters = chapters_from_podcast_json(json).unwrap();
        assert_eq!(chapters.len(), 3);
        assert_eq!(chapters[0].title, "Intro");
        assert_eq!(chapters[0].start_ms, 0);
        assert_eq!(chapters[1].start_ms, 210_500);
        assert_eq!(chapters[1].url, "https://example.com/a");
        assert_eq!(chapters[2].start_ms, 900_000);
    }

    #[test]
    fn id3_chap_frame_round_trip() {
        let tag = sample_id3_chapter("ch1", 15_000, "Cold open");
        let chapters = chapters_from_id3(&tag);
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0].start_ms, 15_000);
        assert_eq!(chapters[0].title, "Cold open");
        assert!(chapters_from_id3(b"not a tag").is_empty());
    }
}
