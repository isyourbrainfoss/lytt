// SPDX-License-Identifier: GPL-3.0-or-later
//! Cover widgets and the blurred now-playing backdrop.
//!
//! The blurred texture is rendered once per cover (and again when the page
//! size or the light/dark scheme changes), not on every frame. The opacity,
//! the fixed blur, `render_texture`, and the timed cross-fade follow the
//! approach in Gelly's album-art backdrop (GPL-3.0-or-later,
//! https://github.com/Fingel/gelly). This is a reimplementation.

use gtk::gdk::Texture;
use gtk::prelude::*;
use gtk::{gdk, glib, graphene};
use lytt::art;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};

/// Shared textures for the rows on screen plus a few screens of scrolling.
/// 96 px thumbnails are small; keeping more of them avoids decoding the same
/// cover again every time a row is recycled.
const MEMORY_CAP: usize = 128;

pub struct CoverSlot {
    pub root: gtk::Widget,
    pub picture: gtk::Picture,
    pub placeholder: gtk::Image,
}

pub fn thumb_cover() -> CoverSlot {
    cover_slot(48, 24, false)
}

pub fn bar_cover() -> CoverSlot {
    cover_slot(44, 22, false)
}

pub fn detail_cover() -> CoverSlot {
    cover_slot(112, 48, true)
}

pub fn now_cover() -> CoverSlot {
    cover_slot(280, 72, true)
}

fn cover_slot(size: i32, icon: i32, card: bool) -> CoverSlot {
    let tile = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    tile.set_size_request(size, size);
    tile.set_overflow(gtk::Overflow::Hidden);
    tile.add_css_class("cover-tile");
    tile.set_halign(gtk::Align::Center);
    tile.set_valign(gtk::Align::Center);
    let overlay = gtk::Overlay::new();
    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.set_can_shrink(true);
    picture.set_size_request(size, size);
    let placeholder = gtk::Image::from_icon_name("audio-x-generic-symbolic");
    placeholder.set_pixel_size(icon);
    placeholder.set_halign(gtk::Align::Center);
    placeholder.set_valign(gtk::Align::Center);
    overlay.set_child(Some(&picture));
    overlay.add_overlay(&placeholder);
    // A Picture's natural size is its texture's size, so a 96 px thumbnail
    // texture would push the slot past `size`. Clamp both axes to the slot.
    let clamp_v = adw::Clamp::builder()
        .orientation(gtk::Orientation::Vertical)
        .maximum_size(size)
        .tightening_threshold(size)
        .child(&overlay)
        .build();
    let clamp_h = adw::Clamp::builder()
        .orientation(gtk::Orientation::Horizontal)
        .maximum_size(size)
        .tightening_threshold(size)
        .child(&clamp_v)
        .build();
    tile.append(&clamp_h);
    let root: gtk::Widget = if card {
        let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        outer.add_css_class("card");
        outer.add_css_class("cover-card");
        outer.set_halign(gtk::Align::Center);
        outer.append(&tile);
        outer.upcast()
    } else {
        tile.upcast()
    };
    CoverSlot {
        root,
        picture,
        placeholder,
    }
}

pub fn blur_picture() -> gtk::Picture {
    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.set_can_shrink(true);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    picture.set_halign(gtk::Align::Fill);
    picture.set_valign(gtk::Align::Fill);
    picture.set_can_target(false);
    picture.set_opacity(0.0);
    picture.add_css_class("np-blur");
    picture
}

