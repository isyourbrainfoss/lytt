// SPDX-License-Identifier: GPL-3.0-or-later
//! Adaptive shell: sidebar of views on a wide window, one pane under 600 px,
//! and a player bar that opens the now-playing page.

use adw::prelude::*;
use gtk::{gio, glib};
use lytt::art;
use lytt::chapters;
use lytt::inhibit::Inhibit;
use lytt::model::{self, Episode, ItunesHit, Show, ShowPageState, show_page_state};
use lytt::mpris::{self, Cmd};
use lytt::net;
use lytt::opml;
use lytt::playback::{self, Transport};
use lytt::player::{Event, Player, SinkPref};
use lytt::store::Store;
use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VIEWS: &[(&str, &str, &str, &str)] = &[
    (
        "continue",
        "Continue",
        "media-seek-forward-symbolic",
        "Episodes you have started show up here.",
    ),
    (
        "queue",
        "Queue",
        "view-list-symbolic",
        "Add episodes to listen to them in order.",
    ),
    (
        "new",
        "New",
        "starred-symbolic",
        "Unplayed episodes show up here.",
    ),
    (
        "shows",
        "Shows",
        "audio-x-generic-symbolic",
        "Subscribe to a show to see it here.",
    ),
    (
        "downloads",
        "Downloads",
        "folder-download-symbolic",
        "Downloaded episodes are kept for offline listening.",
    ),
];

/// Newest unplayed rows built at once. Further rows are a "Show more" action.
const NEW_LIST_PAGE: i64 = 200;
/// How long a play may take to reach PLAYING before it counts as failed.
/// Buffering streams are exempt; this catches a pipeline that never starts.
const PLAY_START_TIMEOUT: Duration = Duration::from_secs(20);
/// Covers fetched before the first frame. The rest wait until deferred init.
const EAGER_ART_ROWS: usize = 16;

const VIEW_CONTINUE: u8 = 1 << 0;
const VIEW_QUEUE: u8 = 1 << 1;
const VIEW_NEW: u8 = 1 << 2;
const VIEW_SHOWS: u8 = 1 << 3;
const VIEW_DOWNLOADS: u8 = 1 << 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Library,
    Queue,
    Downloads,
}

enum Work {
    Reload,
    Toast(String),
    Search(Vec<ItunesHit>),
    Chapters(i64),
    /// A download thread for this episode finished (either way).
    DownloadDone(i64),
    /// A feed refresh finished: the number of episodes stored, or why not.
    ShowRefreshed {
        id: i64,
        title: String,
        result: std::result::Result<usize, String>,
    },
}

/// The show page on top of the navigation stack, refilled when its feed
/// finishes refreshing.
struct ShowPage {
    id: i64,
    list: gtk::ListBox,
    status: adw::StatusPage,
    refresh: gtk::Button,
    page: adw::NavigationPage,
    /// Rows built so far. Big shows have close to a thousand episodes.
    limit: Cell<usize>,
}

struct PendingArt {
    picture: gtk::Picture,
    placeholder: gtk::Image,
    url: Option<String>,
    edge: u32,
}

struct PlayState {
    episode: Option<Episode>,
    from_queue: bool,
    speed: f64,
    sleep_at_end: bool,
    sleep_until: Option<Instant>,
    last_flush: Instant,
    scrub_until: Instant,
    shown_position: i64,
}

/// Wakes the main loop. The closure writes one byte; the UI thread drains it.
type Wake = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct WorkTx {
    tx: Sender<Work>,
    poke: Wake,
}

