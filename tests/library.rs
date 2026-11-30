// SPDX-License-Identifier: GPL-3.0-or-later
//! Library behaviour that must hold without a display: the last episode,
//! per-episode positions, the played threshold, the queue, and a kill.

use lytt::model::{ParsedEpisode, ParsedFeed};
use lytt::playback::Transport;
use lytt::store::Store;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn scratch(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("lytt-{name}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn episode(guid: &str, title: &str, duration_ms: i64) -> ParsedEpisode {
    ParsedEpisode {
        guid: guid.into(),
        title: title.into(),
        description: String::new(),
        audio_url: format!("https://cdn.example.com/{guid}.mp3"),
        mime: "audio/mpeg".into(),
        duration_ms: Some(duration_ms),
        published: 1_700_000_000,
        image_url: String::new(),
        chapters_url: String::new(),
        chapters: Vec::new(),
    }
}

#[test]
fn search_artwork_is_kept_when_the_feed_has_no_image() {
    let dir = scratch("artwork");
    let store = Store::open(&dir).unwrap();
    let show = store
        .subscribe_with_art(
            "https://example.com/feed.xml",
            "Example Radio",
            "https://cdn.example.com/600.jpg",
        )
        .unwrap();
    assert_eq!(
        store.shows().unwrap()[0].image_url,
        "https://cdn.example.com/600.jpg"
    );
    let mut with_art = episode("one", "One", 1_200_000);
    with_art.image_url = "https://cdn.example.com/ep.jpg".into();
    let feed = ParsedFeed {
        title: "Example Radio".into(),
        description: String::new(),
        site_url: String::new(),
        image_url: String::new(),
        author: "Ada".into(),
        episodes: vec![with_art, episode("two", "Two", 300_000)],
    };
    store.apply_feed(show, &feed).unwrap();
    assert_eq!(
        store.shows().unwrap()[0].image_url,
        "https://cdn.example.com/600.jpg"
    );
    let episodes = store.episodes_for_show(show).unwrap();
    let one = episodes.iter().find(|item| item.guid == "one").unwrap();
    let two = episodes.iter().find(|item| item.guid == "two").unwrap();
    assert_eq!(one.image_url, "https://cdn.example.com/ep.jpg");
    assert_eq!(two.image_url, "");
    assert_eq!(one.show_image_url, "https://cdn.example.com/600.jpg");
    let with_show_art = ParsedFeed {
        title: "Example Radio".into(),
        description: String::new(),
        site_url: String::new(),
        image_url: "https://cdn.example.com/feed.png".into(),
        author: "Ada".into(),
        episodes: vec![episode("two", "Two", 300_000)],
    };
    store.apply_feed(show, &with_show_art).unwrap();
    assert_eq!(
        store.shows().unwrap()[0].image_url,
        "https://cdn.example.com/feed.png"
    );
    let episodes = store.episodes_for_show(show).unwrap();
    assert_eq!(
        episodes
            .iter()
            .find(|item| item.guid == "one")
            .unwrap()
            .image_url,
        "https://cdn.example.com/ep.jpg"
    );
    assert_eq!(
        episodes
            .iter()
            .find(|item| item.guid == "two")
            .unwrap()
            .image_url,
        ""
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn sample_library(dir: &std::path::Path) -> (Store, i64, i64) {
    let store = Store::open(dir).unwrap();
    let show = store
        .subscribe("https://example.com/feed.xml", "Example")
        .unwrap();
    let feed = lytt::model::ParsedFeed {
        title: "Example".into(),
        description: String::new(),
        site_url: String::new(),
        image_url: String::new(),
        author: "Ada".into(),
        episodes: vec![
            episode("one", "One", 1_200_000),
            episode("two", "Two", 300_000),
        ],
    };
    store.apply_feed(show, &feed).unwrap();
    let episodes = store.episodes_for_show(show).unwrap();
    let one = episodes.iter().find(|e| e.guid == "one").unwrap().id;
    let two = episodes.iter().find(|e| e.guid == "two").unwrap().id;
    (store, one, two)
}

#[test]
fn wal_is_durable_and_full_synchronous() {
    let dir = scratch("wal");
    let store = Store::open(&dir).unwrap();
    assert_eq!(store.journal_mode().unwrap(), "wal");
    assert_eq!(store.synchronous_level().unwrap(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn last_episode_and_per_episode_positions_survive_reopen() {
    let dir = scratch("persist");
    let (store, one, two) = sample_library(&dir);
    assert!(!store.record(one, Transport::Play, false, 1.0).unwrap());
    assert!(!store.episode(one).unwrap().unwrap().played);
    store.save_position(one, 125_000, false, 1.0).unwrap();
    store.save_position(two, 40_000, false, 1.25).unwrap();
    drop(store);

    let store = Store::open(&dir).unwrap();
    let now = store.now_playing().unwrap();
    assert_eq!(now.episode_id, Some(two));
    assert_eq!(now.position_ms, 40_000);
    assert!((now.speed - 1.25).abs() < 0.001);
    assert_eq!(store.episode(one).unwrap().unwrap().position_ms, 125_000);
    assert_eq!(store.episode(two).unwrap().unwrap().position_ms, 40_000);
    assert!(!store.episode(one).unwrap().unwrap().played);
    let continue_ids: Vec<_> = store
        .continue_list()
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert!(continue_ids.contains(&one) && continue_ids.contains(&two));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn kill_after_flush_keeps_the_last_position() {
    let dir = scratch("kill");
    let (store, one, _) = sample_library(&dir);
    store.save_position(one, 424_242, false, 1.0).unwrap();
    // Drop the connection the way a kill drops the process: no extra
    // checkpoint call, just close. WAL + synchronous=FULL already committed.
    drop(store);
    let store = Store::open(&dir).unwrap();
    assert_eq!(store.now_playing().unwrap().position_ms, 424_242);
    assert_eq!(store.episode(one).unwrap().unwrap().position_ms, 424_242);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn played_threshold_is_not_the_play_button() {
    let dir = scratch("played");
    let (store, one, two) = sample_library(&dir);
    assert!(!store.record(one, Transport::Play, false, 1.0).unwrap());
    assert!(!store.episode(one).unwrap().unwrap().played);
    // 20 minutes: 95% is the earlier mark.
    assert!(!store.save_position(one, 60_000, false, 1.0).unwrap());
    assert!(store.save_position(one, 1_140_000, false, 1.0).unwrap());
    assert!(store.episode(one).unwrap().unwrap().played);
    // 5 minutes: 30 seconds left comes first. Seeking back does not unmark
    // a finished episode; a fresh one still trips at 4:30.
    assert!(!store.save_position(two, 269_000, false, 1.0).unwrap());
    assert!(!store.episode(two).unwrap().unwrap().played);
    assert!(store.save_position(two, 270_000, false, 1.0).unwrap());
    assert!(store.episode(two).unwrap().unwrap().played);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn queue_add_next_reorder_remove_and_persist() {
    let dir = scratch("queue");
    let (store, one, two) = sample_library(&dir);
    let show = store.shows().unwrap()[0].id;
    let mut third = episode("three", "Three", 60_000);
    third.published = 1_700_000_100;
    store
        .apply_feed(
            show,
            &lytt::model::ParsedFeed {
                title: "Example".into(),
                description: String::new(),
                site_url: String::new(),
                image_url: String::new(),
                author: String::new(),
                episodes: vec![third],
            },
        )
        .unwrap();
    let three = store
        .episodes_for_show(show)
        .unwrap()
        .into_iter()
        .find(|e| e.guid == "three")
        .unwrap()
        .id;
    store.queue_add(one).unwrap();
    store.queue_add(two).unwrap();
    store.queue_add_next(three, Some(one)).unwrap();
    assert_eq!(store.queue_ids().unwrap(), vec![one, three, two]);
    store.queue_reorder(&[two, one]).unwrap();
    assert_eq!(store.queue_ids().unwrap(), vec![two, one]);
    store.queue_remove(two).unwrap();
    assert_eq!(store.queue_ids().unwrap(), vec![one]);
    store.queue_add_next(three, None).unwrap();
    assert_eq!(store.queue_ids().unwrap(), vec![three, one]);
    drop(store);
    let store = Store::open(&dir).unwrap();
    assert_eq!(store.queue_ids().unwrap(), vec![three, one]);
    let next = store.complete_and_next(three, true, false).unwrap();
    assert_eq!(next, Some(one));
    assert!(store.episode(three).unwrap().unwrap().played);
    assert_eq!(store.queue_ids().unwrap(), vec![one]);
    assert_eq!(store.now_playing().unwrap().episode_id, Some(one));
    assert_eq!(store.complete_and_next(one, false, false).unwrap(), None);
    assert_eq!(store.now_playing().unwrap().episode_id, Some(one));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opml_import_exports_the_same_feeds() {
    let dir = scratch("opml");
    let store = Store::open(&dir).unwrap();
    let xml = include_str!("fixtures/gnome-podcasts.opml");
    let outlines = lytt::opml::parse(xml).unwrap();
    for outline in &outlines {
        let id = store.subscribe(&outline.feed_url, &outline.title).unwrap();
        assert!(id > 0);
    }
    let exported_rows = store.feed_urls().unwrap();
    let triples: Vec<_> = exported_rows
        .into_iter()
        .map(|(url, title)| (title, url, String::new()))
        .collect();
    let xml = lytt::opml::export(&triples);
    let again = lytt::opml::parse(&xml).unwrap();
    let mut urls: Vec<_> = again.into_iter().map(|o| o.feed_url).collect();
    urls.sort();
    assert_eq!(
        urls,
        vec![
            "https://example.com/news.xml".to_string(),
            "https://example.org/stories.xml".to_string(),
            "https://feeds.example.net/tech.xml".to_string(),
        ]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn keep_streams_is_off_by_default_and_persists() {
    let dir = scratch("keep-streams");
    {
        let store = Store::open(&dir).unwrap();
        assert!(!store.keep_streams_enabled());
        store.set_keep_streams_enabled(true).unwrap();
    }
    let store = Store::open(&dir).unwrap();
    assert!(store.keep_streams_enabled());
    store.set_keep_streams_enabled(false).unwrap();
    assert!(!store.keep_streams_enabled());
}

/// Wolfgang Wee Uncut (Omny Studio) as Apple Podcasts search hands it out:
/// many namespaces, CDATA HTML, `media:content`, non-permalink guids and a
/// repeated item. Subscribing must leave the episodes readable for the show
/// page and the New list.
#[test]
fn omny_feed_subscribes_and_lists_every_episode() {
    let dir = scratch("omny");
    let store = Store::open(&dir).unwrap();
    let url = "https://www.omnycontent.com/d/playlist/x/y/z/podcast.rss";
    let id = store
        .subscribe_with_art(url, "Wolfgang Wee Uncut", "https://is1.example/art.jpg")
        .unwrap();
    let xml = include_str!("fixtures/omny-wolfgang-wee.xml");
    let feed = lytt::feed::parse(xml).unwrap();
    assert_eq!(feed.title, "Wolfgang Wee Uncut");
    assert_eq!(feed.episodes.len(), 4, "the repeated item is parsed too");
    store.apply_feed(id, &feed).unwrap();
    let episodes = store.episodes_for_show(id).unwrap();
    assert_eq!(episodes.len(), 3, "a repeated guid is stored once");
    assert!(
        episodes
            .iter()
            .all(|e| e.audio_url.starts_with("https://traffic.omny.fm/"))
    );
    assert!(episodes.iter().all(|e| e.duration_ms.unwrap_or(0) > 0));
    assert!(episodes[0].title.starts_with("#830"));
    assert_eq!(store.new_list().unwrap().len(), 3);
    // A second refresh changes nothing.
    store.apply_feed(id, &feed).unwrap();
    assert_eq!(store.episodes_for_show(id).unwrap().len(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}
