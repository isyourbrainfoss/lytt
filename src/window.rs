// SPDX-License-Identifier: GPL-3.0-or-later
//! Adaptive shell: sidebar of views on a wide window, one pane under 600 px,
//! and a player bar that opens the now-playing page.

use adw::prelude::*;
use gtk::{gio, glib};
use lytt::art;
use lytt::chapters;
use lytt::inhibit::Inhibit;
use lytt::model::{self, Episode, EpisodeRef, ItunesHit, Show, ShowPageState, show_page_state};
use lytt::mpris::{self, Cmd};
use lytt::net;
use lytt::opml;
use lytt::playback::{self, Transport};
use lytt::player::{Event, Player, SinkPref};
use lytt::store::{PlayNote, Store};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    LoginDone(std::result::Result<(), String>),
    LogoutDone(std::result::Result<(), String>),
    SyncDone(lytt::sync::SyncReport),
    /// Held remote positions matched after a feed refresh.
    SyncApplied,
    /// Episode search inside a show finished on a worker thread.
    EpisodeSearchDone {
        generation: u64,
        show_id: i64,
        query: String,
        result: std::result::Result<Vec<EpisodeRef>, String>,
    },
}

/// The episode details page, refilled when the episode changes.
struct DetailsPage {
    id: i64,
    page: adw::NavigationPage,
    body: gtk::Box,
    scroll: gtk::ScrolledWindow,
    /// The Play/Pause/Resume pill, kept in step by `refresh_chrome`.
    play: RefCell<Option<adw::ButtonContent>>,
    /// Started and not finished, so the pill says Resume.
    resumable: Cell<bool>,
}

/// The show page on top of the navigation stack, refilled when its feed
/// finishes refreshing.
struct ShowPage {
    id: i64,
    board: crate::episode_list::EpisodeBoard,
    status: adw::StatusPage,
    refresh: gtk::Button,
    page: adw::NavigationPage,
    search_toggle: gtk::ToggleButton,
    search_entry: gtk::SearchEntry,
    /// The query the list is filtered by. Empty when the full list shows.
    search_query: RefCell<String>,
}

/// Typing pause before an episode search starts.
const EPISODE_SEARCH_DELAY: Duration = Duration::from_millis(150);

struct PendingArt {
    picture: gtk::Picture,
    placeholder: gtk::Image,
    url: Option<String>,
    edge: u32,
}

const STARTUP_REFRESH_DELAY: Duration = Duration::from_secs(2);
/// Shows refreshed more recently than this are skipped at startup.
const STARTUP_REFRESH_AGE: Duration = Duration::from_secs(30 * 60);
const PERIODIC_REFRESH: Duration = Duration::from_secs(2 * 60 * 60);
/// Full sync after the first frame. Later than the feed refresh so the two
/// workers are not always stacked on the same second.
const STARTUP_SYNC_DELAY: Duration = Duration::from_secs(5);
/// Push pending plays after pause, stop, or a settled seek. One-shot.
const SYNC_PUSH_DELAY: Duration = Duration::from_secs(10);
const SEEK_NOTE_DELAY: Duration = Duration::from_secs(2);