/// One blurred cover, painted by the window's renderer.
///
/// `opacity` is baked into the texture so dark and light schemes can dim the
/// art differently without blurring again every frame.
pub fn render_blur(
    widget: &impl IsA<gtk::Widget>,
    texture: &Texture,
    width: i32,
    height: i32,
    opacity: f64,
) -> Option<Texture> {
    if width < 2 || height < 2 || opacity <= 0.0 {
        return None;
    }
    let width = width.min(4096);
    let height = height.min(4096);
    let src_w = texture.width().max(0) as u32;
    let src_h = texture.height().max(0) as u32;
    let dest = art::cover_dest(src_w, src_h, width as u32, height as u32);
    if dest.width <= 1.0 || dest.height <= 1.0 {
        return None;
    }
    let snapshot = gtk::Snapshot::new();
    snapshot.push_opacity(opacity);
    snapshot.push_blur(80.0);
    snapshot.save();
    snapshot.translate(&graphene::Point::new(dest.x, dest.y));
    texture.snapshot(&snapshot, f64::from(dest.width), f64::from(dest.height));
    snapshot.restore();
    snapshot.pop();
    snapshot.pop();
    let node = snapshot.to_node()?;
    let rect = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
    let widget = widget.upcast_ref::<gtk::Widget>();
    let renderer = widget.native()?.renderer()?;
    Some(renderer.render_texture(&node, Some(&rect)))
}

pub fn install_css() {
    if gdk::Display::default().is_none() {
        return;
    }
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let Some(display) = gdk::Display::default() else {
            return;
        };
        let provider = gtk::CssProvider::new();
        provider.load_from_string(include_str!("style.css"));
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        // The display holds its own reference. Forget the Rust wrapper so a
        // later drop cannot unload the stylesheet.
        std::mem::forget(provider);
    });
}

pub struct LoadedArt {
    pub url: String,
    pub edge: u32,
    pub texture: Texture,
}

struct Waiter {
    picture: glib::WeakRef<gtk::Picture>,
    placeholder: glib::WeakRef<gtk::Image>,
}

struct Job {
    url: String,
    edge: u32,
}

enum ArtMsg {
    Ready {
        url: String,
        edge: u32,
        path: PathBuf,
    },
    Failed {
        url: String,
        edge: u32,
    },
}

struct Memory {
    map: HashMap<(String, u32), Texture>,
    order: VecDeque<(String, u32)>,
}

impl Memory {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn touch(&mut self, url: &str, edge: u32) -> Option<Texture> {
        let key = (url.to_string(), edge);
        let texture = self.map.get(&key)?.clone();
        if let Some(pos) = self.order.iter().position(|item| item == &key) {
            self.order.remove(pos);
        }
        self.order.push_back(key);
        Some(texture)
    }