impl WorkTx {
    fn send(&self, work: Work) -> bool {
        let ok = self.tx.send(work).is_ok();
        (self.poke)();
        ok
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TickMode {
    Off,
    /// 500 ms: progress labels while the window is on screen.
    Ui,
    /// Position flush and the sleep timer while playing off screen.
    Flush,
}

fn make_wake() -> (Wake, UnixStream) {
    let (read, write) = UnixStream::pair().expect("lytt: wake socket");
    read.set_nonblocking(true).expect("lytt: wake socket");
    write.set_nonblocking(true).expect("lytt: wake socket");
    let write = Arc::new(Mutex::new(write));
    let poke_write = Arc::clone(&write);
    let wake: Wake = Arc::new(move || {
        let mut socket = match poke_write.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // One unread byte is enough. A full buffer means a wake is pending.
        let _ = socket.write(&[1]);
    });
    (wake, read)
}

pub struct Window {
    app: adw::Application,
    win: adw::ApplicationWindow,
    toast: adw::ToastOverlay,
    split: adw::NavigationSplitView,
    nav: adw::NavigationView,
    stack: gtk::Stack,
    content_title: gtk::Label,
    sidebar: gtk::ListBox,
    continue_list: gtk::ListBox,
    queue_list: gtk::ListBox,
    new_list: gtk::ListBox,
    shows_list: gtk::ListBox,
    downloads_list: gtk::ListBox,
    bar_title: gtk::Label,
    bar_sub: gtk::Label,
    bar_play: gtk::Button,
    bar_back: gtk::Button,
    bar_fwd: gtk::Button,
    bar_pos: gtk::Label,
    bar_cover: gtk::Picture,
    bar_fallback: gtk::Image,
    bar_scale: gtk::Scale,
    bar_open: gtk::Button,
    np_page: RefCell<Option<adw::NavigationPage>>,
    np: RefCell<Option<NowPlaying>>,
    art: crate::covers::ArtBoard,
    bound_art: RefCell<Option<String>>,
    large_art: RefCell<Option<(String, gtk::gdk::Texture)>>,
    blur_key: RefCell<Option<(i32, i32, bool, String)>>,
    blur_on_b: Cell<bool>,
    blur_gen: Cell<u64>,
    blur_anim: RefCell<Option<adw::TimedAnimation>>,
    search_results: RefCell<Option<gtk::ListBox>>,
    subscribe_dialog: RefCell<Option<adw::Dialog>>,
    store: Store,
    player: RefCell<Option<Player>>,
    mpris: RefCell<Option<mpris::Mpris>>,
    mpris_rx: RefCell<Receiver<Cmd>>,
    work_rx: RefCell<Receiver<Work>>,
    work_tx: WorkTx,
    wake: Wake,
    tick_mode: Cell<TickMode>,
    tick_source: RefCell<Option<glib::SourceId>>,
    /// True while `on_play_tick` is on the stack. The running source is ended
    /// with `ControlFlow::Break` instead of `SourceId::remove`.
    in_tick: Cell<bool>,
    tick_break: Cell<bool>,
    sink_release: RefCell<Option<glib::SourceId>>,
    hidden_exit: RefCell<Option<glib::SourceId>>,
    shown_once: Cell<bool>,
    buffering: Cell<bool>,
    play: RefCell<PlayState>,
    hits: RefCell<Vec<ItunesHit>>,
    inhibit: Inhibit,
    capture: Cell<bool>,
    /// Episodes with a download thread running, so each is fetched once.
    downloading: RefCell<std::collections::HashSet<i64>>,
    me: RefCell<Weak<Window>>,
    trace: crate::startup::Trace,
    startup_done: Cell<bool>,
    first_frame_seen: Cell<bool>,
    paint_armed: Cell<bool>,
    views_filled: Cell<u8>,
    views_dirty: Cell<u8>,
    new_limit: Cell<i64>,
    deferred_art: RefCell<Vec<PendingArt>>,
    show_page: RefCell<Option<ShowPage>>,
    /// Shows with a feed fetch running, so each is fetched once at a time.
    refreshing: RefCell<std::collections::HashSet<i64>>,
    /// The last refresh failure per show, shown on its page until it works.
    refresh_errors: RefCell<std::collections::HashMap<i64, String>>,
}

impl Window {
    pub fn new(app: &adw::Application, store: Store, trace: crate::startup::Trace) -> Rc<Self> {
        let capture = std::env::var_os("LYTT_CAPTURE").is_some();
        let (width, height) = parse_size(960, 640);
        apply_scheme();
        crate::covers::install_css();
        if capture {
            if let Some(settings) = gtk::Settings::default() {
                settings.set_gtk_enable_animations(false);
            }
        }
        let (wake, wake_read) = make_wake();
        let (work_tx, work_rx) = mpsc::channel();
        let work_tx = WorkTx {
            tx: work_tx,
            poke: wake.clone(),
        };
        // Replaced once MPRIS starts, after the first frame. Dropping the
        // sender makes `try_recv` return immediately until then.
        let (mpris_tx, mpris_rx) = mpsc::channel();
        drop(mpris_tx);

        let toast = adw::ToastOverlay::new();
        let split = adw::NavigationSplitView::new();
        split.set_min_sidebar_width(220.0);
        split.set_max_sidebar_width(280.0);
        let sidebar = gtk::ListBox::new();
        sidebar.add_css_class("navigation-sidebar");
        sidebar.set_selection_mode(gtk::SelectionMode::Single);
        for (name, title, icon, _) in VIEWS {
            sidebar.append(&side_row(name, title, icon));
        }
        let side_header = adw::HeaderBar::new();
        side_header.set_title_widget(Some(&gtk::Label::new(Some("Lytt"))));
        let side_toolbar = adw::ToolbarView::new();
        side_toolbar.add_top_bar(&side_header);
        side_toolbar.set_content(Some(&sidebar));
        let side_page = adw::NavigationPage::new(&side_toolbar, "Lytt");
        split.set_sidebar(Some(&side_page));

        let content_title = gtk::Label::new(Some("Continue"));
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&content_title));
        let menu = app_menu();
        let menu_btn = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .tooltip_text("Menu")
            .build();
        header.pack_end(&menu_btn);
        let refresh_btn = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh_btn.set_tooltip_text(Some("Refresh feeds"));
        header.pack_start(&refresh_btn);
        let add_btn = gtk::Button::from_icon_name("list-add-symbolic");
        add_btn.set_tooltip_text(Some("Subscribe"));
        header.pack_start(&add_btn);

        let stack = gtk::Stack::new();
        let continue_list = episode_list();
        let queue_list = episode_list();
        let new_list = episode_list();
        let shows_list = episode_list();
        let downloads_list = episode_list();
        stack.add_named(&view_pane(&continue_list, VIEWS[0].3), Some("continue"));
        stack.add_named(&view_pane(&queue_list, VIEWS[1].3), Some("queue"));
        stack.add_named(&view_pane(&new_list, VIEWS[2].3), Some("new"));
        stack.add_named(&view_pane(&shows_list, VIEWS[3].3), Some("shows"));
        stack.add_named(&view_pane(&downloads_list, VIEWS[4].3), Some("downloads"));
        stack.set_visible_child_name("continue");

        let content_toolbar = adw::ToolbarView::new();
        content_toolbar.add_top_bar(&header);
        content_toolbar.set_content(Some(&stack));
        let root_page = adw::NavigationPage::builder()
            .title("Continue")
            .tag("library")
            .child(&content_toolbar)
            .build();
        let nav = adw::NavigationView::new();
        nav.add(&root_page);

        let content_page = adw::NavigationPage::new(&nav, "Library");
        split.set_content(Some(&content_page));

        let bar = player_bar();
        let shell = gtk::Box::new(gtk::Orientation::Vertical, 0);
        shell.append(&split);
        split.set_vexpand(true);
        shell.append(&bar.root);
        toast.set_child(Some(&shell));

        let win = adw::ApplicationWindow::builder()
            .application(app)
            .title("Lytt")
            .default_width(width)
            .default_height(height)
            .content(&toast)
            .build();
        win.set_size_request(360, 294);
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            600.0,
            adw::LengthUnit::Px,
        ));
        let collapsed = true.to_value();
        breakpoint.add_setter(&split, "collapsed", Some(&collapsed));
        // On a phone the thin progress line already shows where you are; give
        // the episode title the room instead of the position label.
        let hidden = false.to_value();
        breakpoint.add_setter(&bar.position, "visible", Some(&hidden));
        win.add_breakpoint(breakpoint);

        let this = Rc::new(Self {
            app: app.clone(),
            win,
            toast,
            split,
            nav,
            stack,
            content_title,
            sidebar,
            continue_list,
            queue_list,
            new_list,
            shows_list,
            downloads_list,
            bar_title: bar.title,
            bar_sub: bar.subtitle,
            bar_play: bar.play,
            bar_back: bar.back,
            bar_fwd: bar.forward,
            bar_pos: bar.position,
            bar_cover: bar.cover,
            bar_fallback: bar.fallback,
            bar_scale: bar.scale,
            bar_open: bar.open,
            np_page: RefCell::new(None),
            np: RefCell::new(None),
            art: crate::covers::ArtBoard::with_poke(wake.clone()),
            bound_art: RefCell::new(None),
            large_art: RefCell::new(None),
            blur_key: RefCell::new(None),
            blur_on_b: Cell::new(false),
            blur_gen: Cell::new(0),
            blur_anim: RefCell::new(None),
            search_results: RefCell::new(None),
            subscribe_dialog: RefCell::new(None),
            store,
            player: RefCell::new(None),
            mpris: RefCell::new(None),
            mpris_rx: RefCell::new(mpris_rx),
            work_rx: RefCell::new(work_rx),
            work_tx,
            wake,
            tick_mode: Cell::new(TickMode::Off),
            tick_source: RefCell::new(None),
            in_tick: Cell::new(false),
            tick_break: Cell::new(false),
            sink_release: RefCell::new(None),
            hidden_exit: RefCell::new(None),
            shown_once: Cell::new(false),
            buffering: Cell::new(false),
            play: RefCell::new(PlayState {
                episode: None,
                from_queue: false,
                speed: 1.0,
                sleep_at_end: false,
                sleep_until: None,
                last_flush: Instant::now(),
                scrub_until: Instant::now(),
                shown_position: 0,
            }),
            hits: RefCell::new(Vec::new()),
            inhibit: Inhibit::new(app),
            capture: Cell::new(capture),
            downloading: RefCell::new(std::collections::HashSet::new()),
            me: RefCell::new(Weak::new()),
            trace,
            startup_done: Cell::new(false),
            first_frame_seen: Cell::new(false),
            paint_armed: Cell::new(false),
            views_filled: Cell::new(0),
            views_dirty: Cell::new(0),
            new_limit: Cell::new(NEW_LIST_PAGE),
            deferred_art: RefCell::new(Vec::new()),
            show_page: RefCell::new(None),
            refreshing: RefCell::new(std::collections::HashSet::new()),
            refresh_errors: RefCell::new(std::collections::HashMap::new()),
        });
        *this.me.borrow_mut() = Rc::downgrade(&this);
        this.wire(refresh_btn, add_btn);
        this.reload_lists();
        this.refresh_skip_labels();
        if capture {
            let _ = this.store.seed_demo();
            this.reload_lists();
            // No audio pipeline: the screenshot only needs the saved row.
            this.show_saved_episode(false);
            this.schedule_capture(width, height);
        } else {
            this.install_signals();
        }
        // Connect before present so the map handler sees the first paint.
        this.arm_first_frame();
        let visible = this.clone();
        this.win
            .connect_visible_notify(move |_| visible.on_shell_changed());
        let suspended = this.clone();
        this.win
            .connect_suspended_notify(move |_| suspended.on_shell_changed());
        this.trace.mark("window");
        this.win.present();
        this.attach_wake(wake_read);
        let theme = this.clone();
        adw::StyleManager::default().connect_dark_notify(move |_| {
            *theme.blur_key.borrow_mut() = None;
            theme.maybe_render_blur();
        });
        this
    }

    /// First frame via the frame clock. If the clock never appears, idle runs
    /// the same path so `LYTT_EXIT_AFTER_FIRST_FRAME` cannot hang.
    fn arm_first_frame(&self) {
        let this = self.rc();
        let win = this.win.clone();
        win.connect_map(move |win| {
            // present() can run before the window is mapped. The hidden-exit
            // timer must not start in that gap.
            this.shown_once.set(true);
            if this.first_frame_seen.get() {
                return;
            }
            if let Some(clock) = win.frame_clock() {
                this.watch_paint(&clock);
            } else {
                let this = this.clone();
                glib::idle_add_local_once(move || {
                    if !this.first_frame_seen.get() {
                        this.on_first_frame();
                    }
                });
            }
        });
    }

    fn watch_paint(&self, clock: &gtk::gdk::FrameClock) {
        if self.paint_armed.replace(true) {
            return;
        }
        let this = self.rc();
        let id_slot: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::new(RefCell::new(None));
        let slot = id_slot.clone();
        let id = clock.connect_after_paint(move |_| {
            if this.first_frame_seen.get() {
                return;
            }
            if let Some(id) = slot.borrow_mut().take() {
                if let Some(clock) = this.win.frame_clock() {
                    clock.disconnect(id);
                }
            }
            this.on_first_frame();
        });
        *id_slot.borrow_mut() = Some(id);
    }

    fn on_first_frame(&self) {
        if self.first_frame_seen.replace(true) {
            return;
        }
        self.trace.mark("first-frame");
        if crate::startup::exit_after_first_frame() {
            self.app.quit();
            return;
        }
        let this = self.rc();
        glib::idle_add_local_once(move || this.deferred_init());
    }

    fn deferred_init(&self) {
        if self.startup_done.replace(true) {
            return;
        }
        self.flush_deferred_art();
        if !self.capture.get() {
            let _ = self.ensure_player();
            self.start_mpris();
            // A download killed half-way leaves only a .part file; drop it.
            net::remove_partials(&lytt::paths::downloads_dir());
            // Restored paused, after the first frame so GStreamer is not on
            // the path that paints the window.
            self.show_saved_episode(true);
        }
        self.trace.mark("deferred");
    }

    fn flush_deferred_art(&self) {
        let pending = std::mem::take(&mut *self.deferred_art.borrow_mut());
        for item in pending {
            self.art.request(
                &item.picture,
                &item.placeholder,
                item.url.as_deref(),
                item.edge,
            );
        }
    }

    fn request_row_art(
        &self,
        picture: &gtk::Picture,
        placeholder: &gtk::Image,
        url: Option<&str>,
        edge: u32,
        index: usize,
    ) {
        if self.startup_done.get() || index < EAGER_ART_ROWS {
            self.art.request(picture, placeholder, url, edge);
        } else {
            self.deferred_art.borrow_mut().push(PendingArt {
                picture: picture.clone(),
                placeholder: placeholder.clone(),
                url: url.map(str::to_string),
                edge,
            });
        }
    }

    fn ensure_player(&self) -> bool {
        if self.player.borrow().is_some() {
            return true;
        }
        let pref = if self.capture.get() {
            SinkPref::Fake
        } else {
            SinkPref::Auto
        };
        match Player::with_wake(pref, self.wake.clone()) {
            Ok(player) => {
                *self.player.borrow_mut() = Some(player);
                true
            }
            Err(err) => {
                eprintln!("lytt: audio: {err}");
                match Player::with_wake(SinkPref::Fake, self.wake.clone()) {
                    Ok(player) => {
                        *self.player.borrow_mut() = Some(player);
                        true
                    }
                    Err(err) => {
                        eprintln!("lytt: audio: {err}");
                        false
                    }
                }
            }
        }
    }

    fn start_mpris(&self) {
        if self.capture.get() || self.mpris.borrow().is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        *self.mpris_rx.borrow_mut() = rx;
        // No session bus is normal in a headless benchmark. Stay quiet.
        if let Ok(mpris) = mpris::Mpris::start(tx, self.wake.clone()) {
            *self.mpris.borrow_mut() = Some(mpris);
        }
    }

    fn audio_playing(&self) -> bool {
        self.player
            .borrow()
            .as_ref()
            .is_some_and(|player| player.is_playing())
    }

    fn audio_has_media(&self) -> bool {
        self.player
            .borrow()
            .as_ref()
            .is_some_and(|player| player.has_media())
    }

    fn audio_position_ms(&self) -> i64 {
        self.player
            .borrow()
            .as_ref()
            .map(|player| player.position_ms())
            .unwrap_or(0)
    }

    fn audio_duration_ms(&self) -> Option<i64> {
        self.player
            .borrow()
            .as_ref()
            .and_then(|player| player.duration_ms())
    }

    fn audio_poll(&self) -> Vec<Event> {
        self.player
            .borrow()
            .as_ref()
            .map(|player| player.poll())
            .unwrap_or_default()
    }

    fn audio_open(&self, uri: &str) -> std::result::Result<(), String> {
        if !self.ensure_player() {
            return Err("audio is unavailable".into());
        }
        let player = self.player.borrow();
        let Some(player) = player.as_ref() else {
            return Err("audio is unavailable".into());
        };
        player.open(uri)
    }

    fn audio_play(&self) {
        if let Some(player) = self.player.borrow().as_ref() {
            player.play();
        }
        self.arm_start_check();
    }

    /// If audio has not started some seconds after play, and the stream is
    /// not buffering, say so and stop showing a pause button. Without this a
    /// sink that never connects left the UI "playing" at a frozen position.
    fn arm_start_check(&self) {
        if self.capture.get() {
            return;
        }
        let this = self.rc();
        glib::timeout_add_local_once(PLAY_START_TIMEOUT, move || {
            let stalled = this
                .player
                .borrow()
                .as_ref()
                .is_some_and(|player| player.stalled());
            if !stalled || this.buffering.get() {
                return;
            }
            if let Some(player) = this.player.borrow().as_ref() {
                player.release_device();
            }
            this.toast(
                "Playback did not start. Check the network and sound output, then try again.",
            );
            this.after_playback_failure();
        });
    }

    fn after_playback_failure(&self) {
        self.buffering.set(false);
        self.flush_position();
        self.sync_inhibit();
        self.refresh_chrome();
        self.publish_mpris(false);
    }

    fn audio_pause(&self) {
        if let Some(player) = self.player.borrow().as_ref() {
            player.pause();
        }
    }

    fn audio_seek(&self, ms: i64) {
        if let Some(player) = self.player.borrow().as_ref() {
            player.seek_ms(ms);
        }
    }

    fn audio_queue_seek(&self, ms: i64) {
        if let Some(player) = self.player.borrow().as_ref() {
            player.queue_seek(ms);
        }
    }

    fn audio_set_rate(&self, rate: f64) {
        if let Some(player) = self.player.borrow().as_ref() {
            player.set_rate(rate);
        }
    }

    fn audio_release_device(&self) {
        if let Some(player) = self.player.borrow().as_ref() {
            player.release_device();
        }
        self.buffering.set(false);
    }

    fn np(&self) -> Option<NowPlaying> {
        self.np.borrow().clone()
    }

    fn set_np_sleep(&self, text: &str) {
        if let Some(np) = self.np() {
            np.sleep.set_label(text);
        }
    }

    fn rc(&self) -> Rc<Self> {
        self.me.borrow().upgrade().expect("window")
    }

    pub fn flush_position(&self) {
        let Some(id) = self
            .play
            .borrow()
            .episode
            .as_ref()
            .map(|episode| episode.id)
        else {
            return;
        };
        let position = self.current_position();
        let from_queue = self.play.borrow().from_queue;
        let speed = self.play.borrow().speed;
        let _ = self.store.save_position(id, position, from_queue, speed);
        let mut play = self.play.borrow_mut();
        play.shown_position = position;
        if let Some(episode) = play.episode.as_mut() {
            episode.position_ms = position;
        }
        play.last_flush = Instant::now();
    }

    fn wire(&self, refresh_btn: gtk::Button, add_btn: gtk::Button) {
        let this = self.rc();
        let narrow = self.rc();
        // Episode rows put their secondary actions in a menu when the split
        // view is collapsed (phone width), so titles are not cut off.
        self.split
            .connect_collapsed_notify(move |_| narrow.reload_lists());
        self.sidebar.connect_row_selected(move |_, row| {
            if let Some(row) = row {
                this.show_view(&row.widget_name());
            }
        });
        self.sidebar
            .select_row(self.sidebar.row_at_index(0).as_ref());

        let this = self.rc();
        refresh_btn.connect_clicked(move |_| this.refresh_all());
        let this = self.rc();
        add_btn.connect_clicked(move |_| this.present_subscribe());

        self.bind_list(&self.continue_list, RowKind::Library);
        self.bind_list(&self.queue_list, RowKind::Queue);
        self.bind_list(&self.new_list, RowKind::Library);
        self.bind_list(&self.downloads_list, RowKind::Downloads);
        let this = self.rc();
        self.shows_list.connect_row_activated(move |_, row| {
            if let Some(id) = row
                .widget_name()
                .strip_prefix('s')
                .and_then(|s| s.parse().ok())
            {
                this.open_show(id);
            }
        });

        let this = self.rc();
        self.bar_play.connect_clicked(move |_| this.toggle_play());
        let this = self.rc();
        self.bar_back
            .connect_clicked(move |_| this.skip(-this.store.skip_back_ms()));
        let this = self.rc();
        self.bar_fwd
            .connect_clicked(move |_| this.skip(this.store.skip_forward_ms()));

        let this = self.rc();
        self.bar_open
            .connect_clicked(move |_| this.open_now_playing());

        let this = self.rc();
        self.bar_scale.connect_change_value(move |_, _, value| {
            this.play.borrow_mut().scrub_until = Instant::now() + Duration::from_millis(400);
            this.seek_to(value as i64);
            glib::Propagation::Proceed
        });

        self.add_actions();
        let this = self.rc();
        self.win.connect_close_request(move |win| {
            this.flush_position();
            if this.audio_playing() {
                win.set_hide_on_close(true);
            } else {
                this.inhibit.set_playing(false);
                win.set_hide_on_close(false);
            }
            glib::Propagation::Proceed
        });

        let key = gtk::EventControllerKey::new();
        let this = self.rc();
        key.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::space {
                this.toggle_play();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.win.add_controller(key);
    }

    fn wire_now_playing(&self, np: &NowPlaying) {
        let this = self.rc();
        np.play.connect_clicked(move |_| this.toggle_play());
        let this = self.rc();
        np.back
            .connect_clicked(move |_| this.skip(-this.store.skip_back_ms()));
        let this = self.rc();
        np.forward
            .connect_clicked(move |_| this.skip(this.store.skip_forward_ms()));
        let this = self.rc();
        np.scale.connect_change_value(move |_, _, value| {
            this.play.borrow_mut().scrub_until = Instant::now() + Duration::from_millis(400);
            this.seek_to(value as i64);
            glib::Propagation::Proceed
        });
        let this = self.rc();
        np.speed.connect_clicked(move |btn| this.speed_menu(btn));
        let this = self.rc();
        np.sleep.connect_clicked(move |btn| this.sleep_menu(btn));
        let this = self.rc();
        np.chapters.connect_row_activated(move |_, row| {
            if let Ok(ms) = row.widget_name().parse::<i64>() {
                this.seek_to(ms);
            }
        });
    }

    fn ensure_now_playing(&self) {
        if self.np.borrow().is_some() {
            return;
        }
        let (page, np) = now_playing_page();
        self.wire_now_playing(&np);
        *self.np.borrow_mut() = Some(np);
        *self.np_page.borrow_mut() = Some(page);
        self.refresh_skip_labels();
        self.refresh_chrome();
        self.fill_chapters();
    }

    fn present_subscribe(&self) {
        self.ensure_subscribe();
        if let Some(dialog) = self.subscribe_dialog.borrow().clone() {
            dialog.present(Some(&self.win));
        }
    }

    fn ensure_subscribe(&self) {
        if self.subscribe_dialog.borrow().is_some() {
            return;
        }
        let (dialog, results) = build_subscribe_dialog();
        let this = self.rc();
        results.connect_row_activated(move |_, row| {
            let index = row.index() as usize;
            if let Some(hit) = this.hits.borrow().get(index).cloned() {
                this.subscribe_feed(&hit.feed_url, &hit.name, &hit.artwork);
            }
        });
        if let Some(child) = dialog.child() {
            let this = self.rc();
            if let Some(button) = find_named(&child, "subscribe").and_downcast::<gtk::Button>() {
                let this = this.clone();
                button.connect_clicked(move |_| {
                    let url = this
                        .subscribe_dialog
                        .borrow()
                        .as_ref()
                        .and_then(|dialog| dialog.child())
                        .as_ref()
                        .and_then(|widget| find_named(widget, "feed-url"))
                        .and_downcast::<gtk::Entry>()
                        .map(|entry| entry.text().to_string())
                        .unwrap_or_default();
                    this.subscribe_feed(&url, "", "");
                });
            }
            if let Some(entry) = find_named(&child, "feed-url").and_downcast::<gtk::Entry>() {
                // Enter in the URL field subscribes, like the button.
                let this = self.rc();
                entry.connect_activate(move |entry| {
                    let url = entry.text().to_string();
                    this.subscribe_feed(&url, "", "");
                });
            }
            if let Some(button) = find_named(&child, "itunes-go").and_downcast::<gtk::Button>() {
                let this = self.rc();
                button.connect_clicked(move |_| this.search_itunes());
            }
            if let Some(entry) =
                find_named(&child, "itunes-search").and_downcast::<gtk::SearchEntry>()
            {
                let this = self.rc();
                entry.connect_activate(move |_| this.search_itunes());
            }
        }
        *self.search_results.borrow_mut() = Some(results);
        *self.subscribe_dialog.borrow_mut() = Some(dialog);
    }

    fn add_actions(&self) {
        self.action("preferences", |this| this.preferences());
        self.action("import-opml", |this| this.import_opml());
        self.action("export-opml", |this| this.export_opml());
        self.action("shortcuts", |this| this.shortcuts());
        self.action("about", |this| this.about());
        self.action("refresh", |this| this.refresh_all());
        self.action("subscribe", |this| {
            this.present_subscribe();
        });
        let this = self.rc();
        let quit = gio::SimpleAction::new("quit", None);
        quit.connect_activate(move |_, _| {
            this.flush_position();
            this.inhibit.set_playing(false);
            this.app.quit();
        });
        self.win.add_action(&quit);
        self.app.set_accels_for_action("win.quit", &["<Control>q"]);
        self.app
            .set_accels_for_action("win.preferences", &["<Control>comma"]);
        self.app
            .set_accels_for_action("win.refresh", &["<Control>r"]);
    }

    fn action(&self, name: &str, f: impl Fn(&Rc<Self>) + 'static) {
        let this = self.rc();
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(move |_, _| f(&this));
        self.win.add_action(&action);
    }

    fn install_signals(&self) {
        for signal in [libc_sigint(), libc_sigterm()] {
            let weak = Rc::downgrade(&self.rc());
            // The returned id does not disarm the handler when dropped.
            glib::unix_signal_add_local(signal, move || {
                if let Some(window) = weak.upgrade() {
                    window.flush_position();
                    window.inhibit.set_playing(false);
                    window.app.quit();
                }
                glib::ControlFlow::Break
            });
        }
    }

    fn show_view(&self, name: &str) {
        if self.stack.visible_child_name().as_deref() != Some(name) {
            self.stack.set_visible_child_name(name);
        }
        if let Some((_, title, _, _)) = VIEWS.iter().find(|view| view.0 == name) {
            self.content_title.set_text(title);
        }
        self.split.set_show_content(true);
        self.ensure_view(name);
    }

    fn view_bit(name: &str) -> Option<u8> {
        match name {
            "continue" => Some(VIEW_CONTINUE),
            "queue" => Some(VIEW_QUEUE),
            "new" => Some(VIEW_NEW),
            "shows" => Some(VIEW_SHOWS),
            "downloads" => Some(VIEW_DOWNLOADS),
            _ => None,
        }
    }

    fn ensure_view(&self, name: &str) {
        let Some(bit) = Self::view_bit(name) else {
            return;
        };
        let filled = self.views_filled.get();
        let dirty = self.views_dirty.get();
        if filled & bit == 0 || dirty & bit != 0 {
            self.fill_view(bit);
            self.views_filled.set(filled | bit);
            self.views_dirty.set(dirty & !bit);
        }
    }

    fn fill_view(&self, bit: u8) {
        match bit {
            VIEW_CONTINUE => self.fill_episode_list(
                &self.continue_list,
                &self.store.continue_list().unwrap_or_default(),
                RowKind::Library,
            ),
            VIEW_QUEUE => self.fill_episode_list(
                &self.queue_list,
                &self.store.queue().unwrap_or_default(),
                RowKind::Queue,
            ),
            VIEW_NEW => self.fill_new(),
            VIEW_SHOWS => self.fill_shows(),
            VIEW_DOWNLOADS => self.fill_episode_list(
                &self.downloads_list,
                &self.store.downloads().unwrap_or_default(),
                RowKind::Downloads,
            ),
            _ => {}
        }
    }

    fn fill_new(&self) {
        let limit = self.new_limit.get().max(0);
        let (episodes, more) = self
            .store
            .new_list_limited(limit)
            .unwrap_or_else(|_| (Vec::new(), false));
        self.fill_episode_list(&self.new_list, &episodes, RowKind::Library);
        if more {
            self.new_list.append(&show_more_row());
            set_empty(&self.new_list, false);
        }
    }

    fn bind_list(&self, list: &gtk::ListBox, kind: RowKind) {
        let this = self.rc();
        list.connect_row_activated(move |_, row| {
            let name = row.widget_name();
            if name == "show-more" {
                this.new_limit
                    .set(this.new_limit.get().saturating_add(NEW_LIST_PAGE));
                this.fill_new();
                return;
            }
            if let Ok(id) = name.parse::<i64>() {
                this.play_id(id, kind == RowKind::Queue, true);
            }
        });
    }

    fn reload_lists(&self) {
        let visible = self
            .stack
            .visible_child_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| "continue".into());
        let bit = Self::view_bit(&visible).unwrap_or(VIEW_CONTINUE);
        self.fill_view(bit);
        let filled = self.views_filled.get() | bit;
        self.views_filled.set(filled);
        self.views_dirty
            .set((self.views_dirty.get() & !bit) | (filled & !bit));
    }

    fn fill_episode_list(&self, list: &gtk::ListBox, episodes: &[Episode], kind: RowKind) {
        clear(list);
        for (index, episode) in episodes.iter().enumerate() {
            list.append(&self.episode_row(episode, kind, index));
        }
        set_empty(list, episodes.is_empty());
    }

    fn fill_shows(&self) {
        let shows = self.store.shows().unwrap_or_default();
        clear(&self.shows_list);
        for (index, show) in shows.iter().enumerate() {
            self.shows_list.append(&self.show_row(show, index));
        }
        set_empty(&self.shows_list, shows.is_empty());
    }

    fn episode_row(&self, episode: &Episode, kind: RowKind, index: usize) -> gtk::ListBoxRow {
        let row = gtk::ListBoxRow::new();
        row.set_widget_name(&episode.id.to_string());
        let playing = self.play.borrow().episode.as_ref().map(|item| item.id) == Some(episode.id);
        if playing {
            row.add_css_class("episode-playing");
        }
        let outer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        outer.set_margin_top(6);
        outer.set_margin_bottom(6);
        outer.set_margin_start(8);
        outer.set_margin_end(6);
        let mark = gtk::Box::new(gtk::Orientation::Vertical, 0);
        mark.add_css_class("playing-mark");
        mark.set_size_request(4, 24);
        mark.set_valign(gtk::Align::Center);
        outer.append(&mark);
        let cover = crate::covers::thumb_cover();
        let url = art::choose_art_url(&episode.image_url, &episode.show_image_url);
        self.request_row_art(
            &cover.picture,
            &cover.placeholder,
            url,
            art::THUMB_PX,
            index,
        );
        outer.append(&cover.root);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let title = gtk::Label::new(Some(&episode.title));
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_halign(gtk::Align::Start);
        title.set_xalign(0.0);
        let subtitle = gtk::Label::new(Some(&episode_subtitle(episode)));
        subtitle.add_css_class("dim-label");
        subtitle.add_css_class("caption");
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);
        subtitle.set_halign(gtk::Align::Start);
        text.append(&title);
        text.append(&subtitle);
        outer.append(&text);
        let id = episode.id;
        let play = icon_button("media-playback-start-symbolic", "Play");
        let this = self.rc();
        let from_queue = kind == RowKind::Queue;
        play.connect_clicked(move |_| this.play_id(id, from_queue, true));
        outer.append(&play);
        let mut actions: Vec<RowAction<'_>> = Vec::new();
        match kind {
            RowKind::Queue => {
                let this = self.rc();
                actions.push((
                    "go-up-symbolic",
                    "Move earlier",
                    Box::new(move || this.move_queue(id, -1)),
                ));
                let this = self.rc();
                actions.push((
                    "go-down-symbolic",
                    "Move later",
                    Box::new(move || this.move_queue(id, 1)),
                ));
                let this = self.rc();
                actions.push((
                    "list-remove-symbolic",
                    "Remove from queue",
                    Box::new(move || {
                        let _ = this.store.queue_remove(id);
                        this.reload_lists();
                    }),
                ));
            }
            RowKind::Downloads => {
                let this = self.rc();
                actions.push((
                    "user-trash-symbolic",
                    "Remove download",
                    Box::new(move || this.remove_download(id)),
                ));
            }
            RowKind::Library => {
                let this = self.rc();
                actions.push((
                    "list-add-symbolic",
                    "Add to queue",
                    Box::new(move || this.queue_add(id, false)),
                ));
                let this = self.rc();
                actions.push((
                    "media-playlist-consecutive-symbolic",
                    "Play next",
                    Box::new(move || this.queue_add(id, true)),
                ));
                if episode.local_path.is_none() {
                    let this = self.rc();
                    actions.push((
                        "folder-download-symbolic",
                        "Download",
                        Box::new(move || this.download(id)),
                    ));
                }
            }
        }
        if self.split.is_collapsed() && actions.len() > 1 {
            outer.append(&row_menu(actions));
        } else {
            for (icon, label, act) in actions {
                let button = icon_button(icon, label);
                button.connect_clicked(move |_| act());
                outer.append(&button);
            }
        }
        row.set_child(Some(&outer));
        let notes = model::plain_text(&episode.description);
        // Show notes can be pages long; a tooltip is a preview.
        let mut preview: String = notes.chars().take(280).collect();
        if preview.len() < notes.len() {
            preview.push('…');
        }
        row.set_tooltip_text(Some(&preview));
        row
    }

    fn play_id(&self, id: i64, from_queue: bool, autoplay: bool) {
        let Ok(Some(episode)) = self.store.episode(id) else {
            return;
        };
        self.load_episode(episode, from_queue, autoplay);
    }

    fn load_episode(&self, mut episode: Episode, from_queue: bool, autoplay: bool) {
        let speed = self.play.borrow().speed;
        // A played or finished episode starts again from 0 instead of ending
        // at once.
        let start =
            playback::resume_position(episode.position_ms, episode.duration_ms, episode.played);
        if start != episode.position_ms {
            episode.position_ms = start;
            let _ = self
                .store
                .save_position(episode.id, start, from_queue, speed);
        }
        {
            let mut play = self.play.borrow_mut();
            play.episode = Some(episode.clone());
            play.from_queue = from_queue;
            play.shown_position = episode.position_ms;
            play.last_flush = Instant::now();
        }
        let _ = self
            .store
            .record(episode.id, Transport::Play, from_queue, speed);
        let uri = model::media_uri(&episode);
        let skip_stream = self.capture.get() && uri.starts_with("http");
        if !skip_stream {
            if let Err(err) = self.audio_open(&uri) {
                self.toast(&err);
            } else {
                self.audio_set_rate(speed);
                if episode.position_ms > 0 {
                    self.audio_queue_seek(episode.position_ms);
                }
            }
        }
        self.attach_local_chapters(&episode);
        if !episode.chapters_url.is_empty() && !self.capture.get() {
            self.fetch_remote_chapters(episode.id, episode.chapters_url.clone());
        }
        if autoplay && !skip_stream && self.audio_has_media() {
            self.audio_play();
            self.maybe_keep_stream();
        }
        self.sync_inhibit();
        self.refresh_chrome();
        self.publish_mpris(false);
        self.reload_lists();
    }

    fn show_saved_episode(&self, open_player: bool) {
        let Ok(now) = self.store.now_playing() else {
            return;
        };
        let Some(id) = now.episode_id else {
            return;
        };
        let Ok(Some(episode)) = self.store.episode(id) else {
            return;
        };
        self.play.borrow_mut().speed = playback::clamp_speed(now.speed);
        if open_player {
            // Restored paused. record(Play) only stores which episode is current.
            let speed = self.play.borrow().speed;
            self.load_episode(episode, now.from_queue, false);
            self.audio_set_rate(speed);
            self.audio_pause();
            self.sync_inhibit();
        } else {
            self.play.borrow_mut().episode = Some(episode.clone());
            self.play.borrow_mut().from_queue = now.from_queue;
            self.play.borrow_mut().shown_position = episode.position_ms;
            self.refresh_chrome();
            self.fill_chapters();
            self.reload_lists();
        }
    }

    fn toggle_play(&self) {
        if self.play.borrow().episode.is_none() {
            self.toast("Choose an episode first");
            return;
        }
        if self.audio_playing() {
            self.user_pause();
        } else if self.audio_has_media() {
            let position = self.current_position();
            let duration = self
                .play
                .borrow()
                .episode
                .as_ref()
                .and_then(|e| e.duration_ms);
            if position > 0 && playback::resume_position(position, duration, false) == 0 {
                // Paused at the end (for example after the last episode
                // finished): start over instead of ending at once.
                self.seek_to(0);
            }
            self.audio_play();
            self.maybe_keep_stream();
            if let Some(episode) = self.play.borrow().episode.clone() {
                let from_queue = self.play.borrow().from_queue;
                let speed = self.play.borrow().speed;
                let _ = self
                    .store
                    .record(episode.id, Transport::Play, from_queue, speed);
            }
            self.sync_inhibit();
            self.refresh_chrome();
            self.publish_mpris(false);
        } else {
            // Copy out first: the `if let` scrutinee's borrow would live
            // through the body, and load_episode borrows `play` mutably.
            // This path runs whenever the pipeline was released (5 minutes
            // on pause, or after a playback error) and used to panic.
            let saved = {
                let play = self.play.borrow();
                play.episode
                    .clone()
                    .map(|episode| (episode, play.from_queue))
            };
            if let Some((episode, from_queue)) = saved {
                self.load_episode(episode, from_queue, true);
            }
        }
    }

    fn user_pause(&self) {
        self.audio_pause();
        self.flush_position();
        self.sync_inhibit();
        self.refresh_chrome();
        self.publish_mpris(false);
        // Do not quit when hidden: the lock screen, the car or a headset may
        // press play again. A one-shot exits after HIDDEN_PAUSED_EXIT instead.
    }

    fn user_stop(&self) {
        self.audio_pause();
        self.seek_to(0);
        self.sync_inhibit();
    }

    fn seek_to(&self, ms: i64) {
        let Some(episode) = self.play.borrow().episode.clone() else {
            return;
        };
        let ms = ms.max(0);
        if self.audio_has_media() {
            self.audio_seek(ms);
        }
        {
            let mut play = self.play.borrow_mut();
            play.shown_position = ms;
            if let Some(current) = play.episode.as_mut() {
                current.position_ms = ms;
            }
            play.last_flush = Instant::now();
        }
        let from_queue = self.play.borrow().from_queue;
        let speed = self.play.borrow().speed;
        let _ = self.store.save_position(episode.id, ms, from_queue, speed);
        self.refresh_chrome();
        self.publish_mpris(true);
    }

    fn skip(&self, delta_ms: i64) {
        self.seek_to(self.current_position().saturating_add(delta_ms));
    }

    fn set_speed(&self, speed: f64) {
        let speed = playback::clamp_speed(speed);
        self.play.borrow_mut().speed = speed;
        self.audio_set_rate(speed);
        if let Some(np) = self.np() {
            np.speed.set_label(&speed_label(speed));
        }
        self.flush_position();
        self.refresh_chrome();
        self.publish_mpris(false);
    }

    fn current_position(&self) -> i64 {
        if self.audio_has_media() && !self.capture.get() {
            self.audio_position_ms()
        } else {
            self.play.borrow().shown_position
        }
    }

    /// The window is on screen. Suspended (Phosh covers the app) counts as hidden
    /// for painting, but not for the 30 minute quit, which still uses `is_visible`.
    fn chrome_visible(&self) -> bool {
        self.win.is_visible() && self.win.is_mapped() && !self.win.is_suspended()
    }

    fn now_playing_showing(&self) -> bool {
        self.nav
            .visible_page()
            .and_then(|page| page.tag())
            .as_deref()
            == Some("now-playing")
    }

    fn on_shell_changed(&self) {
        self.sync_runtime();
        if self.chrome_visible() {
            self.refresh_chrome();
        }
    }

    fn attach_wake(&self, read: UnixStream) {
        let fd = read.as_raw_fd();
        let incoming = Rc::new(RefCell::new(read));
        let this = self.rc();
        // `SourceId` does not remove the watch on drop. The closure owns the
        // read end, so the descriptor stays open for the process.
        glib::unix_fd_add_local(
            fd,
            glib::IOCondition::IN | glib::IOCondition::HUP,
            move |_fd, _cond| {
                let mut buf = [0u8; 256];
                loop {
                    match incoming.borrow_mut().read(&mut buf) {
                        Ok(0) => return glib::ControlFlow::Break,
                        Ok(_) => continue,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => return glib::ControlFlow::Break,
                    }
                }
                this.on_wake();
                glib::ControlFlow::Continue
            },
        );
        // Covers requested while the window was built may already be queued.
        self.on_wake();
    }

    fn on_wake(&self) {
        self.drain_work();
        self.drain_mpris();
        self.drain_art();
        if !self.capture.get() {
            self.apply_player_events();
        }
    }

    fn apply_player_events(&self) {
        let events = self.audio_poll();
        let mut inhibit_changed = false;
        for event in events {
            match event {
                Event::Eos => self.on_eos(),
                Event::Error(err) => {
                    // The player has already dropped the failed pipeline.
                    self.toast(&err);
                    self.after_playback_failure();
                    inhibit_changed = false;
                }
                Event::Duration(ms) => self.note_duration(ms),
                Event::Buffering(percent) => {
                    let buffering = percent < 100;
                    if self.buffering.replace(buffering) != buffering {
                        inhibit_changed = true;
                    }
                }
            }
        }
        if inhibit_changed {
            self.sync_inhibit();
        }
    }

    fn sync_inhibit(&self) {
        let playing = self.audio_playing();
        if !playing {
            self.buffering.set(false);
        }
        let hold = playback::should_inhibit(playing, self.buffering.get());
        self.inhibit.set_playing(hold);
        // Hide-on-close follows the intent to keep playing, including while
        // the stream is buffering.
        self.win.set_hide_on_close(playing);
        self.sync_runtime();
    }

    /// Timers exist only while something is in progress. Nothing here polls
    /// when the queue is idle and audio is paused.
    fn sync_runtime(&self) {
        self.sync_ticks();
        self.sync_sink_release();
        self.sync_hidden_exit();
    }

    fn sync_ticks(&self) {
        let mode = if self.capture.get() || !self.audio_playing() {
            TickMode::Off
        } else if self.chrome_visible() {
            TickMode::Ui
        } else {
            TickMode::Flush
        };
        if self.tick_mode.get() == mode {
            return;
        }
        self.tick_mode.set(mode);
        self.disarm_tick();
        let this = self.rc();
        let id = match mode {
            TickMode::Off => return,
            TickMode::Ui => {
                glib::timeout_add_local(Duration::from_millis(500), move || this.on_play_tick(true))
            }
            TickMode::Flush => glib::timeout_add_local(playback::POSITION_FLUSH_EVERY, move || {
                this.on_play_tick(false)
            }),
        };
        *self.tick_source.borrow_mut() = Some(id);
    }

    /// Drop the play tick. From inside the tick, glib destroys it when the
    /// callback returns `Break`. From anywhere else, `SourceId::remove` does.
    fn disarm_tick(&self) {
        let Some(id) = self.tick_source.borrow_mut().take() else {
            return;
        };
        if self.in_tick.get() {
            self.tick_break.set(true);
        } else {
            id.remove();
        }
    }

    fn on_play_tick(&self, paint: bool) -> glib::ControlFlow {
        self.in_tick.set(true);
        self.tick_break.set(false);
        self.apply_player_events();
        if self.audio_playing() {
            let position = self.audio_position_ms();
            self.play.borrow_mut().shown_position = position;
            if let Some(duration) = self.audio_duration_ms() {
                self.note_duration(duration);
            }
            if self.play.borrow().last_flush.elapsed() >= playback::POSITION_FLUSH_EVERY {
                self.flush_position();
            }
            let mut slept = false;
            // Copy out: the borrow must end before the body mutates `play`.
            let sleep_until = self.play.borrow().sleep_until;
            if let Some(until) = sleep_until {
                if Instant::now() >= until {
                    self.play.borrow_mut().sleep_until = None;
                    self.set_np_sleep("Sleep");
                    self.toast("Sleep timer");
                    self.user_pause();
                    slept = true;
                }
            }
            if !slept {
                if paint && self.chrome_visible() {
                    self.refresh_chrome();
                }
                self.publish_mpris(false);
            }
        } else {
            self.sync_runtime();
        }
        let stop = self.tick_break.get();
        self.in_tick.set(false);
        if stop {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    }

    fn sync_sink_release(&self) {
        let hold_device = !self.capture.get() && !self.audio_playing() && self.audio_has_media();
        if !hold_device {
            cancel_source(&self.sink_release);
            return;
        }
        if self.sink_release.borrow().is_some() {
            return;
        }
        let this = self.rc();
        let id = glib::timeout_add_local_once(playback::PAUSED_SINK_RELEASE, move || {
            // Already dispatched. `SourceId::remove` would look the id up again.
            this.sink_release.borrow_mut().take();
            if this.audio_playing() || !this.audio_has_media() {
                return;
            }
            // Position is still queryable until the pipeline goes NULL.
            this.flush_position();
            this.audio_release_device();
            this.sync_inhibit();
        });
        *self.sink_release.borrow_mut() = Some(id);
    }

    /// Hidden and paused for HIDDEN_PAUSED_EXIT: save and exit. Hidden and
    /// playing, or visible: keep running. Not armed before the first map.
    fn sync_hidden_exit(&self) {
        let hidden_paused =
            self.shown_once.get() && !self.win.is_visible() && !self.audio_playing();
        if !hidden_paused {
            cancel_source(&self.hidden_exit);
            return;
        }
        if self.hidden_exit.borrow().is_some() {
            return;
        }
        let this = self.rc();
        let id = glib::timeout_add_local_once(playback::HIDDEN_PAUSED_EXIT, move || {
            this.hidden_exit.borrow_mut().take();
            if this.shown_once.get() && !this.win.is_visible() && !this.audio_playing() {
                this.flush_position();
                this.inhibit.set_playing(false);
                this.app.quit();
            }
        });
        *self.hidden_exit.borrow_mut() = Some(id);
    }

    fn note_duration(&self, ms: i64) {
        let Some(episode) = self.play.borrow().episode.clone() else {
            return;
        };
        let _ = self.store.set_duration(episode.id, ms);
        if let Some(current) = self.play.borrow_mut().episode.as_mut() {
            if current.duration_ms.is_none() || current.duration_ms == Some(0) {
                current.duration_ms = Some(ms);
            }
        }
    }

    fn on_eos(&self) {
        let Some(episode) = self.play.borrow().episode.clone() else {
            return;
        };
        let from_queue = self.play.borrow().from_queue;
        let speed = self.play.borrow().speed;
        let sleep_at_end = self.play.borrow().sleep_at_end;
        let _ = self
            .store
            .record(episode.id, Transport::End, from_queue, speed);
        self.audio_pause();
        self.play.borrow_mut().sleep_at_end = false;
        self.set_np_sleep("Sleep");
        let next = self
            .store
            .complete_and_next(episode.id, from_queue, sleep_at_end)
            .ok()
            .flatten();
        if let Some(id) = next {
            if let Ok(Some(episode)) = self.store.episode(id) {
                self.load_episode(episode, true, true);
                return;
            }
        }
        self.sync_inhibit();
        self.refresh_chrome();
        self.publish_mpris(false);
        self.reload_lists();
        // Stay alive while hidden; see user_pause().
    }

    fn queue_add(&self, id: i64, play_next: bool) {
        let result = if play_next {
            let after = self.play.borrow().episode.as_ref().map(|e| e.id);
            self.store.queue_add_next(id, after)
        } else {
            self.store.queue_add(id)
        };
        match result {
            Ok(()) => self.toast(if play_next {
                "Will play next"
            } else {
                "Added to queue"
            }),
            Err(err) => self.toast(&err),
        }
        self.reload_lists();
    }

    fn move_queue(&self, id: i64, dir: i32) {
        let Ok(mut ids) = self.store.queue_ids() else {
            return;
        };
        let Some(index) = ids.iter().position(|item| *item == id) else {
            return;
        };
        let target = index as i32 + dir;
        if target < 0 || target >= ids.len() as i32 {
            return;
        }
        ids.swap(index, target as usize);
        let _ = self.store.queue_reorder(&ids);
        self.reload_lists();
    }

    fn download(&self, id: i64) {
        self.start_download(id, false);
    }

    /// Download an episode once. `quiet` is the "Save episodes while
    /// streaming" path: no toasts except on success.
    fn start_download(&self, id: i64, quiet: bool) {
        let Ok(Some(episode)) = self.store.episode(id) else {
            return;
        };
        if episode.audio_url.is_empty() {
            if !quiet {
                self.toast("This episode has no audio link");
            }
            return;
        }
        if has_local_file(&episode) {
            return;
        }
        if !self.downloading.borrow_mut().insert(id) {
            if !quiet {
                self.toast("Already downloading");
            }
            return;
        }
        if !quiet {
            self.toast("Downloading…");
        }
        let store = self.store.clone();
        let tx = self.work_tx.clone();
        std::thread::spawn(move || {
            run_download(&store, &tx, &episode, quiet);
            let _ = tx.send(Work::DownloadDone(episode.id));
        });
    }

    /// With "Save episodes while streaming" on, keep a remote stream that is
    /// starting to play. Runs once per episode and never for local files.
    fn maybe_keep_stream(&self) {
        if self.capture.get() {
            return;
        }
        let Some(episode) = self.play.borrow().episode.clone() else {
            return;
        };
        let uri = model::media_uri(&episode);
        let in_flight = self.downloading.borrow().contains(&episode.id);
        if net::should_keep_stream(
            self.store.keep_streams_enabled(),
            &uri,
            has_local_file(&episode),
            in_flight,
        ) {
            self.start_download(episode.id, true);
        }
    }

    fn remove_download(&self, id: i64) {
        if let Ok(Some(episode)) = self.store.episode(id) {
            if let Some(path) = episode.local_path {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = self.store.set_local_path(id, None);
        self.reload_lists();
        self.toast("Download removed");
    }

    fn refresh_all(&self) {
        self.art.clear_failures();
        *self.bound_art.borrow_mut() = None;
        let shows = self.store.shows().unwrap_or_default();
        if shows.is_empty() {
            self.toast("No shows to refresh");
            return;
        }
        self.toast(&format!("Refreshing {} shows", shows.len()));
        for show in shows {
            self.refresh_show(show.id, show.feed_url, show.title);
        }
    }

    fn refresh_show(&self, id: i64, url: String, title: String) {
        if !self.refreshing.borrow_mut().insert(id) {
            return;
        }
        self.update_show_page(id);
        let store = self.store.clone();
        let tx = self.work_tx.clone();
        std::thread::spawn(move || {
            let result = refresh_feed(&store, id, &url);
            let _ = tx.send(Work::ShowRefreshed { id, title, result });
        });
    }

    fn refresh_show_id(&self, id: i64) {
        let Ok(shows) = self.store.shows() else {
            return;
        };
        if let Some(show) = shows.into_iter().find(|show| show.id == id) {
            self.refresh_show(show.id, show.feed_url, show.title);
        }
    }

    fn on_show_refreshed(&self, id: i64, title: &str, result: std::result::Result<usize, String>) {
        self.refreshing.borrow_mut().remove(&id);
        match result {
            Ok(_) => {
                self.refresh_errors.borrow_mut().remove(&id);
            }
            Err(err) => {
                let name = if title.trim().is_empty() {
                    "Feed"
                } else {
                    title
                };
                let toast = adw::Toast::new(&format!("{name}: {err}"));
                toast.set_timeout(8);
                toast.set_button_label(Some("Retry"));
                let this = self.rc();
                toast.connect_button_clicked(move |_| this.refresh_show_id(id));
                self.toast.add_toast(toast);
                self.refresh_errors.borrow_mut().insert(id, err);
            }
        }
        self.update_show_page(id);
    }

    /// Refill the open show page if it is the show `id`.
    fn update_show_page(&self, id: i64) {
        let open = self.show_page.borrow().as_ref().map(|page| page.id);
        if open == Some(id) {
            self.fill_show_page();
        }
    }

    fn fill_show_page(&self) {
        let Some((id, list, status, refresh, limit)) =
            self.show_page.borrow().as_ref().map(|page| {
                (
                    page.id,
                    page.list.clone(),
                    page.status.clone(),
                    page.refresh.clone(),
                    page.limit.get(),
                )
            })
        else {
            return;
        };
        let episodes = self.store.episodes_for_show(id);
        let refreshing = self.refreshing.borrow().contains(&id);
        let error = match &episodes {
            Ok(_) => self.refresh_errors.borrow().get(&id).cloned(),
            Err(err) => Some(err.clone()),
        };
        let episodes = episodes.unwrap_or_default();
        refresh.set_sensitive(!refreshing);
        let state = show_page_state(episodes.len(), refreshing, error.as_deref());
        apply_show_status(&status, &state, &self.rc(), id);
        let shown = episodes.len().min(limit);
        self.fill_episode_list(&list, &episodes[..shown], RowKind::Library);
        if shown < episodes.len() {
            list.append(&show_more_row());
            set_empty(&list, false);
        }
    }

    fn subscribe_feed(&self, url: &str, title: &str, image: &str) {
        let url = url.trim();
        if url.is_empty() {
            self.toast("Enter a feed URL");
            return;
        }
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            self.toast("Feed URL must start with http:// or https://");
            return;
        }
        match self.store.subscribe_with_art(url, title, image) {
            Ok(id) => {
                self.toast("Subscribed. Fetching episodes…");
                self.refresh_show(id, url.to_string(), title.to_string());
                self.reload_lists();
                self.show_view("shows");
                if let Some(dialog) = self.subscribe_dialog.borrow().clone() {
                    dialog.close();
                }
                // The page shows "Fetching episodes…" and fills itself in
                // when the fetch is done.
                self.open_show(id);
            }
            Err(err) => self.toast(&err),
        }
    }

    fn open_show(&self, id: i64) {
        let Ok(shows) = self.store.shows() else {
            return;
        };
        let Some(show) = shows.into_iter().find(|show| show.id == id) else {
            return;
        };
        let list = episode_list();
        let list_for_more = list.clone();
        // The list must sit inside its Stack before it is filled, or
        // `set_empty` finds no Stack and the page stays on "Nothing here".
        let pane = view_pane(&list, "This show has no episodes yet.");
        let status = pane
            .child_by_name("empty")
            .and_downcast::<adw::StatusPage>()
            .expect("view_pane has a status page");
        let header = adw::HeaderBar::new();
        let refresh = icon_button("view-refresh-symbolic", "Refresh this show");
        header.pack_start(&refresh);
        // Icon only: a text button pushed the page past 360 px on phones.
        let remove = icon_button("user-trash-symbolic", "Unsubscribe");
        header.pack_end(&remove);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&pane));
        let page = adw::NavigationPage::new(&toolbar, &show.title);
        let this = self.rc();
        let show_id = show.id;
        let show_title = show.title.clone();
        remove.connect_clicked(move |_| this.confirm_unsubscribe(show_id, show_title.clone()));
        let this = self.rc();
        refresh.connect_clicked(move |_| this.refresh_show_id(show_id));
        let this = self.rc();
        page.connect_hidden(move |hidden| {
            let mut open = this.show_page.borrow_mut();
            if open.as_ref().map(|p| &p.page) == Some(hidden) && hidden.parent().is_none() {
                *open = None;
            }
        });
        *self.show_page.borrow_mut() = Some(ShowPage {
            id: show.id,
            list,
            status,
            refresh,
            page: page.clone(),
            limit: Cell::new(NEW_LIST_PAGE as usize),
        });
        let this = self.rc();
        list_for_more.connect_row_activated(move |_, row| {
            if row.widget_name() == "show-more" {
                if let Some(page) = this.show_page.borrow().as_ref() {
                    page.limit
                        .set(page.limit.get().saturating_add(NEW_LIST_PAGE as usize));
                }
                this.fill_show_page();
            }
        });
        self.fill_show_page();
        self.nav.push(&page);
    }

    fn confirm_unsubscribe(&self, id: i64, title: String) {
        let dialog = adw::AlertDialog::builder()
            .heading("Unsubscribe?")
            .body(format!(
                "{title} and its episodes will be removed from this device."
            ))
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("remove", "Unsubscribe");
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        let this = self.rc();
        dialog.connect_response(None, move |dialog, response| {
            if response == "remove" {
                if let Err(err) = this.store.unsubscribe(id) {
                    this.toast(&err);
                } else {
                    this.toast("Unsubscribed");
                    this.nav.pop();
                    this.reload_lists();
                }
            }
            dialog.close();
        });
        dialog.present(Some(&self.win));
    }

    fn open_now_playing(&self) {
        self.ensure_now_playing();
        let Some(page) = self.np_page.borrow().clone() else {
            return;
        };
        let tag = self.nav.visible_page().and_then(|page| page.tag());
        if tag.as_deref() != Some("now-playing") {
            self.nav.push(&page);
        }
        self.fill_chapters();
        self.maybe_render_blur();
    }

    fn fill_chapters(&self) {
        let Some(np) = self.np() else {
            return;
        };
        clear(&np.chapters);
        let Some(episode) = self.play.borrow().episode.clone() else {
            np.chapters_label.set_visible(false);
            np.chapters.set_visible(false);
            return;
        };
        let chapters = self.store.chapters(episode.id).unwrap_or_default();
        for chapter in &chapters {
            let row = gtk::ListBoxRow::new();
            let label = gtk::Label::new(Some(&format!(
                "{}  {}",
                model::format_clock(chapter.start_ms),
                chapter.title
            )));
            label.set_halign(gtk::Align::Start);
            label.set_margin_top(8);
            label.set_margin_bottom(8);
            label.set_margin_start(12);
            label.set_margin_end(12);
            row.set_child(Some(&label));
            row.set_widget_name(&chapter.start_ms.to_string());
            np.chapters.append(&row);
        }
        let has = !chapters.is_empty();
        np.chapters_label.set_visible(has);
        np.chapters.set_visible(has);
    }

    fn attach_local_chapters(&self, episode: &Episode) {
        let Some(path) = episode.local_path.as_ref() else {
            return;
        };
        let chapters = chapters::chapters_in_file(std::path::Path::new(path));
        if !chapters.is_empty() {
            let _ = self.store.replace_chapters(episode.id, &chapters);
        }
    }

    fn fetch_remote_chapters(&self, id: i64, url: String) {
        let store = self.store.clone();
        let tx = self.work_tx.clone();
        std::thread::spawn(move || {
            let Ok(text) = net::fetch_text(&url) else {
                return;
            };
            let Ok(parsed) = chapters::chapters_from_podcast_json(&text).or_else(|_| {
                // Some feeds point at Podcast Index JSON with the same shape.
                chapters::chapters_from_podcast_json(&text)
            }) else {
                return;
            };
            if parsed.is_empty() {
                return;
            }
            let _ = store.replace_chapters(id, &parsed);
            let _ = tx.send(Work::Chapters(id));
        });
    }

    fn speed_menu(&self, button: &gtk::Button) {
        let pop = gtk::Popover::new();
        pop.set_parent(button);
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for speed in [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0] {
            let choice = gtk::Button::with_label(&speed_label(speed));
            choice.add_css_class("flat");
            let this = self.rc();
            choice.connect_clicked(move |btn| {
                this.set_speed(speed);
                if let Some(pop) = btn.ancestor(gtk::Popover::static_type()) {
                    pop.downcast::<gtk::Popover>().unwrap().popdown();
                }
            });
            box_.append(&choice);
        }
        pop.set_child(Some(&box_));
        pop.popup();
    }

    fn sleep_menu(&self, button: &gtk::Button) {
        let pop = gtk::Popover::new();
        pop.set_parent(button);
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let choices: &[(&str, Option<u64>)] = &[
            ("Off", None),
            ("15 minutes", Some(15)),
            ("30 minutes", Some(30)),
            ("45 minutes", Some(45)),
            ("60 minutes", Some(60)),
            ("End of episode", None),
        ];
        for (index, (label, minutes)) in choices.iter().enumerate() {
            let choice = gtk::Button::with_label(label);
            choice.add_css_class("flat");
            let this = self.rc();
            let label = (*label).to_string();
            choice.connect_clicked(move |btn| {
                if label == "End of episode" {
                    this.play.borrow_mut().sleep_at_end = true;
                    this.play.borrow_mut().sleep_until = None;
                    this.set_np_sleep("End");
                    this.toast("Will pause at the end of this episode");
                } else if let Some(minutes) = *minutes {
                    this.play.borrow_mut().sleep_at_end = false;
                    this.play.borrow_mut().sleep_until =
                        Some(Instant::now() + Duration::from_secs(minutes * 60));
                    this.set_np_sleep(&format!("{minutes} min"));
                    this.toast(&format!("Sleep timer: {minutes} minutes"));
                } else {
                    this.play.borrow_mut().sleep_at_end = false;
                    this.play.borrow_mut().sleep_until = None;
                    this.set_np_sleep("Sleep");
                    this.toast("Sleep timer off");
                }
                let _ = index;
                if let Some(pop) = btn.ancestor(gtk::Popover::static_type()) {
                    pop.downcast::<gtk::Popover>().unwrap().popdown();
                }
            });
            box_.append(&choice);
        }
        pop.set_child(Some(&box_));
        pop.popup();
    }

    fn preferences(&self) {
        let dialog = adw::Dialog::new();
        dialog.set_title("Preferences");
        dialog.set_content_width(380);
        dialog.set_content_height(420);
        let header = adw::HeaderBar::new();
        let page = adw::PreferencesPage::new();
        let group = adw::PreferencesGroup::new();
        group.set_title("Skip buttons");
        group.set_description(Some(
            "Shown on the player. Defaults are 10 seconds back and 30 seconds forward.",
        ));
        let back = spin_row("Skip back (seconds)", self.store.skip_back_ms() / 1000);
        let forward = spin_row(
            "Skip forward (seconds)",
            self.store.skip_forward_ms() / 1000,
        );
        group.add(&back.row);
        group.add(&forward.row);
        page.add(&group);
        let look = adw::PreferencesGroup::new();
        look.set_title("Appearance");
        let blur = adw::SwitchRow::new();
        blur.set_title("Blurred background");
        let blur_forced = std::env::var_os("LYTT_NO_BLUR").is_some();
        if blur_forced {
            blur.set_subtitle("Turned off by LYTT_NO_BLUR");
            blur.set_active(false);
            blur.set_sensitive(false);
        } else {
            blur.set_subtitle("A soft cover behind Now playing");
            blur.set_active(self.store.blur_enabled());
        }
        let this = self.rc();
        blur.connect_active_notify(move |row| {
            if std::env::var_os("LYTT_NO_BLUR").is_some() {
                return;
            }
            let _ = this.store.set_blur_enabled(row.is_active());
            *this.blur_key.borrow_mut() = None;
            if row.is_active() {
                this.maybe_render_blur();
            } else {
                this.clear_blur();
            }
        });
        look.add(&blur);
        page.add(&look);
        let offline = adw::PreferencesGroup::new();
        offline.set_title("Downloads");
        let keep = adw::SwitchRow::new();
        keep.set_title("Save episodes while streaming");
        keep.set_subtitle(
            "Also save a streamed episode to Downloads, so it plays offline next time",
        );
        keep.set_active(self.store.keep_streams_enabled());
        let this = self.rc();
        keep.connect_active_notify(move |row| {
            let _ = this.store.set_keep_streams_enabled(row.is_active());
            if row.is_active() && this.audio_playing() {
                this.maybe_keep_stream();
            }
        });
        offline.add(&keep);
        page.add(&offline);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&page));
        dialog.set_child(Some(&toolbar));
        let this = self.rc();
        let store = self.store.clone();
        back.spin.connect_value_changed(move |spin| {
            let _ = store.set_setting("skip_back_ms", &((spin.value() as i64) * 1000).to_string());
            this.refresh_skip_labels();
        });
        let this = self.rc();
        let store = self.store.clone();
        forward.spin.connect_value_changed(move |spin| {
            let _ = store.set_setting(
                "skip_forward_ms",
                &((spin.value() as i64) * 1000).to_string(),
            );
            this.refresh_skip_labels();
        });
        dialog.present(Some(&self.win));
    }

    fn refresh_skip_labels(&self) {
        let np = self.np();
        apply_skip_labels(
            &self.bar_back,
            np.as_ref().map(|np| &np.back),
            &self.bar_fwd,
            np.as_ref().map(|np| &np.forward),
            &self.store,
        );
    }

    fn import_opml(&self) {
        let dialog = gtk::FileDialog::builder()
            .title("Import OPML")
            .modal(true)
            .build();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("OPML"));
        filter.add_pattern("*.opml");
        filter.add_pattern("*.xml");
        dialog.set_default_filter(Some(&filter));
        let this = self.rc();
        dialog.open(Some(&self.win), None::<&gio::Cancellable>, move |result| {
            let Ok(file) = result else {
                return;
            };
            let Ok((bytes, _)) = file.load_contents(None::<&gio::Cancellable>) else {
                this.toast("Could not read that file");
                return;
            };
            let xml = String::from_utf8_lossy(&bytes);
            let outlines = match opml::parse(&xml) {
                Ok(outlines) => outlines,
                Err(err) => {
                    this.toast(&err);
                    return;
                }
            };
            let count = outlines.len();
            for outline in outlines {
                let title = if outline.title.is_empty() {
                    outline.feed_url.clone()
                } else {
                    outline.title
                };
                if let Ok(id) = this.store.subscribe(&outline.feed_url, &title) {
                    this.refresh_show(id, outline.feed_url, title);
                }
            }
            this.toast(&format!("Importing {count} feeds"));
            this.reload_lists();
            this.show_view("shows");
        });
    }

    fn export_opml(&self) {
        let shows = self.store.shows().unwrap_or_default();
        let triples: Vec<(String, String, String)> = shows
            .into_iter()
            .map(|show| (show.title, show.feed_url, show.site_url))
            .collect();
        let xml = opml::export(&triples);
        let dialog = gtk::FileDialog::builder()
            .title("Export OPML")
            .initial_name("podcasts.opml")
            .modal(true)
            .build();
        let this_win = self.win.clone();
        let toast = self.toast.clone();
        dialog.save(Some(&self.win), None::<&gio::Cancellable>, move |result| {
            let Ok(file) = result else {
                return;
            };
            let Some(path) = file.path() else {
                return;
            };
            match std::fs::write(&path, &xml) {
                Ok(()) => toast.add_toast(adw::Toast::new("Exported OPML")),
                Err(err) => toast.add_toast(adw::Toast::new(&err.to_string())),
            }
            let _ = this_win;
        });
    }

    fn shortcuts(&self) {
        let back = self.store.skip_back_ms() / 1000;
        let forward = self.store.skip_forward_ms() / 1000;
        let dialog = adw::AlertDialog::builder()
            .heading("Keyboard shortcuts")
            .body(format!(
                "Space    Play or pause\n−{back} / +{forward}    Skip, on the player bar\nCtrl+R    Refresh feeds\nCtrl+,    Preferences\nCtrl+Q    Quit and save the position\n\nClosing the window while audio is playing hides Lytt and leaves the episode running. Pausing after that quits."
            ))
            .build();
        dialog.add_response("close", "Close");
        dialog.present(Some(&self.win));
    }

    fn about(&self) {
        let about = adw::AboutWindow::builder()
            .application_name("Lytt")
            .application_icon("io.github.isyourbrainfoss.Lytt")
            .developer_name("Isyour Brainfoss")
            .version(env!("CARGO_PKG_VERSION"))
            .license_type(gtk::License::Gpl30)
            .comments("Remembers the episode and the position, and keeps a listening queue. The blurred Now playing backdrop is inspired by Gelly.")
            .website("https://github.com/isyourbrainfoss/lytt")
            .issue_url("https://github.com/isyourbrainfoss/lytt/issues")
            .copyright("© 2026 Isyour Brainfoss")
            .transient_for(&self.win)
            .build();
        about.present();
    }

    fn refresh_chrome(&self) {
        let episode = self.play.borrow().episode.clone();
        let position = self.current_position();
        let duration = episode.as_ref().and_then(|e| e.duration_ms).or_else(|| {
            if self.audio_has_media() {
                self.audio_duration_ms()
            } else {
                None
            }
        });
        let title = episode
            .as_ref()
            .map(|e| e.title.as_str())
            .unwrap_or("Nothing playing");
        let show = episode
            .as_ref()
            .map(|e| e.show_title.as_str())
            .unwrap_or("");
        self.bar_title.set_text(title);
        self.bar_sub.set_text(show);
        self.bar_pos.set_text(&model::format_clock(position));
        let playing = self.audio_playing();
        let icon = if playing {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        };
        self.bar_play.set_icon_name(icon);
        self.bar_play
            .set_tooltip_text(Some(if playing { "Pause" } else { "Play" }));
        let upper = duration.unwrap_or(position.max(1)).max(position).max(1) as f64;
        let scrub = self.play.borrow().scrub_until <= Instant::now();
        if scrub {
            self.bar_scale.set_range(0.0, upper);
            self.bar_scale.set_value(position as f64);
        }
        if let Some(np) = self.np() {
            np.title.set_text(title);
            np.show.set_text(show);
            np.position.set_text(&model::format_clock(position));
            np.duration.set_text(
                &duration
                    .map(model::format_clock)
                    .unwrap_or_else(|| "–".into()),
            );
            np.play.set_icon_name(icon);
            if scrub {
                np.scale.set_range(0.0, upper);
                np.scale.set_value(position as f64);
            }
            np.speed.set_label(&speed_label(self.play.borrow().speed));
        }
        self.refresh_art();
    }

    fn publish_mpris(&self, seeked: bool) {
        if self.mpris.borrow().is_none() {
            return;
        }
        let snap = self.mpris_snap();
        let mpris = self.mpris.borrow();
        let Some(mpris) = mpris.as_ref() else {
            return;
        };
        if seeked {
            mpris.seeked(snap.position_us);
        }
        mpris.publish(snap);
    }

    fn mpris_snap(&self) -> mpris::Snap {
        let episode = self.play.borrow().episode.clone();
        let has_track = episode.is_some();
        let position = self.current_position().saturating_mul(1000);
        let length = episode
            .as_ref()
            .and_then(|e| e.duration_ms)
            .unwrap_or(0)
            .saturating_mul(1000);
        // Next / Previous skip in time, so they work whenever an episode is loaded.
        let can_go_next = has_track;
        let art_url = episode
            .as_ref()
            .and_then(|e| art::cached_art_uri(&e.image_url, &e.show_image_url))
            .unwrap_or_default();
        mpris::Snap {
            playback: playback::playback_status_name(self.audio_playing(), has_track).into(),
            title: episode
                .as_ref()
                .map(|e| e.title.clone())
                .unwrap_or_default(),
            artist: episode
                .as_ref()
                .map(|e| e.show_title.clone())
                .unwrap_or_default(),
            url: episode.as_ref().map(model::media_uri).unwrap_or_default(),
            art_url,
            position_us: position,
            length_us: length,
            rate: self.play.borrow().speed,
            can_go_next,
            can_seek: has_track,
            has_track,
            track: episode
                .as_ref()
                .map(|e| format!("/io/github/isyourbrainfoss/Lytt/Episode{}", e.id))
                .unwrap_or_else(|| "/org/mpris/MediaPlayer2/TrackList/NoTrack".into()),
        }
    }

    fn drain_mpris(&self) {
        let mut cmds = Vec::new();
        while let Ok(cmd) = self.mpris_rx.borrow_mut().try_recv() {
            cmds.push(cmd);
        }
        for cmd in cmds {
            self.handle_mpris(cmd);
        }
    }

    fn handle_mpris(&self, cmd: Cmd) {
        match cmd {
            Cmd::Raise => {
                self.win.set_visible(true);
                self.win.present();
            }
            Cmd::Quit => {
                self.flush_position();
                self.inhibit.set_playing(false);
                self.app.quit();
            }
            Cmd::Play => {
                if !self.audio_playing() {
                    self.toggle_play();
                }
            }
            Cmd::PlayPause => self.toggle_play(),
            Cmd::Pause => {
                if self.audio_playing() {
                    self.user_pause();
                }
            }
            Cmd::Stop => self.user_stop(),
            // Steering wheel and headset buttons skip inside the episode,
            // AntennaPod-style. They never switch episodes.
            Cmd::Next => self.skip(playback::steering_skip_ms(
                true,
                self.store.skip_back_ms(),
                self.store.skip_forward_ms(),
            )),
            Cmd::Previous => self.skip(playback::steering_skip_ms(
                false,
                self.store.skip_back_ms(),
                self.store.skip_forward_ms(),
            )),
            Cmd::Seek(offset_us) => self.skip(offset_us / 1000),
            Cmd::SetPosition(position_us) => self.seek_to(position_us / 1000),
            Cmd::SetRate(rate) => self.set_speed(rate),
        }
    }

    fn drain_work(&self) {
        let mut batch = Vec::new();
        while let Ok(work) = self.work_rx.borrow_mut().try_recv() {
            batch.push(work);
        }
        let mut reload = false;
        for work in batch {
            match work {
                Work::Reload => reload = true,
                Work::Toast(text) => self.toast(&text),
                Work::Search(hits) => self.show_hits(hits),
                Work::DownloadDone(id) => {
                    self.downloading.borrow_mut().remove(&id);
                }
                Work::ShowRefreshed { id, title, result } => {
                    self.on_show_refreshed(id, &title, result);
                    reload = true;
                }
                Work::Chapters(id) => {
                    let current = self.play.borrow().episode.as_ref().map(|e| e.id);
                    if current == Some(id) {
                        self.fill_chapters();
                    }
                }
            }
        }
        if reload {
            *self.bound_art.borrow_mut() = None;
            self.reload_lists();
            self.refresh_art();
        }
    }

    fn show_hits(&self, hits: Vec<ItunesHit>) {
        self.ensure_subscribe();
        let Some(results) = self.search_results.borrow().clone() else {
            return;
        };
        clear(&results);
        if hits.is_empty() {
            self.toast("No podcasts found");
        }
        for hit in &hits {
            let row = gtk::ListBoxRow::new();
            let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            box_.set_margin_top(6);
            box_.set_margin_bottom(6);
            box_.set_margin_start(8);
            box_.set_margin_end(12);
            let cover = crate::covers::thumb_cover();
            let artwork = if hit.artwork.trim().is_empty() {
                None
            } else {
                Some(hit.artwork.as_str())
            };
            self.art
                .request(&cover.picture, &cover.placeholder, artwork, art::THUMB_PX);
            box_.append(&cover.root);
            let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
            text.set_hexpand(true);
            text.set_valign(gtk::Align::Center);
            let title = gtk::Label::new(Some(&hit.name));
            title.set_halign(gtk::Align::Start);
            title.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let author = gtk::Label::new(Some(&hit.author));
            author.add_css_class("dim-label");
            author.add_css_class("caption");
            author.set_halign(gtk::Align::Start);
            author.set_ellipsize(gtk::pango::EllipsizeMode::End);
            text.append(&title);
            text.append(&author);
            box_.append(&text);
            row.set_child(Some(&box_));
            results.append(&row);
        }
        *self.hits.borrow_mut() = hits;
    }

    fn toast(&self, text: &str) {
        let toast = adw::Toast::new(text);
        toast.set_timeout(3);
        self.toast.add_toast(toast);
    }

    fn schedule_capture(&self, width: i32, height: i32) {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_enable_animations(false);
        }
        let view = std::env::var("LYTT_CAPTURE_VIEW").unwrap_or_else(|_| "continue".into());
        let this = self.rc();
        glib::timeout_add_local_once(Duration::from_millis(300), move || {
            if view == "now-playing" {
                this.show_view("continue");
                this.open_now_playing();
            } else if VIEWS.iter().any(|item| item.0 == view) {
                this.show_view(&view);
                let mut index = 0;
                while let Some(row) = this.sidebar.row_at_index(index) {
                    if row.widget_name() == view {
                        this.sidebar.select_row(Some(&row));
                        break;
                    }
                    index += 1;
                }
            }
            this.capture_resize(width, height, 0);
        });
    }

    fn capture_ready(&self) -> bool {
        if !self.deferred_art.borrow().is_empty() || !self.art.is_idle() {
            return false;
        }
        let view = std::env::var("LYTT_CAPTURE_VIEW").unwrap_or_else(|_| "continue".into());
        if view != "now-playing" || !self.store.blur_enabled() {
            return true;
        }
        let Some(url) = self.current_art_url() else {
            return true;
        };
        let have = self
            .large_art
            .borrow()
            .as_ref()
            .is_some_and(|(loaded, _)| loaded == &url);
        if !have {
            return true;
        }
        let Some(np) = self.np() else {
            return false;
        };
        let width = np.overlay.width();
        let height = np.overlay.height();
        if width < 2 || height < 2 {
            return false;
        }
        let dark = adw::StyleManager::default().is_dark();
        self.blur_key.borrow().as_ref() == Some(&(width, height, dark, url))
    }

    fn capture_wait(&self, tries: u8) {
        self.flush_deferred_art();
        self.drain_art();
        if tries < 80 && !self.capture_ready() {
            let this = self.rc();
            glib::timeout_add_local_once(Duration::from_millis(100), move || {
                this.capture_wait(tries + 1);
            });
            return;
        }
        self.capture_shot();
    }

    fn capture_resize(&self, width: i32, height: i32, tries: u8) {
        let Some(content) = self.win.content() else {
            return;
        };
        if tries < 6 && (content.width() != width || content.height() != height) {
            self.win.set_default_size(
                self.win.default_width() + width - content.width(),
                self.win.default_height() + height - content.height(),
            );
            let this = self.rc();
            glib::timeout_add_local_once(Duration::from_millis(200), move || {
                this.capture_resize(width, height, tries + 1);
            });
            return;
        }
        self.capture_wait(0);
    }

    fn capture_shot(&self) {
        let this = self.rc();
        glib::timeout_add_local_once(Duration::from_millis(250), move || {
            let paint = gtk::WidgetPaintable::new(Some(&this.win));
            let snapshot = gtk::Snapshot::new();
            paint.snapshot(
                snapshot.upcast_ref::<gtk::gdk::Snapshot>(),
                this.win.width() as f64,
                this.win.height() as f64,
            );
            let Some(node) = snapshot.to_node() else {
                eprintln!("lytt: screenshot has no render node");
                this.win.close();
                return;
            };
            let Some(content) = this.win.content() else {
                return;
            };
            let Some(origin) =
                content.compute_point(&this.win, &gtk::graphene::Point::new(0.0, 0.0))
            else {
                return;
            };
            let rect = gtk::graphene::Rect::new(
                origin.x(),
                origin.y(),
                content.width() as f32,
                content.height() as f32,
            );
            let Some(renderer) = this.win.renderer() else {
                eprintln!("lytt: no renderer");
                this.win.close();
                return;
            };
            let texture = renderer.render_texture(&node, Some(&rect));
            let path = std::env::var("LYTT_CAPTURE").unwrap_or_else(|_| "screenshot.png".into());
            if let Err(err) = texture.save_to_png(&path) {
                eprintln!("lytt: save screenshot: {err}");
            }
            this.win.close();
        });
    }

    fn current_art_url(&self) -> Option<String> {
        let episode = self.play.borrow().episode.clone()?;
        art::choose_art_url(&episode.image_url, &episode.show_image_url).map(str::to_string)
    }

    fn refresh_art(&self) {
        let url = self.current_art_url();
        let same = self.bound_art.borrow().as_deref() == url.as_deref();
        if !same {
            *self.bound_art.borrow_mut() = url.clone();
            let previous = self
                .large_art
                .borrow()
                .as_ref()
                .map(|(loaded, _)| loaded.clone());
            if previous.as_deref() != url.as_deref() {
                *self.large_art.borrow_mut() = None;
                *self.blur_key.borrow_mut() = None;
            }
            let _thumb = self.art.request(
                &self.bar_cover,
                &self.bar_fallback,
                url.as_deref(),
                art::THUMB_PX,
            );
        }
        // The now-playing page is built on first open, after the bar cover.
        let large_loaded = self
            .large_art
            .borrow()
            .as_ref()
            .map(|(loaded, _)| loaded.clone());
        if self.np().is_some() && large_loaded.as_deref() != url.as_deref() {
            if let Some(np) = self.np() {
                if let (Some(loaded), Some(texture)) = (
                    url.clone(),
                    self.art
                        .request(&np.cover, &np.fallback, url.as_deref(), art::LARGE_PX),
                ) {
                    *self.large_art.borrow_mut() = Some((loaded, texture));
                }
            }
        }
        if self.current_art_url().is_none() {
            self.clear_blur();
        }
        self.maybe_render_blur();
    }

    fn drain_art(&self) {
        let loaded_any = {
            let batch = self.art.poll();
            let any = !batch.is_empty();
            self.apply_loaded_art(batch);
            any
        };
        if loaded_any {
            // A cover may have just reached the cache; let MPRIS show it.
            self.publish_mpris(false);
        }
        self.maybe_render_blur();
    }

    fn apply_loaded_art(&self, batch: Vec<crate::covers::LoadedArt>) {
        for loaded in batch {
            if loaded.edge != art::LARGE_PX {
                continue;
            }
            if self.current_art_url().as_deref() == Some(loaded.url.as_str()) {
                *self.large_art.borrow_mut() = Some((loaded.url, loaded.texture));
                *self.blur_key.borrow_mut() = None;
            }
        }
    }

    fn maybe_render_blur(&self) {
        // Blur is a GPU snapshot. Skip it unless Now playing is actually showing.
        if !self.chrome_visible() || !self.now_playing_showing() {
            return;
        }
        let Some(np) = self.np() else {
            return;
        };
        if !self.store.blur_enabled() {
            if self.blur_key.borrow().is_some()
                || np.blur_a.paintable().is_some()
                || np.blur_b.paintable().is_some()
            {
                self.clear_blur();
            }
            return;
        }
        let Some(url) = self.current_art_url() else {
            if np.blur_a.paintable().is_some() || np.blur_b.paintable().is_some() {
                self.clear_blur();
            }
            return;
        };
        let Some(texture) = self
            .large_art
            .borrow()
            .as_ref()
            .filter(|(loaded, _)| loaded == &url)
            .map(|(_, texture)| texture.clone())
        else {
            return;
        };
        let width = np.overlay.width();
        let height = np.overlay.height();
        if width < 2 || height < 2 {
            return;
        }
        let dark = adw::StyleManager::default().is_dark();
        let key = (width, height, dark, url);
        if self.blur_key.borrow().as_ref() == Some(&key) {
            return;
        }
        let opacity = if dark { 0.22 } else { 0.30 };
        let Some(blurred) = crate::covers::render_blur(&self.win, &texture, width, height, opacity)
        else {
            return;
        };
        *self.blur_key.borrow_mut() = Some(key);
        self.crossfade_blur(&blurred);
    }

    fn clear_blur(&self) {
        self.blur_gen.set(self.blur_gen.get().wrapping_add(1));
        if let Some(anim) = self.blur_anim.borrow_mut().take() {
            anim.pause();
        }
        if let Some(np) = self.np() {
            np.blur_a.set_paintable(None::<&gtk::gdk::Texture>);
            np.blur_b.set_paintable(None::<&gtk::gdk::Texture>);
            np.blur_a.set_opacity(0.0);
            np.blur_b.set_opacity(0.0);
        }
        *self.blur_key.borrow_mut() = None;
    }

    fn crossfade_blur(&self, texture: &gtk::gdk::Texture) {
        let Some(np) = self.np() else {
            return;
        };
        self.blur_gen.set(self.blur_gen.get().wrapping_add(1));
        let generation = self.blur_gen.get();
        if let Some(anim) = self.blur_anim.borrow_mut().take() {
            anim.pause();
        }
        let use_b = !self.blur_on_b.get();
        let (incoming, outgoing) = if use_b {
            (np.blur_b.clone(), np.blur_a.clone())
        } else {
            (np.blur_a.clone(), np.blur_b.clone())
        };
        incoming.set_paintable(Some(texture));
        let animate = gtk::Settings::default()
            .is_some_and(|settings| settings.is_gtk_enable_animations())
            && outgoing.paintable().is_some();
        if !animate {
            incoming.set_opacity(1.0);
            outgoing.set_opacity(0.0);
            outgoing.set_paintable(None::<&gtk::gdk::Texture>);
            self.blur_on_b.set(use_b);
            return;
        }
        incoming.set_opacity(0.0);
        let inc = incoming.clone();
        let out = outgoing.clone();
        let weak = Rc::downgrade(&self.rc());
        let target = adw::CallbackAnimationTarget::new(move |value| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.blur_gen.get() != generation {
                return;
            }
            inc.set_opacity(value);
            out.set_opacity(1.0 - value);
        });
        let anim = adw::TimedAnimation::new(&np.overlay, 0.0, 1.0, 500, target);
        anim.set_easing(adw::Easing::EaseOutCubic);
        let weak_done = Rc::downgrade(&self.rc());
        let out_done = outgoing.clone();
        anim.connect_done(move |_| {
            let Some(window) = weak_done.upgrade() else {
                return;
            };
            if window.blur_gen.get() != generation {
                return;
            }
            out_done.set_opacity(0.0);
            out_done.set_paintable(None::<&gtk::gdk::Texture>);
        });
        self.blur_on_b.set(use_b);
        anim.play();
        *self.blur_anim.borrow_mut() = Some(anim);
    }

    fn show_row(&self, show: &Show, index: usize) -> gtk::ListBoxRow {
        let row = gtk::ListBoxRow::new();
        row.set_widget_name(&format!("s{}", show.id));
        let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        box_.set_margin_top(6);
        box_.set_margin_bottom(6);
        box_.set_margin_start(8);
        box_.set_margin_end(12);
        let cover = crate::covers::thumb_cover();
        let url = if show.image_url.trim().is_empty() {
            None
        } else {
            Some(show.image_url.as_str())
        };
        self.request_row_art(
            &cover.picture,
            &cover.placeholder,
            url,
            art::THUMB_PX,
            index,
        );
        box_.append(&cover.root);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let title = gtk::Label::new(Some(&show.title));
        title.set_halign(gtk::Align::Start);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let author = gtk::Label::new(Some(if show.author.is_empty() {
            show.feed_url.as_str()
        } else {
            show.author.as_str()
        }));
        author.add_css_class("dim-label");
        author.add_css_class("caption");
        author.set_halign(gtk::Align::Start);
        author.set_ellipsize(gtk::pango::EllipsizeMode::End);
        text.append(&title);
        text.append(&author);
        box_.append(&text);
        row.set_child(Some(&box_));
        row
    }
}

