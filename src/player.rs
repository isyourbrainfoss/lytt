// SPDX-License-Identifier: GPL-3.0-or-later
//! Playback through GStreamer's `playbin`, with the audio sink chosen here
//! (PipeWire, PulseAudio, or a clocked fakesink in tests).
//!
//! Uncompressed WAV is also played on a small `filesrc ! rawaudioparse`
//! pipeline when the `wavparse` element is not installed. The UI asks for
//! position while audio is playing; this type does not touch SQLite.
//!
//! Network streams keep about 15 seconds or 8 MiB of buffer. After a long
//! pause, [`Player::release_device`] drops the pipeline to NULL so the audio
//! server can sleep. The position is kept. The next [`Player::open`] seeks
//! back.

use crate::playback;
use gst::prelude::*;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

/// Wakes the UI thread after a bus message. A no-op is fine in tests.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

fn noop_wake() -> Wake {
    Arc::new(|| {})
}

/// Network buffer: 15 seconds, capped at 8 MiB. `buffer-duration` is
/// nanoseconds (`gint64`). `buffer-size` is bytes (`gint`).
const BUFFER_DURATION_NS: i64 = 15 * 1_000_000_000;
const BUFFER_SIZE_BYTES: i32 = 8 * 1024 * 1024;

pub enum SinkPref {
    /// The first of [`AUTO_SINKS`] that can open the sound server, then
    /// fakesink.
    Auto,
    /// Clocked fakesink, for tests and headless runs.
    Fake,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Eos,
    Error(String),
    Duration(i64),
    /// Playbin buffering percent. Below 100 the stream is not moving.
    Buffering(i32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    None,
    Play,
    Pcm,
}

struct PcmEngine {
    pipeline: gst::Pipeline,
    /// Removes the bus watch when the pipeline is dropped.
    _watch: gst::bus::BusWatchGuard,
    duration_ms: i64,
    raw: PathBuf,
}

impl Drop for PcmEngine {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        let _ = std::fs::remove_file(&self.raw);
    }
}

pub struct Player {
    playbin: gst::Element,
    /// Keeps playbin's bus watch alive for the life of the player.
    _watch: gst::bus::BusWatchGuard,
    pcm: RefCell<Option<PcmEngine>>,
    tx: Sender<Event>,
    rx: RefCell<Receiver<Event>>,
    mode: Cell<Mode>,
    playing: Cell<bool>,
    position: Cell<i64>,
    duration: Cell<i64>,
    rate: Cell<f64>,
    pending_seek: Cell<Option<i64>>,
    sink: SinkPref,
    wake: Wake,
}

impl Player {
    pub fn new(sink: SinkPref) -> Result<Self, String> {
        Self::with_wake(sink, noop_wake())
    }

