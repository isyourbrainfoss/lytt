// SPDX-License-Identifier: GPL-3.0-or-later
//! MPRIS on the session bus so a lock screen, Bluetooth headphones or a car
//! can control playback. The well-known name is
//! `org.mpris.MediaPlayer2.Lytt`, plus an instance name for this process.
//! If there is no session bus the app keeps playing without MPRIS.

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use zbus::blocking::Connection;
use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

pub const BUS_NAME: &str = "org.mpris.MediaPlayer2.Lytt";
pub const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";

#[derive(Clone, Debug)]
pub struct Snap {
    pub playback: String,
    pub title: String,
    pub artist: String,
    pub url: String,
    /// `file://` URI of cached cover art, empty when none is cached.
    pub art_url: String,
    pub position_us: i64,
    pub length_us: i64,
    pub rate: f64,
    pub can_go_next: bool,
    pub can_seek: bool,
    pub has_track: bool,
    pub track: String,
}

impl Snap {
    pub fn stopped() -> Self {
        Self {
            playback: "Stopped".into(),
            title: String::new(),
            artist: String::new(),
            url: String::new(),
            art_url: String::new(),
            position_us: 0,
            length_us: 0,
            rate: 1.0,
            can_go_next: false,
            can_seek: false,
            has_track: false,
            track: NO_TRACK.into(),
        }
    }
}

#[derive(Debug)]
pub enum Cmd {
    Raise,
    Quit,
    Play,
    Pause,
    PlayPause,
    Stop,
    Next,
    Previous,
    /// Relative offset in microseconds, as MPRIS `Seek` defines it.
    Seek(i64),
    /// Absolute position in microseconds.
    SetPosition(i64),
    SetRate(f64),
}

struct Shared {
    snap: Mutex<Snap>,
    tx: Mutex<Sender<Cmd>>,
    poke: Arc<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn snap(&self) -> Snap {
        self.snap.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn send(&self, cmd: Cmd) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(cmd);
        }
        (self.poke)();
    }
}

struct Root {
    shared: Arc<Shared>,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {
        self.shared.send(Cmd::Raise);
    }

