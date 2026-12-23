# Avvik

Deviations and decisions for Lytt. Each entry records what changed, why, which files, the sha256, the off switch, and the rollback.

The app was called Podcast GTK during development. Entries below the rename entry still use that name, `podcast-gtk`, `PODCAST_GTK_*` and `io.github.isyourbrainfoss.PodcastGtk`. Those switches are now `LYTT_*`. The binary is `lytt`. The app id is `io.github.isyourbrainfoss.Lytt`.

This app has not been run on a phone. Meson and the screenshot harness were not run on this desk: `meson`, `ninja`, `xvfb-run` and `weston` are not installed, and `pacman` needs a password that was not available.

## 0.1.6 (2026-12-02) — Nextcloud GPodder Sync

### What

Preferences → Sync logs in to the Nextcloud app GPodder Sync (`/index.php/apps/gpoddersync`) and syncs subscriptions and episode positions with AntennaPod and Kasts. The queue is not synced.

The app password is stored with `oo7` 0.5 (`async-std` + `native_crypto`, no Tokio). `Keyring::new()` uses the Secret portal file backend when the process is sandboxed, and the Secret Service over D-Bus otherwise. Calls block on `async-io` on a worker thread. Attributes are `application` = `io.github.isyourbrainfoss.Lytt`, `server`, and `user`. The password is never written to SQLite, GSettings, or a file of ours, and it is never put in a log or an error string. `LYTT_SYNC_PASSWORD`, when set and non-empty, replaces the keyring read and is never written. Flatpak needs no extra permission for the portal. `--talk-name=org.freedesktop.secrets` is there so the D-Bus fallback still works inside the sandbox when the portal is missing. HTTP redirects are not followed, so the password is only sent to the normalized host.

The server URL may be a host, with or without a scheme (default `https`), a trailing slash, `/index.php`, or the gPodder path. A Nextcloud subdirectory is kept. Basic auth is the Nextcloud user and an app password. `401` is "The app password was not accepted". `404` is "GPodder Sync app is not installed on this Nextcloud".

A remote PLAY matches the episode media URL first (`episodes.audio_url`), then the guid inside the show whose feed URL matches `podcast`, then a guid that occurs once. Feed and media URLs treat `http` and `https` as the same and ignore one trailing slash. The remote position is applied only when its timestamp is strictly newer than `position_updated_at`. Played uses the existing rule: 95% of the duration, or 30 seconds left on a longer episode. Position 0 is not played. The episode that is actually playing is left alone. A loaded but paused episode takes the newer position, and the paused player is moved there (`Window::adopt_synced_position`), so pressing play continues where the other device stopped. Playback never starts by itself. Reopening the saved episode at startup no longer moves `position_updated_at`; the timestamp moves only when the position or played state changes, so a stale position on this device cannot look newer than the other device's. A PLAY that does not match yet, or that was skipped because the episode is playing, is kept in `sync_remote_actions` (capped at 2000) and tried again after each feed refresh and at the next sync. The server's action cursor still moves forward.

The first sync uploads every local subscription and pulls `since=0`. It also offers what was listened to before sync was set up: in-progress episodes and played ones, newest first, capped at 2000, each with the time it happened (`position_updated_at`) rather than the time of the sync, so a newer position elsewhere still wins. A pull keeps only the newest PLAY per episode (AntennaPod sends one per pause), reads the library once per pass and matches through URL and guid hash maps (`sync::EpisodeIndex`). Held actions are retried on a worker 3 s after the last feed refresh settles, never on the GTK thread. Measured on the box, one core, release build: a first sync that pulls 3000 actions (1000 matching a 4200-episode library) took 0.33 s; retrying 2000 held actions took 11 ms. Mark all as played queues its actions in one SQL statement instead of one write per episode. Remote unsubscribes are ignored on that pass, so logging in merges the two libraries. Later syncs apply removals. A show that is actually playing is not removed; the removal waits until a later sync, after playback has stopped. New remote shows are fetched in the background with no toast. Pending subscription rows cancel when add and remove meet. One pending PLAY is kept per episode, and the latest note wins. Marking played sends position = duration (or 1/1 when the duration is unknown). Marking unplayed sends position 0. Stop seeks to 0, so the other device can treat the episode as not started.

Sync runs on a worker: about five seconds after the first frame, on the existing two-hour refresh, from Sync now, and about ten seconds after pause, stop, end of episode, or a seek that settles while paused. Resuming playback cancels that ten-second push. The pending row stays and goes out on the next pause or the two-hour sync. Nothing sync-related runs on the main thread before the first frame. `LYTT_BENCH` and `LYTT_CAPTURE` do not sync. Two syncs do not run at once. A failure keeps the pending rows and the previous success time. A background failure toasts only the first time, until a sync succeeds. `LYTT_OPEN_PREFERENCES=quit` opens Preferences after the first frame and quits; it is for a headless smoke run.

`LYTT_BENCH` before/after was not measured.

### Why

AntennaPod and Kasts already share this Nextcloud app. A merge on first login avoids deleting a library that the server has never seen. Keeping unmatched actions, instead of freezing the cursor, means a position still applies after the feed arrives. The portal backend is what Flatpak can use without a talk-name; the talk-name only covers the fallback.

### Files