struct Bar {
    root: gtk::Overlay,
    title: gtk::Label,
    subtitle: gtk::Label,
    play: gtk::Button,
    back: gtk::Button,
    forward: gtk::Button,
    position: gtk::Label,
    open: gtk::Button,
    scale: gtk::Scale,
    cover: gtk::Picture,
    fallback: gtk::Image,
}

/// A downloaded file that is really on disk.
fn has_local_file(episode: &Episode) -> bool {
    episode
        .local_path
        .as_deref()
        .is_some_and(|path| std::path::Path::new(path).is_file())
}

/// Worker-thread body of a download. The episode is only marked downloaded
/// after `net::download_to` has renamed a complete file into place.
fn run_download(store: &Store, tx: &WorkTx, episode: &Episode, quiet: bool) {
    let dir = lytt::paths::downloads_dir();
    if let Err(err) = std::fs::create_dir_all(&dir) {
        if !quiet {
            let _ = tx.send(Work::Toast(err.to_string()));
        }
        return;
    }
    let dest = dir.join(net::download_filename(episode.id, &episode.audio_url));
    match net::download_to(&episode.audio_url, &dest) {
        Ok(()) => {
            let path = dest.to_string_lossy().to_string();
            if let Err(err) = store.set_local_path(episode.id, Some(&path)) {
                let _ = std::fs::remove_file(&dest);
                if !quiet {
                    let _ = tx.send(Work::Toast(err));
                }
                return;
            }
            let chapters = chapters::chapters_in_file(&dest);
            if !chapters.is_empty() {
                let _ = store.replace_chapters(episode.id, &chapters);
                let _ = tx.send(Work::Chapters(episode.id));
            }
            let text = if quiet {
                format!("Saved {} for offline listening", episode.title)
            } else {
                format!("Downloaded {}", episode.title)
            };
            let _ = tx.send(Work::Toast(text));
            let _ = tx.send(Work::Reload);
        }
        Err(err) => {
            if quiet {
                eprintln!("lytt: keep stream {}: {err}", episode.id);
            } else {
                let _ = tx.send(Work::Toast(err));
            }
        }
    }
}

