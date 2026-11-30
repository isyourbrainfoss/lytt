// SPDX-License-Identifier: GPL-3.0-or-later
//! Seed a library for startup measurements.
//! `cargo run --release --example benchseed -- <dir> 20 300`

use lytt::model::{ParsedEpisode, ParsedFeed};
use lytt::playback::Transport;
use lytt::store::Store;

fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).unwrap());
    let shows: usize = std::env::args().nth(2).unwrap().parse().unwrap();
    let per: usize = std::env::args().nth(3).unwrap().parse().unwrap();
    let store = Store::open(&dir).unwrap();
    let mut first = None;
    for s in 0..shows {
        let id = store
            .subscribe(
                &format!("https://example.com/show{s}.xml"),
                &format!("Show {s}"),
            )
            .unwrap();
        let episodes = (0..per)
            .map(|e| ParsedEpisode {
                guid: format!("s{s}e{e}"),
                title: format!("Show {s} episode {e} with a reasonably long title"),
                description: "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(20),
                audio_url: format!("https://example.com/s{s}e{e}.mp3"),
                mime: "audio/mpeg".into(),
                duration_ms: Some(3_600_000),
                published: 1_700_000_000 + (e as i64) * 86_400,
                image_url: format!("https://example.com/s{s}.jpg"),
                chapters_url: String::new(),
                chapters: Vec::new(),
            })
            .collect();
        store
            .apply_feed(
                id,
                &ParsedFeed {
                    title: format!("Show {s}"),
                    description: "d".into(),
                    site_url: String::new(),
                    image_url: format!("https://example.com/s{s}.jpg"),
                    author: "a".into(),
                    episodes,
                },
            )
            .unwrap();
        if first.is_none() {
            first = Some(id);
        }
    }
    let eps = store.episodes_for_show(first.unwrap()).unwrap();
    for e in eps.iter().take(10) {
        store.queue_add(e.id).unwrap();
    }
    for e in eps.iter().skip(10).take(30) {
        store
            .record(e.id, Transport::Tick(600_000), false, 1.0)
            .unwrap();
    }
    store
        .record(eps[0].id, Transport::Tick(900_000), true, 1.0)
        .unwrap();
    println!("seeded {}", shows * per);
}
