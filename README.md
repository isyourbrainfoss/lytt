> **Note**
> This is very experimental. Assume nothing here is written, or necessarily read through or fully understood, by a human unless stated, and that includes this text. Use it at your own risk, but you're encouraged to reuse any parts you find useful. The human work here is mainly ideas, testing in reality, and persistence with a vision.

# Lytt

It was called Podcast GTK during development.

Lytt is a small GTK 4 / libadwaita podcast player. The command is `lytt`. The app id is `io.github.isyourbrainfoss.Lytt`. It targets a Fairphone-sized Phosh window (about 360 px wide) and a normal desktop.

It is written for GTK 4.12 and libadwaita 1.5 so a GNOME 51 Flatpak stays in range. It is a new program. It is not a fork of GNOME Podcasts. Feed parsing, the queue rules and the played threshold are original. GNOME Podcasts (GPL-3.0-or-later) was read for ideas only; no file and no substantial function was copied from it.

Cover art is shown on lists, on the player bar, and large on Now playing. The blurred backdrop, the rounded cover and the transport row take their idea from [Gelly](https://github.com/Fingel/gelly) (GPL-3.0-or-later), a Jellyfin music client. That backdrop was reimplemented for this GTK 4.12 floor. No Gelly source was copied.

## Why it exists

On 2026-11-29 the podcast app on the lab phone had three gaps:

1. It did not remember which episode was playing, or where in that episode playback was, after the app was closed.
2. Episodes were only a chronological inbox.
3. There was no usable listening queue.

Lytt stores the current episode and a position for every episode, restores that episode paused at the saved position on the next launch, and keeps a queue you can reorder.

## What v0 does

- Remembers the last episode and the position across close and kill. Positions are written every few seconds while audio is moving, and on pause, seek, skip, speed change, stop, end of stream, window close and shutdown. The database uses SQLite WAL with `synchronous=FULL`.
- An episode becomes played at 95% of its duration or when 30 seconds are left, whichever comes first. Pressing play does not mark it played.
- Queue: add, add next, drag by the handle to reorder, move up, move down, remove, download. The queue is stored. When playback of a queue item reaches the end, the next item starts.
- Tap an episode to open its details: cover, show, date, time left, played and downloaded state, Play or Resume, queue, download or delete, mark played or unplayed, chapters (tap one to play from there) and the show notes with working links. The play button on a row plays at once. A show's menu has Mark all as played and Unsubscribe.
- Rows show up to two lines of title, then time left (or length), date and show, with small icons for downloaded and played episodes.
- Views: Continue (started, not played), Queue, New (unplayed), Shows, Downloads. Under 600 px the sidebar collapses to one pane. The player bar stays at the bottom, with a small cover and a thin seek line along its top edge. Tap the title on the bar to open Now playing.
- Cover art on every list row (including Apple Podcasts search results), in the player bar, and large on Now playing. An episode picture wins; otherwise the show picture is used. Search artwork is kept when the feed has no image. Pictures are scaled off the UI thread and cached as PNG under `$XDG_CACHE_HOME/lytt/art/` (or `LYTT_CACHE_DIR`). Now playing can draw that cover, blurred, behind the page. Turn the blur off under Preferences, or set `LYTT_NO_BLUR`.
- Subscribe with an RSS or Atom URL, search Apple Podcasts, import OPML (including a GNOME Podcasts export) and export OPML. Feed refresh runs off the UI thread. Shows not refreshed in the last 30 minutes are refreshed quietly a few seconds after start, and every two hours while Lytt runs; errors from these show on the show page, not as toasts. The main menu (Subscribe, Refresh, OPML, Preferences, About) is in the sidebar header, and in the content header at phone width.
- Playback through GStreamer `playbin`: play, pause, seek, skip back (default 10 seconds) and forward (default 30 seconds), speed from 0.5× to 2×, chapters when the feed or a local file has them, stream or download. Downloads are written to a `.part` file and renamed only when complete. Preferences → Downloads → "Save episodes while streaming" (off by default) also saves a streamed episode to Downloads in the background, once, so it plays from the local file next time. Row actions other than Play are in a "More" menu. Deleting a download can be undone from the toast for a few seconds. Unsubscribing asks first, says how many downloads go with it, and deletes those files.
- MPRIS as `org.mpris.MediaPlayer2.Lytt` (and an instance name) so a lock screen or Bluetooth device can play, pause, seek and skip.
- While audio is playing, the app inhibits suspend only (GTK and the desktop portal), not idle, and holds the process. The screen can still blank and lock. Closing the window hides it and leaves the audio running. Pausing after the window is hidden keeps the app and MPRIS alive, so the lock screen, a headset or the car can resume it; it saves and exits after 30 minutes paused and hidden. MPRIS Next and Previous (steering wheel, headset) skip forward and back inside the episode by the skip settings (default +30 s / −10 s), as AntennaPod does; they never switch episodes. MPRIS metadata carries `mpris:artUrl` as a `file://` path to the cached cover. A played or finished episode starts again from 0 when you play it. A sleep timer can pause after 15, 30, 45 or 60 minutes, or at the end of the episode; it only counts down while audio plays. Now playing and the player bar show the speed when it is not 1× and the time left on the sleep timer.
- Library files live in `$XDG_DATA_HOME/lytt/` unless `LYTT_DATA_DIR` is set.
- Sync subscriptions and episode positions with Nextcloud's GPodder Sync app. See below. The queue is not synced.

This has not been tried on a phone.

## Build and run

Dependencies: Rust 1.85 or newer, GTK 4.12, libadwaita 1.5, GStreamer (the `playbin` element, from gst-plugins-base), and a session bus if you want MPRIS.

```sh
cargo run
```

Release build and install with Meson, once `meson` and `ninja` are installed:

```sh
meson setup _build
meson compile -C _build
sudo meson install -C _build
```

Tests:

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

`LYTT_TRACE=1` prints `trace: <label>-handler <ms>` (time inside the handler) and `trace: <label> <ms>` (time until the next painted frame) for opening a show, going back, switching views, episode details, play, subscribe search results, and Now playing. Opening a show and the first visit to New or Downloads also print `<label>-fill` for binding the visible rows after that shell frame. There is no Show more row; the bench prints `trace: show-more absent`. A cover that is already decoded does not print `cover-apply`. Unset, the trace prints nothing.

`LYTT_BENCH=1` turns that trace on and, after the first frame, drives the same actions on the library in `LYTT_DATA_DIR`, then quits. It does not refresh feeds. Seed a library with `cargo run --release --example benchseed -- <dir> 20 300 1500` (the last number is an extra show of that many episodes).

Frame times need a compositor that paints on a vsync clock. On GTK 4.24, `gtk4-broadwayd` reports `after-paint` about a second late unless a Broadway client is connected, and a client that speaks the whole protocol crashes the daemon. Handler times from Broadway match a real compositor; paint times do not. One headless run:

```sh
mutter --headless --no-x11 --wayland-display lyttbench --virtual-monitor 360x720
GDK_BACKEND=wayland WAYLAND_DISPLAY=lyttbench LYTT_SIZE=360x720 \
  LYTT_DATA_DIR=<dir> LYTT_CACHE_DIR=<cache> LYTT_BENCH=1 GTK_A11Y=none \
  taskset -c 0 target/release/lytt
```

Screenshots of the demo library (needs a display, or `xvfb-run`):

```sh
cargo build
xvfb-run -a -s "-screen 0 1920x1200x24" build-aux/screenshots.sh
```

Pictures land in `screenshots/` as `phone-360x720-<view>-<scheme>.png` and `desktop-1280x800-<view>-<scheme>.png`.

## Flatpak

The manifest is `build-aux/flatpak/io.github.isyourbrainfoss.Lytt.json` (GNOME 51, rust-stable 26.08, vendored Cargo sources, offline build).

Published from v0.1.0 on in the signed isyourbrainfoss remote (this is not Flathub). The GNOME 51 runtime comes from Flathub, so the `flathub` remote must already be configured:

```sh
flatpak remote-add --user --if-not-exists isyourbrainfoss \
  https://isyourbrainfoss.github.io/flatpak/isyourbrainfoss.flatpakrepo
flatpak install --user isyourbrainfoss io.github.isyourbrainfoss.Lytt
```

The remote site is https://isyourbrainfoss.github.io/flatpak/. A snippet for that repo's `apps.yml` is in `docs/apps.yml.snippet`.

A bundle from the [GitHub Release](https://github.com/isyourbrainfoss/lytt/releases/latest) installs without the remote, but then gets no updates (the phone wants the aarch64 build):

```sh
flatpak install --user ./io.github.isyourbrainfoss.Lytt-aarch64.flatpak
```

## Sync with Nextcloud

Lytt can share subscriptions and play positions with the Nextcloud app [GPodder Sync](https://github.com/thrillfall/nextcloud-gpodder). AntennaPod and Kasts use the same API.

1. In Nextcloud, install **GPodder Sync** from Apps → Multimedia.
2. Create an app password under Personal settings → Security.
3. In Lytt, open Preferences → Sync. Enter the server (for example `cloud.example.com`), your Nextcloud user name, and the app password, then choose Log in.

What syncs: subscribed shows, and the position and played state of episodes. The queue does not. A position is sent when playback pauses or stops, when a seek settles, when an episode ends, and when you mark an episode played or unplayed. Lytt also syncs a few seconds after startup, every two hours while it is open, and when you press Sync now.

The app password is kept in the desktop keyring, not in the library database. Log out removes the account from this device and leaves the podcasts where they are. The first sync merges the two sides: shows that exist only on this device are uploaded, and nothing already here is deleted.

## Data

`LYTT_DATA_DIR` overrides the data directory. Otherwise the app uses `$XDG_DATA_HOME/lytt` or `~/.local/share/lytt`. The database is `lytt.db`. Downloads are under `downloads/` in that directory. Cover art is cached in `$XDG_CACHE_HOME/lytt/art` (`LYTT_CACHE_DIR` overrides that directory).

On a host install, the first start moves `$XDG_DATA_HOME/podcast-gtk` to `$XDG_DATA_HOME/lytt` when the new directory does not exist yet, renames `podcast-gtk.db` (and its `-wal` / `-shm` files) to `lytt.db`, and rewrites downloaded `local_path`s that pointed into the old folder. The art cache is moved the same way. Setting `LYTT_DATA_DIR` or `LYTT_CACHE_DIR` skips that move.

A Flatpak of Lytt uses a new app id, so its sandbox data directory (`~/.var/app/io.github.isyourbrainfoss.Lytt/`) starts empty. The old Podcast GTK sandbox is a different directory and is not imported.

## License

GPL-3.0-or-later. See `LICENSE`. App icons and metainfo are CC0-1.0.