/// A "more" menu button holding a row's secondary actions, used at phone
/// width. The popover closes before the action runs, because some actions
/// rebuild the list and drop this row.
/// Icon name, label, and what the action does.
type RowAction<'a> = (&'a str, &'a str, Box<dyn Fn()>);

fn row_menu(actions: Vec<RowAction<'_>>) -> gtk::MenuButton {
    let popover = gtk::Popover::new();
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    for (icon, label, act) in actions {
        let button = gtk::Button::new();
        button.add_css_class("flat");
        let content = adw::ButtonContent::builder()
            .icon_name(icon)
            .label(label)
            .halign(gtk::Align::Start)
            .build();
        button.set_child(Some(&content));
        let pop = popover.clone();
        button.connect_clicked(move |_| {
            pop.popdown();
            act();
        });
        column.append(&button);
    }
    popover.set_child(Some(&column));
    let menu = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text("More")
        .popover(&popover)
        .valign(gtk::Align::Center)
        .build();
    menu.add_css_class("flat");
    menu
}

fn player_bar() -> Bar {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_margin_top(8);
    row.set_margin_bottom(6);
    row.set_margin_start(8);
    row.set_margin_end(8);
    let cover = crate::covers::bar_cover();
    cover.root.set_margin_top(2);
    let text_btn = gtk::Button::new();
    text_btn.add_css_class("flat");
    text_btn.set_hexpand(true);
    text_btn.set_tooltip_text(Some("Now playing"));
    let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let title = gtk::Label::new(Some("Nothing playing"));
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_halign(gtk::Align::Start);
    title.set_xalign(0.0);
    let subtitle = gtk::Label::new(None);
    subtitle.add_css_class("dim-label");
    subtitle.add_css_class("caption");
    subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);
    subtitle.set_halign(gtk::Align::Start);
    text.append(&title);
    text.append(&subtitle);
    text_btn.set_child(Some(&text));
    let back = gtk::Button::with_label("−10");
    back.set_tooltip_text(Some("Skip back 10 seconds"));
    back.add_css_class("flat");
    let play = gtk::Button::from_icon_name("media-playback-start-symbolic");
    play.set_tooltip_text(Some("Play"));
    play.add_css_class("circular");
    let forward = gtk::Button::with_label("+30");
    forward.set_tooltip_text(Some("Skip forward 30 seconds"));
    forward.add_css_class("flat");
    let position = gtk::Label::new(Some("0:00"));
    position.add_css_class("numeric");
    position.add_css_class("caption");
    position.add_css_class("dim-label");
    for button in [&back, &play, &forward] {
        button.set_valign(gtk::Align::Center);
    }
    row.append(&cover.root);
    row.append(&text_btn);
    row.append(&back);
    row.append(&play);
    row.append(&forward);
    row.append(&position);
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 1000.0);
    scale.set_draw_value(false);
    scale.add_css_class("player-progress");
    scale.set_hexpand(true);
    scale.set_halign(gtk::Align::Fill);
    scale.set_valign(gtk::Align::Start);
    scale.set_tooltip_text(Some("Position"));
    let root = gtk::Overlay::new();
    root.add_css_class("player-bar");
    root.set_child(Some(&row));
    root.add_overlay(&scale);
    Bar {
        root,
        title,
        subtitle,
        play,
        back,
        forward,
        position,
        open: text_btn,
        scale,
        cover: cover.picture,
        fallback: cover.placeholder,
    }
}