- `src/sync.rs`
- `src/secret.rs`
- `src/store.rs`
- `src/window.rs`
- `src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `build-aux/flatpak/io.github.isyourbrainfoss.Lytt.json`
- `build-aux/flatpak/cargo-sources.json`
- `build-aux/flatpak/README.md`
- `README.md`

### sha256

| File | sha256 |
|---|---|
| `src/sync.rs` | `db0ebfc26c4359d437e4f3d63428b9cd3a06e52647ce85b78694ca5cfefa6b02` |
| `src/secret.rs` | `aebd174a2be04fcf884f11f103e60f93902bf75c62ac3831868e0be811902108` |
| `src/store.rs` | `902ccf5232ac34476601befb73f4ae2132ea87d74f685e5edbc813eb59afb7ad` |
| `src/window.rs` | `aa0cd9bdb7cae52b5ff813d1afdeb433f814601aac571f3f5f8fa76b0cdd0631` |
| `src/lib.rs` | `61fa0b73997f873b419a90da1aaeec2fb6f4613a8c1fcc5d4d5b43ec3049f801` |
| `Cargo.toml` | `ea50458dbecc0309285f10fc4ec3c962a3d415e9dd708861f5b73340b0cafe20` |
| `Cargo.lock` | `46766f5b7af89bbc3473c8d04419ab35be19babbf44705f319dc543cd1794cf5` |
| `build-aux/flatpak/io.github.isyourbrainfoss.Lytt.json` | `255f8a7998ab21404afdafce49433084c55b296f7f392bdebffea883ece566e9` |
| `build-aux/flatpak/cargo-sources.json` | `c9b79ab2b9964dd024833ec3715b36e3e4a65450f2a85c67528e5a9333aee4ae` |
| `build-aux/flatpak/README.md` | `385582af56425a144b07d311166416cb00434c385240259493f2994c139d7aac` |
| `README.md` | `7bd7a032fde28a263ef7a48ebb10a18165fb0219cf83f7a0780b9d7b1edbce90` |

### Off switch

Leave the server and username empty. With no account, subscribe and playback do not queue changes, and the timers return without a network call. Log out clears the sync settings, the pending rows, and the keyring item, and keeps the library.

### Rollback

Revert the sync commits. The new tables are unused if the code is gone. An existing `lytt.db` keeps its shows and episodes either way.

## 2026-11-30 — Snappy lists: one screen of rows, shell paints first

### What

Episode lists for a show, Continue, New, and Downloads no longer build a `GtkListBox` page of 200 rows, and they do not use `GtkListView`. GTK 4.12 through 4.24 keeps `GTK_LIST_VIEW_MAX_LIST_ITEMS` (200) list-view rows alive, plus a couple of extras, even when the viewport holds about ten. On one core that first layout was the multi-hundred-millisecond hitch.

Each of those lists now stores every episode and keeps 12 to 48 row widgets, enough for the viewport plus a small buffer (`ROW_HEIGHT` is 84 CSS pixels, so a 360×720 window binds 12). Scrolling rebinds those widgets. The page shell is pushed first. Rows are bound from the frame clock's `after-paint`, so the navigation frame does not include the query. Descriptions stay off the list query (the light-list commit). The in-memory cover cache holds 128 thumbnails, and a row rebound to the same art does not decode again.

Queue stays a `ListBox` so drag-to-reorder and the undo-on-delete path are unchanged. Shows stays a `ListBox`; a library of a few dozen shows does not need recycling. "Show more" is gone. `LYTT_BENCH` prints `trace: show-more absent`.

`LYTT_TRACE` still prints `trace: <label>-handler <ms>` and `trace: <label> <ms>`. Show open and the first visit to New or Downloads also print `<label>-fill` for the bind after the shell frame. The paint callback is armed when the trace starts, so a fill scheduled later is not part of the shell's number.

### Why

Opening a subscription was slow on a Fairphone 5. Measured here on one x86 core (`taskset -c 0`), not on that phone, with a headless mutter at 360×720, `GTK_A11Y=none`, a release build, and `benchseed` of 20 shows × 300 episodes plus one show of 1500 (7500 episodes). Broadway's frame clock on GTK 4.24 does not report a real paint, so these numbers are from mutter. Median of three runs after one discarded warmup. Times are handler / painted frame, in milliseconds.

Before is the list-box UI (trace commit, eager rows, page of 200). After is this tree. "Fill" is the frame that binds the visible rows. The before UI had no separate fill line: the first paint included the row build.

| Action | Before, 1 core | After, 1 core | Before, 1 core + competitor | After, 1 core + competitor |
| --- | --- | --- | --- | --- |
| Open show | 54 / 466 | 1 / 7 | 74 / 629 | 2 / 16 |
| Open show, rows bound | — | 5 / 35 | — | 6 / 41 |
| Back from show | (not traced) | 0 / 2 | (not traced) | 0 / 16 |
| Continue | 0 / 11 | 0 / 9 | 0 / 11 | 0 / 8 |
| Queue | 3 / 42 | 1 / 29 | 4 / 55 | 3 / 37 |
| New | 44 / 428 | 0 / 8 | 62 / 575 | 0 / 17 |
| New, rows bound | — | 17 / 38 | — | 22 / 50 |
| Show more | 96 / 754 | absent | 130 / 1018 | absent |
| Shows | 4 / 25 | 2 / 18 | 5 / 29 | 1 / 20 |
| Downloads | 0 / 23 | 0 / 4 | 0 / 23 | 0 / 18 |
| Downloads, rows bound | — | 0 / 5 | — | 0 / 8 |
| Episode details | 1 / 48 | 0 / 13 | 3 / 61 | 0 / 14 |
| Episode details, filled | — | 0 / 29 | — | 1 / 40 |
| Back from episode | (not traced) | 0 / 8 | (not traced) | 0 / 14 |
| Now playing | 1 / 16 | 1 / 16 | 1 / 35 | 1 / 18 |
| Play | 3 / 3 | 3 / 7 | 4 / 15 | 4 / 6 |
| Search results | 1 / 7 | 1 / 9 | 3 / 9 | 1 / 10 |

The 1500-episode show query plus binding 12 rows is the 5 ms fill handler, under the 10 ms line, so it stays on the main thread. The New list is every unplayed episode (about 7500 here) and its fill handler is 17 ms; the rows are on screen at 38 ms. No worker was added.

Screenshot capture (`LYTT_CAPTURE`) still fills the requested view synchronously and still waits until cover art is idle. It was not run here: there is no Xvfb. Drag-to-reorder was not exercised; that code path is the old queue list. Touch scrolling was not exercised.

### Files

- `src/episode_list.rs`
- `src/window.rs`
- `src/interact.rs`
- `src/covers.rs`
- `src/style.css`
- `src/main.rs`

### sha256

| File | sha256 |
| --- | --- |
| `src/episode_list.rs` | `f538ea226ec46e3eeebfb8d6e483ffed2065a038347e2d84e2e1774c871f1859` |
| `src/window.rs` | `2cd4bc2490a14035104c5bf7951d14f12b95702d1aee845fbaa56d501ef3e384` |
| `src/interact.rs` | `82cf06ecd8df9f4a3da4ebf27d282f76972c880b90f776cc78b2233f68ac77be` |
| `src/covers.rs` | `0d0eab652bd5f3e5797fcc929b0d7df509d067c4178553ce6a1ee183f406b335` |
| `src/style.css` | `102da31a513860a2b36bd6c8c512edf37c87c1ad61d61e50c0579c033535422f` |
| `src/main.rs` | `04fe9f9f29775ad93a1f24d13b7cbee36431ae0af7f89cd90266783eea68b288` |

### Off switch

None. `LYTT_TRACE` and `LYTT_BENCH` only print timings.

### Rollback

Revert the recycle commit. The light episode-list query can stay; list rows never needed the description column. Queue order and saved positions are untouched.

## 2026-11-30 — Battery: no idle timers, release a paused audio device

### What

Nothing polls while the app is paused and no work is queued. The 500 ms UI tick and the 50 ms art poll are gone. A 500 ms tick runs only while audio is playing and the window is on screen (`visible`, mapped, and not `suspended`). While audio is playing but the window is hidden or suspended, a 5 second tick flushes the position, checks the sleep timer, and publishes the MPRIS position. It does not update labels or the blur. Pausing, the end of the stream, or stop cancels the tick.

The position is written every 5 seconds while audio is moving (it was 3 seconds), and still on pause, seek, skip, speed change, stop, end of stream, window close, shutdown, SIGINT and SIGTERM. Those writes also update the in-memory episode position, so reopening the URI seeks to the position that was saved.

Download, feed refresh, chapter fetch, and iTunes search results wake the main loop by writing one byte on a `UnixStream` pair. The art worker and the GStreamer bus watches do the same after they enqueue a message. `unix_fd_add_local` drains the socket and applies the queues. `glib::MainContext::channel` is not in glib 0.21, and no crate was added. A full socket already has a wake pending, so a failed write is ignored.

Playbin keeps a 15 second network buffer (`buffer-duration`, `gint64` nanoseconds) capped at 8 MiB (`buffer-size`, `gint`). The bus is a watch, not a poll. After 5 minutes paused with media loaded (`PAUSED_SINK_RELEASE`), a one-shot flushes the position and sets the pipeline to NULL, which drops the PipeWire or Pulse stream. The position is kept. The next play opens the URI and seeks. `playback::step_sink` and `resume_reopens` are that rule without GStreamer. The hidden-and-paused 30 minute exit is the same one-shot, armed only after the window has been mapped once, and cancelled when the window is shown or playback starts. It still uses “not visible”, not “suspended”.

Suspend inhibit is held only while sound is moving (`should_inhibit`: playing and not buffering). Hide-on-close still follows the intent to play, including during buffering. The portal session is still opened only when the inhibit is acquired. Downloads do not take an inhibit or an application hold. There is no feed refresh and no network poll at startup. The Now playing blur is rendered only when that page is showing and the window is on screen, and only when the cover, size, or scheme changes.

### Why

On the Fairphone 5 a timer that fires twice a second, and a paused audio device, both keep the phone awake. Idle should sleep. A paused episode should still resume at the saved position, including after the audio device has been released.

Database timings are the ones in the startup entry: steady-state open 359 µs, Continue 62 µs, a page of 200 new episodes 297 µs. First-frame numbers are in the startup entry. There is no power meter, and the phone’s battery was not measured. The WAV playback test passes with the buffer properties set, which checks that those GStreamer types are accepted. With audio paused and no worker message, no timeout is armed.

### Files

- `src/playback.rs`
- `src/player.rs`
- `src/mpris.rs`
- `src/covers.rs`
- `src/window.rs`

### sha256

| File | sha256 |
|---|---|
| `src/playback.rs` | `e3c280688fa3e607468e29320743ca73ad3889023c90d64c406935bb86655af4` |
| `src/player.rs` | `2938f96e7edc54a848fa2f354498e0e3c769e16b8ec69c32041082ef8a999584` |
| `src/mpris.rs` | `f250dec3b021773bf722d0726e8c72a5416f58d64f114e1237904d272a1425d0` |
| `src/covers.rs` | `7614d01637216abe53e9e92345622b3b3076580f5e92522e36b31d6c831aace9` |
| `src/window.rs` | `24e0b8da3704b3e345145b112fbaf3c45639fb3380d32d18397396367330ea87` |

### Off switch

None. There is no variable that brings the always-on tick back, or that keeps the audio device open across a long pause.

### Rollback

Revert this commit. Positions already saved stay valid. The next play opens the stream again if the device was released.

## 2026-11-30 — Startup: first frame before audio, paged lists, indexes

### What

`LYTT_STARTUP_TRACE=1` prints `lytt: startup <phase> <ms>` to stderr for `main`, `db`, `window`, `first-frame` and `deferred`. With the variable unset, the trace formats nothing. `LYTT_EXIT_AFTER_FIRST_FRAME=1` quits after the `first-frame` line and before deferred init, so a benchmark loop can time the paint. The first frame is the window frame clock's `after-paint`, connected from `map` before `present`. If that clock is missing, an idle callback runs the same path so the process does not wait forever.

GStreamer (`gst::init` and the playbin), the MPRIS session bus, `remove_partials`, and reopening the saved episode are deferred until an idle callback after the first frame. A missing session bus is ignored. The saved episode still loads paused at its saved position, just after the first frame. Screenshot runs (`LYTT_CAPTURE`) never open the audio pipeline. The subscribe dialog and the Now playing page are built on first use. Only the visible library view is filled at start (Continue). Other views fill on first show, and a reload marks the ones already built dirty. New shows the newest 200 unplayed episodes plus a "Show more" row (`NEW_LIST_PAGE`). The first 16 row covers are requested immediately. The rest wait until deferred init. `examples/benchseed.rs` seeds a library (`cargo run --release --example benchseed -- <dir> 20 300`).

SQLite gains indexes, created once: `episodes_show_published (show_id, published DESC, id DESC)`, partial `episodes_continue` on `(position_updated_at DESC, id DESC) WHERE played = 0 AND position_ms > 0`, partial `episodes_new` on `(published DESC, id DESC) WHERE played = 0 AND position_ms = 0`, partial `episodes_local_path`, `queue_sort (sort_index, episode_id)`, and `chapters_episode (episode_id, start_ms)`. A later open only reads `sqlite_master`. WAL and `synchronous=FULL` stay. `EXPLAIN QUERY PLAN` for those queries is `list_queries_use_the_startup_indexes`. A general `(played, position_ms)` index was left out because the planner preferred it and then sorted the continue and new lists.

The release profile is `opt-level = 3`, `lto = "fat"`, `codegen-units = 1`, `strip = true`, `debug = 0`. Panic stays unwind. Nothing in the tree uses `catch_unwind`, and a panic on the art or download thread should not abort the process. `build-aux/cargo-build.py` already passes `--release`. The 500 ms UI tick and the 50 ms art poll are still always armed. The battery entry removes them.

### Why

On a 6000-episode library the cost was building every row and starting GStreamer before the window painted. The database open itself was already under a millisecond.

Measured on this desk with `cargo run --release --no-default-features --example querytime` (the example was deleted after the run). The library was 20 shows × 300 episodes. Before the indexes, release with `strip` and `debug = 0` and no LTO: open under 1 ms, `new_list` 20–21 ms (5969 rows), `continue_list` 1–2 ms (31), `queue` 1 ms (10), `shows` under 1 ms (20). After the indexes, fat LTO, second open (indexes already present): open 359 µs, full `new_list` 12201 µs (5969 rows), `new_list_limited(200)` 297 µs (more rows remain), `continue_list` 62 µs (31), `queue` 32 µs (10), `shows` 24 µs (20). The first open that created the indexes took 10565 µs. Startup fills Continue only, so that path is the 62 µs query plus a handful of rows. First frame (process start to the first `after-paint`) was measured on the agent box (Debian 13, GTK 4.18, libadwaita 1.7) under Xvfb with `GDK_BACKEND=x11`, `GSK_RENDERER=cairo`, `GTK_A11Y=none`, release builds, a fresh copy of the library per run, six runs each, pinned with `taskset` to simulate a phone with few cores. Before is c1fdd70 with a throwaway timer at the same two points; after is this tree with `LYTT_STARTUP_TRACE=1 LYTT_EXIT_AFTER_FIRST_FRAME=1`. Medians:

| Library | Cores | Before (c1fdd70) | After |
| --- | --- | --- | --- |
| 6000 episodes, warm cache | 1 | 7490 ms | 246 ms |
| 6000 episodes, cold cache (`drop_caches`) | 1 | 7740 ms | 362 ms |
| 6000 episodes, warm cache | 2 | 7650 ms | 232 ms |
| 6000 episodes, warm cache | 8 | 7610 ms | 217 ms |
| 500 episodes, warm cache | 1 | 788 ms | 298 ms |
| 500 episodes, warm cache | 2 | 775 ms | 228 ms |
| empty library | all | 155–190 ms | 140–160 ms |

With one core and 6000 episodes the trace reads `db 19`, `window 186`, `first-frame 295`, `deferred 415` (GStreamer, MPRIS and the saved episode ready). These are box numbers, not Fairphone 5 numbers; the phone was not used.

### Files

- `Cargo.toml`
- `Cargo.lock`
- `src/startup.rs`
- `src/main.rs`
- `src/window.rs`
- `src/store.rs`
- `examples/benchseed.rs`

### sha256

| File | sha256 |
|---|---|
| `Cargo.toml` | `16b4ec85ceca0b54d48ad3a82c5f9b4b76ed01fd18145ddb2d1813b3549dac58` |
| `Cargo.lock` | `fc0a633e1503d88ad306b71db8e8e3f3d221b255e70808892d47924436cdb720` |
| `src/startup.rs` | `029d25fdc0b712ec144eaec4b47ad5f154b5fbfcda6b13c0af15e309e06a46f4` |
| `src/main.rs` | `eef3f89ae82fc8b45e0bd6bf37cac9431c3235747c9638d3ec8fec2fa5e69dda` |
| `src/window.rs` | `24e0b8da3704b3e345145b112fbaf3c45639fb3380d32d18397396367330ea87` |
| `src/store.rs` | `9798bf820a84f85ec4701a1f4600c7dbc15751599109c4c5c39f262e5754da11` |
| `examples/benchseed.rs` | `e593a59bf69ee58410d9696665ec67af6d067cfda2fab4e43ddabaf3faa89fc1` |

### Off switch

`LYTT_STARTUP_TRACE` and `LYTT_EXIT_AFTER_FIRST_FRAME` are inert when unset. There is no switch that puts GStreamer back before the first frame. Revert the commit to do that.

### Rollback

Revert this commit. Existing databases keep the new indexes; they are harmless if the old queries return. A database created by this build still opens in the previous build because the schema tables did not change.

## 2026-11-30 — Rename Podcast GTK to Lytt

### What

The program is Lytt (Norwegian “listen”). The app id is `io.github.isyourbrainfoss.Lytt`, the Cargo package and binary are `lytt`, and the library crate is `lytt`. The display name is Lytt. MPRIS owns `org.mpris.MediaPlayer2.Lytt` and `org.mpris.MediaPlayer2.Lytt.instance<pid>`. The object path is still `/org/mpris/MediaPlayer2`. Track ids are `/io/github/isyourbrainfoss/Lytt/Episode<N>`.

Environment variables are `LYTT_DATA_DIR`, `LYTT_CACHE_DIR`, `LYTT_CAPTURE`, `LYTT_CAPTURE_VIEW`, `LYTT_SIZE`, `LYTT_COLOR_SCHEME` and `LYTT_NO_BLUR`. The data directory is `$XDG_DATA_HOME/lytt` (database `lytt.db`). The art cache is `$XDG_CACHE_HOME/lytt/art`.

On a host start, if the new data directory does not exist and `$XDG_DATA_HOME/podcast-gtk` does, `migrate_legacy_library` renames that directory, renames `podcast-gtk.db`, `podcast-gtk.db-wal` and `podcast-gtk.db-shm` to `lytt.db` (and the same suffixes), and rewrites `episodes.local_path` values that start with the old directory. The art cache is moved the same way when `$XDG_CACHE_HOME/lytt/art` does not exist yet. A half-finished move that left `podcast-gtk.db` inside the new directory is finished on the next start. `LYTT_DATA_DIR` and `LYTT_CACHE_DIR` skip the move so tests never touch a real library.

Inside Flatpak the app id changed, so the sandbox (`~/.var/app/io.github.isyourbrainfoss.Lytt/`) is a new empty directory. The old Podcast GTK sandbox is not visible to it and is not imported.

Version stays 0.1.0. The metainfo release note is “First release.” CI runs `appstreamcli validate --no-net` on the metainfo (it has no `@vars@`) and `desktop-file-validate` on a copy named `io.github.isyourbrainfoss.Lytt.desktop`.

### Why

The owner asked for a better name before installing on the phone, and for an existing host library to come along. The public repository will be renamed to `isyourbrainfoss/lytt` separately. No tag was created here.

### Files

- `Cargo.toml`
- `meson.build`
- `src/paths.rs`
- `src/store.rs`
- `src/art.rs`
- `src/main.rs`
- `src/mpris.rs`
- `data/io.github.isyourbrainfoss.Lytt.desktop.in`
- `data/io.github.isyourbrainfoss.Lytt.metainfo.xml.in`
- `src/window.rs`
- `Cargo.toml`
- `build-aux/flatpak/io.github.isyourbrainfoss.Lytt.json`
- `.github/workflows/ci.yml`
- `README.md`

### sha256

| File | sha256 |
|---|---|
| `Cargo.toml` | `16b4ec85ceca0b54d48ad3a82c5f9b4b76ed01fd18145ddb2d1813b3549dac58` |
| `meson.build` | `9d5e0060a754bd6ecda268ff578a7a50c614661cdc3fc88819e9a237862b65ec` |
| `src/paths.rs` | `cc316b01773615b3f8e0d9d23196ac700de9a302c5c7d7dcb1b0841e5716b6a9` |
| `src/store.rs` | `9798bf820a84f85ec4701a1f4600c7dbc15751599109c4c5c39f262e5754da11` |
| `src/art.rs` | `d7a5e8d021703e3acff3f41b633a6d05c8fbc6b0f3af0915e987a85ddb36d4b0` |
| `src/main.rs` | `eef3f89ae82fc8b45e0bd6bf37cac9431c3235747c9638d3ec8fec2fa5e69dda` |
| `src/mpris.rs` | `f250dec3b021773bf722d0726e8c72a5416f58d64f114e1237904d272a1425d0` |
| `data/io.github.isyourbrainfoss.Lytt.metainfo.xml.in` | `d7f20fe956ca9a5c215164b81349fc0ff0b486ae9c99c412c68d0502204cc7a3` |
| `data/io.github.isyourbrainfoss.Lytt.desktop.in` | `9b37c7d04e75c4fc94a65072cd74ce4066b2d371d404bef6db0619ac04a95eff` |
| `build-aux/flatpak/io.github.isyourbrainfoss.Lytt.json` | `8fc4171a7801e013666f4d72e3235dca9c30bcf5800df210aef2af79dfe41e7f` |
| `.github/workflows/ci.yml` | `87b57ce07a0e9370d21b6c3849da484b39b965c2db9398b0009dff8e10d4b610` |
| `README.md` | `08c712419935d991ebf25a6fa060f451935ab8ae6d9e6ca81e475e5cadc539c7` |

### Off switch

Set `LYTT_DATA_DIR` (and `LYTT_CACHE_DIR` for art) to skip the move from `podcast-gtk`.

### Rollback

Move `$XDG_DATA_HOME/lytt` back to `$XDG_DATA_HOME/podcast-gtk`, and rename `lytt.db`, `lytt.db-wal` and `lytt.db-shm` to `podcast-gtk.db` (and the same suffixes). Revert this commit to restore the Podcast GTK app id. A Flatpak sandbox under the Lytt app id can be removed with `flatpak uninstall`; it does not contain the old sandbox's library.

## 2026-11-30 — Cover art, and a blurred Now playing page inspired by Gelly

### What

Episode and show covers are stored on `shows.image_url` and `episodes.image_url`. Both columns were already in the schema. Opening an older database adds them if they are missing. A feed refresh writes a new picture, and an empty feed value does not wipe a picture that is already stored. Subscribing from Apple Podcasts search calls `subscribe_with_art` with `artworkUrl600`, and that value stays until a feed actually provides a show image.

`src/art.rs` is GTK-free apart from the `ui`-feature decode path. The cache file name is FNV-1a 64 of the URL plus the target edge (`<16 hex>-<edge>.png`). `std::collections::hash_map::DefaultHasher` is not used, because it is not stable across Rust versions. The directory is `$XDG_CACHE_HOME/podcast-gtk/art`, then `~/.cache/podcast-gtk/art`. `PODCAST_GTK_CACHE_DIR`, when set and non-empty, is the directory itself. In a Flatpak, `XDG_CACHE_HOME` is already per-app. Two sizes are written: 96 px (the HiDPI source for a 48 px row) and 600 px. Decode uses `gdk_pixbuf` from the gtk4 crate: fit, centre-crop to a square, never upscale. HTTP uses the existing `ureq` client with a 15 second timeout and a 10 MB cap. `file://` and absolute paths are read from disk, which is how the demo library avoids the network.