    fn insert(&mut self, key: (String, u32), texture: Texture) {
        if let Some(pos) = self.order.iter().position(|item| item == &key) {
            self.order.remove(pos);
        }
        self.map.insert(key.clone(), texture);
        self.order.push_back(key);
        while self.order.len() > MEMORY_CAP {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

const ART_WORKERS: usize = 2;

/// Where a new job goes: right after the large covers already queued. So
/// large covers keep their arrival order ahead of every thumbnail, and a
/// thumbnail goes before older thumbnails.
fn queue_slot(queued: impl Iterator<Item = u32>) -> usize {
    queued.take_while(|queued| *queued > art::THUMB_PX).count()
}

pub struct ArtBoard {
    memory: RefCell<Memory>,
    inflight: RefCell<HashSet<(String, u32)>>,
    waiters: RefCell<HashMap<(String, u32), Vec<Waiter>>>,
    failed: RefCell<HashSet<(String, u32)>>,
    jobs: Arc<JobQueue>,
    rx: RefCell<Receiver<ArtMsg>>,
}

impl ArtBoard {
    /// `poke` runs on the worker after a cover is ready or has failed, so the
    /// main loop can apply it without a timer.
    pub fn with_poke(poke: Arc<dyn Fn() + Send + Sync>) -> Self {
        let job_tx = Arc::new(JobQueue::default());
        let job_rx = job_tx.clone();
        let (msg_tx, msg_rx) = mpsc::channel::<ArtMsg>();
        // Two workers: most of the time goes to the network, and one slow
        // host should not hold up every other cover.
        for n in 0..ART_WORKERS {
            let jobs = job_rx.clone();
            let out = msg_tx.clone();
            let poke = poke.clone();
            let _ = std::thread::Builder::new()
                .name(format!("lytt-art-{n}"))
                .spawn(move || art_worker(jobs, out, poke));
        }
        drop(msg_tx);
        Self {
            memory: RefCell::new(Memory::new()),
            inflight: RefCell::new(HashSet::new()),
            waiters: RefCell::new(HashMap::new()),
            failed: RefCell::new(HashSet::new()),
            jobs: job_tx,
            rx: RefCell::new(msg_rx),
        }
    }

    pub fn is_idle(&self) -> bool {
        self.inflight.borrow().is_empty()
    }

    pub fn clear_failures(&self) {
        self.failed.borrow_mut().clear();
    }

    /// Point `picture` at `url`. A hit in memory or on disk returns the texture
    /// immediately. Otherwise a worker fetches and scales it.
    pub fn request(
        &self,
        picture: &gtk::Picture,
        placeholder: &gtk::Image,
        url: Option<&str>,
        edge: u32,
    ) -> Option<Texture> {
        let Some(url) = url.map(str::trim).filter(|url| !url.is_empty()) else {
            self.forget_previous(picture, "");
            picture.set_widget_name("");
            clear_cover(picture, placeholder);
            return None;
        };
        let expected = mark(edge, url);
        // A recycled row bound to the same cover already has the texture.
        if picture.widget_name() == expected && picture.paintable().is_some() {
            placeholder.set_visible(false);
            return picture
                .paintable()
                .and_then(|paintable| paintable.downcast::<Texture>().ok());
        }
        self.forget_previous(picture, &expected);
        picture.set_widget_name(&expected);
        if let Some(texture) = self.memory.borrow_mut().touch(url, edge) {
            apply_cover(picture, placeholder, &texture);
            return Some(texture);
        }
        if let Some(path) = art::cached_file(&art::cache_dir(), url, edge) {
            match Texture::from_filename(&path) {
                Ok(texture) => {
                    self.memory
                        .borrow_mut()
                        .insert((url.to_string(), edge), texture.clone());
                    apply_cover(picture, placeholder, &texture);
                    return Some(texture);
                }
                Err(_) => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let key = (url.to_string(), edge);
        if self.failed.borrow().contains(&key) {
            clear_cover(picture, placeholder);
            return None;
        }
        self.waiters
            .borrow_mut()
            .entry(key.clone())
            .or_default()
            .push(Waiter {
                picture: picture.downgrade(),
                placeholder: placeholder.downgrade(),
            });
        clear_cover(picture, placeholder);
        if self.inflight.borrow_mut().insert(key.clone()) {
            self.jobs.push(Job {
                url: url.to_string(),
                edge,
            });
        }
        None
    }

    /// A recycled row that moves on to another cover no longer waits for the
    /// old one. When nobody else waits for it and its job has not started,
    /// the job is dropped, so a fast scroll through a long show does not
    /// leave a backlog of covers for rows that are gone.
    fn forget_previous(&self, picture: &gtk::Picture, next: &str) {
        let name = picture.widget_name();
        if name.is_empty() || name.as_str() == next {
            return;
        }
        let Some((edge, url)) = name.split_once(':') else {
            return;
        };
        let Ok(edge) = edge.parse::<u32>() else {
            return;
        };
        let key = (url.to_string(), edge);
        let mut waiters = self.waiters.borrow_mut();
        let Some(list) = waiters.get_mut(&key) else {
            return;
        };
        list.retain(|waiter| {
            waiter
                .picture
                .upgrade()
                .is_some_and(|other| &other != picture)
        });
        if !list.is_empty() {
            return;
        }
        waiters.remove(&key);
        if self.jobs.cancel(&key.0, key.1) {
            self.inflight.borrow_mut().remove(&key);
        }
    }

    pub fn poll(&self) -> Vec<LoadedArt> {
        let mut loaded = Vec::new();
        while let Ok(msg) = self.rx.borrow_mut().try_recv() {
            match msg {
                ArtMsg::Ready { url, edge, path } => {
                    let key = (url.clone(), edge);
                    self.inflight.borrow_mut().remove(&key);
                    match Texture::from_filename(&path) {
                        Ok(texture) => {
                            self.memory.borrow_mut().insert(key, texture.clone());
                            self.fanout(&url, edge, Some(&texture));
                            loaded.push(LoadedArt { url, edge, texture });
                        }
                        Err(err) => {
                            eprintln!("lytt: cover art: {err}");
                            self.failed.borrow_mut().insert(key);
                            self.fanout(&url, edge, None);
                        }
                    }
                }
                ArtMsg::Failed { url, edge } => {
                    let key = (url.clone(), edge);
                    self.inflight.borrow_mut().remove(&key);
                    self.failed.borrow_mut().insert(key);
                    self.fanout(&url, edge, None);
                }
            }
        }
        loaded
    }

    fn fanout(&self, url: &str, edge: u32, texture: Option<&Texture>) {
        let Some(waiters) = self.waiters.borrow_mut().remove(&(url.to_string(), edge)) else {
            return;
        };
        let expected = mark(edge, url);
        for waiter in waiters {
            let Some(picture) = waiter.picture.upgrade() else {
                continue;
            };
            if picture.widget_name() != expected {
                continue;
            }
            let Some(placeholder) = waiter.placeholder.upgrade() else {
                continue;
            };
            if let Some(texture) = texture {
                apply_cover(&picture, &placeholder, texture);
            } else {
                clear_cover(&picture, &placeholder);
            }
        }
    }
}

fn mark(edge: u32, url: &str) -> String {
    format!("{edge}:{url}")
}

fn apply_cover(picture: &gtk::Picture, placeholder: &gtk::Image, texture: &Texture) {
    picture.set_paintable(Some(texture));
    placeholder.set_visible(false);
}

fn clear_cover(picture: &gtk::Picture, placeholder: &gtk::Image) {
    picture.set_paintable(None::<&Texture>);
    placeholder.set_visible(true);
}

/// Pending covers. A large cover (details or now playing) goes ahead of the
/// list thumbnails. Among thumbnails the newest request goes first, so the
/// rows on screen after a scroll load before the ones scrolled past.
#[derive(Default)]
struct JobQueue {
    jobs: Mutex<VecDeque<Job>>,
    ready: Condvar,
}

impl JobQueue {
    fn push(&self, job: Job) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let at = queue_slot(jobs.iter().map(|queued| queued.edge));
        jobs.insert(at, job);
        self.ready.notify_one();
    }

    /// Drop a job that has not started yet. Returns whether it was queued.
    fn cancel(&self, url: &str, edge: u32) -> bool {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let before = jobs.len();
        jobs.retain(|job| !(job.edge == edge && job.url == url));
        jobs.len() != before
    }

    fn pop(&self) -> Job {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(job) = jobs.pop_front() {
                return job;
            }
            jobs = self.ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn art_worker(jobs: Arc<JobQueue>, out: Sender<ArtMsg>, poke: Arc<dyn Fn() + Send + Sync>) {
    loop {
        let job = jobs.pop();
        let msg = match art::ensure_cached(&job.url, job.edge) {
            Ok(path) => ArtMsg::Ready {
                url: job.url,
                edge: job.edge,
                path,
            },
            Err(err) => {
                eprintln!("lytt: cover art: {err}");
                ArtMsg::Failed {
                    url: job.url,
                    edge: job.edge,
                }
            }
        };
        if out.send(msg).is_err() {
            break;
        }
        poke();
    }
}

#[cfg(test)]
mod tests {
    use super::queue_slot;
    use lytt::art::THUMB_PX;

    #[test]
    fn new_jobs_go_after_large_covers() {
        let big = THUMB_PX * 4;
        assert_eq!(queue_slot([].into_iter()), 0);
        assert_eq!(queue_slot([THUMB_PX, THUMB_PX].into_iter()), 0);
        assert_eq!(queue_slot([big, THUMB_PX, big].into_iter()), 1);
        assert_eq!(queue_slot([big, big, THUMB_PX].into_iter()), 2);
    }
}
