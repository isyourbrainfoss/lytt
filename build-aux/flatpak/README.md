# Flatpak packaging

GNOME 51 runtime, with the `org.freedesktop.Sdk.Extension.rust-stable` 26.08 SDK extension.
The checked-in `cargo-sources.json` is generated from `Cargo.lock` by
[flatpak-cargo-generator](https://github.com/flatpak/flatpak-builder-tools). Regenerate it
after changing Cargo dependencies:

```sh
uv run https://raw.githubusercontent.com/flatpak/flatpak-builder-tools/master/cargo/flatpak-cargo-generator.py Cargo.lock -o build-aux/flatpak/cargo-sources.json
```

The build is offline (`CARGO_NET_OFFLINE`, `cargo --offline`). Downloads the app makes
at runtime stay in its XDG data directory. The manifest does not ask for
`--device=all` or the home filesystem.

```sh
flatpak install --user flathub org.gnome.Platform//51 org.gnome.Sdk//51 org.freedesktop.Sdk.Extension.rust-stable//26.08
flatpak-builder --user --force-clean --repo=flatpak-repo flatpak-build build-aux/flatpak/io.github.isyourbrainfoss.Lytt.json
flatpak build-bundle flatpak-repo lytt-x86_64.flatpak io.github.isyourbrainfoss.Lytt
```

Finish arguments: Wayland, fallback X11, IPC, network, PulseAudio, DRI, the MPRIS
names `org.mpris.MediaPlayer2.Lytt` and `org.mpris.MediaPlayer2.Lytt.*`,
talk access to `org.freedesktop.portal.Desktop` for the idle/suspend inhibit,
and `--talk-name=org.freedesktop.secrets`. The Nextcloud app password is stored
with libsecret (`oo7`). Inside Flatpak, `oo7` uses the Secret portal's file
backend and needs no extra permission for that. The D-Bus name is only for the
fallback, when the portal is missing. `LYTT_SYNC_PASSWORD` can stand in for the
keyring read in a headless test; it is never written.

The app id changed from `io.github.isyourbrainfoss.PodcastGtk`, so a Flatpak install
gets a new sandbox (`~/.var/app/io.github.isyourbrainfoss.Lytt/`). A host
`podcast-gtk` data directory is not visible there and is not migrated. A host
(non-Flatpak) install moves that directory on first start. See the README.

## Publishing

Pushing a `v*` tag makes CI build both arches, attach
`io.github.isyourbrainfoss.Lytt-{x86_64,aarch64}.flatpak` (and `.sha256`) to the
GitHub Release, and notify [isyourbrainfoss/flatpak](https://github.com/isyourbrainfoss/flatpak)
when `FLATPAK_DISPATCH_TOKEN` is set. That repo signs and serves them at
https://isyourbrainfoss.github.io/flatpak/ (remote `isyourbrainfoss`).

This app is not published yet. Do not create the tag from a local checkout until
the release is intentional.