    pub fn with_wake(sink: SinkPref, wake: Wake) -> Result<Self, String> {
        gst::init().map_err(|e| e.to_string())?;
        let playbin = gst::ElementFactory::make("playbin")
            .build()
            .map_err(|e| e.to_string())?;
        playbin.set_property("buffer-duration", BUFFER_DURATION_NS);
        playbin.set_property("buffer-size", BUFFER_SIZE_BYTES);
        let video = fake_sink(false)?;
        playbin.set_property("video-sink", &video);
        let audio = make_sink(&sink)?;
        playbin.set_property("audio-sink", &audio);
        // Some podcast CDNs refuse GStreamer's default agent.
        playbin.connect("source-setup", false, |values| {
            if let Some(source) = values.get(1).and_then(|v| v.get::<gst::Element>().ok()) {
                if source.has_property("user-agent") {
                    source.set_property("user-agent", crate::net::USER_AGENT);
                }
            }
            None
        });
        let (tx, rx) = mpsc::channel();
        let tx_watch = tx.clone();
        let watched = playbin.clone();
        let wake_watch = wake.clone();
        let watch = playbin
            .bus()
            .ok_or("playbin has no bus")?
            .add_watch(move |_, message| {
                let sent = match message.view() {
                    gst::MessageView::Eos(..) => tx_watch.send(Event::Eos).is_ok(),
                    gst::MessageView::Error(error) => tx_watch
                        .send(Event::Error(describe_gst_error(
                            &error.error().to_string(),
                            error.debug().as_ref().map(|d| d.as_str()),
                        )))
                        .is_ok(),
                    gst::MessageView::Buffering(buffering) => {
                        tx_watch.send(Event::Buffering(buffering.percent())).is_ok()
                    }
                    gst::MessageView::DurationChanged(_) | gst::MessageView::AsyncDone(_) => {
                        if let Some(duration) = watched.query_duration::<gst::ClockTime>() {
                            tx_watch
                                .send(Event::Duration(duration.mseconds() as i64))
                                .is_ok()
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                if sent {
                    wake_watch();
                }
                gst::glib::ControlFlow::Continue
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            playbin,
            _watch: watch,
            pcm: RefCell::new(None),
            tx,
            rx: RefCell::new(rx),
            mode: Cell::new(Mode::None),
            playing: Cell::new(false),
            position: Cell::new(0),
            duration: Cell::new(-1),
            rate: Cell::new(1.0),
            pending_seek: Cell::new(None),
            sink,
            wake,
        })
    }

    pub fn open(&self, uri: &str) -> Result<(), String> {
        self.stop();
        self.duration.set(-1);
        self.position.set(0);
        if let Some(path) = file_path_from_uri(uri) {
            if path.extension().and_then(|e| e.to_str()) == Some("wav")
                && gst::ElementFactory::find("wavparse").is_none()
            {
                let wav = read_wav(&path)?;
                self.start_pcm(wav)?;
                return Ok(());
            }
        }
        self.mode.set(Mode::Play);
        self.playbin.set_property("uri", uri);
        self.playbin
            .set_state(gst::State::Paused)
            .map_err(|e| e.to_string())?;
        self.playing.set(false);
        Ok(())
    }

    pub fn play(&self) {
        match self.mode.get() {
            Mode::Play => {
                let _ = self.playbin.set_state(gst::State::Playing);
            }
            Mode::Pcm => {
                if let Some(pcm) = self.pcm.borrow().as_ref() {
                    let _ = pcm.pipeline.set_state(gst::State::Playing);
                }
            }
            Mode::None => return,
        }
        self.playing.set(true);
    }

    pub fn pause(&self) {
        match self.mode.get() {
            Mode::Play => {
                let _ = self.playbin.set_state(gst::State::Paused);
            }
            Mode::Pcm => {
                if let Some(pcm) = self.pcm.borrow().as_ref() {
                    let _ = pcm.pipeline.set_state(gst::State::Paused);
                }
            }
            Mode::None => return,
        }
        self.playing.set(false);
    }

    pub fn stop(&self) {
        self.playing.set(false);
        self.mode.set(Mode::None);
        self.pending_seek.set(None);
        let _ = self.playbin.set_state(gst::State::Null);
        if let Some(pcm) = self.pcm.borrow_mut().take() {
            let _ = pcm.pipeline.set_state(gst::State::Null);
        }
    }

    /// Drop the audio device and keep the last position. `has_media` becomes
    /// false, so the next play goes through `open` and seeks back. Query the
    /// position before calling this; a NULL pipeline cannot answer it.
    pub fn release_device(&self) {
        let pos = self.position_ms();
        self.playing.set(false);
        self.pending_seek.set(None);
        let _ = self.playbin.set_state(gst::State::Null);
        if let Some(pcm) = self.pcm.borrow_mut().take() {
            let _ = pcm.pipeline.set_state(gst::State::Null);
        }
        self.mode.set(Mode::None);
        self.position.set(pos);
    }

    pub fn seek_ms(&self, ms: i64) {
        self.pending_seek.set(None);
        self.seek_now(ms.max(0));
    }

    /// Seek once the duration is known. Play ignores a seek that arrives
    /// before the pipeline has prerolled.
    pub fn queue_seek(&self, ms: i64) {
        self.pending_seek.set(Some(ms.max(0)));
        self.apply_pending_seek();
    }

    pub fn set_rate(&self, rate: f64) {
        let rate = playback::clamp_speed(rate);
        // Setting the rate seeks, and that seek used the cached position.
        // `load_episode` opens the URI, sets the rate and then queues the
        // resume seek; the startup restore sets the rate once more after
        // that. When the resume seek was still waiting for the stream to
        // preroll, the cache was 0 and this seek threw the resume away, so
        // the episode started from the beginning. A rate that does not
        // change needs no seek, and a seek that is still pending carries the
        // new rate itself.
        if (self.rate.get() - rate).abs() < f64::EPSILON {
            return;
        }
        self.rate.set(rate);
        if self.pending_seek.get().is_some() {
            return;
        }
        let current = self.position_ms().max(0);
        if self.mode.get() == Mode::Play {
            self.seek_now(current);
        } else if self.mode.get() == Mode::Pcm {
            let pos = current as u64;
            if let Some(pcm) = self.pcm.borrow().as_ref() {
                let _ = pcm.pipeline.seek(
                    rate,
                    gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                    gst::SeekType::Set,
                    gst::ClockTime::from_mseconds(pos),
                    gst::SeekType::None,
                    gst::ClockTime::NONE,
                );
            }
        }
    }

    pub fn set_volume(&self, volume: f64) {
        let volume = volume.clamp(0.0, 1.5);
        if self.mode.get() != Mode::Pcm {
            self.playbin.set_property("volume", volume);
        }
    }

    pub fn rate(&self) -> f64 {
        self.rate.get()
    }

    /// Play was asked for but the pipeline is not in PLAYING. Buffering
    /// keeps a stream in PAUSED, so the caller checks that separately.
    pub fn stalled(&self) -> bool {
        if !self.playing.get() {
            return false;
        }
        let (_, current, _) = match self.mode.get() {
            Mode::Play => self.playbin.state(gst::ClockTime::ZERO),
            Mode::Pcm => match self.pcm.borrow().as_ref() {
                Some(pcm) => pcm.pipeline.state(gst::ClockTime::ZERO),
                None => return false,
            },
            Mode::None => return false,
        };
        current != gst::State::Playing
    }

    pub fn is_playing(&self) -> bool {
        self.playing.get()
    }

    pub fn has_media(&self) -> bool {
        self.mode.get() != Mode::None
    }

    pub fn using_pcm(&self) -> bool {
        self.mode.get() == Mode::Pcm
    }

    pub fn position_ms(&self) -> i64 {
        if self.pending_seek.get().is_some() {
            self.apply_pending_seek();
            if let Some(still) = self.pending_seek.get() {
                return still;
            }
        }
        let queried = match self.mode.get() {
            Mode::Play => self
                .playbin
                .query_position::<gst::ClockTime>()
                .map(|t| t.mseconds() as i64),
            Mode::Pcm => self.pcm.borrow().as_ref().and_then(|pcm| {
                pcm.pipeline
                    .query_position::<gst::ClockTime>()
                    .map(|t| t.mseconds() as i64)
            }),
            Mode::None => None,
        };
        if let Some(ms) = queried {
            self.position.set(ms);
            ms
        } else {
            self.position.get()
        }
    }

    pub fn duration_ms(&self) -> Option<i64> {
        if let Some(pcm) = self.pcm.borrow().as_ref() {
            return Some(pcm.duration_ms);
        }
        if self.mode.get() == Mode::Play {
            if let Some(t) = self.playbin.query_duration::<gst::ClockTime>() {
                let ms = t.mseconds() as i64;
                self.duration.set(ms);
                return Some(ms);
            }
        }
        let cached = self.duration.get();
        if cached >= 0 { Some(cached) } else { None }
    }

    pub fn poll(&self) -> Vec<Event> {
        let mut events = Vec::new();
        let mut failed = false;
        while let Ok(event) = self.rx.borrow_mut().try_recv() {
            match &event {
                Event::Duration(ms) => self.duration.set(*ms),
                Event::Error(_) => failed = true,
                _ => {}
            }
            events.push(event);
        }
        if failed {
            // A pipeline in error never plays. Drop it and keep the
            // position, so the UI stops claiming to play and the next
            // play opens the episode again.
            self.release_device();
        }
        if self.duration.get() < 0 {
            if let Some(ms) = self
                .playbin
                .query_duration::<gst::ClockTime>()
                .map(|t| t.mseconds() as i64)
            {
                self.duration.set(ms);
            }
        }
        self.apply_pending_seek();
        events
    }

    pub fn wait_until(&self, mut pred: impl FnMut(&Self) -> bool, timeout: Duration) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            let _ = self.poll();
            if pred(self) {
                return true;
            }
            while gst::glib::MainContext::default().iteration(false) {}
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn apply_pending_seek(&self) {
        let Some(ms) = self.pending_seek.get() else {
            return;
        };
        let ready = match self.mode.get() {
            Mode::Pcm => self.pcm.borrow().is_some(),
            Mode::Play => {
                self.playbin.query_duration::<gst::ClockTime>().is_some()
                    || self.duration.get() >= 0
            }
            Mode::None => false,
        };
        if ready {
            self.pending_seek.set(None);
            self.seek_now(ms);
        }
    }

    fn seek_now(&self, ms: i64) {
        let ms = ms.max(0);
        self.position.set(ms);
        let clock = gst::ClockTime::from_mseconds(ms as u64);
        match self.mode.get() {
            Mode::Play => {
                let _ = self.playbin.seek(
                    self.rate.get(),
                    gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                    gst::SeekType::Set,
                    clock,
                    gst::SeekType::None,
                    gst::ClockTime::NONE,
                );
            }
            Mode::Pcm => {
                if let Some(pcm) = self.pcm.borrow().as_ref() {
                    let _ = pcm
                        .pipeline
                        .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, clock);
                }
            }
            Mode::None => {}
        }
    }

    fn start_pcm(&self, wav: WavPcm) -> Result<(), String> {
        let raw = write_raw(&wav.data)?;
        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("filesrc")
            .property("location", raw.to_string_lossy().to_string())
            .build()
            .map_err(|e| e.to_string())?;
        let parse = gst::ElementFactory::make("rawaudioparse")
            .build()
            .map_err(|e| e.to_string())?;
        parse.set_property_from_str("pcm-format", "s16le");
        parse.set_property("sample-rate", wav.rate);
        parse.set_property("num-channels", wav.channels);
        let convert = gst::ElementFactory::make("audioconvert")
            .build()
            .map_err(|e| e.to_string())?;
        let resample = gst::ElementFactory::make("audioresample")
            .build()
            .map_err(|e| e.to_string())?;
        let sink = make_sink(&self.sink)?;
        pipeline
            .add_many([&src, &parse, &convert, &resample, &sink])
            .map_err(|e| e.to_string())?;
        gst::Element::link_many([&src, &parse, &convert, &resample, &sink])
            .map_err(|e| e.to_string())?;
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        let watch = pipeline
            .bus()
            .ok_or("pcm pipeline has no bus")?
            .add_watch(move |_, message| {
                let sent = match message.view() {
                    gst::MessageView::Eos(..) => tx.send(Event::Eos).is_ok(),
                    gst::MessageView::Error(error) => tx
                        .send(Event::Error(describe_gst_error(
                            &error.error().to_string(),
                            error.debug().as_ref().map(|d| d.as_str()),
                        )))
                        .is_ok(),
                    _ => false,
                };
                if sent {
                    wake();
                }
                gst::glib::ControlFlow::Continue
            })
            .map_err(|e| e.to_string())?;
        pipeline
            .set_state(gst::State::Paused)
            .map_err(|e| e.to_string())?;
        let _ = pipeline.state(gst::ClockTime::from_seconds(2));
        let bytes_per_frame = (2 * wav.channels).max(1) as usize;
        let frames = wav.data.len() / bytes_per_frame;
        let duration_ms = frames as i64 * 1000 / i64::from(wav.rate.max(1));
        self.duration.set(duration_ms);
        *self.pcm.borrow_mut() = Some(PcmEngine {
            pipeline,
            _watch: watch,
            duration_ms,
            raw,
        });
        self.mode.set(Mode::Pcm);
        self.playing.set(false);
        Ok(())
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

fn make_sink(pref: &SinkPref) -> Result<gst::Element, String> {
    match pref {
        SinkPref::Fake => fake_sink(true),
        SinkPref::Auto => {
            for name in AUTO_SINKS {
                let Ok(element) = gst::ElementFactory::make(name).build() else {
                    continue;
                };
                // Creating a sink always works; connecting is what fails.
                // pipewiresink is in the GNOME runtime but the Flatpak only
                // has the PulseAudio socket, so it said "Failed to connect"
                // on every play. READY opens the server connection.
                if element.set_state(gst::State::Ready).is_ok() {
                    let _ = element.set_state(gst::State::Null);
                    return Ok(element);
                }
                let _ = element.set_state(gst::State::Null);
                eprintln!("lytt: audio: {name} cannot reach a sound server");
            }
            fake_sink(true)
        }
    }
}

/// Tried in order. PulseAudio first: inside Flatpak `--socket=pulseaudio`
/// is the sound socket, and PipeWire desktops serve it through
/// pipewire-pulse. pipewiresink needs the PipeWire socket, which the
/// sandbox does not have.
pub const AUTO_SINKS: [&str; 3] = ["pulsesink", "pipewiresink", "autoaudiosink"];

/// A GStreamer error for a toast. The short message alone ("Failed to
/// connect", "Internal data stream error") says too little, so the first
/// useful line of the debug text is added.
pub fn describe_gst_error(message: &str, debug: Option<&str>) -> String {
    // Debug text looks like "file.c(712): func (): /GstPlayBin:playbin0/
    // GstPipeWireSink:pipewiresink0:\nconnection error". Keep the element
    // name and the reason after the newline.
    let mut lines = debug
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let first = lines.next().unwrap_or("");
    let element = first
        .rsplit_once("): ")
        .map(|(_, path)| path)
        .unwrap_or("")
        .trim_end_matches(':')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .rsplit(':')
        .next()
        .unwrap_or("")
        .to_string();
    let reason = lines.collect::<Vec<_>>().join(" ");
    let detail = match (element.is_empty(), reason.is_empty()) {
        (true, true) if !first.contains("): ") => first.to_string(),
        (true, true) => String::new(),
        (false, true) => element,
        (true, false) => reason,
        (false, false) => format!("{element}: {reason}"),
    };
    let message = message.trim();
    let base = if message.is_empty() {
        "Playback failed".to_string()
    } else {
        format!("Playback failed: {message}")
    };
    if detail.is_empty() || detail == message {
        base
    } else {
        let mut short: String = detail.chars().take(160).collect();
        if short.len() < detail.len() {
            short.push('…');
        }
        format!("{base} ({short})")
    }
}

fn fake_sink(sync: bool) -> Result<gst::Element, String> {
    let sink = gst::ElementFactory::make("fakesink")
        .build()
        .map_err(|e| e.to_string())?;
    sink.set_property("sync", sync);
    Ok(sink)
}

struct WavPcm {
    rate: i32,
    channels: i32,
    data: Vec<u8>,
}

fn read_wav(path: &Path) -> Result<WavPcm, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    if data.len() < 44 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err("not a PCM wav".into());
    }
    let mut offset = 12usize;
    let mut rate = 0i32;
    let mut channels = 0i32;
    let mut bits = 0i32;
    let mut format = 0i32;
    let mut pcm = None;
    while offset + 8 <= data.len() {
        let id = &data[offset..offset + 4];
        let size =
            u32::from_le_bytes(data[offset + 4..offset + 8].try_into().unwrap_or([0; 4])) as usize;
        let body = offset + 8;
        if body > data.len() {
            break;
        }
        let body_end = body.saturating_add(size).min(data.len());
        if id == b"fmt " && body + 16 <= data.len() {
            format = i32::from(u16::from_le_bytes([data[body], data[body + 1]]));
            channels = i32::from(u16::from_le_bytes([data[body + 2], data[body + 3]]));
            rate = u32::from_le_bytes(data[body + 4..body + 8].try_into().unwrap_or([0; 4])) as i32;
            bits = i32::from(u16::from_le_bytes([data[body + 14], data[body + 15]]));
        } else if id == b"data" {
            pcm = Some(data[body..body_end].to_vec());
        }
        offset = body_end + (size % 2);
    }
    if format != 1 || bits != 16 || rate <= 0 || channels <= 0 {
        return Err("need 16-bit PCM wav when wavparse is not installed".into());
    }
    Ok(WavPcm {
        rate,
        channels,
        data: pcm.ok_or("wav has no data chunk")?,
    })
}

fn write_raw(pcm: &[u8]) -> Result<PathBuf, String> {
    let path = std::env::temp_dir().join(format!(
        "lytt-{}-{}.raw",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&path, pcm).map_err(|e| e.to_string())?;
    Ok(path)
}

fn file_path_from_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode(path);
    if decoded.is_empty() {
        None
    } else {
        Some(PathBuf::from(decoded))
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn pulse_is_tried_before_pipewire() {
        // The Flatpak has the PulseAudio socket only.
        assert_eq!(super::AUTO_SINKS[0], "pulsesink");
        let pw = super::AUTO_SINKS.iter().position(|s| *s == "pipewiresink");
        assert!(pw.unwrap() > 0);
    }

    #[test]
    fn gst_errors_keep_the_useful_detail() {
        let text = super::describe_gst_error(
            "Failed to connect",
            Some(
                "../src/gst/gstpipewiresink.c(712): gst_pipewire_sink_open (): /GstPlayBin:playbin0/GstPipeWireSink:pipewiresink0:\nconnection error",
            ),
        );
        assert!(text.starts_with("Playback failed: Failed to connect"));
        assert!(text.contains("pipewiresink0: connection error"), "{text}");
        assert_eq!(
            super::describe_gst_error("Oops", None),
            "Playback failed: Oops"
        );
    }

    use super::*;
    use crate::model::file_uri;
    use crate::store::Store;
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn local_wav_seeks_and_the_position_survives_reopen() {
        let dir = std::env::temp_dir().join(format!("lytt-play-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("tone.wav");
        write_tone(&wav, 8_000, 3);
        let player = Player::new(SinkPref::Fake).expect("player");
        player.open(&file_uri(&wav)).expect("open");
        assert!(
            player.wait_until(
                |p| p.duration_ms().unwrap_or(0) > 2_000,
                Duration::from_secs(12)
            ),
            "duration never arrived, pcm={}",
            player.using_pcm()
        );
        player.seek_ms(1_500);
        assert!(
            player.wait_until(
                |p| {
                    let pos = p.position_ms();
                    (1_000..2_200).contains(&pos)
                },
                Duration::from_secs(8)
            ),
            "seek landed at {} ms",
            player.position_ms()
        );
        player.play();
        let before = player.position_ms();
        assert!(player.wait_until(|p| p.position_ms() > before + 200, Duration::from_secs(8)));
        player.pause();
        let saved = player.position_ms();
        let store = Store::open(&dir).unwrap();
        let show = store
            .subscribe("https://example.com/tone.xml", "Tone")
            .unwrap();
        let feed = crate::model::ParsedFeed {
            title: "Tone".into(),
            description: String::new(),
            site_url: String::new(),
            image_url: String::new(),
            author: String::new(),
            episodes: vec![crate::model::ParsedEpisode {
                guid: "tone".into(),
                title: "Tone".into(),
                description: String::new(),
                audio_url: file_uri(&wav),
                mime: "audio/wav".into(),
                duration_ms: player.duration_ms(),
                published: 0,
                image_url: String::new(),
                chapters_url: String::new(),
                chapters: Vec::new(),
            }],
        };
        store.apply_feed(show, &feed).unwrap();
        let episode = store.episodes_for_show(show).unwrap().remove(0);
        store.save_position(episode.id, saved, false, 1.0).unwrap();
        drop(player);
        drop(store);
        let store = Store::open(&dir).unwrap();
        let now = store.now_playing().unwrap();
        assert_eq!(now.episode_id, Some(episode.id));
        assert!((now.position_ms - saved).abs() < 50);
        let again = Player::new(SinkPref::Fake).expect("reopen");
        again.open(&file_uri(&wav)).expect("reopen file");
        again.queue_seek(now.position_ms);
        assert!(
            again.wait_until(
                |p| (p.position_ms() - now.position_ms).abs() < 500,
                Duration::from_secs(8)
            ),
            "restored {} vs {}",
            again.position_ms(),
            now.position_ms
        );
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_tone(path: &Path, rate: u32, seconds: u32) {
        let frames = rate * seconds;
        let data_len = frames * 2;
        let mut bytes = Vec::with_capacity(44 + data_len as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            let sample =
                ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 8_000.0) as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lytt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn near(player: &Player, target: i64, slack: i64) -> bool {
        player.wait_until(
            |p| (p.position_ms() - target).abs() < slack,
            Duration::from_secs(8),
        )
    }

    #[test]
    fn startup_rate_call_keeps_a_resume_seek_that_is_still_pending() {
        let dir = temp_dir("rate-pending");
        let wav = dir.join("tone.wav");
        write_tone(&wav, 8_000, 6);
        let player = Player::new(SinkPref::Fake).expect("player");
        player.open(&file_uri(&wav)).expect("open");
        // Right after open the stream has not prerolled, so the resume seek
        // stays pending. The startup restore then sets the rate again.
        player.queue_seek(3_000);
        player.set_rate(1.0);
        assert!(
            player.wait_until(
                |p| p.duration_ms().unwrap_or(0) > 2_000,
                Duration::from_secs(12)
            ),
            "duration never arrived"
        );
        assert!(
            near(&player, 3_000, 400),
            "resume was lost, position {} ms",
            player.position_ms()
        );
        // Loading also sets the rate before the resume seek is queued.
        player.open(&file_uri(&wav)).expect("reopen");
        player.set_rate(1.0);
        player.queue_seek(2_500);
        player.set_rate(1.0);
        assert!(
            near(&player, 2_500, 400),
            "resume was lost, position {} ms",
            player.position_ms()
        );
        drop(player);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn changing_the_rate_keeps_the_current_position() {
        let dir = temp_dir("rate-change");
        let wav = dir.join("tone.wav");
        write_tone(&wav, 8_000, 8);
        let player = Player::new(SinkPref::Fake).expect("player");
        player.open(&file_uri(&wav)).expect("open");
        assert!(
            player.wait_until(
                |p| p.duration_ms().unwrap_or(0) > 2_000,
                Duration::from_secs(12)
            ),
            "duration never arrived"
        );
        player.queue_seek(1_000);
        assert!(near(&player, 1_000, 400));
        player.play();
        assert!(player.wait_until(|p| p.position_ms() > 3_000, Duration::from_secs(10)));
        player.pause();
        let before = player.position_ms();
        // Paused, as after a resume: changing speed must not jump back to
        // the position where playback started.
        player.set_rate(1.5);
        std::thread::sleep(Duration::from_millis(300));
        let after = player.position_ms();
        assert!(
            (after - before).abs() < 500,
            "speed change moved {before} -> {after}"
        );
        assert!((player.rate() - 1.5).abs() < 1e-9);
        drop(player);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paused_near_the_end_resumes_near_the_end_after_reopen() {
        let dir = temp_dir("near-end-reopen");
        let wav = dir.join("tone.wav");
        write_tone(&wav, 8_000, 10);
        let store = Store::open(&dir).unwrap();
        let show = store
            .subscribe("https://example.com/tone.xml", "Tone")
            .unwrap();
        let feed = crate::model::ParsedFeed {
            title: "Tone".into(),
            description: String::new(),
            site_url: String::new(),
            image_url: String::new(),
            author: String::new(),
            episodes: vec![crate::model::ParsedEpisode {
                guid: "tone".into(),
                title: "Tone".into(),
                description: String::new(),
                audio_url: file_uri(&wav),
                mime: "audio/wav".into(),
                // Feed duration far too short, as real feeds sometimes are.
                duration_ms: Some(4_000),
                published: 0,
                image_url: String::new(),
                chapters_url: String::new(),
                chapters: Vec::new(),
            }],
        };
        store.apply_feed(show, &feed).unwrap();
        let episode = store.episodes_for_show(show).unwrap().remove(0);
        let player = Player::new(SinkPref::Fake).expect("player");
        player.open(&file_uri(&wav)).expect("open");
        assert!(
            player.wait_until(
                |p| p.duration_ms().unwrap_or(0) > 9_000,
                Duration::from_secs(12)
            ),
            "duration never arrived, pcm={}",
            player.using_pcm()
        );
        let measured = player.duration_ms().unwrap();
        store.set_duration(episode.id, measured).unwrap();
        // Pause in the last second: inside the played zone.
        let pause_at = measured - 300;
        player.seek_ms(pause_at);
        assert!(near(&player, pause_at, 400));
        player.pause();
        store
            .save_position(episode.id, player.position_ms(), false, 1.0)
            .unwrap();
        drop(player);
        drop(store);

        // Next launch: restore paused, then set the rate as startup does.
        let store = Store::open(&dir).unwrap();
        let saved = store.episode(episode.id).unwrap().unwrap();
        assert!(saved.played, "near the end is marked played");
        let start =
            crate::playback::resume_position(saved.position_ms, saved.duration_ms, saved.played);
        assert!(
            (start - pause_at).abs() < 400,
            "resume position {start}, paused at {pause_at}"
        );
        let again = Player::new(SinkPref::Fake).expect("reopen");
        again.open(&file_uri(&wav)).expect("reopen file");
        again.set_rate(1.0);
        again.queue_seek(start);
        again.set_rate(1.0);
        assert!(
            near(&again, pause_at, 500),
            "restored {} vs paused {pause_at}",
            again.position_ms()
        );
        again.play();
        assert!(
            again.wait_until(|p| p.position_ms() > pause_at + 100, Duration::from_secs(8))
                || again.position_ms() >= pause_at
        );
        assert!(
            again.position_ms() > pause_at - 500,
            "play restarted from {}",
            again.position_ms()
        );
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