#[derive(Clone)]
struct NowPlaying {
    title: gtk::Label,
    show: gtk::Label,
    scale: gtk::Scale,
    position: gtk::Label,
    duration: gtk::Label,
    play: gtk::Button,
    back: gtk::Button,
    forward: gtk::Button,
    speed: gtk::Button,
    sleep: gtk::Button,
    chapters: gtk::ListBox,
    chapters_label: gtk::Label,
    cover: gtk::Picture,
    fallback: gtk::Image,
    blur_a: gtk::Picture,
    blur_b: gtk::Picture,
    overlay: gtk::Overlay,
}

fn now_playing_page() -> (adw::NavigationPage, NowPlaying) {
    let blur_a = crate::covers::blur_picture();
    let blur_b = crate::covers::blur_picture();
    let blur_layer = gtk::Overlay::new();
    blur_layer.set_child(Some(&blur_a));
    blur_layer.add_overlay(&blur_b);
    blur_layer.set_hexpand(true);
    blur_layer.set_vexpand(true);
    let cover = crate::covers::now_cover();
    let title = gtk::Label::new(Some("Nothing playing"));
    title.add_css_class("title-2");
    title.set_wrap(true);
    title.set_justify(gtk::Justification::Center);
    title.set_halign(gtk::Align::Center);
    title.set_xalign(0.5);
    let show = gtk::Label::new(None);
    show.add_css_class("dim-label");
    show.set_halign(gtk::Align::Center);
    show.set_justify(gtk::Justification::Center);
    show.set_wrap(true);
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 1000.0);
    scale.set_draw_value(false);
    scale.set_hexpand(true);
    scale.set_valign(gtk::Align::Center);
    let position = gtk::Label::new(Some("0:00"));
    position.add_css_class("numeric");
    position.add_css_class("caption");
    let duration = gtk::Label::new(Some("–"));
    duration.add_css_class("numeric");
    duration.add_css_class("caption");
    let times = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    times.append(&position);
    times.append(&scale);
    times.append(&duration);
    let back = gtk::Button::with_label("−10");
    back.add_css_class("circular");
    back.set_size_request(48, 48);
    back.set_tooltip_text(Some("Skip back 10 seconds"));
    let play = gtk::Button::from_icon_name("media-playback-start-symbolic");
    play.add_css_class("pill");
    play.add_css_class("suggested-action");
    play.add_css_class("np-play");
    play.set_tooltip_text(Some("Play"));
    let forward = gtk::Button::with_label("+30");
    forward.add_css_class("circular");
    forward.set_size_request(48, 48);
    forward.set_tooltip_text(Some("Skip forward 30 seconds"));
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    controls.set_halign(gtk::Align::Center);
    controls.set_margin_top(8);
    controls.append(&back);
    controls.append(&play);
    controls.append(&forward);
    let speed = gtk::Button::with_label("1×");
    speed.add_css_class("flat");
    speed.set_tooltip_text(Some("Playback speed"));
    let sleep = gtk::Button::with_label("Sleep");
    sleep.add_css_class("flat");
    sleep.set_tooltip_text(Some("Sleep timer"));
    let extras = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    extras.set_halign(gtk::Align::Center);
    extras.append(&speed);
    extras.append(&sleep);
    let chapter_label = gtk::Label::new(Some("Chapters"));
    chapter_label.add_css_class("heading");
    chapter_label.set_halign(gtk::Align::Start);
    chapter_label.set_margin_top(12);
    chapter_label.set_visible(false);
    let chapters = gtk::ListBox::new();
    chapters.add_css_class("boxed-list");
    chapters.add_css_class("np-sheet");
    chapters.set_selection_mode(gtk::SelectionMode::None);
    chapters.set_visible(false);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_top(16);
    body.set_margin_bottom(16);
    body.set_margin_start(16);
    body.set_margin_end(16);
    body.append(&cover.root);
    body.append(&title);
    body.append(&show);
    body.append(&times);
    body.append(&controls);
    body.append(&extras);
    body.append(&chapter_label);
    body.append(&chapters);
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(420);
    clamp.set_child(Some(&body));
    let scroll = gtk::ScrolledWindow::new();
    scroll.add_css_class("np-scroll");
    scroll.set_vexpand(true);
    scroll.set_child(Some(&clamp));
    let header = adw::HeaderBar::new();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_css_class("np-toolbar");
    toolbar.set_top_bar_style(adw::ToolbarStyle::Flat);
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&scroll));
    toolbar.set_hexpand(true);
    toolbar.set_vexpand(true);
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&blur_layer));
    overlay.add_overlay(&toolbar);
    let page = adw::NavigationPage::builder()
        .title("Now playing")
        .tag("now-playing")
        .child(&overlay)
        .build();
    (
        page,
        NowPlaying {
            title,
            show,
            scale,
            position,
            duration,
            play,
            back,
            forward,
            speed,
            sleep,
            chapters,
            chapters_label: chapter_label,
            cover: cover.picture,
            fallback: cover.placeholder,
            blur_a,
            blur_b,
            overlay,
        },
    )
}