The UI keeps one worker thread. The main loop polls it every 50 ms, the same shape as feed refresh. A hit in the memory cache (36 textures, keyed by URL and edge) or an existing PNG is applied immediately and is not downloaded again. In-flight requests for the same URL and edge are de-duplicated. A failed URL becomes the placeholder tile (`audio-x-generic-symbolic` on `alpha(@accent_bg_color, 0.15)`) and does not raise a toast.

Rows in Continue, Queue, New, Shows, Downloads and the subscribe search list show a 48 px rounded thumbnail. The player bar shows a 44 px cover to the left of the title. Now playing shows a 280 px rounded card (12 px radius, soft shadow). The current episode's row uses `alpha(@accent_bg_color, 0.08)` and a 4 px accent pill.

The Now playing blur follows Gelly's approach and is a reimplementation. Gelly is GPL-3.0-or-later (https://github.com/Fingel/gelly). No Gelly source was copied. On each cover change, and again when the page size or the light/dark scheme changes, the window renderer snapshots the cover once with opacity baked in and a blur radius of 80, via `render_texture`. That texture is painted behind the page. A second texture cross-fades over it in 500 ms with `adw::TimedAnimation` and `EaseOutCubic` (`Easing::EaseOut` needs libadwaita 1.7, which is above this floor). Dark scheme opacity is 0.22. Light scheme opacity is 0.30. Screenshot mode and `gtk-enable-animations = false` snap the fade. The blur is only on the Now playing page, not behind the whole window, so a 360 px list stays readable. Chapter lists on that page use `alpha(@card_bg_color, 0.6)`. GTK 4.12 has no `color-mix()` and no `:root` variables. The stylesheet does not use the `dimmed` class. It uses `dim-label`. CSS is loaded with `gtk::CssProvider::load_from_string` from `include_str!("style.css")`.