    fn quit(&self) {
        self.shared.send(Cmd::Quit);
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn identity(&self) -> &str {
        "Lytt"
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        "io.github.isyourbrainfoss.Lytt"
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<&str> {
        vec!["http", "https", "file"]
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<&str> {
        vec![
            "audio/mpeg",
            "audio/mp4",
            "audio/ogg",
            "audio/flac",
            "audio/wav",
        ]
    }
}

struct PlayerIface {
    shared: Arc<Shared>,
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl PlayerIface {
    fn next(&self) {
        self.shared.send(Cmd::Next);
    }

    fn previous(&self) {
        self.shared.send(Cmd::Previous);
    }

    fn pause(&self) {
        self.shared.send(Cmd::Pause);
    }

    fn play_pause(&self) {
        self.shared.send(Cmd::PlayPause);
    }

    fn stop(&self) {
        self.shared.send(Cmd::Stop);
    }

    fn play(&self) {
        self.shared.send(Cmd::Play);
    }

    fn seek(&self, offset: i64) {
        self.shared.send(Cmd::Seek(offset));
    }

    fn set_position(&self, _track: ObjectPath<'_>, position: i64) {
        self.shared.send(Cmd::SetPosition(position));
    }

    fn open_uri(&self, _uri: &str) {}

    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.shared.snap().playback
    }

    #[zbus(property)]
    fn loop_status(&self) -> &str {
        "None"
    }

    #[zbus(property)]
    fn set_loop_status(&self, _value: &str) {}

    #[zbus(property)]
    fn rate(&self) -> f64 {
        self.shared.snap().rate
    }

    #[zbus(property)]
    fn set_rate(&self, rate: f64) {
        self.shared.send(Cmd::SetRate(rate));
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        metadata(&self.shared.snap())
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn set_volume(&self, _volume: f64) {}

    #[zbus(property)]
    fn position(&self) -> i64 {
        self.shared.snap().position_us
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        0.5
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        2.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.shared.snap().can_go_next
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.shared.snap().has_track
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.shared.snap().has_track
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.shared.snap().has_track
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.shared.snap().can_seek
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

pub struct Mpris {
    conn: Connection,
    shared: Arc<Shared>,
}

impl Mpris {
    pub fn start(tx: Sender<Cmd>, poke: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            snap: Mutex::new(Snap::stopped()),
            tx: Mutex::new(tx),
            poke,
        });
        let instance = format!("{BUS_NAME}.instance{}", std::process::id());
        let conn = zbus::blocking::connection::Builder::session()
            .map_err(|e| e.to_string())?
            .name(BUS_NAME)
            .map_err(|e| e.to_string())?
            .name(instance.as_str())
            .map_err(|e| e.to_string())?
            .serve_at(
                OBJECT_PATH,
                Root {
                    shared: shared.clone(),
                },
            )
            .map_err(|e| e.to_string())?
            .serve_at(
                OBJECT_PATH,
                PlayerIface {
                    shared: shared.clone(),
                },
            )
            .map_err(|e| e.to_string())?
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { conn, shared })
    }

    /// Publish metadata and status. Position is readable but not signaled;
    /// MPRIS clients poll it. Call [`Self::seeked`] after a real seek.
    pub fn publish(&self, snap: Snap) {
        let old = {
            let mut guard = self.shared.snap.lock().unwrap_or_else(|p| p.into_inner());
            let old = guard.clone();
            *guard = snap.clone();
            old
        };
        let _ = properties_changed(&self.conn, &old, &snap);
    }

    pub fn seeked(&self, position_us: i64) {
        {
            let mut guard = self.shared.snap.lock().unwrap_or_else(|p| p.into_inner());
            guard.position_us = position_us;
        }
        let body: i64 = position_us;
        let _ = self.conn.emit_signal(
            Option::<&str>::None,
            OBJECT_PATH,
            "org.mpris.MediaPlayer2.Player",
            "Seeked",
            &body,
        );
    }
}

fn metadata(snap: &Snap) -> HashMap<String, OwnedValue> {
    let mut map = HashMap::new();
    let track = if snap.has_track {
        snap.track.as_str()
    } else {
        NO_TRACK
    };
    if let Ok(path) = OwnedObjectPath::try_from(track) {
        insert(&mut map, "mpris:trackid", path);
    }
    insert(&mut map, "xesam:title", snap.title.clone());
    insert(&mut map, "xesam:artist", vec![snap.artist.clone()]);
    if !snap.url.is_empty() {
        insert(&mut map, "xesam:url", snap.url.clone());
    }
    if snap.length_us > 0 {
        insert(&mut map, "mpris:length", snap.length_us);
    }
    if !snap.art_url.is_empty() {
        insert(&mut map, "mpris:artUrl", snap.art_url.clone());
    }
    map
}

fn insert(map: &mut HashMap<String, OwnedValue>, key: &str, value: impl Into<Value<'static>>) {
    if let Ok(owned) = OwnedValue::try_from(value.into()) {
        map.insert(key.to_string(), owned);
    }
}

fn properties_changed(conn: &Connection, old: &Snap, new: &Snap) -> zbus::Result<()> {
    let mut changed: HashMap<&str, OwnedValue> = HashMap::new();
    if old.playback != new.playback {
        insert_ref(&mut changed, "PlaybackStatus", new.playback.clone());
    }
    if old.rate != new.rate {
        insert_ref(&mut changed, "Rate", new.rate);
    }
    if old.can_go_next != new.can_go_next {
        insert_ref(&mut changed, "CanGoNext", new.can_go_next);
    }
    if old.can_seek != new.can_seek {
        insert_ref(&mut changed, "CanSeek", new.can_seek);
    }
    if old.has_track != new.has_track {
        insert_ref(&mut changed, "CanPlay", new.has_track);
        insert_ref(&mut changed, "CanPause", new.has_track);
        insert_ref(&mut changed, "CanGoPrevious", new.has_track);
    }
    if old.title != new.title
        || old.artist != new.artist
        || old.url != new.url
        || old.art_url != new.art_url
        || old.track != new.track
        || old.length_us != new.length_us
    {
        if let Ok(value) = OwnedValue::try_from(Value::from(metadata(new))) {
            changed.insert("Metadata", value);
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    let invalidated: Vec<&str> = Vec::new();
    conn.emit_signal(
        Option::<&str>::None,
        OBJECT_PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &("org.mpris.MediaPlayer2.Player", changed, invalidated),
    )
}

fn insert_ref(
    map: &mut HashMap<&str, OwnedValue>,
    key: &'static str,
    value: impl Into<Value<'static>>,
) {
    if let Ok(owned) = OwnedValue::try_from(value.into()) {
        map.insert(key, owned);
    }
}