fn build_subscribe_dialog() -> (adw::Dialog, gtk::ListBox) {
    let dialog = subscribe_dialog();
    let search_results = gtk::ListBox::new();
    search_results.add_css_class("boxed-list");
    search_results.set_selection_mode(gtk::SelectionMode::None);
    if let Some(slot) = dialog
        .child()
        .and_then(|widget| find_named(&widget, "search-results"))
    {
        if let Some(parent) = slot.parent() {
            let scroll = gtk::ScrolledWindow::new();
            scroll.set_vexpand(true);
            scroll.set_min_content_height(160);
            scroll.set_child(Some(&search_results));
            replace_child(&parent, &slot, &scroll);
        }
    }
    (dialog, search_results)
}

fn subscribe_dialog() -> adw::Dialog {
    let dialog = adw::Dialog::new();
    dialog.set_title("Subscribe");
    dialog.set_content_width(400);
    dialog.set_content_height(520);
    let header = adw::HeaderBar::new();
    let url = gtk::Entry::new();
    url.set_placeholder_text(Some("https://example.com/feed.xml"));
    url.set_widget_name("feed-url");
    let subscribe = gtk::Button::with_label("Subscribe");
    subscribe.add_css_class("suggested-action");
    subscribe.set_widget_name("subscribe");
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search Apple Podcasts"));
    search.set_widget_name("itunes-search");
    let find = gtk::Button::with_label("Search");
    find.set_widget_name("itunes-go");
    let results = gtk::Label::new(None);
    results.set_widget_name("search-results");
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
    box_.set_margin_top(12);
    box_.set_margin_bottom(12);
    box_.set_margin_start(12);
    box_.set_margin_end(12);
    let rss = gtk::Label::new(Some("RSS or Atom URL"));
    rss.set_halign(gtk::Align::Start);
    rss.add_css_class("heading");
    let apple = gtk::Label::new(Some("Apple Podcasts"));
    apple.set_halign(gtk::Align::Start);
    apple.add_css_class("heading");
    apple.set_margin_top(8);
    box_.append(&rss);
    box_.append(&url);
    box_.append(&subscribe);
    box_.append(&apple);
    box_.append(&search);
    box_.append(&find);
    box_.append(&results);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&box_));
    dialog.set_child(Some(&toolbar));
    dialog
}