The window's minimum size is 360×294 so `AdwApplicationWindow` has a minimum. The 600 px breakpoint is unchanged. The player bar's top edge is a thin seekable scale (no separate slider knob; the trough grows on hover). "Play next" uses `media-playlist-consecutive-symbolic`.

The demo library points at three CC0 geometric PNGs in `data/demo/` through `file://`. Winter market has no picture, and Long Stories has no show picture, so that row shows the placeholder. `build-aux/screenshots.sh` still takes the same 24 shots. Each process waits until the art queue is idle and, on Now playing with blur enabled, until the blurred texture matches the page, for up to 8 seconds. The script's per-shot timeout is 40 seconds. Screenshots were not rendered on this desk: there is no Xvfb here.

### Why

The owner asked to put cover images in both places (the lists and Now playing), to make the app prettier with some blur, and to borrow style from Gelly.

### Files

- `src/art.rs`
- `src/covers.rs`
- `src/style.css`
- `src/window.rs`
- `src/store.rs`
- `src/net.rs`
- `src/model.rs`
- `src/main.rs`
- `src/lib.rs`
- `tests/library.rs`
- `data/demo/`
- `build-aux/screenshots.sh`
- `README.md`

### sha256

| File | sha256 |
|---|---|
| `src/art.rs` | `d7a5e8d021703e3acff3f41b633a6d05c8fbc6b0f3af0915e987a85ddb36d4b0` |
| `src/covers.rs` | `7614d01637216abe53e9e92345622b3b3076580f5e92522e36b31d6c831aace9` |
| `src/style.css` | `2b4115961870392b9446ec9d7c835b4ab8a40dd7497ce695a6e8adb8e619bffb` |
| `src/window.rs` | `24e0b8da3704b3e345145b112fbaf3c45639fb3380d32d18397396367330ea87` |
| `src/store.rs` | `9798bf820a84f85ec4701a1f4600c7dbc15751599109c4c5c39f262e5754da11` |
| `src/net.rs` | `ac7a777d34619c3018a02a6685f2096cd4407dfea16e04ba7bed7b91a1acb206` |
| `data/demo/news.png` | `cc996687a57540703c4faf709b3205ba3f2015b54aa613657990ba9ed1954cf4` |
| `data/demo/harbour.png` | `3aaec435d53ed913ba3596e2c29f088d9b2f8aa39f790c2a81cf8c1decd3cad0` |
| `data/demo/home.png` | `8f74e6801732507a9064a2cf2cc986953b668473141ae60f0d2d10b55a13a800` |
| `README.md` | `08c712419935d991ebf25a6fa060f451935ab8ae6d9e6ca81e475e5cadc539c7` |

