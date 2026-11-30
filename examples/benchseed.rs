// SPDX-License-Identifier: GPL-3.0-or-later
//! Seed a library for startup and interaction measurements.
//! `cargo run --release --example benchseed -- <dir> 20 300`
//! An optional fourth argument adds one more show with that many episodes:
//! `cargo run --release --example benchseed -- <dir> 20 300 1500`

use lytt::model::{ParsedEpisode, ParsedFeed};
use lytt::playback::Transport;
use lytt::store::Store;

fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).unwrap());
    let shows: usize = std::env::args().nth(2).unwrap().parse().unwrap();
    let per: usize = std::env::args().nth(3).unwrap().parse().unwrap();
    let large: usize = std::env::args()
        .nth(4)
        .map(|value| value.parse().unwrap())
        .unwrap_or(0);
    let store = Store::open(&dir).unwrap();
    let mut first = None;
    for s in 0..shows {
        let id = seed_show(&store, s, per);
        if first.is_none() {
            first = Some(id);
        }
    }
    if large > 0 {
        let id = seed_show(&store, shows, large);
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
    println!("seeded {}", shows * per + large);
}

fn seed_show(store: &Store, show: usize, episodes: usize) -> i64 {
    let id = store
        .subscribe(
            &format!("https://example.com/show{show}.xml"),
            &format!("Show {show}"),
        )
        .unwrap();
    let episodes = (0..episodes)
        .map(|episode| ParsedEpisode {
            guid: format!("s{show}e{episode}"),
            title: format!("Show {show} episode {episode} with a reasonably long title"),
            description: show_notes(show, episode),
            audio_url: format!("https://example.com/s{show}e{episode}.mp3"),
            mime: "audio/mpeg".into(),
            duration_ms: Some(3_600_000),
            published: 1_700_000_000 + (episode as i64) * 86_400,
            image_url: format!("https://example.com/s{show}.jpg"),
            chapters_url: String::new(),
            chapters: Vec::new(),
        })
        .collect();
    store
        .apply_feed(
            id,
            &ParsedFeed {
                title: format!("Show {show}"),
                description: "d".into(),
                site_url: String::new(),
                image_url: format!("https://example.com/s{show}.jpg"),
                author: "a".into(),
                episodes,
            },
        )
        .unwrap();
    id
}

/// A few kilobytes of HTML show notes, with entities and links, like a real feed.
fn show_notes(show: usize, episode: usize) -> String {
    let paragraph = format!(
        "<p>Show {show}, episode {episode}. We talk about the week&#8217;s news \
         &amp; a long walk through town. <a href=\"https://example.com/s{show}e{episode}\">\
         Full notes</a> are on the site.</p>\
         <ul><li>First point &mdash; with a dash</li>\
         <li>Second point about the guest</li>\
         <li>Third point, with &#x201C;quotes&#x201D; and an ellipsis&hellip;</li></ul>\
         <p>More text&nbsp;with a non-breaking space, an &euro; sign and a line<br/>break.</p>"
    );
    paragraph.repeat(12)
}