struct PlayState {
    episode: Option<Episode>,
    from_queue: bool,
    speed: f64,
    sleep_at_end: bool,
    sleep_until: Option<Instant>,
    /// Time left on the sleep timer while paused. The timer only runs while
    /// audio plays.
    sleep_left: Option<Duration>,
    last_flush: Instant,
    scrub_until: Instant,
    shown_position: i64,
    /// The loaded episode ran to the end of its stream and nothing followed.
    /// Only then does the next play start again from 0. A pause near the end
    /// leaves this false, even when the episode is already marked played.
    ended: bool,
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
    continue_list: crate::episode_list::EpisodeBoard,
    queue_list: gtk::ListBox,
    new_list: crate::episode_list::EpisodeBoard,
    shows_list: gtk::ListBox,
    downloads_list: crate::episode_list::EpisodeBoard,
    bar_title: gtk::Label,
    bar_sub: gtk::Label,
    bar_show: gtk::Button,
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
    /// Virtual lists whose fill is already waiting on an idle. A second visit
    /// before that idle runs must not schedule another query.
    fills_queued: Cell<u8>,
    deferred_art: RefCell<Vec<PendingArt>>,
    show_page: RefCell<Option<ShowPage>>,
    details: RefCell<Option<DetailsPage>>,
    bar_status: gtk::Label,
    /// Shows with a feed fetch running, so each is fetched once at a time.
    refreshing: RefCell<std::collections::HashSet<i64>>,
    /// The last refresh failure per show, shown on its page until it works.
    refresh_errors: RefCell<std::collections::HashMap<i64, String>>,
    /// Background refreshes: errors are kept for the show page, no toasts.
    quiet_refresh: RefCell<HashSet<i64>>,
    /// Re-entry guard so a sidebar select inside `show_view` is not traced twice.
    in_show_view: Cell<bool>,
    /// One-shot push after pause or a settled seek. Not a repeating timer.
    sync_push: RefCell<Option<glib::SourceId>>,
    seek_note: RefCell<Option<glib::SourceId>>,
    /// Counts episode searches; a result from an older search is dropped.
    episode_search_generation: Cell<u64>,
    /// Debounce timer for typing in the show page search.
    episode_search_timer: RefCell<Option<glib::SourceId>>,
    sync_running: Cell<bool>,
    auth_busy: Cell<bool>,
    sync_group: RefCell<Option<adw::PreferencesGroup>>,
    sync_rows: RefCell<Vec<gtk::Widget>>,
    sync_form_gen: Cell<u64>,
    sync_form_error: RefCell<String>,
    /// Server and username typed into the login form, kept across a failed
    /// attempt so the form does not come back empty. Never the password.
    sync_draft: RefCell<(String, String)>,
    /// One-shot that matches held remote positions after feed refreshes.
    unmatched_retry: RefCell<Option<glib::SourceId>>,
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
        // On a phone the sidebar is the first page, so the main menu
        // (Preferences, OPML, About) has to be reachable from here too.
        let side_menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&app_menu())
            .tooltip_text("Main menu")
            .build();
        side_header.pack_end(&side_menu);
        let side_add = gtk::Button::from_icon_name("list-add-symbolic");
        side_add.set_tooltip_text(Some("Subscribe"));
        side_add.set_action_name(Some("win.subscribe"));
        side_header.pack_start(&side_add);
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
            .tooltip_text("Main menu")
            .build();
        header.pack_end(&menu_btn);
        let refresh_btn = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh_btn.set_tooltip_text(Some("Refresh feeds"));
        header.pack_start(&refresh_btn);
        let add_btn = gtk::Button::from_icon_name("list-add-symbolic");
        add_btn.set_tooltip_text(Some("Subscribe"));
        header.pack_start(&add_btn);

        let stack = gtk::Stack::new();
        let continue_list = crate::episode_list::EpisodeBoard::new(VIEWS[0].3);
        let queue_list = episode_list();
        let new_list = crate::episode_list::EpisodeBoard::new(VIEWS[2].3);
        let shows_list = episode_list();
        let downloads_list = crate::episode_list::EpisodeBoard::new(VIEWS[4].3);
        stack.add_named(&continue_list.stack(), Some("continue"));
        stack.add_named(&view_pane(&queue_list, VIEWS[1].3, false), Some("queue"));
        stack.add_named(&new_list.stack(), Some("new"));
        stack.add_named(&view_pane(&shows_list, VIEWS[3].3, true), Some("shows"));
        stack.add_named(&downloads_list.stack(), Some("downloads"));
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
        // −10 is on the now-playing page; +30 stays for skipping ads.
        breakpoint.add_setter(&bar.back, "visible", Some(&hidden));
        // Wide, the sidebar header carries Subscribe and the main menu; on
        // a phone the content page needs its own.
        let shown = true.to_value();
        menu_btn.set_visible(false);
        add_btn.set_visible(false);
        breakpoint.add_setter(&menu_btn, "visible", Some(&shown));
        breakpoint.add_setter(&add_btn, "visible", Some(&shown));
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
            bar_show: bar.show,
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
                sleep_left: None,
                last_flush: Instant::now(),
                scrub_until: Instant::now(),
                shown_position: 0,
                ended: false,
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
            fills_queued: Cell::new(0),
            deferred_art: RefCell::new(Vec::new()),
            show_page: RefCell::new(None),
            details: RefCell::new(None),
            bar_status: bar.status,
            refreshing: RefCell::new(std::collections::HashSet::new()),
            refresh_errors: RefCell::new(std::collections::HashMap::new()),
            quiet_refresh: RefCell::new(HashSet::new()),
            in_show_view: Cell::new(false),
            sync_push: RefCell::new(None),
            seek_note: RefCell::new(None),
            episode_search_generation: Cell::new(0),
            episode_search_timer: RefCell::new(None),
            sync_running: Cell::new(false),
            auth_busy: Cell::new(false),
            sync_group: RefCell::new(None),
            sync_rows: RefCell::new(Vec::new()),
            sync_form_gen: Cell::new(0),
            sync_form_error: RefCell::new(String::new()),
            sync_draft: RefCell::new((String::new(), String::new())),
            unmatched_retry: RefCell::new(None),
        });
        *this.me.borrow_mut() = Rc::downgrade(&this);
        this.bind_virtual(&this.continue_list, false);
        this.bind_virtual(&this.new_list, false);
        this.bind_virtual(&this.downloads_list, false);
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
            // Left behind when the app quit before an Undo toast closed.
            // Only with a readable library, or everything would look orphaned.
            if let Ok(downloads) = self.store.downloads_refs() {
                let keep: HashSet<std::path::PathBuf> = downloads
                    .into_iter()
                    .filter_map(|episode| episode.local_path.map(Into::into))
                    .collect();
                net::remove_orphans(&lytt::paths::downloads_dir(), &keep);
            }
            // New episodes without a manual refresh: once shortly after
            // start, off the first-frame path, then every two hours.
            // A scripted bench must not start a feed refresh under the timings.
            if !crate::interact::bench() {
                let this = self.rc();
                glib::timeout_add_local_once(STARTUP_REFRESH_DELAY, move || {
                    this.refresh_stale(STARTUP_REFRESH_AGE);
                });
                let this = self.rc();
                glib::timeout_add_local(PERIODIC_REFRESH, move || {
                    this.refresh_stale(PERIODIC_REFRESH - Duration::from_secs(600));
                    this.start_sync(false, false);
                    glib::ControlFlow::Continue
                });
                let this = self.rc();
                glib::timeout_add_local_once(STARTUP_SYNC_DELAY, move || {
                    this.start_sync(false, false);
                });
            }
        }
        if !crate::interact::bench() && std::env::var_os("LYTT_OPEN_PREFERENCES").is_some() {
            self.preferences();
            if std::env::var("LYTT_OPEN_PREFERENCES").ok().as_deref() == Some("quit") {
                let app = self.app.clone();
                glib::timeout_add_local_once(Duration::from_secs(1), move || {
                    app.quit();
                });
            }
        }
        self.trace.mark("deferred");
        if crate::interact::bench() {
            let this = self.rc();
            glib::idle_add_local_once(move || this.bench_step(0));
        }
    }

    /// Scripted pass for `LYTT_BENCH`. Each step runs, then the next one is
    /// scheduled after the following painted frame (or a 1.5 s fallback).
    fn bench_step(&self, step: usize) {
        let cont = match step {
            0 => {
                self.bench_open_largest_show();
                true
            }
            1 => {
                self.nav.pop();
                true
            }
            2 => {
                self.show_view("continue");
                true
            }
            3 => {
                self.show_view("queue");
                true
            }
            4 => {
                self.show_view("new");
                true
            }
            5 => {
                self.bench_show_more();
                true
            }
            6 => {
                self.show_view("shows");
                true
            }
            7 => {
                self.show_view("downloads");
                true
            }
            8 => {
                self.bench_open_episode();
                true
            }
            9 => {
                self.nav.pop();
                true
            }
            10 => {
                self.open_now_playing();
                true
            }
            11 => {
                self.nav.pop();
                true
            }
            12 => {
                self.bench_press_play();
                true
            }
            13 => {
                self.bench_search_results();
                true
            }
            14 => {
                self.bench_request_cover();
                true
            }
            _ => {
                self.bench_finish_cover(0);
                false
            }
        };
        if cont {
            self.bench_after_frame(step);
        }
    }

    fn bench_after_frame(&self, step: usize) {
        let gate = Rc::new(Cell::new(true));
        let advance: Rc<dyn Fn()> = {
            let this = self.rc();
            let gate = gate.clone();
            Rc::new(move || {
                if !gate.replace(false) {
                    return;
                }
                let this = this.clone();
                glib::timeout_add_local_once(Duration::from_millis(40), move || {
                    this.bench_step(step + 1);
                });
            })
        };
        if let Some(clock) = self.win.frame_clock() {
            let advance = advance.clone();
            let id_slot: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::new(RefCell::new(None));
            let slot = id_slot.clone();
            let win = self.win.clone();
            let id = clock.connect_after_paint(move |_| {
                if let Some(id) = slot.borrow_mut().take() {
                    if let Some(clock) = win.frame_clock() {
                        clock.disconnect(id);
                    }
                }
                advance();
            });
            *id_slot.borrow_mut() = Some(id);
        }
        glib::timeout_add_local_once(Duration::from_millis(1500), move || advance());
    }

    fn bench_open_largest_show(&self) {
        match self.store.largest_show_id() {
            Ok(Some(id)) => self.open_show(id),
            Ok(None) => eprintln!("lytt: bench: library has no shows"),
            Err(err) => eprintln!("lytt: bench: {err}"),
        }
    }

    fn bench_show_more(&self) {
        // Episode lists are virtualized, so there is no "Show more" row.
        eprintln!("trace: show-more absent");
    }

    fn bench_open_episode(&self) {
        let id = self
            .store
            .largest_show_id()
            .ok()
            .flatten()
            .and_then(|show| self.store.newest_episode_id(show).ok().flatten());
        if let Some(id) = id {
            self.open_episode(id);
        } else {
            eprintln!("lytt: bench: no episode to open");
        }
    }

    fn bench_press_play(&self) {
        let id = self
            .store
            .largest_show_id()
            .ok()
            .flatten()
            .and_then(|show| self.store.newest_episode_id(show).ok().flatten());
        if let Some(id) = id {
            self.play_id(id, false, true);
        }
    }

    fn bench_search_results(&self) {
        let hits = (0..30)
            .map(|index| ItunesHit {
                name: format!("Bench podcast {index} with a reasonably long name"),
                author: format!("Bench author {index}"),
                feed_url: format!("https://example.com/bench{index}.xml"),
                artwork: String::new(),
            })
            .collect();
        self.show_hits(hits);
    }

    fn bench_request_cover(&self) {
        let path =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/demo/harbour.png");
        let uri = model::file_uri(&path);
        self.art.request(
            &self.bar_cover,
            &self.bar_fallback,
            Some(&uri),
            art::THUMB_PX,
        );
    }

    /// Wait until the cover worker has applied (or give up), then quit.
    fn bench_finish_cover(&self, tries: u8) {
        self.drain_art();
        if tries < 40 && !self.art.is_idle() {
            let this = self.rc();
            glib::timeout_add_local_once(Duration::from_millis(50), move || {
                this.bench_finish_cover(tries + 1);
            });
            return;
        }
        let this = self.rc();
        glib::timeout_add_local_once(Duration::from_millis(80), move || {
            this.app.quit();
        });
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
        self.thaw_sleep();
        // Resuming cancels a push that was waiting on the pause. The pending
        // row stays and goes out on the next pause, or on the two-hour sync.
        cancel_source(&self.sync_push);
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
        self.freeze_sleep();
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

    /// Start, change or clear the sleep timer. A timer set while paused
    /// starts counting when audio plays.
    fn set_sleep(&self, length: Option<Duration>, at_end: bool) {
        let playing = self.audio_playing();
        {
            let mut play = self.play.borrow_mut();
            play.sleep_at_end = at_end;
            play.sleep_until = None;
            play.sleep_left = None;
            if let Some(length) = length {
                if playing {
                    play.sleep_until = Some(Instant::now() + length);
                } else {
                    play.sleep_left = Some(length);
                }
            }
        }
        self.refresh_chrome();
    }

    /// Stop the sleep countdown while paused, keeping the time left.
    fn freeze_sleep(&self) {
        let mut play = self.play.borrow_mut();
        if let Some(until) = play.sleep_until.take() {
            play.sleep_left = Some(until.saturating_duration_since(Instant::now()));
        }
    }

    fn thaw_sleep(&self) {
        let mut play = self.play.borrow_mut();
        if let Some(left) = play.sleep_left.take() {
            play.sleep_until = Some(Instant::now() + left);
        }
    }

    /// "12:34" left on the sleep timer, "End" for end of episode.
    fn sleep_text(&self) -> Option<String> {
        let play = self.play.borrow();
        if play.sleep_at_end {
            return Some("End of episode".into());
        }
        let left = play
            .sleep_until
            .map(|until| until.saturating_duration_since(Instant::now()))
            .or(play.sleep_left)?;
        Some(model::format_clock(left.as_millis() as i64 + 999))
    }

    fn clear_sleep_label(&self) {
        self.refresh_chrome();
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

        self.bind_list(&self.queue_list);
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
        self.bar_show.connect_clicked(move |_| {
            let id = this.play.borrow().episode.as_ref().map(|e| e.show_id);
            if let Some(id) = id {
                this.open_show(id);
            }
        });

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

        // Ctrl+F opens the episode search while a show page is on screen.
        // Capture phase, so a focused row or entry does not swallow it.
        let find = gtk::EventControllerKey::new();
        find.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = self.rc();
        find.connect_key_pressed(move |_, key, _, state| {
            let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            if ctrl
                && matches!(key, gtk::gdk::Key::f | gtk::gdk::Key::F)
                && this.open_episode_search()
            {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.win.add_controller(find);
    }

    fn wire_now_playing(&self, np: &NowPlaying) {
        let this = self.rc();
        np.show_btn.connect_clicked(move |_| {
            let id = this.play.borrow().episode.as_ref().map(|e| e.show_id);
            if let Some(id) = id {
                this.open_show(id);
            }
        });
        let this = self.rc();
        np.info.connect_clicked(move |_| {
            let id = this.play.borrow().episode.as_ref().map(|e| e.id);
            if let Some(id) = id {
                this.open_episode(id);
            }
        });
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
        let this = self.rc();
        let trace_win = self.win.clone();
        self.nav.connect_popped(move |_, page| {
            let label = match page.tag().as_deref() {
                Some("episode") => "back-episode",
                Some("show") => "back-show",
                _ => return,
            };
            let _trace = if this.first_frame_seen.get() {
                Some(crate::interact::FrameTrace::start(&trace_win, label))
            } else {
                None
            };
            match page.tag().as_deref() {
                Some("episode") => {
                    let mut open = this.details.borrow_mut();
                    if open.as_ref().is_some_and(|details| details.page == *page) {
                        *open = None;
                    }
                }
                Some("show") => {
                    let mut open = this.show_page.borrow_mut();
                    if open.as_ref().is_some_and(|show| show.page == *page) {
                        *open = None;
                        drop(open);
                        this.cancel_episode_search();
                    }
                }
                _ => {}
            }
        });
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
        let root = !self.in_show_view.replace(true);
        let _trace = if root && self.first_frame_seen.get() {
            Some(crate::interact::FrameTrace::start(
                &self.win,
                view_trace_label(name),
            ))
        } else {
            None
        };
        if self.stack.visible_child_name().as_deref() != Some(name) {
            self.stack.set_visible_child_name(name);
        }
        if let Some((_, title, _, _)) = VIEWS.iter().find(|view| view.0 == name) {
            self.content_title.set_text(title);
        }
        // Keep the sidebar in step when a view opens from code (import,
        // subscribe), not only from a sidebar click.
        let selected = self.sidebar.selected_row().map(|row| row.widget_name());
        if selected.as_deref() != Some(name) {
            let mut index = 0;
            while let Some(row) = self.sidebar.row_at_index(index) {
                if row.widget_name() == name {
                    self.sidebar.select_row(Some(&row));
                    break;
                }
                index += 1;
            }
        }
        self.split.set_show_content(true);
        self.ensure_view(name);
        if root {
            self.in_show_view.set(false);
        }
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
        if filled & bit != 0 && dirty & bit == 0 {
            return;
        }
        // Continue, New, and Downloads can be thousands of rows. Paint the
        // empty viewport first, then query. Queue and Shows stay synchronous:
        // they are short, and Queue still rebuilds a ListBox.
        let defer = self.first_frame_seen.get()
            && !self.capture.get()
            && matches!(bit, VIEW_CONTINUE | VIEW_NEW | VIEW_DOWNLOADS);
        if defer {
            if self.fills_queued.get() & bit != 0 {
                return;
            }
            self.fills_queued.set(self.fills_queued.get() | bit);
            let this = self.rc();
            // After the shell's paint, not on an idle: a default idle runs
            // before the next vsync, so it would be part of that first frame.
            crate::interact::after_next_paint(&self.win, move || {
                this.fills_queued.set(this.fills_queued.get() & !bit);
                let _trace = crate::interact::FrameTrace::start(&this.win, fill_trace_label(bit));
                this.fill_view(bit);
                this.views_filled.set(this.views_filled.get() | bit);
                this.views_dirty.set(this.views_dirty.get() & !bit);
            });
            return;
        }
        self.fill_view(bit);
        self.views_filled.set(filled | bit);
        self.views_dirty.set(dirty & !bit);
    }

    fn fill_view(&self, bit: u8) {
        match bit {
            VIEW_CONTINUE => {
                let rows = self.store.continue_list_refs().unwrap_or_default();
                self.continue_list.set_episodes(rows);
            }
            VIEW_QUEUE => self.fill_episode_list(
                &self.queue_list,
                &self.store.queue().unwrap_or_default(),
                RowKind::Queue,
            ),
            VIEW_NEW => {
                let rows = self.store.new_list_refs().unwrap_or_default();
                self.new_list.set_episodes(rows);
            }
            VIEW_SHOWS => self.fill_shows(),
            VIEW_DOWNLOADS => {
                let rows = self.store.downloads_refs().unwrap_or_default();
                self.downloads_list.set_episodes(rows);
            }
            _ => {}
        }
    }

    fn bind_list(&self, list: &gtk::ListBox) {
        let this = self.rc();
        list.connect_row_activated(move |_, row| {
            if let Ok(id) = row.widget_name().parse::<i64>() {
                this.open_episode(id);
            }
        });
    }

    /// Row factory for one recycled episode list. The board builds a screen
    /// of rows once and asks us to rebind them as the user scrolls.
    /// `in_show` is true on a show's own page, where the show name is
    /// redundant and is left out.
    fn bind_virtual(&self, board: &crate::episode_list::EpisodeBoard, in_show: bool) {
        let this = self.rc();
        board.connect_rows(
            move || this.setup_virtual_row(),
            {
                let this = self.rc();
                move |row, episode| this.bind_virtual_row(row, episode, in_show)
            },
            {
                let this = self.rc();
                move |row| this.unbind_virtual_row(row)
            },
        );
        let this = self.rc();
        board.connect_activate(move |id| this.open_episode(id));
    }

    fn setup_virtual_row(&self) -> gtk::Widget {
        let parts = virtual_row_parts();
        let this = self.rc();
        parts.play.connect_clicked(move |button| {
            let Some(id) = row_episode_id(button.upcast_ref()) else {
                return;
            };
            this.play_id(id, false, true);
        });
        let this = self.rc();
        parts.show.connect_clicked(move |button| {
            let Some(id) = row_episode_id(button.upcast_ref()) else {
                return;
            };
            if let Some(episode) = this.episode_on_screen(id) {
                this.open_show(episode.show_id);
            }
        });
        let this = self.rc();
        parts.menu.connect_clicked(move |button| {
            let Some(id) = row_episode_id(button.upcast_ref()) else {
                return;
            };
            let Some(episode) = this.episode_on_screen(id) else {
                return;
            };
            let actions = this.episode_actions(&episode, RowKind::Library);
            popup_menu(button, Rc::new(actions));
        });
        let text_click = self.row_open_gesture();
        parts.text.add_controller(text_click);
        let cover_click = self.row_open_gesture();
        parts.cover.add_controller(cover_click);
        parts.root.upcast()
    }

    /// Open the episode when the title or the cover is clicked, but not when
    /// the pointer moved far enough to be a scroll.
    fn row_open_gesture(&self) -> gtk::GestureClick {
        let click = gtk::GestureClick::new();
        let origin = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
        let pressed = origin.clone();
        click.connect_pressed(move |_, _, x, y| {
            pressed.set((x, y));
        });
        let this = self.rc();
        click.connect_released(move |gesture, n, x, y| {
            if n != 1 {
                return;
            }
            let (ox, oy) = origin.get();
            if (x - ox).abs() > 8.0 || (y - oy).abs() > 8.0 {
                return;
            }
            let Some(widget) = gesture.widget() else {
                return;
            };
            let Some(id) = row_episode_id(&widget) else {
                return;
            };
            this.open_episode(id);
        });
        click
    }

    fn episode_on_screen(&self, id: i64) -> Option<EpisodeRef> {
        if let Some(page) = self.show_page.borrow().as_ref()
            && let Some(episode) = page.board.episode_by_id(id)
        {
            return Some(episode);
        }
        self.continue_list
            .episode_by_id(id)
            .or_else(|| self.new_list.episode_by_id(id))
            .or_else(|| self.downloads_list.episode_by_id(id))
    }

    fn bind_virtual_row(&self, row: &gtk::Widget, episode: &EpisodeRef, in_show: bool) {
        let Some(parts) = row_parts(row) else {
            return;
        };
        parts.title.set_text(&episode.title);
        if episode.played {
            parts.title.add_css_class("dim-label");
        } else {
            parts.title.remove_css_class("dim-label");
        }
        parts.subtitle.set_text(&episode_subtitle(
            episode.played,
            episode.position_ms,
            episode.duration_ms,
            episode.published,
        ));
        let show_known = !in_show && !episode.show_title.is_empty();
        parts.show.set_visible(show_known);
        if show_known {
            parts.show_label.set_text(&episode.show_title);
            parts
                .show
                .update_property(&[gtk::accessible::Property::Label(&format!(
                    "Open show {}",
                    episode.show_title
                ))]);
        }
        parts
            .downloaded
            .set_visible(has_local_file(episode.local_path.as_deref()));
        parts.played.set_visible(episode.played);
        let playing = self.play.borrow().episode.as_ref().map(|item| item.id) == Some(episode.id);
        if playing {
            parts.root.add_css_class("episode-playing");
        } else {
            parts.root.remove_css_class("episode-playing");
        }
        let url = art::choose_art_url(&episode.image_url, &episode.show_image_url);
        self.art
            .request(&parts.picture, &parts.placeholder, url, art::THUMB_PX);
    }

    fn unbind_virtual_row(&self, row: &gtk::Widget) {
        let Some(parts) = row_parts(row) else {
            return;
        };
        parts.root.remove_css_class("episode-playing");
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
        outer.set_margin_start(if kind == RowKind::Queue { 2 } else { 8 });
        outer.set_margin_end(4);
        if kind == RowKind::Queue {
            outer.append(&self.queue_drag_handle(&row, episode.id));
        }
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
        // Two lines of title on a phone, then an ellipsis.
        let title = gtk::Label::new(Some(&episode.title));
        title.set_wrap(true);
        title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        title.set_lines(2);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_width_chars(1);
        title.set_halign(gtk::Align::Start);
        title.set_xalign(0.0);
        if episode.played {
            title.add_css_class("dim-label");
        }
        let meta = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        if has_local_file(episode.local_path.as_deref()) {
            let saved = gtk::Image::from_icon_name("folder-download-symbolic");
            saved.set_pixel_size(12);
            saved.add_css_class("dim-label");
            saved.set_tooltip_text(Some("Downloaded"));
            meta.append(&saved);
        }
        if episode.played {
            let done = gtk::Image::from_icon_name("object-select-symbolic");
            done.set_pixel_size(12);
            done.add_css_class("dim-label");
            done.set_tooltip_text(Some("Played"));
            meta.append(&done);
        }
        let mut queue_show = None;
        let subtitle = gtk::Label::new(Some(&episode_subtitle(
            episode.played,
            episode.position_ms,
            episode.duration_ms,
            episode.published,
        )));
        subtitle.add_css_class("dim-label");
        subtitle.add_css_class("caption");
        subtitle.set_halign(gtk::Align::Start);
        subtitle.set_xalign(0.0);
        meta.append(&subtitle);
        if !episode.show_title.is_empty() {
            let (show, show_label) = show_link(true, false);
            show_label.set_text(&episode.show_title);
            show.update_property(&[gtk::accessible::Property::Label(&format!(
                "Open show {}",
                episode.show_title
            ))]);
            let this = self.rc();
            let show_id = episode.show_id;
            show.connect_clicked(move |_| this.open_show(show_id));
            if kind == RowKind::Queue {
                // The drag handle leaves too little room beside the time.
                queue_show = Some(show);
            } else {
                meta.append(&show);
            }
        }
        text.append(&title);
        text.append(&meta);
        if let Some(show) = queue_show {
            text.append(&show);
        }
        outer.append(&text);
        let id = episode.id;
        let play = icon_button("media-playback-start-symbolic", "Play");
        let this = self.rc();
        let from_queue = kind == RowKind::Queue;
        play.connect_clicked(move |_| this.play_id(id, from_queue, true));
        outer.append(&play);
        outer.append(&row_menu(
            self.episode_actions(&EpisodeRef::from_episode(episode), kind),
        ));
        row.set_child(Some(&outer));
        row
    }

    /// Everything a row's menu offers, also used by the details page.
    fn episode_actions(&self, episode: &EpisodeRef, kind: RowKind) -> Vec<RowAction<'static>> {
        let id = episode.id;
        let mut actions: Vec<RowAction<'static>> = Vec::new();
        let this = self.rc();
        actions.push((
            "help-about-symbolic",
            "Details",
            Box::new(move || this.open_episode(id)),
        ));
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
            }
        }
        if has_local_file(episode.local_path.as_deref()) {
            let this = self.rc();
            actions.push((
                "user-trash-symbolic",
                "Delete download",
                Box::new(move || this.remove_download(id)),
            ));
        } else if !episode.audio_url.is_empty() {
            let this = self.rc();
            actions.push((
                "folder-download-symbolic",
                "Download",
                Box::new(move || this.download(id)),
            ));
        }
        let this = self.rc();
        if episode.played {
            actions.push((
                "edit-undo-symbolic",
                "Mark as unplayed",
                Box::new(move || this.set_played(id, false)),
            ));
        } else {
            actions.push((
                "object-select-symbolic",
                "Mark as played",
                Box::new(move || this.set_played(id, true)),
            ));
        }
        actions
    }

    /// A drag handle for queue rows. Dragging starts only from the handle,
    /// so a touch scroll over the row still scrolls.
    fn queue_drag_handle(&self, row: &gtk::ListBoxRow, id: i64) -> gtk::Widget {
        let handle = gtk::Image::from_icon_name("list-drag-handle-symbolic");
        handle.add_css_class("dim-label");
        handle.set_tooltip_text(Some("Drag to reorder"));
        handle.set_margin_start(4);
        handle.set_margin_end(2);
        handle.set_valign(gtk::Align::Center);
        let source = gtk::DragSource::new();
        source.set_actions(gtk::gdk::DragAction::MOVE);
        source.connect_prepare(move |_, _, _| {
            Some(gtk::gdk::ContentProvider::for_value(&id.to_value()))
        });
        let row_for_icon = row.clone();
        source.connect_drag_begin(move |source, _| {
            let paintable = gtk::WidgetPaintable::new(Some(&row_for_icon));
            source.set_icon(Some(&paintable), 24, 24);
        });
        handle.add_controller(source);
        let target = gtk::DropTarget::new(i64::static_type(), gtk::gdk::DragAction::MOVE);
        let this = self.rc();
        target.connect_drop(move |_, value, _, _| {
            let Ok(dragged) = value.get::<i64>() else {
                return false;
            };
            this.drop_in_queue(dragged, id);
            true
        });
        row.add_controller(target);
        handle.upcast()
    }

    fn drop_in_queue(&self, dragged: i64, onto: i64) {
        let Ok(ids) = self.store.queue_ids() else {
            return;
        };
        let reordered = playback::move_in_order(&ids, dragged, onto);
        if reordered != ids {
            let _ = self.store.queue_reorder(&reordered);
            self.reload_lists();
        }
    }

    fn set_played(&self, id: i64, played: bool) {
        if let Err(err) = self.store.mark_played(id, played) {
            self.toast(&err);
            return;
        }
        cancel_source(&self.seek_note);
        self.arm_sync_push();
        let current = self.play.borrow().episode.as_ref().map(|e| e.id) == Some(id);
        if current {
            if let Some(episode) = self.play.borrow_mut().episode.as_mut() {
                episode.played = played;
            }
        }
        if let Some(show) = self.show_page.borrow().as_ref().map(|page| page.id) {
            self.update_show_page(show);
        }
        self.reload_lists();
        self.fill_details();
        self.toast(if played {
            "Marked as played"
        } else {
            "Marked as unplayed"
        });
    }

    fn mark_show_played(&self, show_id: i64) {
        match self.store.mark_show_played(show_id) {
            Ok(0) => self.toast("Everything here is already played"),
            Ok(count) => {
                self.toast(&format!("Marked {count} episodes as played"));
                cancel_source(&self.seek_note);
                self.arm_sync_push();
            }
            Err(err) => self.toast(&err),
        }
        self.update_show_page(show_id);
        self.reload_lists();
    }

    /// Play an episode from a point, for chapters on the details page.
    fn play_at(&self, id: i64, ms: i64) {
        let current = self.play.borrow().episode.as_ref().map(|e| e.id) == Some(id);
        if !current {
            // Start at the chapter: a seek right after loading is lost while
            // the stream is still opening.
            let Ok(Some(mut episode)) = self.store.episode(id) else {
                return;
            };
            episode.position_ms = ms.max(0);
            episode.played = false;
            self.load_episode(episode, false, true);
            return;
        }
        self.seek_to(ms);
        if !self.audio_playing() {
            self.toggle_play();
        }
    }

    fn open_episode(&self, id: i64) {
        let _trace = if self.first_frame_seen.get() {
            Some(crate::interact::FrameTrace::start(
                &self.win,
                "open-episode",
            ))
        } else {
            None
        };
        if !self.store.episode_exists(id).unwrap_or(false) {
            return;
        }
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(12);
        body.set_margin_bottom(24);
        body.set_margin_start(16);
        body.set_margin_end(16);
        let clamp = adw::Clamp::new();
        clamp.set_maximum_size(640);
        clamp.set_child(Some(&body));
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_hscrollbar_policy(gtk::PolicyType::Never);
        scroll.set_vexpand(true);
        scroll.set_child(Some(&clamp));
        let header = adw::HeaderBar::new();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&scroll));
        let page = adw::NavigationPage::builder()
            .title("Episode")
            .tag("episode")
            .child(&toolbar)
            .build();
        let this = self.rc();
        page.connect_hidden(move |hidden| {
            let leaving = hidden.parent().is_none();
            let mut open = this.details.borrow_mut();
            if open.as_ref().map(|d| &d.page) == Some(hidden) && leaving {
                *open = None;
            }
        });
        *self.details.borrow_mut() = Some(DetailsPage {
            id,
            page: page.clone(),
            body,
            scroll: scroll.clone(),
            play: RefCell::new(None),
            resumable: Cell::new(false),
        });
        if self.nav.visible_page().and_then(|p| p.tag()).as_deref() == Some("episode") {
            self.nav.pop();
        }
        self.nav.push(&page);
        let this = self.rc();
        if self.first_frame_seen.get() {
            crate::interact::after_next_paint(&self.win, move || {
                let _fill = crate::interact::FrameTrace::start(&this.win, "open-episode-fill");
                this.load_open_episode();
            });
        } else {
            self.load_open_episode();
        }
    }

    /// Show notes and chapters, after the details page is already on screen.
    fn load_open_episode(&self) {
        let Some(id) = self.details.borrow().as_ref().map(|page| page.id) else {
            return;
        };
        let Ok(Some(episode)) = self.store.episode(id) else {
            return;
        };
        if self.store.chapters(id).unwrap_or_default().is_empty() {
            if !episode.chapters_url.is_empty() {
                self.fetch_remote_chapters(id, episode.chapters_url.clone());
            } else {
                self.attach_local_chapters(&episode);
            }
        }
        self.fill_details();
    }

    /// Keep the details page's play pill in step with playback.
    fn sync_details_play(&self) {
        let Some((id, content)) = self
            .details
            .borrow()
            .as_ref()
            .and_then(|d| d.play.borrow().clone().map(|content| (d.id, content)))
        else {
            return;
        };
        let current = self.play.borrow().episode.as_ref().map(|e| e.id) == Some(id);
        let playing = current && self.audio_playing();
        let resumable = current
            || self
                .details
                .borrow()
                .as_ref()
                .is_some_and(|d| d.resumable.get());
        let (icon, label) = if playing {
            ("media-playback-pause-symbolic", "Pause")
        } else if resumable {
            ("media-playback-start-symbolic", "Resume")
        } else {
            ("media-playback-start-symbolic", "Play")
        };
        if content.label() != label {
            content.set_label(label);
            content.set_icon_name(icon);
        }
    }

    fn fill_details(&self) {
        let Some((id, body, scroll)) = self
            .details
            .borrow()
            .as_ref()
            .map(|d| (d.id, d.body.clone(), d.scroll.clone()))
        else {
            return;
        };
        let Ok(Some(episode)) = self.store.episode(id) else {
            return;
        };
        // Refills come from background refreshes too; keep the reader's
        // place in the show notes.
        let offset = scroll.vadjustment().value();
        if offset > 0.0 {
            let adjustment = scroll.vadjustment();
            glib::idle_add_local_once(move || adjustment.set_value(offset));
        }
        while let Some(child) = body.first_child() {
            body.remove(&child);
        }
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let cover = crate::covers::detail_cover();
        let url = art::choose_art_url(&episode.image_url, &episode.show_image_url);
        self.art
            .request(&cover.picture, &cover.placeholder, url, art::LARGE_PX);
        cover.root.set_valign(gtk::Align::Start);
        top.append(&cover.root);
        let heading = gtk::Box::new(gtk::Orientation::Vertical, 4);
        heading.set_hexpand(true);
        heading.set_valign(gtk::Align::Center);
        let title = gtk::Label::new(Some(&episode.title));
        title.add_css_class("title-3");
        title.set_wrap(true);
        title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        title.set_xalign(0.0);
        title.set_width_chars(1);
        heading.append(&title);
        if !episode.show_title.is_empty() {
            let (show, label) = show_link(false, true);
            show.add_css_class("show-link-large");
            show.set_halign(gtk::Align::Fill);
            label.set_text(&episode.show_title);
            label.set_wrap(true);
            label.set_max_width_chars(40);
            label.set_ellipsize(gtk::pango::EllipsizeMode::None);
            show.update_property(&[gtk::accessible::Property::Label(&format!(
                "Open show {}",
                episode.show_title
            ))]);
            let this = self.rc();
            let show_id = episode.show_id;
            show.connect_clicked(move |_| this.open_show(show_id));
            heading.append(&show);
        }
        let mut facts = Vec::new();
        let date = model::format_date(episode.published);
        if !date.is_empty() {
            facts.push(date);
        }
        let shown = shown_position(&episode);
        if let Some(left) = model::time_left(
            shown,
            playback::effective_duration(episode.duration_ms, shown),
        ) {
            facts.push(left);
        }
        if episode.played {
            facts.push("Played".into());
        }
        if has_local_file(episode.local_path.as_deref()) {
            facts.push("Downloaded".into());
        } else if self.downloading.borrow().contains(&id) {
            facts.push("Downloading…".into());
        }
        let meta = gtk::Label::new(Some(&facts.join(" · ")));
        meta.add_css_class("dim-label");
        meta.add_css_class("caption");
        meta.set_wrap(true);
        meta.set_xalign(0.0);
        heading.append(&meta);
        top.append(&heading);
        body.append(&top);

        let play = gtk::Button::new();
        let content = adw::ButtonContent::new();
        play.set_child(Some(&content));
        if let Some(details) = self.details.borrow().as_ref() {
            *details.play.borrow_mut() = Some(content);
            details
                .resumable
                .set(episode.position_ms > 0 && !episode.played);
        }
        self.sync_details_play();
        play.add_css_class("pill");
        play.add_css_class("suggested-action");
        play.set_halign(gtk::Align::Start);
        let this = self.rc();
        play.connect_clicked(move |_| {
            let current = this.play.borrow().episode.as_ref().map(|e| e.id) == Some(id);
            if current {
                this.toggle_play();
            } else {
                this.play_id(id, false, true);
            }
            this.sync_details_play();
        });
        body.append(&play);

        // Wraps onto more lines on a phone instead of widening the page.
        let actions = gtk::FlowBox::new();
        actions.set_selection_mode(gtk::SelectionMode::None);
        actions.set_column_spacing(6);
        actions.set_row_spacing(6);
        actions.set_max_children_per_line(4);
        actions.set_homogeneous(false);
        for (icon, text, act) in self
            .episode_actions(&EpisodeRef::from_episode(&episode), RowKind::Library)
            .into_iter()
            .skip(1)
        {
            let button = gtk::Button::new();
            button.set_child(Some(
                &adw::ButtonContent::builder()
                    .icon_name(icon)
                    .label(text)
                    .build(),
            ));
            let this = self.rc();
            button.connect_clicked(move |_| {
                act();
                this.fill_details();
            });
            actions.insert(&button, -1);
        }
        body.append(&actions);

        let chapters = self.store.chapters(id).unwrap_or_default();
        if !chapters.is_empty() {
            let heading = gtk::Label::new(Some("Chapters"));
            heading.add_css_class("heading");
            heading.set_xalign(0.0);
            heading.set_margin_top(8);
            body.append(&heading);
            let list = gtk::ListBox::new();
            list.add_css_class("boxed-list");
            list.set_selection_mode(gtk::SelectionMode::None);
            for chapter in &chapters {
                let row = adw::ActionRow::new();
                row.set_title(&glib::markup_escape_text(&chapter.title));
                row.set_title_lines(2);
                row.add_prefix(&{
                    let time = gtk::Label::new(Some(&model::format_clock(chapter.start_ms)));
                    time.set_width_chars(5);
                    time.set_xalign(1.0);
                    time.add_css_class("numeric");
                    time.add_css_class("dim-label");
                    time
                });
                row.set_activatable(true);
                let this = self.rc();
                let start = chapter.start_ms;
                row.connect_activated(move |_| this.play_at(id, start));
                list.append(&row);
            }
            body.append(&list);
        }

        let notes = model::notes_markup(&episode.description);
        if !notes.trim().is_empty() {
            let heading = gtk::Label::new(Some("Show notes"));
            heading.add_css_class("heading");
            heading.set_xalign(0.0);
            heading.set_margin_top(8);
            body.append(&heading);
            let label = gtk::Label::new(None);
            if label_markup_ok(&notes) {
                label.set_markup(&notes);
            } else {
                label.set_text(&model::plain_text(&episode.description));
            }
            label.set_wrap(true);
            label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            label.set_xalign(0.0);
            label.set_width_chars(1);
            label.set_selectable(true);
            label.add_css_class("show-notes");
            body.append(&label);
        }
    }

    fn play_id(&self, id: i64, from_queue: bool, autoplay: bool) {
        let _trace = if self.first_frame_seen.get() {
            Some(crate::interact::FrameTrace::start(&self.win, "play"))
        } else {
            None
        };
        let Ok(Some(episode)) = self.store.episode(id) else {
            return;
        };
        self.load_episode(episode, from_queue, autoplay);
    }

    fn load_episode(&self, mut episode: Episode, from_queue: bool, autoplay: bool) {
        let speed = self.play.borrow().speed;
        // A finished episode starts again from 0. One that was only paused
        // near the end, even if already marked played, keeps its position.
        let start =
            playback::resume_position(episode.position_ms, episode.duration_ms, episode.played);
        // Loaded at 0 because it had finished: play starts at the top, and
        // the pipeline may still sit at the end if this is the same episode.
        let finished_at_top = start == 0 && start != episode.position_ms;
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
            play.ended = finished_at_top;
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
        let _trace = if self.first_frame_seen.get() {
            Some(crate::interact::FrameTrace::start(&self.win, "play"))
        } else {
            None
        };
        if self.play.borrow().episode.is_none() {
            self.toast("Choose an episode first");
            return;
        }
        if self.audio_playing() {
            self.user_pause();
        } else if self.audio_has_media() {
            if self.play.borrow().ended {
                // The stream ran to its end: start over instead of ending at once.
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
                if self.play.borrow().ended {
                    self.play.borrow_mut().ended = false;
                    self.seek_to(0);
                }
                self.load_episode(episode, from_queue, true);
            }
        }
    }

    fn user_pause(&self) {
        self.audio_pause();
        self.flush_position();
        self.flush_play_note();
        self.arm_sync_push();
        self.sync_inhibit();
        self.refresh_chrome();
        self.publish_mpris(false);
        // Do not quit when hidden: the lock screen, the car or a headset may
        // press play again. A one-shot exits after HIDDEN_PAUSED_EXIT instead.
    }

    fn user_stop(&self) {
        self.audio_pause();
        self.seek_to(0);
        // Stop seeks to 0. That position is what the other apps receive, so a
        // remote device can treat the episode as not started.
        self.flush_play_note();
        self.arm_sync_push();
        self.sync_inhibit();
    }

    fn seek_to(&self, ms: i64) {
        let Some(episode) = self.play.borrow().episode.clone() else {
            return;
        };
        let ms = ms.max(0);
        self.play.borrow_mut().ended = false;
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
        self.schedule_seek_note();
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
                    self.clear_sleep_label();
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
        if ms <= 0 {
            return;
        }
        let _ = self.store.set_duration(episode.id, ms);
        // The stream length replaces the feed length, which is often shorter.
        if let Some(current) = self.play.borrow_mut().episode.as_mut() {
            current.duration_ms = Some(ms);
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
        cancel_source(&self.seek_note);
        let _ = self.store.note_play(episode.id, PlayNote::Played);
        self.arm_sync_push();
        self.audio_pause();
        // The stream sits at its end. Rewind it and show 0, which is what
        // Transport::End stored, so a later flush cannot write the end
        // position back and the next play starts from the top.
        self.audio_seek(0);
        {
            let mut play = self.play.borrow_mut();
            play.ended = true;
            play.shown_position = 0;
            if let Some(current) = play.episode.as_mut() {
                current.position_ms = 0;
                current.played = true;
            }
        }
        self.play.borrow_mut().sleep_at_end = false;
        self.clear_sleep_label();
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
        if has_local_file(episode.local_path.as_deref()) {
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
            has_local_file(episode.local_path.as_deref()),
            in_flight,
        ) {
            self.start_download(episode.id, true);
        }
    }

    /// Forget the file at once but delete it only when the toast goes away
    /// without Undo.
    fn remove_download(&self, id: i64) {
        let Ok(Some(episode)) = self.store.episode(id) else {
            return;
        };
        let Some(path) = episode.local_path.filter(|path| !path.is_empty()) else {
            return;
        };
        let _ = self.store.set_local_path(id, None);
        self.reload_lists();
        self.fill_details();
        let toast = adw::Toast::new("Download deleted");
        toast.set_button_label(Some("Undo"));
        toast.set_timeout(5);
        let undone = Rc::new(Cell::new(false));
        let this = self.rc();
        let undo_path = path.clone();
        let flag = undone.clone();
        toast.connect_button_clicked(move |_| {
            flag.set(true);
            let _ = this.store.set_local_path(id, Some(&undo_path));
            this.reload_lists();
            this.fill_details();
        });
        toast.connect_dismissed(move |_| {
            if !undone.get() {
                let _ = std::fs::remove_file(&path);
            }
        });
        self.toast.add_toast(toast);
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

    /// Refresh shows not fetched for `max_age`, without toasts.
    fn refresh_stale(&self, max_age: Duration) {
        let shows = self
            .store
            .shows_needing_refresh(max_age.as_secs() as i64)
            .unwrap_or_default();
        for show in shows {
            if self.refreshing.borrow().contains(&show.id) {
                continue;
            }
            self.quiet_refresh.borrow_mut().insert(show.id);
            self.refresh_show(show.id, show.feed_url, show.title);
        }
    }

    fn refresh_show_id(&self, id: i64) {
        let Ok(Some(show)) = self.store.show(id) else {
            return;
        };
        self.refresh_show(show.id, show.feed_url, show.title);
    }

    fn on_show_refreshed(&self, id: i64, title: &str, result: std::result::Result<usize, String>) {
        self.refreshing.borrow_mut().remove(&id);
        let quiet = self.quiet_refresh.borrow_mut().remove(&id);
        match result {
            Ok(_) => {
                self.refresh_errors.borrow_mut().remove(&id);
            }
            Err(err) if quiet => {
                eprintln!("lytt: background refresh of {title}: {err}");
                self.refresh_errors.borrow_mut().insert(id, err);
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
        self.arm_unmatched_retry();
    }

    /// Match held remote positions against newly fetched episodes. Startup
    /// refreshes many shows at once, so this waits for them to settle, and
    /// the matching runs on a worker, not the GTK thread.
    fn arm_unmatched_retry(&self) {
        if self.store.sync_account().ok().flatten().is_none() {
            return;
        }
        cancel_source(&self.unmatched_retry);
        let this = self.rc();
        let id = glib::timeout_add_local_once(Duration::from_secs(3), move || {
            this.unmatched_retry.borrow_mut().take();
            let loaded = this.sync_protected_episode();
            let store = this.store.clone();
            let tx = this.work_tx.clone();
            std::thread::spawn(move || {
                if lytt::sync::retry_unmatched(&store, loaded).unwrap_or(false) {
                    let _ = tx.send(Work::SyncApplied);
                }
            });
        });
        *self.unmatched_retry.borrow_mut() = Some(id);
    }

    /// Refill the open show page if it is the show `id`.
    fn update_show_page(&self, id: i64) {
        let open = self.show_page.borrow().as_ref().map(|page| page.id);
        if open == Some(id) {
            self.fill_show_page();
        }
    }

    fn fill_show_page(&self) {
        let Some((id, board, status, refresh)) = self.show_page.borrow().as_ref().map(|page| {
            (
                page.id,
                page.board.clone(),
                page.status.clone(),
                page.refresh.clone(),
            )
        }) else {
            return;
        };
        let episodes = self.store.episodes_for_show_list(id);
        let refreshing = self.refreshing.borrow().contains(&id);
        let error = match &episodes {
            Ok(_) => self.refresh_errors.borrow().get(&id).cloned(),
            Err(err) => Some(err.clone()),
        };
        let episodes = episodes.unwrap_or_default();
        refresh.set_sensitive(!refreshing);
        let state = show_page_state(episodes.len(), refreshing, error.as_deref());
        apply_show_status(&status, &state, &self.rc(), id);
        // Subscribing by URL names the page after the URL until the feed's
        // own title arrives.
        if let Ok(Some(show)) = self.store.show(id) {
            if let Some(page) = self.show_page.borrow().as_ref() {
                if !show.title.is_empty() && page.page.title() != show.title {
                    page.page.set_title(&show.title);
                }
            }
        }
        let query = self
            .show_page
            .borrow()
            .as_ref()
            .map(|page| page.search_query.borrow().clone())
            .unwrap_or_default();
        if !query.is_empty() && !episodes.is_empty() {
            cancel_source(&self.episode_search_timer);
            // Keep the filtered view: search again instead of showing
            // everything. The current rows stay until the result arrives.
            self.start_episode_search(id, query);
            return;
        }
        // An empty show keeps its own status (fetching, failed, no episodes).
        board.set_episodes(episodes);
    }

    /// Drop any pending or running episode search result.
    fn cancel_episode_search(&self) {
        cancel_source(&self.episode_search_timer);
        self.episode_search_generation
            .set(self.episode_search_generation.get().wrapping_add(1));
    }

    /// The text in the open show page's search entry, if the search is open.
    fn episode_search_text(&self) -> Option<(i64, String)> {
        let page = self.show_page.borrow();
        let page = page.as_ref()?;
        if !page.search_toggle.is_active() {
            return Some((page.id, String::new()));
        }
        Some((page.id, page.search_entry.text().trim().to_string()))
    }

    /// The search entry changed. Clearing restores the full list at once;
    /// typing starts a search after a short pause.
    fn on_episode_search_changed(&self) {
        let Some((id, query)) = self.episode_search_text() else {
            return;
        };
        self.cancel_episode_search();
        if let Some(page) = self.show_page.borrow().as_ref() {
            *page.search_query.borrow_mut() = query.clone();
        }
        if query.is_empty() {
            self.fill_show_page();
            return;
        }
        let this = self.rc();
        let timer = glib::timeout_add_local_once(EPISODE_SEARCH_DELAY, move || {
            this.episode_search_timer.borrow_mut().take();
            this.start_episode_search(id, query);
        });
        *self.episode_search_timer.borrow_mut() = Some(timer);
    }

    /// Run the search on a worker thread so a long show does not stall typing.
    fn start_episode_search(&self, show_id: i64, query: String) {
        let generation = self.episode_search_generation.get().wrapping_add(1);
        self.episode_search_generation.set(generation);
        let store = self.store.clone();
        let tx = self.work_tx.clone();
        std::thread::spawn(move || {
            let result = store.search_episodes_for_show(show_id, &query);
            let _ = tx.send(Work::EpisodeSearchDone {
                generation,
                show_id,
                query,
                result,
            });
        });
    }

    fn on_episode_search_done(
        &self,
        generation: u64,
        show_id: i64,
        query: &str,
        result: std::result::Result<Vec<EpisodeRef>, String>,
    ) {
        if generation != self.episode_search_generation.get() {
            return;
        }
        let current = self.episode_search_text();
        let Some((open_id, current_query)) = current else {
            return;
        };
        if open_id != show_id || current_query != query {
            return;
        }
        let still_wanted = self
            .show_page
            .borrow()
            .as_ref()
            .is_some_and(|page| *page.search_query.borrow() == query);
        if !still_wanted {
            return;
        }
        match result {
            Ok(episodes) => self.show_episode_search_results(show_id, query, episodes),
            Err(err) => self.toast(&err),
        }
    }

    fn show_episode_search_results(&self, show_id: i64, query: &str, episodes: Vec<EpisodeRef>) {
        let Some((board, status)) = self
            .show_page
            .borrow()
            .as_ref()
            .filter(|page| page.id == show_id)
            .map(|page| (page.board.clone(), page.status.clone()))
        else {
            return;
        };
        if episodes.is_empty() && !query.is_empty() {
            status.set_icon_name(Some("system-search-symbolic"));
            status.set_title("No matching episodes");
            status.set_description(Some("Try a different search term."));
            status.set_child(None::<&gtk::Widget>);
        }
        board.set_episodes(episodes);
        if std::env::var_os("LYTT_TRACE").is_some() {
            eprintln!("lytt: trace episode-search {query:?} shown");
        }
    }

    /// Ctrl+F on the show page opens the episode search and focuses it.
    fn open_episode_search(&self) -> bool {
        let visible = self.nav.visible_page();
        let Some((toggle, entry)) = self
            .show_page
            .borrow()
            .as_ref()
            .filter(|page| visible.as_ref() == Some(&page.page))
            .map(|page| (page.search_toggle.clone(), page.search_entry.clone()))
        else {
            return false;
        };
        toggle.set_active(true);
        entry.grab_focus();
        entry.select_region(0, -1);
        true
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
        let _trace = if self.first_frame_seen.get() {
            Some(crate::interact::FrameTrace::start(&self.win, "open-show"))
        } else {
            None
        };
        let Ok(Some(show)) = self.store.show(id) else {
            return;
        };
        // From Now playing: close it first, so Back from the show goes to
        // where the user was before. A show already open further down the
        // stack is returned to instead of being stacked again.
        if self.now_playing_showing() {
            self.nav.pop();
        }
        let name = format!("show-{id}");
        let open = self
            .nav
            .navigation_stack()
            .iter::<adw::NavigationPage>()
            .flatten()
            .find(|page| page.widget_name() == name);
        if let Some(open) = open {
            if self.nav.visible_page().as_ref() != Some(&open) {
                self.nav.pop_to_page(&open);
            }
            return;
        }
        let board = crate::episode_list::EpisodeBoard::new("This show has no episodes yet.");
        self.bind_virtual(&board, true);
        let pane = board.stack();
        let Some(status) = board.status() else {
            return;
        };
        self.cancel_episode_search();
        let header = adw::HeaderBar::new();
        let refresh = icon_button("view-refresh-symbolic", "Refresh this show");
        header.pack_start(&refresh);
        let search_toggle = gtk::ToggleButton::new();
        search_toggle.set_icon_name("system-search-symbolic");
        search_toggle.set_tooltip_text(Some("Search episodes"));
        search_toggle.add_css_class("flat");
        search_toggle.set_valign(gtk::Align::Center);
        header.pack_end(&search_toggle);
        let search_entry = gtk::SearchEntry::new();
        search_entry.set_placeholder_text(Some("Search episodes"));
        search_entry.set_hexpand(true);
        let search_bar = gtk::SearchBar::new();
        search_bar.set_child(Some(&search_entry));
        search_bar.connect_entry(&search_entry);
        search_toggle
            .bind_property("active", &search_bar, "search-mode-enabled")
            .bidirectional()
            .sync_create()
            .build();
        // A menu instead of more header buttons, so the title still fits
        // at 360 px.
        let this = self.rc();
        let this_unsub = self.rc();
        let show_id = show.id;
        let show_title = show.title.clone();
        let more = row_menu(vec![
            (
                "object-select-symbolic",
                "Mark all as played",
                Box::new(move || this.mark_show_played(show_id)),
            ),
            (
                "user-trash-symbolic",
                "Unsubscribe…",
                Box::new(move || this_unsub.confirm_unsubscribe(show_id, show_title.clone())),
            ),
        ]);
        more.set_tooltip_text(Some("Show menu"));
        more.remove_css_class("flat");
        header.pack_end(&more);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&search_bar);
        toolbar.set_content(Some(&pane));
        let page = adw::NavigationPage::new(&toolbar, &show.title);
        page.set_tag(Some("show"));
        page.set_widget_name(&name);
        let this = self.rc();
        refresh.connect_clicked(move |_| this.refresh_show_id(show_id));
        let this = self.rc();
        page.connect_hidden(move |hidden| {
            let leaving = hidden.parent().is_none();
            let mut open = this.show_page.borrow_mut();
            if open.as_ref().map(|p| &p.page) == Some(hidden) && leaving {
                *open = None;
                drop(open);
                this.cancel_episode_search();
            }
        });
        *self.show_page.borrow_mut() = Some(ShowPage {
            id: show.id,
            board,
            status,
            refresh,
            page: page.clone(),
            search_toggle: search_toggle.clone(),
            search_entry: search_entry.clone(),
            search_query: RefCell::new(String::new()),
        });
        let this = self.rc();
        search_entry.connect_search_changed(move |_| this.on_episode_search_changed());
        let this = self.rc();
        search_entry.connect_stop_search(move |_| {
            if let Some(page) = this.show_page.borrow().as_ref() {
                page.search_toggle.set_active(false);
            }
        });
        let this = self.rc();
        search_toggle.connect_toggled(move |toggle| {
            if !toggle.is_active() {
                // Closing the search restores the full list right away.
                this.cancel_episode_search();
                let had_query = this.show_page.borrow().as_ref().is_some_and(|page| {
                    let had = !page.search_query.borrow().is_empty();
                    page.search_query.borrow_mut().clear();
                    had
                });
                if had_query {
                    this.fill_show_page();
                }
            }
        });
        // The shell paints before the episode query. A show opened before the
        // first frame (none today) still fills immediately so that frame has rows.
        self.nav.push(&page);
        let this = self.rc();
        if self.first_frame_seen.get() {
            // The open-show trace armed its paint callback before this, so
            // the shell frame is recorded and then this fill runs.
            crate::interact::after_next_paint(&self.win, move || {
                let _fill = crate::interact::FrameTrace::start(&this.win, "open-show-fill");
                this.fill_show_page();
            });
        } else {
            self.fill_show_page();
        }
    }

    fn confirm_unsubscribe(&self, id: i64, title: String) {
        let files: Vec<String> = self
            .store
            .downloads_for_show(id)
            .unwrap_or_default()
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        let bytes: u64 = files
            .iter()
            .filter_map(|path| std::fs::metadata(path).ok())
            .map(|meta| meta.len())
            .sum();
        let mut body = format!("{title} and its episodes will be removed from this device.");
        if !files.is_empty() {
            body.push_str(&format!(
                " {} downloaded episode{} ({}) will be deleted.",
                files.len(),
                if files.len() == 1 { "" } else { "s" },
                glib::format_size(bytes)
            ));
        }
        let dialog = adw::AlertDialog::builder()
            .heading("Unsubscribe?")
            .body(body)
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("remove", "Unsubscribe");
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let this = self.rc();
        dialog.connect_response(None, move |dialog, response| {
            if response == "remove" {
                this.unsubscribe(id, &files);
            }
            dialog.close();
        });
        dialog.present(Some(&self.win));
    }

    fn unsubscribe(&self, id: i64, files: &[String]) {
        let current = self
            .play
            .borrow()
            .episode
            .as_ref()
            .is_some_and(|episode| episode.show_id == id);
        if current {
            if let Some(player) = self.player.borrow().as_ref() {
                player.stop();
            }
            {
                let mut play = self.play.borrow_mut();
                play.episode = None;
                play.from_queue = false;
                play.shown_position = 0;
            }
            self.buffering.set(false);
            self.sync_inhibit();
            self.publish_mpris(false);
        }
        if let Err(err) = self.store.unsubscribe(id) {
            self.toast(&err);
            return;
        }
        for path in files {
            let _ = std::fs::remove_file(path);
        }
        // The show page, its episodes and now playing may all be gone.
        self.nav.pop_to_tag("library");
        self.toast("Unsubscribed");
        self.refresh_chrome();
        self.reload_lists();
    }

    fn open_now_playing(&self) {
        let _trace = if self.first_frame_seen.get() {
            Some(crate::interact::FrameTrace::start(&self.win, "now-playing"))
        } else {
            None
        };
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
                    this.set_sleep(None, true);
                    this.toast("Will pause at the end of this episode");
                } else if let Some(minutes) = *minutes {
                    this.set_sleep(Some(Duration::from_secs(minutes * 60)), false);
                    this.toast(&format!("Sleep timer: {minutes} minutes"));
                } else {
                    this.set_sleep(None, false);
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

    fn install_sync_group(&self, page: &adw::PreferencesPage) {
        let group = adw::PreferencesGroup::new();
        group.set_title("Sync");
        group.set_description(Some(
            "Nextcloud GPodder Sync: subscriptions and positions, shared with AntennaPod and Kasts",
        ));
        page.add(&group);
        let form_gen = self.sync_form_gen.get().wrapping_add(1);
        self.sync_form_gen.set(form_gen);
        *self.sync_group.borrow_mut() = Some(group);
        self.fill_sync_form();
    }

    fn fill_sync_form(&self) {
        let Some(group) = self.sync_group.borrow().clone() else {
            return;
        };
        for row in self.sync_rows.borrow_mut().drain(..) {
            group.remove(&row);
        }
        if self.auth_busy.get() {
            let row = adw::ActionRow::new();
            row.set_title("Contacting Nextcloud…");
            let spinner = gtk::Spinner::new();
            spinner.start();
            row.add_suffix(&spinner);
            self.add_sync_row(&group, &row);
            return;
        }
        match self.store.sync_account() {
            Ok(Some(account)) => self.fill_sync_logged_in(&group, &account),
            _ => self.fill_sync_logged_out(&group),
        }
    }

    fn fill_sync_logged_out(&self, group: &adw::PreferencesGroup) {
        let server = adw::EntryRow::builder().title("Server").build();
        server.set_tooltip_text(Some("For example, cloud.example.com"));
        let username = adw::EntryRow::builder().title("Username").build();
        let password = adw::PasswordEntryRow::builder()
            .title("App password")
            .build();
        {
            let draft = self.sync_draft.borrow();
            server.set_text(&draft.0);
            username.set_text(&draft.1);
        }
        let error_text = self.sync_form_error.borrow().clone();
        let error = gtk::Label::new(Some(&error_text));
        error.set_wrap(true);
        error.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        error.set_xalign(0.0);
        error.set_max_width_chars(28);
        error.add_css_class("caption");
        error.add_css_class("error");
        error.set_visible(!error_text.is_empty());
        error.set_margin_top(6);
        let button = gtk::Button::with_label("Log in");
        button.add_css_class("suggested-action");
        button.set_margin_top(12);
        button.set_hexpand(true);
        let this = self.rc();
        let server_row = server.clone();
        let username_row = username.clone();
        let password_row = password.clone();
        button.connect_clicked(move |_| {
            this.submit_login(
                server_row.text().to_string(),
                username_row.text().to_string(),
                password_row.text().to_string(),
            );
        });
        self.add_sync_row(group, &server);
        self.add_sync_row(group, &username);
        self.add_sync_row(group, &password);
        self.add_sync_row(group, &error);
        self.add_sync_row(group, &button);
    }

    fn fill_sync_logged_in(
        &self,
        group: &adw::PreferencesGroup,
        account: &lytt::store::SyncAccount,
    ) {
        let cursor = self.store.sync_cursor().unwrap_or(lytt::store::SyncCursor {
            last_unix: 0,
            error: String::new(),
            failure_seen: false,
        });
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        let row = adw::ActionRow::new();
        row.set_title(&lytt::sync::account_title(
            &account.username,
            &account.server,
        ));
        row.set_subtitle(&lytt::sync::status_subtitle(&cursor, now));
        row.set_title_lines(2);
        row.set_subtitle_lines(4);
        let sync_now = gtk::Button::with_label("Sync now");
        sync_now.add_css_class("suggested-action");
        sync_now.set_hexpand(true);
        sync_now.set_margin_top(12);
        let this = self.rc();
        sync_now.connect_clicked(move |_| this.start_sync(false, true));
        let logout = gtk::Button::with_label("Log out");
        logout.add_css_class("destructive-action");
        logout.set_hexpand(true);
        logout.set_margin_top(6);
        let this = self.rc();
        logout.connect_clicked(move |_| this.submit_logout());
        self.add_sync_row(group, &row);
        self.add_sync_row(group, &sync_now);
        self.add_sync_row(group, &logout);
    }

    fn add_sync_row(&self, group: &adw::PreferencesGroup, widget: &impl IsA<gtk::Widget>) {
        group.add(widget);
        self.sync_rows.borrow_mut().push(widget.clone().upcast());
    }

    fn submit_login(&self, server: String, username: String, password: String) {
        if self.sync_running.get() {
            self.toast("Sync already running");
            return;
        }
        self.sync_form_error.borrow_mut().clear();
        *self.sync_draft.borrow_mut() = (server.clone(), username.clone());
        self.sync_running.set(true);
        self.auth_busy.set(true);
        self.fill_sync_form();
        let store = self.store.clone();
        let tx = self.work_tx.clone();
        std::thread::spawn(move || {
            let result = lytt::sync::login(&store, &server, &username, &password);
            let _ = tx.send(Work::LoginDone(result));
        });
    }

    fn submit_logout(&self) {
        if self.sync_running.get() {
            self.toast("Sync already running");
            return;
        }
        self.sync_running.set(true);
        self.auth_busy.set(true);
        self.fill_sync_form();
        let store = self.store.clone();
        let tx = self.work_tx.clone();
        std::thread::spawn(move || {
            let result = lytt::sync::logout(&store);
            let _ = tx.send(Work::LogoutDone(result));
        });
    }

    fn start_sync(&self, push_only: bool, user_initiated: bool) {
        if crate::interact::bench() || self.capture.get() {
            return;
        }
        if self.store.sync_account().ok().flatten().is_none() {
            if user_initiated {
                self.toast("Log in to Nextcloud first");
            }
            return;
        }
        if push_only && !self.sync_push_pending() {
            return;
        }
        if self.sync_running.get() {
            if push_only {
                self.arm_sync_push();
            } else if user_initiated {
                self.toast("Sync already running");
            }
            return;
        }
        self.sync_running.set(true);
        let loaded = self.sync_protected_episode();
        let playing = if self.audio_playing() {
            self.play
                .borrow()
                .episode
                .as_ref()
                .map(|episode| episode.show_id)
        } else {
            None
        };
        let store = self.store.clone();
        let tx = self.work_tx.clone();
        std::thread::spawn(move || {
            let report = lytt::sync::run(
                &store,
                lytt::sync::SyncOptions {
                    password: None,
                    push_only,
                    user_initiated,
                    loaded_episode_id: loaded,
                    playing_show_id: playing,
                },
            );
            let _ = tx.send(Work::SyncDone(report));
        });
    }

    fn sync_push_pending(&self) -> bool {
        self.store
            .pending_subs()
            .ok()
            .is_some_and(|rows| !rows.is_empty())
            || self
                .store
                .pending_actions()
                .ok()
                .is_some_and(|rows| !rows.is_empty())
            || self
                .store
                .deferred_unsubs()
                .ok()
                .is_some_and(|rows| !rows.is_empty())
    }

    fn arm_sync_push(&self) {
        cancel_source(&self.sync_push);
        if self.store.sync_account().ok().flatten().is_none() {
            return;
        }
        let this = self.rc();
        let id = glib::timeout_add_local_once(SYNC_PUSH_DELAY, move || {
            this.sync_push.borrow_mut().take();
            this.start_sync(true, false);
        });
        *self.sync_push.borrow_mut() = Some(id);
    }

    fn schedule_seek_note(&self) {
        cancel_source(&self.seek_note);
        let this = self.rc();
        let id = glib::timeout_add_local_once(SEEK_NOTE_DELAY, move || {
            this.seek_note.borrow_mut().take();
            this.note_loaded_position();
            if !this.audio_playing() {
                this.arm_sync_push();
            }
        });
        *self.seek_note.borrow_mut() = Some(id);
    }

    fn flush_play_note(&self) {
        cancel_source(&self.seek_note);
        self.note_loaded_position();
    }

    fn note_loaded_position(&self) {
        let Some(id) = self
            .play
            .borrow()
            .episode
            .as_ref()
            .map(|episode| episode.id)
        else {
            return;
        };
        let _ = self.store.note_play(id, PlayNote::Position);
    }

    /// Returns whether Continue, New, or the show list should be reloaded.
    fn finish_sync(&self, report: lytt::sync::SyncReport) -> bool {
        self.sync_running.set(false);
        if report.busy && report.push_only {
            self.arm_sync_push();
        }
        // Held remote positions were already retried inside the sync, on the
        // worker. New shows retry again after their feeds arrive.
        let lists =
            report.lists_changed || !report.added.is_empty() || !report.removed_show_ids.is_empty();
        self.adopt_synced_position();
        for id in &report.removed_show_ids {
            self.drop_removed_show(*id);
        }
        for (id, url) in &report.added {
            self.quiet_refresh.borrow_mut().insert(*id);
            self.refresh_show(*id, url.clone(), url.clone());
        }
        if report.notify && !report.message.is_empty() {
            self.toast(&report.message);
        }
        self.fill_sync_form();
        lists
    }

    /// The episode sync must not move: the loaded one, but only while it
    /// plays. A paused episode takes a newer position from another device.
    fn sync_protected_episode(&self) -> Option<i64> {
        if !self.audio_playing() {
            return None;
        }
        self.play
            .borrow()
            .episode
            .as_ref()
            .map(|episode| episode.id)
    }

    /// After a sync, move the paused player to the position another device
    /// wrote, so pressing play continues from there. Never starts playback.
    fn adopt_synced_position(&self) {
        if self.audio_playing() {
            return;
        }
        let Some(current) = self.play.borrow().episode.clone() else {
            return;
        };
        let Ok(Some(saved)) = self.store.episode(current.id) else {
            return;
        };
        if saved.position_ms == current.position_ms && saved.played == current.played {
            return;
        }
        let start = playback::resume_position(saved.position_ms, saved.duration_ms, saved.played);
        if self.audio_has_media() {
            self.audio_queue_seek(start);
        }
        {
            let mut play = self.play.borrow_mut();
            play.shown_position = start;
            if let Some(episode) = play.episode.as_mut() {
                episode.position_ms = saved.position_ms;
                episode.played = saved.played;
                if episode.duration_ms.is_none() {
                    episode.duration_ms = saved.duration_ms;
                }
            }
            play.last_flush = Instant::now();
        }
        self.refresh_chrome();
        self.publish_mpris(true);
    }

    fn drop_removed_show(&self, show_id: i64) {
        let current = self
            .play
            .borrow()
            .episode
            .as_ref()
            .is_some_and(|episode| episode.show_id == show_id);
        if current {
            if let Some(player) = self.player.borrow().as_ref() {
                player.stop();
            }
            {
                let mut play = self.play.borrow_mut();
                play.episode = None;
                play.from_queue = false;
                play.shown_position = 0;
            }
            self.buffering.set(false);
            self.sync_inhibit();
            self.publish_mpris(false);
            self.refresh_chrome();
        }
        let open = self.show_page.borrow().as_ref().map(|page| page.id);
        let details_gone = self
            .details
            .borrow()
            .as_ref()
            .is_some_and(|page| self.store.episode(page.id).ok().flatten().is_none());
        if open == Some(show_id) || current || details_gone {
            self.nav.pop_to_tag("library");
        }
    }

    fn preferences(&self) {
        let dialog = adw::Dialog::new();
        dialog.set_title("Preferences");
        dialog.set_content_width(380);
        dialog.set_content_height(560);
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
        self.install_sync_group(&page);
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
        let this = self.rc();
        let form_gen = self.sync_form_gen.get();
        dialog.connect_closed(move |_| {
            if this.sync_form_gen.get() == form_gen {
                this.sync_rows.borrow_mut().clear();
                *this.sync_group.borrow_mut() = None;
            }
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
            .developer_name("isyourbrainfoss")
            .version(env!("CARGO_PKG_VERSION"))
            .license_type(gtk::License::Gpl30)
            .comments("Remembers the episode and the position, and keeps a listening queue. The blurred Now playing backdrop is inspired by Gelly.")
            .website("https://github.com/isyourbrainfoss/lytt")
            .issue_url("https://github.com/isyourbrainfoss/lytt/issues")
            .copyright("© 2026 isyourbrainfoss")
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
        // Never show a total shorter than the elapsed time, even if the feed
        // duration is short and the stream length is not known yet.
        let duration = playback::effective_duration(duration, position);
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
        self.bar_show.set_visible(!show.is_empty());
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
            np.show_btn.set_visible(!show.is_empty());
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
        let speed = self.play.borrow().speed;
        let sleep = self.sleep_text();
        if let Some(np) = self.np() {
            match &sleep {
                Some(text) => {
                    np.sleep.set_label(&format!("Sleep · {text}"));
                    np.sleep.add_css_class("accent");
                }
                None => {
                    np.sleep.set_label("Sleep");
                    np.sleep.remove_css_class("accent");
                }
            }
            if (speed - 1.0).abs() > f64::EPSILON {
                np.speed.add_css_class("accent");
            } else {
                np.speed.remove_css_class("accent");
            }
        }
        self.sync_details_play();
        let status = bar_status_text(speed, sleep.as_deref());
        self.bar_status.set_visible(!status.is_empty());
        self.bar_status.set_text(&status);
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
        let length = playback::effective_duration(
            episode.as_ref().and_then(|e| e.duration_ms),
            self.current_position(),
        )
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
        let mut details = false;
        for work in batch {
            match work {
                Work::Reload => reload = true,
                Work::Toast(text) => self.toast(&text),
                Work::Search(hits) => self.show_hits(hits),
                Work::EpisodeSearchDone {
                    generation,
                    show_id,
                    query,
                    result,
                } => self.on_episode_search_done(generation, show_id, &query, result),
                Work::DownloadDone(id) => {
                    self.downloading.borrow_mut().remove(&id);
                    details = true;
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
                    details = true;
                }
                Work::LoginDone(result) => {
                    self.sync_running.set(false);
                    self.auth_busy.set(false);
                    match result {
                        Ok(()) => {
                            self.sync_form_error.borrow_mut().clear();
                            self.fill_sync_form();
                            self.start_sync(false, true);
                        }
                        Err(err) => {
                            *self.sync_form_error.borrow_mut() = err.clone();
                            self.fill_sync_form();
                            self.toast(&err);
                        }
                    }
                }
                Work::LogoutDone(result) => {
                    self.sync_running.set(false);
                    self.auth_busy.set(false);
                    self.sync_form_error.borrow_mut().clear();
                    self.fill_sync_form();
                    self.toast("Logged out. Podcasts on this device stay.");
                    if let Err(err) = result {
                        self.toast(&err);
                    }
                }
                Work::SyncDone(report) => {
                    if self.finish_sync(report) {
                        reload = true;
                    }
                }
                Work::SyncApplied => {
                    self.adopt_synced_position();
                    reload = true;
                }
            }
        }
        if reload || details {
            self.fill_details();
        }
        if reload {
            *self.bound_art.borrow_mut() = None;
            self.reload_lists();
            self.refresh_art();
        }
    }

    fn show_hits(&self, hits: Vec<ItunesHit>) {
        let _trace = if self.first_frame_seen.get() {
            Some(crate::interact::FrameTrace::start(
                &self.win,
                "search-results",
            ))
        } else {
            None
        };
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
        let trace = if self.first_frame_seen.get() {
            Some(crate::interact::FrameTrace::start(&self.win, "cover-apply"))
        } else {
            None
        };
        let loaded_any = {
            let batch = self.art.poll();
            let any = !batch.is_empty();
            self.apply_loaded_art(batch);
            if !any {
                if let Some(trace) = trace {
                    trace.cancel();
                }
            }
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
    show: gtk::Button,
    status: gtk::Label,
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
fn has_local_file(path: Option<&str>) -> bool {
    path.is_some_and(|path| std::path::Path::new(path).is_file())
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

/// Icon name, label, and what the action does.
type RowAction<'a> = (&'a str, &'a str, Box<dyn Fn()>);

/// A "more" button. The popover is built on the first click, not when the
/// row is created, and it is unparented when it closes so the button does
/// not keep the row alive.
fn row_menu(actions: Vec<RowAction<'static>>) -> gtk::Button {
    let button = gtk::Button::from_icon_name("view-more-symbolic");
    button.set_tooltip_text(Some("More"));
    button.add_css_class("flat");
    button.set_valign(gtk::Align::Center);
    let actions = Rc::new(actions);
    button.connect_clicked(move |button| popup_menu(button, actions.clone()));
    button
}

fn popup_menu(button: &gtk::Button, actions: Rc<Vec<RowAction<'static>>>) {
    let popover = gtk::Popover::new();
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    for index in 0..actions.len() {
        let (icon, label, _) = actions[index];
        let item = gtk::Button::new();
        item.add_css_class("flat");
        let content = adw::ButtonContent::builder()
            .icon_name(icon)
            .label(label)
            .halign(gtk::Align::Start)
            .build();
        item.set_child(Some(&content));
        let pop = popover.clone();
        let actions = Rc::clone(&actions);
        item.connect_clicked(move |_| {
            pop.popdown();
            (actions[index].2)();
        });
        column.append(&item);
    }
    popover.set_child(Some(&column));
    popover.set_parent(button);
    popover.connect_closed(|pop| {
        pop.unparent();
    });
    popover.popup();
}

fn player_bar() -> Bar {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_margin_top(8);
    row.set_margin_bottom(6);
    row.set_margin_start(8);
    row.set_margin_end(8);
    let cover = crate::covers::bar_cover();
    cover.root.set_margin_top(2);
    // Two tap targets: the title opens Now playing, the show name opens the show.
    let text_btn = gtk::Button::new();
    text_btn.add_css_class("flat");
    text_btn.add_css_class("bar-title");
    text_btn.set_hexpand(true);
    text_btn.set_tooltip_text(Some("Now playing"));
    let title = gtk::Label::new(Some("Nothing playing"));
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_halign(gtk::Align::Start);
    title.set_hexpand(true);
    title.set_xalign(0.0);
    // Speed and sleep timer, only while one of them is not the default.
    let status = gtk::Label::new(None);
    status.add_css_class("caption");
    status.add_css_class("accent");
    status.add_css_class("numeric");
    status.set_visible(false);
    let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    title_row.append(&title);
    title_row.append(&status);
    text_btn.set_child(Some(&title_row));
    let (show, subtitle) = show_link(true, false);
    show.add_css_class("bar-show");
    show.set_halign(gtk::Align::Fill);
    show.set_visible(false);
    let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
    text.set_hexpand(true);
    text.set_valign(gtk::Align::Center);
    text.append(&text_btn);
    text.append(&show);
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
    row.append(&text);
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
        show,
        status,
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
    show_btn: gtk::Button,
    scale: gtk::Scale,
    position: gtk::Label,
    duration: gtk::Label,
    play: gtk::Button,
    back: gtk::Button,
    forward: gtk::Button,
    speed: gtk::Button,
    sleep: gtk::Button,
    info: gtk::Button,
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
    let (show_btn, show) = show_link(false, true);
    show_btn.add_css_class("show-link-large");
    show_btn.add_css_class("show-link-np");
    show_btn.set_halign(gtk::Align::Center);
    show.set_justify(gtk::Justification::Center);
    show.set_xalign(0.5);
    show.set_wrap(true);
    show.set_max_width_chars(40);
    show.set_ellipsize(gtk::pango::EllipsizeMode::None);
    show_btn.set_visible(false);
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
    body.append(&show_btn);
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
    let info = icon_button("help-about-symbolic", "Episode details");
    header.pack_end(&info);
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
            show_btn,
            scale,
            position,
            duration,
            play,
            back,
            forward,
            speed,
            sleep,
            info,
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

/// Position for "time left": a played episode shows its full length.
fn shown_position(episode: &Episode) -> i64 {
    if episode.played {
        0
    } else {
        episode.position_ms
    }
}

/// Whether GtkLabel will take `markup`. Pango itself has no `<a>`, which
/// only the label understands, so links are taken out before checking.
fn label_markup_ok(markup: &str) -> bool {
    let mut plain = String::with_capacity(markup.len());
    let mut rest = markup;
    while let Some(start) = rest.find("<a href=\"") {
        plain.push_str(&rest[..start]);
        let tail = &rest[start..];
        let Some(end) = tail.find("\">") else {
            return false;
        };
        rest = &tail[end + 2..];
    }
    plain.push_str(rest);
    let plain = plain.replace("</a>", "");
    gtk::pango::parse_markup(&plain, '\0').is_ok()
}

/// "15 min left · 25 Nov 2026". The show name is its own tappable button.
fn episode_subtitle(
    played: bool,
    position_ms: i64,
    duration_ms: Option<i64>,
    published: i64,
) -> String {
    let position = if played { 0 } else { position_ms };
    let mut parts = Vec::new();
    let duration_ms = playback::effective_duration(duration_ms, position);
    if let Some(left) = model::time_left(position, duration_ms) {
        parts.push(left);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let date = model::format_date_short(published, now);
    if !date.is_empty() {
        parts.push(date);
    }
    if parts.is_empty() {
        "–".into()
    } else {
        parts.join(" · ")
    }
}

/// Fetch, parse and store one feed off the UI thread. A feed that parses but
/// has no playable items is an error too, so the user is told why the show
/// stays empty instead of seeing a silent "Nothing here".
fn refresh_feed(store: &Store, id: i64, url: &str) -> std::result::Result<usize, String> {
    let feed = net::fetch_feed(url)?;
    store.apply_feed(id, &feed)?;
    let stored = store.episode_count(id)? as usize;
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
            status.set_icon_name(Some("io.github.isyourbrainfoss.Lytt-symbolic"));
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
            status.set_icon_name(Some("io.github.isyourbrainfoss.Lytt-symbolic"));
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

struct RowParts {
    root: gtk::Box,
    text: gtk::Box,
    cover: gtk::Widget,
    title: gtk::Label,
    subtitle: gtk::Label,
    show: gtk::Button,
    show_label: gtk::Label,
    downloaded: gtk::Image,
    played: gtk::Image,
    picture: gtk::Picture,
    placeholder: gtk::Image,
    play: gtk::Button,
    menu: gtk::Button,
}

fn virtual_row_parts() -> RowParts {
    let root = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    root.add_css_class("episode-row");
    root.set_focusable(true);
    root.set_overflow(gtk::Overflow::Hidden);
    let mark = gtk::Box::new(gtk::Orientation::Vertical, 0);
    mark.add_css_class("playing-mark");
    mark.set_size_request(4, 24);
    mark.set_valign(gtk::Align::Center);
    root.append(&mark);
    let cover = crate::covers::thumb_cover();
    // The picture's widget name is the cover-cache key. Only the placeholder
    // gets a stable name.
    cover.placeholder.set_widget_name("lytt-placeholder");
    cover.root.set_widget_name("lytt-cover");
    root.append(&cover.root);
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_widget_name("lytt-text");
    text.set_hexpand(true);
    text.set_valign(gtk::Align::Center);
    let title = gtk::Label::new(None);
    title.set_widget_name("lytt-title");
    title.set_wrap(true);
    title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    title.set_lines(2);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_width_chars(1);
    title.set_halign(gtk::Align::Start);
    title.set_xalign(0.0);
    let meta = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let downloaded = gtk::Image::from_icon_name("folder-download-symbolic");
    downloaded.set_widget_name("lytt-downloaded");
    downloaded.set_pixel_size(12);
    downloaded.add_css_class("dim-label");
    downloaded.set_tooltip_text(Some("Downloaded"));
    downloaded.set_visible(false);
    let played = gtk::Image::from_icon_name("object-select-symbolic");
    played.set_widget_name("lytt-played");
    played.set_pixel_size(12);
    played.add_css_class("dim-label");
    played.set_tooltip_text(Some("Played"));
    played.set_visible(false);
    let subtitle = gtk::Label::new(None);
    subtitle.set_widget_name("lytt-subtitle");
    subtitle.add_css_class("dim-label");
    subtitle.add_css_class("caption");
    // Time and date keep their full width; the show name gives way first.
    subtitle.set_halign(gtk::Align::Start);
    subtitle.set_xalign(0.0);
    let (show, show_label) = show_link(true, false);
    show.set_widget_name("lytt-show");
    show_label.set_widget_name("lytt-show-label");
    meta.append(&downloaded);
    meta.append(&played);
    meta.append(&subtitle);
    meta.append(&show);
    text.append(&title);
    text.append(&meta);
    root.append(&text);
    let play = icon_button("media-playback-start-symbolic", "Play");
    play.set_widget_name("lytt-play");
    root.append(&play);
    let menu = gtk::Button::from_icon_name("view-more-symbolic");
    menu.set_widget_name("lytt-menu");
    menu.set_tooltip_text(Some("More"));
    menu.add_css_class("flat");
    menu.set_valign(gtk::Align::Center);
    root.append(&menu);
    RowParts {
        root,
        text,
        cover: cover.root,
        title,
        subtitle,
        show,
        show_label,
        downloaded,
        played,
        picture: cover.picture,
        placeholder: cover.placeholder,
        play,
        menu,
    }
}

fn row_parts(row: &gtk::Widget) -> Option<RowParts> {
    // Look the widgets up for the duration of bind. Keeping an owned copy
    // on the row (qdata, a map) is unnecessary: the names stay on the children.
    let root = row.clone().downcast::<gtk::Box>().ok()?;
    Some(RowParts {
        title: find_named(row, "lytt-title")?.downcast().ok()?,
        subtitle: find_named(row, "lytt-subtitle")?.downcast().ok()?,
        show: find_named(row, "lytt-show")?.downcast().ok()?,
        show_label: find_named(row, "lytt-show-label")?.downcast().ok()?,
        downloaded: find_named(row, "lytt-downloaded")?.downcast().ok()?,
        played: find_named(row, "lytt-played")?.downcast().ok()?,
        picture: find_picture(row)?,
        placeholder: find_named(row, "lytt-placeholder")?.downcast().ok()?,
        play: find_named(row, "lytt-play")?.downcast().ok()?,
        menu: find_named(row, "lytt-menu")?.downcast().ok()?,
        text: find_named(row, "lytt-text")?.downcast().ok()?,
        cover: find_named(row, "lytt-cover")?,
        root,
    })
}

fn find_picture(widget: &gtk::Widget) -> Option<gtk::Picture> {
    if let Ok(picture) = widget.clone().downcast::<gtk::Picture>() {
        return Some(picture);
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(found) = find_picture(&current) {
            return Some(found);
        }
        child = current.next_sibling();
    }
    None
}

/// The recycled row's widget name is the episode id. Buttons and the title
/// sit inside that row, so walk up until a name parses.
fn row_episode_id(widget: &gtk::Widget) -> Option<i64> {
    let mut current = Some(widget.clone());
    while let Some(widget) = current {
        if let Ok(id) = widget.widget_name().parse::<i64>()
            && id > 0
        {
            return Some(id);
        }
        current = widget.parent();
    }
    None
}

fn episode_list() -> gtk::ListBox {
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);
    list.set_valign(gtk::Align::Start);
    list
}

fn fill_trace_label(bit: u8) -> &'static str {
    match bit {
        VIEW_CONTINUE => "view-continue-fill",
        VIEW_NEW => "view-new-fill",
        VIEW_DOWNLOADS => "view-downloads-fill",
        _ => "view-fill",
    }
}

fn view_trace_label(name: &str) -> &'static str {
    match name {
        "continue" => "view-continue",
        "queue" => "view-queue",
        "new" => "view-new",
        "shows" => "view-shows",
        "downloads" => "view-downloads",
        _ => "view-other",
    }
}

fn view_pane(list: &gtk::ListBox, empty: &str, subscribe_button: bool) -> gtk::Stack {
    let status = adw::StatusPage::new();
    status.set_title("Nothing here");
    status.set_description(Some(empty));
    status.set_icon_name(Some("io.github.isyourbrainfoss.Lytt-symbolic"));
    if subscribe_button {
        // The first thing a new user needs.
        let subscribe = gtk::Button::with_label("Find a podcast");
        subscribe.add_css_class("pill");
        subscribe.add_css_class("suggested-action");
        subscribe.set_halign(gtk::Align::Center);
        subscribe.set_action_name(Some("win.subscribe"));
        status.set_child(Some(&subscribe));
    }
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

/// A show name that opens the show. Looks like a link (accent colour, and a
/// chevron when `chevron`), and is a real button, so it takes touch, Enter and
/// Space. Returns the button and its label.
fn show_link(compact: bool, chevron: bool) -> (gtk::Button, gtk::Label) {
    let label = gtk::Label::new(None);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_xalign(0.0);
    label.set_halign(gtk::Align::Fill);
    // A wrapping label asks for a narrow "nice" shape, so every variant
    // expands into the width the button gets.
    label.set_hexpand(true);
    if compact {
        label.add_css_class("caption");
        label.set_width_chars(1);
    }
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    inner.append(&label);
    if chevron {
        let arrow = gtk::Image::from_icon_name("go-next-symbolic");
        arrow.set_pixel_size(12);
        inner.append(&arrow);
    }
    let button = gtk::Button::new();
    button.set_child(Some(&inner));
    button.add_css_class("flat");
    button.add_css_class("show-link");
    if compact {
        button.add_css_class("show-link-compact");
    }
    button.set_valign(gtk::Align::Center);
    button.set_tooltip_text(Some("Open show"));
    (button, label)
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
    let feeds = gio::Menu::new();
    feeds.append(Some("Subscribe…"), Some("win.subscribe"));
    feeds.append(Some("Refresh All"), Some("win.refresh"));
    menu.append_section(None, &feeds);
    let opml = gio::Menu::new();
    opml.append(Some("Import OPML…"), Some("win.import-opml"));
    opml.append(Some("Export OPML…"), Some("win.export-opml"));
    menu.append_section(None, &opml);
    let app = gio::Menu::new();
    app.append(Some("Preferences"), Some("win.preferences"));
    app.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
    app.append(Some("About Lytt"), Some("win.about"));
    app.append(Some("Quit"), Some("win.quit"));
    menu.append_section(None, &app);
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

/// "1.5× · 12:34" on the mini player; empty at normal speed with no timer.
fn bar_status_text(speed: f64, sleep: Option<&str>) -> String {
    let mut parts = Vec::new();
    if (speed - 1.0).abs() > f64::EPSILON {
        parts.push(speed_label(speed));
    }
    match sleep {
        Some("End of episode") => parts.push("Sleep: end".to_string()),
        Some(left) => parts.push(format!("Sleep {left}")),
        None => {}
    }
    parts.join(" · ")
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