### Off switch

`PODCAST_GTK_NO_BLUR` forces the blurred backdrop off and disables the Preferences switch. Preferences → Appearance → Blurred background stores `blur_background` as `1` or `0`. The default is on. Either switch only hides the backdrop. Covers in the lists, the player bar and the Now playing card stay.

### Rollback

Revert the cover-art commits. The database columns can stay; they are empty when no picture was saved. Delete `$XDG_CACHE_HOME/podcast-gtk/art/` (or `PODCAST_GTK_CACHE_DIR`) to drop cached PNGs. Nothing outside this app reads them.

## 2026-11-30 — New app, not a fork of GNOME Podcasts

### What

Podcast GTK (`io.github.isyourbrainfoss.PodcastGtk`) is a new GTK 4 / libadwaita program. The binary is `podcast-gtk`. It targets GTK 4.12 and libadwaita 1.5, which is the floor of the GNOME 51 runtime and of Phosh on BengalOS.

GNOME Podcasts (GPL-3.0-or-later, https://gitlab.gnome.org/World/podcasts) was read for ideas: feed shape, GStreamer playback, MPRIS, OPML, and a SQLite library. No file and no substantial function was copied. Feed parsing, the queue rules and the played threshold are original.

### Why

GNOME Podcasts requires GTK 4.15.3 and libadwaita 1.8, which is outside the GNOME 51 Flatpak and the phone. It stores a play position and has a queue table, and it can restore the last episode, but it still marks an episode played as soon as play is pressed. On the lab Fairphone (2026-11-29) the app that was installed played audio, then forgot the episode after close, showed only a chronological inbox, and had no usable queue. This tree is that product, built in range of the phone.

### Files

- `Cargo.toml`
- `src/`
- `README.md`
- `data/io.github.isyourbrainfoss.PodcastGtk.metainfo.xml.in`

### sha256

| File | sha256 |
|---|---|
| `Cargo.toml` | `16b4ec85ceca0b54d48ad3a82c5f9b4b76ed01fd18145ddb2d1813b3549dac58` |
| `README.md` | `08c712419935d991ebf25a6fa060f451935ab8ae6d9e6ca81e475e5cadc539c7` |
| `data/io.github.isyourbrainfoss.PodcastGtk.metainfo.xml.in` | `f7fc35b2daf688c609fbded6406d94c152425d9d2fe14e1ad929b30747b445dc` |

### Off switch

None. There is no compile-time switch that turns this into GNOME Podcasts.

### Rollback

Delete the repository. Nothing here replaces another install.

## 2026-11-30 — Durable position, and played only near the end

### What

The library is SQLite at `$XDG_DATA_HOME/podcast-gtk/podcast-gtk.db`, or under `PODCAST_GTK_DATA_DIR` when that variable is set. The connection uses WAL, `synchronous=FULL`, foreign keys, and a 5 second busy timeout. Each write commits before the method returns.

One row (`playback_state.id = 1`) stores the current episode, its position, the speed, and whether playback was started from the queue. Every episode also stores its own `position_ms`. On the next launch the current episode is loaded into the player and seeked, then left paused.

The UI writes the position every 5 seconds while audio is moving, and on pause, seek, skip, speed change, stop, end of stream, window close, shutdown, SIGINT and SIGTERM. The interval was 3 seconds until the battery entry.

An episode becomes played when the position is past 0 and either it has reached 95% of the duration or 30 seconds remain, whichever comes first. Episodes of 30 seconds or less use only the 95% mark. An unknown duration is marked only when the stream ends. Pressing play does not mark it played. Seeking backwards does not clear the played flag.

When a queue item reaches the end, it is removed from the queue and the next item starts, unless the sleep timer was set to the end of the episode. Finishing an episode with nothing after it keeps that episode as now-playing, paused at the end, so the next launch still opens it. Playing an episode that is marked played, or whose saved position is already in the played zone (95 % or the last 30 s) or past the end, starts from 0 (`playback::resume_position`), so replaying it does not end at once.

### Why

A kill between flushes must not drop the last committed position. WAL plus a full synchronous commit is the durable path that does not need a process to shut down cleanly. Marking played on the play button is the bug that made "continue" useless. The 95% / 30 second rule marks an episode the listener has actually finished, including long episodes where 5% is still many minutes.

### Files

- `src/playback.rs`
- `src/store.rs`
- `src/paths.rs`
- `src/window.rs`
- `tests/library.rs`

### sha256

| File | sha256 |
|---|---|
| `src/playback.rs` | `e3c280688fa3e607468e29320743ca73ad3889023c90d64c406935bb86655af4` |
| `src/store.rs` | `9798bf820a84f85ec4701a1f4600c7dbc15751599109c4c5c39f262e5754da11` |
| `src/window.rs` | `24e0b8da3704b3e345145b112fbaf3c45639fb3380d32d18397396367330ea87` |

### Off switch

There is no preference to disable persistence. Tests point `PODCAST_GTK_DATA_DIR` at a temporary directory so they do not touch a real library.

### Rollback

Revert the commit that introduced `src/store.rs` and `src/playback.rs`. The database file can be deleted; the app creates an empty one on the next start.

## 2026-11-30 — Background playback across lock and window close

### What

While audio is playing, three things stay up:

- `gtk::Application::inhibit` with suspend only (not idle, so the screen can still blank and lock). A cookie of 0 means the window system refused; that cookie is never passed to `uninhibit`.
- `Application::hold()`, stored as `gio::ApplicationHoldGuard`. Dropping the guard releases the hold. gio 0.21 has no `Application::release()`.
- The XDG desktop portal `org.freedesktop.portal.Inhibit` with flag suspend (4) only, when a session bus exists. Portal errors are ignored. The request is closed when playback pauses.

The window's `hide-on-close` is true while playing, so closing the window hides it and the hold keeps the process, and the audio, alive. Pausing while the window is hidden does not quit: the process and MPRIS stay up so the lock screen, a headset or the car can press play again. After 30 minutes paused and hidden (`playback::HIDDEN_PAUSED_EXIT`) the position is flushed and the app exits. SIGINT and SIGTERM flush the position, drop the inhibit, and quit.

MPRIS owns `org.mpris.MediaPlayer2.PodcastGtk` and `org.mpris.MediaPlayer2.PodcastGtk.instance<pid>`. If the session bus is missing, playback continues without MPRIS.

### Why

On Phosh, the device can suspend after the screen locks, which stops audio in an app that is not held and not inhibiting suspend. Idle is not inhibited on purpose: inhibiting idle would keep the phone screen on for a whole episode. The lock screen and Bluetooth controls need MPRIS. The portal inhibit is a second path for desktops where the GTK inhibit is not enough. This was not tested on the Fairphone.

### Files

- `src/inhibit.rs`
- `src/mpris.rs`
- `src/window.rs`
- `src/main.rs`
- `build-aux/flatpak/io.github.isyourbrainfoss.PodcastGtk.json`

### sha256

| File | sha256 |
|---|---|
| `src/inhibit.rs` | `8d7d474d99723847ccde54e8f5f88da08699bf50494d714de696f6d62b44aa5c` |
| `src/mpris.rs` | `f250dec3b021773bf722d0726e8c72a5416f58d64f114e1237904d272a1425d0` |
| `src/window.rs` | `24e0b8da3704b3e345145b112fbaf3c45639fb3380d32d18397396367330ea87` |
| `build-aux/flatpak/io.github.isyourbrainfoss.PodcastGtk.json` | `97c5cfb5a3fb9f916c1d10a3558d3ba3590a91fca1018c522e839768080e8ded` |

### Off switch

Pause. Inhibit, the portal request and the application hold are released when playback stops. MPRIS is skipped when `PODCAST_GTK_CAPTURE` is set (screenshot runs) and when the session bus cannot be opened.

### Rollback

Revert `src/inhibit.rs` and the `sync_inhibit` / `hide-on-close` calls in `src/window.rs`. Audio then stops when the process quits with the window.

## 2026-11-30 — playbin instead of GstPlay, and a WAV fallback

### What

Playback uses GStreamer `playbin`. The video sink is a non-syncing fakesink. The audio sink is pipewiresink, then pulsesink, then autoaudiosink, then a clocked fakesink. Tests and screenshot runs use the fakesink.

`gstreamer-play` (GstPlay) is not used. On the desk's GStreamer 1.28, `GstPlay` has no `audio-sink` or `video-sink` property, so the sink cannot be chosen and a video sink cannot be silenced.

If the file is a local `.wav` and the `wavparse` element is missing, the player parses the WAV header and plays `filesrc ! rawaudioparse ! audioconvert ! audioresample ! sink`. The desk has `rawaudioparse` and does not have `wavparse`. Ubuntu CI installs `gstreamer1.0-plugins-good`, which provides `wavparse`, so the same test uses `playbin` there.

zbus is built with its default features plus `blocking`. Building with `default-features = false` fails because zbus 5 requires `async-io` or `tokio`.

A sleep timer (off, 15, 30, 45, 60 minutes, or end of episode) is in the now-playing view. End of episode does not advance the queue.

### Why

The player has to choose a sink: PipeWire on the phone, and a clocked fakesink in tests so position and seek can be checked without a sound device. GstPlay on this GStreamer cannot do that. The WAV fallback keeps the position test runnable on a desk that has plugins-bad and not plugins-good.

### Files

- `src/player.rs`
- `Cargo.toml`
- `Cargo.lock`
- `meson.build`

### sha256

| File | sha256 |
|---|---|
| `src/player.rs` | `2938f96e7edc54a848fa2f354498e0e3c769e16b8ec69c32041082ef8a999584` |
| `Cargo.toml` | `16b4ec85ceca0b54d48ad3a82c5f9b4b76ed01fd18145ddb2d1813b3549dac58` |
| `Cargo.lock` | `fc0a633e1503d88ad306b71db8e8e3f3d221b255e70808892d47924436cdb720` |
| `meson.build` | `9d5e0060a754bd6ecda268ff578a7a50c614661cdc3fc88819e9a237862b65ec` |

### Off switch

None for the playbin choice. Screenshot runs set `PODCAST_GTK_CAPTURE` and use the fakesink. The sleep timer defaults to off.

### Rollback

Revert `src/player.rs` to a GstPlay backend only on a GStreamer that still exposes the sink properties. The WAV fallback can be removed where `wavparse` is installed.

## 2026-11-30 — Flatpak and CI follow proton-pass-gtk, without a release

### What

The manifest is GNOME 51, SDK extension `org.freedesktop.Sdk.Extension.rust-stable` (CI installs 26.08), Meson, and vendored crates in `build-aux/flatpak/cargo-sources.json`. The build sets `CARGO_NET_OFFLINE`. Finish arguments are Wayland, fallback X11, IPC, network, PulseAudio, DRI, and the two MPRIS names. There is no `--device=all`, no home filesystem, and no extra portal talk-name (the sandbox already reaches xdg-desktop-portal).

CI tests on Ubuntu 24.04 (fmt, `cargo test --locked`, clippy, xvfb screenshots) and builds Flatpak for x86_64 and aarch64. A `v*` tag attaches `io.github.isyourbrainfoss.PodcastGtk-<arch>.flatpak` and the `.sha256` to the GitHub Release, and dispatches `app-updated` to `isyourbrainfoss/flatpak` when `FLATPAK_DISPATCH_TOKEN` is set. No `v*` tag was created here. The app is not published.

`docs/apps.yml.snippet` is the entry for that repo's `apps.yml`. It is not applied from this tree.

Screenshots were not captured here. `build-aux/screenshots.sh` is the harness (360×720 and 1280×800, light and dark). `meson setup` was not run.

### Why

The shared remote and the phone both expect this shape. Vendored sources let the Flatpak build stay offline. Publishing waits for a deliberate tag.

### Files

- `build-aux/flatpak/io.github.isyourbrainfoss.PodcastGtk.json`
- `build-aux/flatpak/cargo-sources.json`
- `.github/workflows/ci.yml`
- `docs/apps.yml.snippet`
- `build-aux/screenshots.sh`
- `meson.build`

### sha256

| File | sha256 |
|---|---|
| `build-aux/flatpak/io.github.isyourbrainfoss.PodcastGtk.json` | `97c5cfb5a3fb9f916c1d10a3558d3ba3590a91fca1018c522e839768080e8ded` |
| `build-aux/flatpak/cargo-sources.json` | `4d22211107fe272b508d2a6b54dfbda7cb03385aff6a1ce2441a394592d94571` |
| `.github/workflows/ci.yml` | `87b57ce07a0e9370d21b6c3849da484b39b965c2db9398b0009dff8e10d4b610` |
| `meson.build` | `9d5e0060a754bd6ecda268ff578a7a50c614661cdc3fc88819e9a237862b65ec` |

### Off switch

Do not push a `v*` tag. Without the tag, CI does not create a release and does not dispatch `app-updated`.

### Rollback

Revert the packaging commit. The `cargo run` binary does not need the manifest.

## 2026-11-30 — Meson, Xvfb and extra GStreamer plugins not installed on desk

### What

`pacman -S meson ninja gst-plugins-base gst-plugins-good gst-libav xorg-server-xvfb weston` needed a sudo password on the desk PC and was not run. `cargo fmt`, `cargo test` and `cargo clippy` ran on desk. `meson setup` was not run anywhere. The screenshots in `screenshots/` were rendered on a separate Debian 13 machine (GTK 4.18, libadwaita 1.7) under Xvfb with `build-aux/screenshots.sh`.

### Why

Nothing was allowed to fight sudo. The CI workflow installs these packages on Ubuntu and runs the Meson and Flatpak builds there.

### Files

- `build-aux/screenshots.sh`
- `screenshots/`
- `.github/workflows/ci.yml`

### Off switch

None needed. Install the packages and run `meson setup _build && meson compile -C _build` to close the gap.

### Rollback

Nothing to roll back.

## 2026-11-30 — MPRIS Next/Previous skip in time, not between episodes

### What

MPRIS `Next` seeks forward by the skip-forward setting (default 30 s) and `Previous` seeks back by the skip-back setting (default 10 s), inside the current episode (`playback::steering_skip_ms`). They never load another episode, and `Previous` never jumps to 0. `CanGoNext` and `CanGoPrevious` are true whenever an episode is loaded. Metadata includes `mpris:artUrl`, a `file://` URI of the cached cover (episode art, else show art; large copy, else thumbnail; only when the file already exists), republished when a cover lands in the cache.

### Why

The owner listens in the car. Steering-wheel and headset buttons send MPRIS Next/Previous, and AntennaPod's default of skipping in time is much more useful for podcasts than switching episodes. The queue still advances at the end of an episode.

### Files

- `src/playback.rs`
- `src/mpris.rs`
- `src/art.rs`
- `src/window.rs`

### Off switch

None. Change the skip lengths in Preferences.

### Rollback

Revert this commit; Next/Previous then move through the queue again.

## 2026-11-30 — Save episodes while streaming, and atomic downloads

### What

A Preferences switch, Downloads → "Save episodes while streaming" (setting `keep_streams`, off by default). When it is on and a remote (`http`/`https`) stream starts playing, the app starts one background download of the same URL into `downloads/` (`net::should_keep_stream`, `Window::maybe_keep_stream`). Playback keeps using the stream; the next time the episode is played, `model::media_uri` picks the local file. Each episode is downloaded at most once at a time (an in-flight set), and episodes that already have a local file are skipped.

All downloads (manual or kept streams) now go through `net::download_to`, which writes `<id>.<ext>.part`, checks the byte count against `Content-Length` when the server sent one, fsyncs, and renames to `<id>.<ext>`. On any error the `.part` file is deleted. The episode's `local_path` is set only after the rename. `.part` files left by a killed process are removed at startup (`net::remove_partials`). Downloads use a 20 s connect and 60 s per-read timeout instead of the old 30 s total timeout, which would have cut off any real episode.

### Why

The owner wants streamed episodes to end up in Downloads without a separate step and without a button on every row. A parallel HTTP download was chosen over playbin's download buffering (`GST_PLAY_FLAG_DOWNLOAD`) because playbin's buffer file is a temporary ring that is not guaranteed to hold the whole file after seeks, is deleted on stop, and is hard to verify as complete. The cost is that the audio is fetched twice once (stream + background download); later plays are local only.

### Files

- `src/net.rs`
- `src/store.rs`
- `src/window.rs`
- `tests/library.rs`

### Off switch

Turn the Preferences switch off (the default).

### Rollback

Revert the commits `fix(net): write downloads atomically…` and `feat(downloads): optionally save episodes while streaming`.

## 2026-11-30 — Row actions in a menu at phone width

### What

When the split view is collapsed (under 600 px), episode rows keep the Play button and put the other actions (queue: move earlier, move later, remove; library: add to queue, play next, download) in a "More" popover (`view-more-symbolic`). Rows are rebuilt when the window crosses the breakpoint. Wider windows keep the inline icon buttons.

### Why

At 360 px the three or four icon buttons cut titles down to a few letters.

### Files

- `src/window.rs`
- `screenshots/phone-360x720-*.png`

### Off switch

None; widen the window to get inline buttons.

### Rollback

Revert `fix(ui): put row actions in a menu at phone width`.

## 0.1.1: empty show page and silent playback failure

### Why

On the phone a fresh subscription to Wolfgang Wee Uncut said "This show
has no episodes yet" although all 922 episodes were stored and listed
under New. The show page filled its list before the list sat inside its
`GtkStack`, so it always showed the empty state, and it never refreshed.
Playing anything failed with "Failed to connect": `pipewiresink` exists in
the GNOME runtime, so it was picked first, but the Flatpak only has the
PulseAudio socket.

### What changed

- The show page is built, then filled, and refilled when its refresh ends.
  It shows "Fetching episodes…", or the failure reason with Try Again, and
  has its own refresh button. It builds 200 rows at a time.
- Subscribing closes the dialog and opens the show page.
- Refresh failures are toasts with the reason and a Retry button.
- Feeds use connect/read timeouts, not a 30 s total deadline. Remote
  chapter files are fetched at play time, not for every episode during a
  refresh.
- The audio sink is the first of `pulsesink`, `pipewiresink`,
  `autoaudiosink` that reaches READY. GStreamer errors are shown with the
  element and reason. After an error, or when a play has not reached
  PLAYING in 20 s without buffering, the pipeline is dropped and the play
  button, MPRIS and the inhibitor are reset.
- Cover art is decoded in-process with the `image` crate. gdk-pixbuf in
  the GNOME 51 runtime uses glycin loader processes, which exited early in
  the Flatpak. gdk-pixbuf stays as a fallback for other formats.
- Play after the pipeline was released (5 minutes on pause, or after an
  error) aborted with a RefCell double borrow; so did the sleep timer.
  The values are now copied out before the mutable borrow.
- The show page's Unsubscribe is an icon button, so the page fits 360 px.
- Enter in the RSS URL field subscribes. Show notes decode named and
  numeric HTML entities; tooltips are a 280-character preview.

### Files

- `src/window.rs`, `src/net.rs`, `src/player.rs`, `src/model.rs`, `src/art.rs`
- `tests/fixtures/omny-wolfgang-wee.xml`

### Rollback

Revert `fix(subscribe): …` and `fix(playback): …`.

## 0.1.2: episode details and phone usability

### Why

After 0.1.1 worked on the phone, using it with real subscriptions (Wolfgang
Wee Uncut, Lex Fridman, Abels tårn, Planet Money) showed it was hard to
use: show notes were only a tooltip, which a touch screen cannot open;
titles were cut after a few words; there was no way to mark an episode
played; the queue could only be reordered one step at a time from a menu;
Preferences and OPML were hidden on the first phone page; and new episodes
only appeared after a manual refresh.

### What changed

- Tapping a row opens an episode details page. The row's play button
  still plays at once. Show notes are converted from HTML to Pango markup
  (paragraphs, lists, bold, italic, http/https/mailto links; other tags
  dropped), with plain text as fallback if the label rejects the markup.
  Chapter files are fetched when the page opens, not during refresh.
- Row titles wrap to two lines; the subtitle starts with time left.
- The queue has drag handles (`GtkDragSource` on the handle only, so a
  swipe on the row still scrolls) and keeps Move earlier/later.
- `Store::mark_played` now resets the position both ways, so a
  marked-played episode leaves Continue and starts from 0.
- Deleting a download clears `local_path` at once and removes the file
  when the Undo toast closes. Files in the downloads folder that no
  episode points at are removed at startup (only when the library could
  be read).
- Unsubscribe moved into a show menu next to Mark all as played. It
  deletes that show's downloaded files and stops playback of the show.
- The sleep timer keeps its remaining time while paused.
- Quiet refresh: 2 s after the first frame for shows older than 30 min,
  then every 2 h. Failures go to the show page and stderr, not toasts.
- The main menu is also in the sidebar header. Under 600 px the −10
  button leaves the player bar (it is on Now playing).
- Cover jobs are a priority queue: a large cover goes before list
  thumbnails.

### Files

- `src/window.rs`, `src/model.rs`, `src/store.rs`, `src/covers.rs`,
  `src/net.rs`, `src/playback.rs`, `src/style.css`

### Rollback

Revert `feat(ui): episode details, played state, quieter refresh and phone fixes`.

## 0.1.3: new app icon

### What

A new app icon: an orange speech bubble with a white sound wave (five
rounded bars), drawn in the GNOME HIG style on the 128 px grid with
GNOME palette colours (Orange 1–5), a soft top highlight and a darker
side for depth. The symbolic icon is the same bubble at 16 px with
three bars cut out, single colour, aligned to the pixel grid.

### Why

The owner found the old teal tile with a wave and a play triangle
unattractive. The bubble says "talk", the bars say "audio"; orange
keeps it warm and apart from GNOME Podcasts. Checked at 128, 64 and
32 px on light and dark backgrounds.

### Files

- `data/icons/hicolor/scalable/apps/io.github.isyourbrainfoss.Lytt.svg`
- `data/icons/hicolor/symbolic/apps/io.github.isyourbrainfoss.Lytt-symbolic.svg`

### Rollback

Revert `feat(icon): orange speech bubble with a sound wave`.

## 0.1.3: cover queue after a fast scroll

### What

A recycled row that moves to another episode withdraws its request for
the old cover; the job is dropped if nobody else waits for it and it has
not started. New thumbnail jobs go ahead of older ones (large covers
still go first), and two worker threads fetch covers.

### Why

On the box, one core, scrolling 300 rows down The Daily (3000 px JPEG
per episode) left the visible rows on placeholders for more than 80 s
while the single worker fetched every cover scrolled past, oldest first.
After the change the visible covers arrived in about 8 s.

### Files

- `src/covers.rs`

### Rollback

Revert `perf(art): drop covers for rows scrolled past and load the newest first`.

## 0.1.4: tappable show name

### What

The show name opens the show page wherever it is shown as context:

- episode rows in Continue, New and Downloads (own button after the
  time and date; in the Queue it sits on its own line because the drag
  handle leaves too little room);
- the mini player (the title still opens Now playing, the show name
  opens the show);
- Now playing (a pill under the title, with a chevron) and the episode
  details page (link with a chevron).

On a show's own page the name is left out of the rows. From Now playing
the page is closed first, so Back lands where the user was; a show that
is already open further down the stack is returned to instead of being
pushed again. Each name is a real button, so touch, Tab and Enter work;
the row tap that opens the episode details is unchanged.

Rows show the date without the year when it is this year ("2 Dec"), so
the show name has room at 360 px. The Shows view has a "Find a podcast"
button when it is empty.

### Tap target sizes

Details and Now playing: 44 px high. Rows, queue rows and the mini
player: 30-34 px high (the full text width), because a 44 px target
would make every row about 28 px taller or grow the player bar.

### Files

- `src/window.rs`, `src/model.rs`, `src/style.css`

### Rollback

Revert the `feat(ui): tappable show name ...` commits.


## 0.1.5: developer name in Bazaar is isyourbrainfoss

### What

The AppStream `<developer>` name is `isyourbrainfoss` (lowercase), so Bazaar shows that under the app title. The developer id is unchanged: `io.github.isyourbrainfoss`. The About dialog in `src/window.rs` and the Cargo.toml authors use the same name.

### Why

The signed Flatpak repo's apps should all show the same developer name in Bazaar. This metainfo had `Isyour Brainfoss`.

### Files

- `data/io.github.isyourbrainfoss.Lytt.metainfo.xml.in`
- `src/window.rs`
- `Cargo.toml`

### sha256

| File | sha256 |
| --- | --- |
| `data/io.github.isyourbrainfoss.Lytt.metainfo.xml.in` | `beff7d81c81eaf61afd30794b4256bc3726858473743d42d0fbcdf6944e5ca56` |

### Off switch

None.

### Rollback

Revert this entry's commit.

## 0.1.7 (2026-12-17) — Episode search inside a show

### What

The show page has a search toggle in the header bar and a `GtkSearchBar` below it. Ctrl+F opens it while the show page is visible. The list shows the episodes of that show where every word of the query is in the title or in the plain text of the description, newest first. No matches shows "No matching episodes".

### Why and trade-offs

- `episodes_for_show_list` is unchanged and still does not read descriptions, so opening a show stays as fast as before.
- Search is a plain scan in Rust, not SQLite FTS. Each search reads the descriptions of one show and strips the HTML with `model::plain_text`, so tags and attributes do not match and entities are decoded. Words can match across title and description. On The Daily (3053 episodes, about 6 MB of HTML descriptions) one search takes about 33 ms in a release build (about 260 ms in a debug build) on one core of the build box. It runs on a worker thread after a 150 ms typing pause, so the UI does not wait. An FTS index would be faster but needs schema changes and index upkeep on every feed refresh; that is not worth it at this size.
- Descriptions are not cached between searches, so each keystroke pause reads them again. This keeps memory flat and always sees refreshed feeds.
- Matching is by substring, not whole words, and does not fold accents ("dod" does not match "død"). Case is ignored, including æ, ø and å.
- A refresh or other refill of the show page while a query is active runs the search again instead of replacing the filtered list. If the show has no episodes, the page keeps its own status.
- Escape in the search entry closes the search (GtkSearchEntry `stop-search`) and restores the full list. The search bar does not capture typing from the page, so list keyboard navigation is unchanged.
- Going back from an episode's details to the show keeps the search. Leaving the show page drops it.

### Files

- `src/store.rs`
- `src/window.rs`

### Rollback

Revert this entry's commit.

## 0.1.8 (2026-12-23) — Playback position, duration and pause near the end

### What

Three reports from 2026-12-23: the saved position was at least 20 minutes behind, elapsed time showed longer than the total, and pausing near the end and pressing play started the episode from 0.

Position:

- `playback::clamp_position` no longer cuts a position down to the stored duration. `Store::record` used it for every tick, seek and skip, so once the playhead passed a feed duration that was shorter than the audio, every save stored the feed length. From then on the saved position stood still while listening continued.
- `Player::set_rate` no longer seeks when the rate does not change, and does not seek while a resume seek is still waiting for the stream to preroll. Setting the rate seeks, and it used the cached position. `load_episode` opens the URI, sets the rate and queues the resume seek. The startup restore (`show_saved_episode(true)`) set the rate once more after that. On a network stream the resume seek is usually still pending at that point, the cache is 0, and the extra seek to 0 cancelled the resume, so the restored episode started from the beginning. A real speed change now seeks to the queried position instead of the cached one.

Duration:

- `Store::set_duration` stores the duration GStreamer reports even when the row already has a feed duration, and sets the new column `episodes.duration_measured`. A feed refresh keeps a measured duration unless the episode's audio URL changed, in which case the new feed duration is taken. Before, the measured duration was only stored when the feed had none, and `note_duration` kept the feed value in memory.
- The Now playing total, the MPRIS length, the episode rows and the details page use `playback::effective_duration`, which is never shorter than the position. The progress bars already used that.

Pause near the end:

- `playback::resume_position` keeps the saved position even when the episode is marked played or the position is in the played zone (95 %, or the last 30 s). It returns 0 only for a played episode whose position equals its duration, which is how versions up to 0.1.7 stored an episode that ran to the end.
- `Transport::End` (end of stream) now stores position 0 and played. `on_eos` rewinds the pipeline to 0 and marks the loaded episode as ended, so a later flush cannot write the end position back.
- Play on the loaded episode (`toggle_play`, also MPRIS Play and PlayPause) starts from 0 only when that ended flag is set. Before, it seeked to 0 whenever the position was in the played zone.
- `load_episode` still writes the start position back when it differs, which now only happens for a finished episode.

### Why and trade-offs

- Feed durations are often shorter than the audio (dynamic ads, VBR MP3 without a correct header, replaced files). Cutting the saved position to that value explains a saved position that is far behind, and once it was cut, a later start saw "at the end" and began from 0. The startup rate seek explains a restored episode that begins from 0 as well.
- Periodic saves already ran every 5 seconds while audio plays, also with the window hidden, and on pause, seek, close, shutdown, SIGINT and SIGTERM. Position queries returned no value, not 0, while buffering or seeking in local checks with playbin, and the player then keeps its cached position. Sync applies a remote position only when it is strictly newer, and never to the episode that is playing. Feed refresh does not touch `position_ms`.
- A position is no longer capped at the end by the store. A skip past the end runs into the end of the stream, which handles it.
- Marking played by hand still resets the position to 0, so that episode starts from the top.
- An episode paused at exactly its stored duration and marked played starts from 0 after a restart, because it cannot be told apart from an old finished row.

### Files

- `src/playback.rs`
- `src/player.rs`
- `src/store.rs`
- `src/window.rs`

### Rollback

Revert this entry's commit. The `duration_measured` column can stay; older versions ignore it.
