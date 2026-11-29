# Avvik

Deviations and decisions for Podcast GTK. Each entry records what changed, why, which files, the sha256, the off switch, and the rollback.

This app has not been run on a phone. Meson and the screenshot harness were not run on this desk: `meson`, `ninja`, `xvfb-run` and `weston` are not installed, and `pacman` needs a password that was not available.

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
| `Cargo.toml` | `155bee30585c0e07f2c707c4f9c16a5433809343923a82f2bbc1255bea2f8d64` |
| `README.md` | `825764aa20e3a33e2c05c3af92bc7e687664010ae72c23e55bd4191d42e5b1d6` |
| `data/io.github.isyourbrainfoss.PodcastGtk.metainfo.xml.in` | `f7fc35b2daf688c609fbded6406d94c152425d9d2fe14e1ad929b30747b445dc` |

### Off switch

None. There is no compile-time switch that turns this into GNOME Podcasts.

### Rollback

Delete the repository. Nothing here replaces another install.

## 2026-11-30 — Durable position, and played only near the end

### What

The library is SQLite at `$XDG_DATA_HOME/podcast-gtk/podcast-gtk.db`, or under `PODCAST_GTK_DATA_DIR` when that variable is set. The connection uses WAL, `synchronous=FULL`, foreign keys, and a 5 second busy timeout. Each write commits before the method returns.

One row (`playback_state.id = 1`) stores the current episode, its position, the speed, and whether playback was started from the queue. Every episode also stores its own `position_ms`. On the next launch the current episode is loaded into the player and seeked, then left paused.

The UI writes the position every 3 seconds while audio is moving, and on pause, seek, skip, speed change, stop, end of stream, window close, shutdown, SIGINT and SIGTERM.

An episode becomes played when the position is past 0 and either it has reached 95% of the duration or 30 seconds remain, whichever comes first. Episodes of 30 seconds or less use only the 95% mark. An unknown duration is marked only when the stream ends. Pressing play does not mark it played. Seeking backwards does not clear the played flag.

When a queue item reaches the end, it is removed from the queue and the next item starts, unless the sleep timer was set to the end of the episode. Finishing an episode with nothing after it keeps that episode as now-playing, paused at the end, so the next launch still opens it.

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
| `src/playback.rs` | `cd735022aa10dd10784ba1877a6413a2e14452a7896bb4d9b752b1c406fb6880` |
| `src/store.rs` | `46f9e5b317d65587a753165aa632cd6061d3d1792e259883c4c1e73313129192` |
| `src/window.rs` | `901d5a17f46971250e82f6513b328a28707028377c1b8abe73c19456b2c22ff7` |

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

The window's `hide-on-close` is true while playing, so closing the window hides it and the hold keeps the process, and the audio, alive. Pausing while the window is hidden quits. SIGINT and SIGTERM flush the position, drop the inhibit, and quit.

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
| `src/mpris.rs` | `1b632cb040cf60915cb273c12b5ccd6b4bd3591370f1a168d527e9463ec827b4` |
| `src/window.rs` | `901d5a17f46971250e82f6513b328a28707028377c1b8abe73c19456b2c22ff7` |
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
| `src/player.rs` | `9231c4d9da94c86bb5a5c2ccf7b961df21e6e014821b55618a73676b17ccab39` |
| `Cargo.toml` | `155bee30585c0e07f2c707c4f9c16a5433809343923a82f2bbc1255bea2f8d64` |
| `Cargo.lock` | `47a991f166bf2909ff0d77368f8136c5c21a386cd1c1fce89dc23be26c519e47` |
| `meson.build` | `fef94a55995f8482a02f934bbcaae6edcd016187783c133da41aa45f0a9a8f0e` |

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
| `.github/workflows/ci.yml` | `031c804a67371d07ad7274be78de331297b86c603c56b295d143890845cd04fb` |
| `meson.build` | `fef94a55995f8482a02f934bbcaae6edcd016187783c133da41aa45f0a9a8f0e` |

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