fn side_row(name: &str, title: &str, icon: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_widget_name(name);
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    box_.set_margin_top(10);
    box_.set_margin_bottom(10);
    box_.set_margin_start(8);
    box_.set_margin_end(8);
    box_.append(&gtk::Image::from_icon_name(icon));
    let label = gtk::Label::new(Some(title));
    label.set_halign(gtk::Align::Start);
    label.set_hexpand(true);
    box_.append(&label);
    row.set_child(Some(&box_));
    row
}

fn episode_subtitle(episode: &Episode) -> String {
    let length = episode
        .duration_ms
        .map(model::format_clock)
        .unwrap_or_else(|| "–".into());
    let progress = if episode.position_ms > 0 {
        format!("{} / {length}", model::format_clock(episode.position_ms))
    } else {
        length
    };
    if episode.show_title.is_empty() {
        progress
    } else {
        format!("{} · {progress}", episode.show_title)
    }
}

/// Fetch, parse and store one feed off the UI thread. A feed that parses but
/// has no playable items is an error too, so the user is told why the show
/// stays empty instead of seeing a silent "Nothing here".
fn refresh_feed(store: &Store, id: i64, url: &str) -> std::result::Result<usize, String> {
    let feed = net::fetch_feed(url)?;
    store.apply_feed(id, &feed)?;
    let stored = store.episodes_for_show(id)?.len();
    if stored == 0 {
        return Err(if feed.episodes.is_empty() {
            "The feed lists no episodes".to_string()
        } else {
            "None of the feed's episodes have audio".to_string()
        });
    }
    Ok(stored)
}

fn apply_show_status(status: &adw::StatusPage, state: &ShowPageState, this: &Rc<Window>, id: i64) {
    match state {
        ShowPageState::Episodes => {
            status.set_child(None::<&gtk::Widget>);
        }
        ShowPageState::Fetching => {
            status.set_title("Fetching episodes…");
            status.set_description(Some("This can take a moment for big shows."));
            let spinner = gtk::Spinner::new();
            spinner.set_spinning(true);
            spinner.set_size_request(32, 32);
            status.set_child(Some(&spinner));
        }
        ShowPageState::Failed(err) => {
            status.set_title("Could not fetch episodes");
            status.set_description(Some(err));
            let retry = gtk::Button::with_label("Try Again");
            retry.add_css_class("pill");
            retry.add_css_class("suggested-action");
            retry.set_halign(gtk::Align::Center);
            let this = this.clone();
            retry.connect_clicked(move |_| this.refresh_show_id(id));
            status.set_child(Some(&retry));
        }
        ShowPageState::Empty => {
            status.set_title("Nothing here");
            status.set_description(Some("This show has no episodes yet."));
            let refresh = gtk::Button::with_label("Refresh");
            refresh.add_css_class("pill");
            refresh.set_halign(gtk::Align::Center);
            let this = this.clone();
            refresh.connect_clicked(move |_| this.refresh_show_id(id));
            status.set_child(Some(&refresh));
        }
    }
}

fn show_more_row() -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_widget_name("show-more");
    let label = gtk::Label::new(Some("Show more"));
    label.add_css_class("heading");
    label.set_margin_top(12);
    label.set_margin_bottom(12);
    row.set_child(Some(&label));
    row
}

fn episode_list() -> gtk::ListBox {
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);
    list.set_valign(gtk::Align::Start);
    list
}

fn view_pane(list: &gtk::ListBox, empty: &str) -> gtk::Stack {
    let status = adw::StatusPage::new();
    status.set_title("Nothing here");
    status.set_description(Some(empty));
    status.set_icon_name(Some("io.github.isyourbrainfoss.Lytt-symbolic"));
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(720);
    clamp.set_margin_top(12);
    clamp.set_margin_bottom(12);
    clamp.set_margin_start(12);
    clamp.set_margin_end(12);
    clamp.set_child(Some(list));
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&clamp));
    let stack = gtk::Stack::new();
    stack.add_named(&scroll, Some("list"));
    stack.add_named(&status, Some("empty"));
    stack.set_visible_child_name("empty");
    stack
}

fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_tooltip_text(Some(tooltip));
    button.add_css_class("flat");
    button.set_valign(gtk::Align::Center);
    button
}

fn clear(list: &gtk::ListBox) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
}

fn set_empty(list: &gtk::ListBox, empty: bool) {
    // The ScrolledWindow wraps the Clamp in a GtkViewport, so walk up to the
    // nearest Stack instead of counting parents.
    let Some(stack) = list
        .ancestor(gtk::Stack::static_type())
        .and_downcast::<gtk::Stack>()
    else {
        return;
    };
    stack.set_visible_child_name(if empty { "empty" } else { "list" });
}

fn app_menu() -> gio::Menu {
    let menu = gio::Menu::new();
    menu.append(Some("Subscribe"), Some("win.subscribe"));
    menu.append(Some("Refresh"), Some("win.refresh"));
    menu.append(Some("Import OPML"), Some("win.import-opml"));
    menu.append(Some("Export OPML"), Some("win.export-opml"));
    menu.append(Some("Preferences"), Some("win.preferences"));
    menu.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
    menu.append(Some("About Lytt"), Some("win.about"));
    menu.append(Some("Quit"), Some("win.quit"));
    menu
}

struct SpinRow {
    row: adw::ActionRow,
    spin: gtk::SpinButton,
}

fn spin_row(title: &str, seconds: i64) -> SpinRow {
    let row = adw::ActionRow::new();
    row.set_title(title);
    let spin = gtk::SpinButton::with_range(1.0, 180.0, 1.0);
    spin.set_value(seconds.max(1) as f64);
    spin.set_valign(gtk::Align::Center);
    row.add_suffix(&spin);
    SpinRow { row, spin }
}

fn apply_skip_labels(
    bar_back: &gtk::Button,
    np_back: Option<&gtk::Button>,
    bar_fwd: &gtk::Button,
    np_fwd: Option<&gtk::Button>,
    store: &Store,
) {
    let back = store.skip_back_ms() / 1000;
    let forward = store.skip_forward_ms() / 1000;
    bar_back.set_label(&format!("−{back}"));
    bar_fwd.set_label(&format!("+{forward}"));
    bar_back.set_tooltip_text(Some(&format!("Skip back {back} seconds")));
    bar_fwd.set_tooltip_text(Some(&format!("Skip forward {forward} seconds")));
    if let Some(np_back) = np_back {
        np_back.set_label(&format!("−{back}"));
        np_back.set_tooltip_text(Some(&format!("Skip back {back} seconds")));
    }
    if let Some(np_fwd) = np_fwd {
        np_fwd.set_label(&format!("+{forward}"));
        np_fwd.set_tooltip_text(Some(&format!("Skip forward {forward} seconds")));
    }
}

fn speed_label(speed: f64) -> String {
    if (speed - speed.round()).abs() < 0.01 {
        format!("{}×", speed.round() as i64)
    } else {
        format!("{speed}×")
    }
}

fn parse_size(default_w: i32, default_h: i32) -> (i32, i32) {
    let Ok(raw) = std::env::var("LYTT_SIZE") else {
        return (default_w, default_h);
    };
    let mut parts = raw.split('x');
    let width = parts
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default_w);
    let height = parts
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default_h);
    (width, height)
}

fn apply_scheme() {
    let Ok(scheme) = std::env::var("LYTT_COLOR_SCHEME") else {
        return;
    };
    let manager = adw::StyleManager::default();
    manager.set_color_scheme(match scheme.as_str() {
        "dark" => adw::ColorScheme::ForceDark,
        "light" => adw::ColorScheme::ForceLight,
        _ => adw::ColorScheme::Default,
    });
}

fn find_named(widget: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
    if widget.widget_name() == name {
        return Some(widget.clone());
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(found) = find_named(&current, name) {
            return Some(found);
        }
        child = current.next_sibling();
    }
    None
}

fn replace_child(parent: &gtk::Widget, old: &gtk::Widget, new_child: &impl IsA<gtk::Widget>) {
    if let Some(box_) = parent.downcast_ref::<gtk::Box>() {
        box_.remove(old);
        box_.append(new_child);
    }
}

/// `glib::SourceId` does not remove the source when dropped.
fn cancel_source(slot: &RefCell<Option<glib::SourceId>>) {
    if let Some(id) = slot.borrow_mut().take() {
        id.remove();
    }
}

fn libc_sigint() -> i32 {
    2
}

fn libc_sigterm() -> i32 {
    15
}

impl Window {
    fn search_itunes(&self) {
        self.ensure_subscribe();
        let Some(dialog) = self.subscribe_dialog.borrow().clone() else {
            return;
        };
        let Some(child) = dialog.child() else {
            return;
        };
        let Some(entry) = find_named(&child, "itunes-search").and_downcast::<gtk::SearchEntry>()
        else {
            return;
        };
        let term = entry.text().to_string();
        if term.trim().is_empty() {
            self.toast("Type a show name");
            return;
        }
        self.toast("Searching…");
        let tx = self.work_tx.clone();
        std::thread::spawn(move || match net::search_itunes(&term) {
            Ok(hits) => {
                let _ = tx.send(Work::Search(hits));
            }
            Err(err) => {
                let _ = tx.send(Work::Toast(err));
            }
        });
    }
}
