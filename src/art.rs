// SPDX-License-Identifier: GPL-3.0-or-later
//! Cover art names, sizes and the on-disk cache.
//!
//! The cache file name is an FNV-1a 64 hash of the URL plus the target edge.
//! `std::collections::hash_map::DefaultHasher` is not used: it is not stable
//! across Rust releases, so a cache file would miss after an upgrade.
//! Decoding and scaling live behind the `ui` feature and are meant to run on
//! a worker thread. The GTK loop only reads the finished PNG.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::net;

pub const THUMB_PX: u32 = 96;
pub const LARGE_PX: u32 = 600;
pub const MAX_ART_BYTES: u64 = 10 * 1024 * 1024;
pub const ART_TIMEOUT: Duration = Duration::from_secs(15);

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// FNV-1a 64. The same bytes always produce the same hash.
pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// `<16 hex chars>-<edge>.png`.
pub fn cache_file_name(url: &str, edge: u32) -> String {
    format!("{:016x}-{edge}.png", fnv1a64(url.as_bytes()))
}

/// Art directory. `LYTT_CACHE_DIR`, when set and non-empty, is the
/// directory itself. Otherwise `$XDG_CACHE_HOME/lytt/art`, then
/// `~/.cache/lytt/art`.
pub fn cache_dir() -> PathBuf {
    let override_dir = std::env::var("LYTT_CACHE_DIR").ok();
    let xdg = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    cache_dir_from(override_dir.as_deref(), xdg.as_deref(), home.as_deref())
}

pub fn cache_dir_from(
    override_dir: Option<&str>,
    xdg_cache: Option<&Path>,
    home: Option<&Path>,
) -> PathBuf {
    if let Some(dir) = override_dir.map(str::trim).filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = xdg_cache.filter(|path| !path.as_os_str().is_empty()) {
        return xdg.join(crate::paths::APP_DIR_NAME).join("art");
    }
    home.unwrap_or_else(|| Path::new("."))
        .join(".cache")
        .join(crate::paths::APP_DIR_NAME)
        .join("art")
}

pub fn cache_path(url: &str, edge: u32) -> PathBuf {
    cache_dir().join(cache_file_name(url, edge))
}

/// `LYTT_CACHE_DIR` is set, so the Podcast GTK cache is left where it is.
pub fn cache_override_set() -> bool {
    std::env::var("LYTT_CACHE_DIR")
        .ok()
        .is_some_and(|dir| !dir.trim().is_empty())
}

/// Pre-rename art cache: `$XDG_CACHE_HOME/podcast-gtk/art`, then
/// `~/.cache/podcast-gtk/art`. Only read by the one-time move to Lytt.
pub fn legacy_cache_dir() -> PathBuf {
    let xdg = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    legacy_cache_dir_from(xdg.as_deref(), home.as_deref())
}

pub fn legacy_cache_dir_from(xdg_cache: Option<&Path>, home: Option<&Path>) -> PathBuf {
    if let Some(xdg) = xdg_cache.filter(|path| !path.as_os_str().is_empty()) {
        return xdg.join(crate::paths::LEGACY_APP_DIR_NAME).join("art");
    }
    home.unwrap_or_else(|| Path::new("."))
        .join(".cache")
        .join(crate::paths::LEGACY_APP_DIR_NAME)
        .join("art")
}

/// Move the old art cache when the new one does not exist yet.
/// An existing new directory wins; the old files are left in place.
pub fn migrate_legacy_cache(new_dir: &Path, legacy_dir: &Path) -> std::io::Result<bool> {
    if new_dir.exists() || !legacy_dir.exists() {
        return Ok(false);
    }
    if let Some(parent) = new_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(legacy_dir, new_dir)?;
    Ok(true)
}

/// A finished cache file for this URL and edge, if one is already on disk.
pub fn cached_file(dir: &Path, url: &str, edge: u32) -> Option<PathBuf> {
    let path = dir.join(cache_file_name(url, edge));
    if path.is_file() { Some(path) } else { None }
}

pub fn is_cached(url: &str, edge: u32) -> bool {
    cache_path(url, edge).is_file()
}

/// `file://` URI of the best cached copy (large, else thumbnail) of the
/// episode art, or the show art as fallback. Only returns files that exist.
pub fn cached_art_uri_in(dir: &Path, episode: &str, show: &str) -> Option<String> {
    let mut urls = Vec::new();
    if !episode.trim().is_empty() {
        urls.push(episode);
    }
    if !show.trim().is_empty() {
        urls.push(show);
    }
    for url in urls {
        for edge in [LARGE_PX, THUMB_PX] {
            if let Some(path) = cached_file(dir, url, edge) {
                let abs = path.canonicalize().unwrap_or(path);
                return Some(file_uri(&abs));
            }
        }
    }
    None
}

pub fn cached_art_uri(episode: &str, show: &str) -> Option<String> {
    cached_art_uri_in(&cache_dir(), episode, show)
}

fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Episode art, otherwise the show art, otherwise nothing.
pub fn choose_art_url<'a>(episode: &'a str, show: &'a str) -> Option<&'a str> {
    let episode = episode.trim();
    if !episode.is_empty() {
        return Some(episode);
    }
    let show = show.trim();
    if !show.is_empty() { Some(show) } else { None }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PxSize {
    pub width: u32,
    pub height: u32,
}

/// Fit inside an `max_edge` square. Never upscales. A zero side stays zero.
pub fn fitted_size(src_w: u32, src_h: u32, max_edge: u32) -> PxSize {
    if src_w == 0 || src_h == 0 || max_edge == 0 {
        return PxSize {
            width: 0,
            height: 0,
        };
    }
    if src_w <= max_edge && src_h <= max_edge {
        return PxSize {
            width: src_w,
            height: src_h,
        };
    }
    if src_w >= src_h {
        PxSize {
            width: max_edge,
            height: ((u64::from(src_h) * u64::from(max_edge)) / u64::from(src_w)).max(1) as u32,
        }
    } else {
        PxSize {
            width: ((u64::from(src_w) * u64::from(max_edge)) / u64::from(src_h)).max(1) as u32,
            height: max_edge,
        }
    }
}

/// Centered square of the source. `side` is the shorter edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverCrop {
    pub x: u32,
    pub y: u32,
    pub side: u32,
}

pub fn cover_crop(src_w: u32, src_h: u32) -> CoverCrop {
    if src_w == 0 || src_h == 0 {
        return CoverCrop {
            x: 0,
            y: 0,
            side: 0,
        };
    }
    if src_w >= src_h {
        CoverCrop {
            x: (src_w - src_h) / 2,
            y: 0,
            side: src_h,
        }
    } else {
        CoverCrop {
            x: 0,
            y: (src_h - src_w) / 2,
            side: src_w,
        }
    }
}

/// Output edge of a square cover. Never larger than the source square.
pub fn cover_output_edge(src_w: u32, src_h: u32, requested: u32) -> u32 {
    cover_crop(src_w, src_h).side.min(requested)
}

/// Decode size that makes the short side `cover_output_edge`, keeping aspect.
/// The caller then centre-crops a square. Zero when the source is empty.
pub fn cover_decode_size(src_w: u32, src_h: u32, edge: u32) -> (u32, u32) {
    let crop = cover_crop(src_w, src_h);
    let out = cover_output_edge(src_w, src_h, edge);
    if crop.side == 0 || out == 0 {
        return (0, 0);
    }
    let width = ((u64::from(src_w) * u64::from(out)) / u64::from(crop.side)).max(1) as u32;
    let height = ((u64::from(src_h) * u64::from(out)) / u64::from(crop.side)).max(1) as u32;
    (width, height)
}

/// Rectangle that covers `dest_w`×`dest_h` with the source, centred.
/// `x` or `y` is negative when the source must spill past the destination.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CoverDest {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

pub fn cover_dest(src_w: u32, src_h: u32, dest_w: u32, dest_h: u32) -> CoverDest {
    if src_w == 0 || src_h == 0 || dest_w == 0 || dest_h == 0 {
        return CoverDest {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
    }
    let scale = (dest_w as f32 / src_w as f32).max(dest_h as f32 / src_h as f32);
    let width = src_w as f32 * scale;
    let height = src_h as f32 * scale;
    CoverDest {
        x: (dest_w as f32 - width) / 2.0,
        y: (dest_h as f32 - height) / 2.0,
        width,
        height,
    }
}

pub fn check_len(len: u64) -> Result<(), String> {
    if len > MAX_ART_BYTES {
        Err(format!("cover image is larger than {MAX_ART_BYTES} bytes"))
    } else {
        Ok(())
    }
}

/// `file://` URL or an absolute path that exists on disk.
pub fn local_source(url: &str) -> Option<PathBuf> {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("file://") {
        let path = PathBuf::from(percent_decode(rest));
        return path.is_file().then_some(path);
    }
    let path = PathBuf::from(url);
    if path.is_absolute() && path.is_file() {
        Some(path)
    } else {
        None
    }
}

/// Bytes for a cover. Local files are read from disk. Anything else is HTTP.
pub fn read_source(url: &str) -> Result<Vec<u8>, String> {
    let url = url.trim();
    if url.starts_with("file://") || Path::new(url).is_absolute() {
        let path = local_source(url).ok_or_else(|| "cover file is missing".to_string())?;
        let len = std::fs::metadata(&path)
            .map_err(|err| err.to_string())?
            .len();
        check_len(len)?;
        return std::fs::read(&path).map_err(|err| err.to_string());
    }
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("cover URL is not http or a local file".into());
    }
    let bytes = net::fetch_bytes(url, MAX_ART_BYTES, ART_TIMEOUT)?;
    check_len(bytes.len() as u64)?;
    Ok(bytes)
}

/// Download and scale when the cache file is absent. Returns the cache path
/// without touching the network when the file is already there.
#[cfg(feature = "ui")]
pub fn ensure_cached(url: &str, edge: u32) -> Result<PathBuf, String> {
    if edge == 0 {
        return Err("cover size is zero".into());
    }
    let dest = cache_path(url, edge);
    if dest.is_file() {
        return Ok(dest);
    }
    let bytes = read_source(url)?;
    write_scaled_png(&dest, edge, &bytes)?;
    Ok(dest)
}

#[cfg(feature = "ui")]
fn write_scaled_png(dest: &Path, edge: u32, bytes: &[u8]) -> Result<(), String> {
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    let seq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // Decode in-process first. In the GNOME 51 runtime gdk-pixbuf hands
    // images to glycin's sandboxed loader processes, which failed inside
    // the Flatpak ("Loader process exited early"). gdk-pixbuf stays as a
    // fallback for formats the image crate is not built with.
    if let Ok(png) = square_png_in_process(bytes, edge) {
        let partial = parent.join(format!(".out-{}-{seq}.png", std::process::id()));
        std::fs::write(&partial, &png).map_err(|err| err.to_string())?;
        return std::fs::rename(&partial, dest).map_err(|err| {
            let _ = std::fs::remove_file(&partial);
            err.to_string()
        });
    }
    let tmp = parent.join(format!(".in-{}-{seq}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|err| err.to_string())?;
    let scaled = match square_from_file(&tmp, edge) {
        Ok(pixbuf) => pixbuf,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    };
    let _ = std::fs::remove_file(&tmp);
    let partial = parent.join(format!(".out-{}-{seq}.png", std::process::id()));
    scaled
        .savev(&partial, "png", &[])
        .map_err(|err| err.to_string())?;
    std::fs::rename(&partial, dest).map_err(|err| {
        let _ = std::fs::remove_file(&partial);
        err.to_string()
    })?;
    Ok(())
}

/// Crop to a centred square and scale to the cover edge, as PNG bytes.
pub fn square_png_in_process(bytes: &[u8], edge: u32) -> Result<Vec<u8>, String> {
    let image = image::load_from_memory(bytes).map_err(|err| err.to_string())?;
    let (src_w, src_h) = (image.width(), image.height());
    let crop = cover_crop(src_w, src_h);
    let out = cover_output_edge(src_w, src_h, edge);
    if crop.side == 0 || out == 0 {
        return Err("cover image has no pixels".into());
    }
    let side = crop.side.min(src_w).min(src_h);
    let x = crop.x.min(src_w.saturating_sub(side));
    let y = crop.y.min(src_h.saturating_sub(side));
    let mut square = image.crop_imm(x, y, side, side);
    if side != out {
        square = square.resize_exact(out, out, image::imageops::FilterType::Triangle);
    }
    let mut png = Vec::new();
    square
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|err| err.to_string())?;
    Ok(png)
}

#[cfg(feature = "ui")]
fn square_from_file(path: &Path, edge: u32) -> Result<gtk::gdk_pixbuf::Pixbuf, String> {
    use gtk::gdk_pixbuf::Pixbuf;

    if let Some((_, width, height)) = Pixbuf::file_info(path) {
        if width > 0 && height > 0 {
            let (decode_w, decode_h) = cover_decode_size(width as u32, height as u32, edge);
            if decode_w > 0 && decode_h > 0 {
                let pixbuf =
                    Pixbuf::from_file_at_scale(path, decode_w as i32, decode_h as i32, true)
                        .map_err(|err| err.to_string())?;
                return square_cover(&pixbuf, edge);
            }
        }
    }
    let pixbuf = Pixbuf::from_file(path).map_err(|err| err.to_string())?;
    square_cover(&pixbuf, edge)
}

#[cfg(feature = "ui")]
fn square_cover(
    pixbuf: &gtk::gdk_pixbuf::Pixbuf,
    edge: u32,
) -> Result<gtk::gdk_pixbuf::Pixbuf, String> {
    use gtk::gdk_pixbuf::InterpType;

    let src_w = pixbuf.width().max(0) as u32;
    let src_h = pixbuf.height().max(0) as u32;
    let crop = cover_crop(src_w, src_h);
    let out = cover_output_edge(src_w, src_h, edge);
    if crop.side == 0 || out == 0 {
        return Err("cover image has no pixels".into());
    }
    let side = crop.side.min(src_w).min(src_h);
    let x = crop.x.min(src_w.saturating_sub(side));
    let y = crop.y.min(src_h.saturating_sub(side));
    let cropped = pixbuf.new_subpixbuf(x as i32, y as i32, side as i32, side as i32);
    if side == out {
        return Ok(cropped);
    }
    cropped
        .scale_simple(out as i32, out as i32, InterpType::Bilinear)
        .ok_or_else(|| "could not scale cover".to_string())
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(value) = u8::from_str_radix(&input[index + 1..index + 3], 16) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_cache_name_are_stable() {
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
        assert_eq!(
            fnv1a64(b"https://example.com/cover.jpg"),
            0xf416ef6a9221dfd2
        );
        assert_eq!(
            cache_file_name("https://example.com/cover.jpg", 96),
            "f416ef6a9221dfd2-96.png"
        );
        assert_eq!(
            cache_file_name("https://example.com/cover.jpg", 600),
            "f416ef6a9221dfd2-600.png"
        );
    }

    #[test]
    fn cache_dir_honours_override_then_xdg_then_home() {
        assert_eq!(
            cache_dir_from(Some("/tmp/pod-art"), None, None),
            PathBuf::from("/tmp/pod-art")
        );
        assert_eq!(
            cache_dir_from(
                Some("  "),
                Some(Path::new("/xdg")),
                Some(Path::new("/home/a"))
            ),
            PathBuf::from("/xdg/lytt/art")
        );
        assert_eq!(
            cache_dir_from(None, Some(Path::new("")), Some(Path::new("/home/a"))),
            PathBuf::from("/home/a/.cache/lytt/art")
        );
        assert_eq!(
            cache_dir_from(None, None, Some(Path::new("/home/a"))),
            PathBuf::from("/home/a/.cache/lytt/art")
        );
    }

    #[test]
    fn legacy_cache_moves_only_when_the_new_dir_is_absent() {
        let base = std::env::temp_dir().join(format!("lytt-art-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let legacy = base.join("podcast-gtk").join("art");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("abc-96.png"), b"png").unwrap();
        let new_dir = base.join("lytt").join("art");
        assert!(migrate_legacy_cache(&new_dir, &legacy).unwrap());
        assert!(new_dir.join("abc-96.png").is_file());
        assert!(!legacy.exists());
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("stay.png"), b"x").unwrap();
        assert!(!migrate_legacy_cache(&new_dir, &legacy).unwrap());
        assert!(legacy.join("stay.png").is_file());
        assert_eq!(
            legacy_cache_dir_from(Some(Path::new("/xdg")), Some(Path::new("/home/a"))),
            PathBuf::from("/xdg/podcast-gtk/art")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fitted_size_handles_landscape_portrait_square_and_tiny() {
        assert_eq!(
            fitted_size(800, 400, 96),
            PxSize {
                width: 96,
                height: 48
            }
        );
        assert_eq!(
            fitted_size(400, 800, 96),
            PxSize {
                width: 48,
                height: 96
            }
        );
        assert_eq!(
            fitted_size(100, 100, 96),
            PxSize {
                width: 96,
                height: 96
            }
        );
        assert_eq!(
            fitted_size(10, 20, 96),
            PxSize {
                width: 10,
                height: 20
            }
        );
        assert_eq!(
            fitted_size(0, 20, 96),
            PxSize {
                width: 0,
                height: 0
            }
        );
    }

    #[test]
    fn cover_crop_and_decode_size() {
        assert_eq!(
            cover_crop(800, 400),
            CoverCrop {
                x: 200,
                y: 0,
                side: 400
            }
        );
        assert_eq!(
            cover_crop(400, 800),
            CoverCrop {
                x: 0,
                y: 200,
                side: 400
            }
        );
        assert_eq!(
            cover_crop(100, 100),
            CoverCrop {
                x: 0,
                y: 0,
                side: 100
            }
        );
        assert_eq!(
            cover_crop(10, 20),
            CoverCrop {
                x: 0,
                y: 5,
                side: 10
            }
        );
        assert_eq!(cover_output_edge(800, 400, 96), 96);
        assert_eq!(cover_output_edge(10, 20, 96), 10);
        assert_eq!(cover_decode_size(800, 400, 96), (192, 96));
        assert_eq!(cover_decode_size(400, 800, 96), (96, 192));
        assert_eq!(cover_decode_size(100, 100, 96), (96, 96));
        assert_eq!(cover_decode_size(10, 20, 96), (10, 20));
        assert_eq!(cover_decode_size(0, 10, 96), (0, 0));
    }

    #[test]
    fn cover_dest_centres_landscape_and_portrait() {
        let wide = cover_dest(400, 200, 100, 100);
        assert!((wide.x - -50.0).abs() < 0.01);
        assert!((wide.y - 0.0).abs() < 0.01);
        assert!((wide.width - 200.0).abs() < 0.01);
        assert!((wide.height - 100.0).abs() < 0.01);
        let tall = cover_dest(200, 400, 100, 100);
        assert!((tall.x - 0.0).abs() < 0.01);
        assert!((tall.y - -50.0).abs() < 0.01);
        let same = cover_dest(80, 80, 80, 80);
        assert_eq!(same.x, 0.0);
        assert_eq!(same.y, 0.0);
        assert_eq!(same.width, 80.0);
    }

    #[test]
    fn choose_art_url_prefers_episode_then_show() {
        assert_eq!(
            choose_art_url(" https://ep/a.jpg ", "https://show/a.jpg"),
            Some("https://ep/a.jpg")
        );
        assert_eq!(
            choose_art_url("  ", "https://show/a.jpg"),
            Some("https://show/a.jpg")
        );
        assert_eq!(choose_art_url("", "   "), None);
    }

    #[test]
    fn cached_file_short_circuits_when_the_png_exists() {
        let dir = std::env::temp_dir().join(format!(
            "lytt-art-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let url = "https://example.com/cover.jpg";
        assert!(cached_file(&dir, url, 96).is_none());
        let path = dir.join(cache_file_name(url, 96));
        std::fs::write(&path, b"already-a-png").unwrap();
        assert_eq!(cached_file(&dir, url, 96).as_deref(), Some(path.as_path()));
        assert!(check_len(MAX_ART_BYTES).is_ok());
        assert!(check_len(MAX_ART_BYTES + 1).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_source_decodes_a_file_url() {
        let dir = std::env::temp_dir().join(format!(
            "lytt-art-file-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("my art.png");
        std::fs::write(&path, b"hello-art").unwrap();
        let uri = crate::model::file_uri(&path);
        assert!(uri.contains("%20"));
        assert_eq!(local_source(&uri).as_deref(), Some(path.as_path()));
        assert_eq!(read_source(&uri).unwrap(), b"hello-art");
        assert!(read_source("file:///no/such/lytt-art.png").is_err());
        assert!(read_source("ftp://example.com/a.png").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        assert_eq!(rgba.len(), (width as usize) * (height as usize) * 4);
        let mut raw = Vec::with_capacity((width as usize * 4 + 1) * height as usize);
        let stride = width as usize * 4;
        for row in 0..height as usize {
            raw.push(0);
            raw.extend_from_slice(&rgba[row * stride..(row + 1) * stride]);
        }
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend(png_chunk(b"IHDR", &ihdr));
        png.extend(png_chunk(b"IDAT", &zlib_store(&raw)));
        png.extend(png_chunk(b"IEND", &[]));
        png
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(4 + data.len());
        body.extend_from_slice(kind);
        body.extend_from_slice(data);
        let crc = crc32(&body);
        let mut out = Vec::new();
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend(body);
        out.extend_from_slice(&crc.to_be_bytes());
        out
    }

    fn zlib_store(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x78, 0x01];
        if data.is_empty() {
            out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
        } else {
            let mut index = 0;
            while index < data.len() {
                let end = (index + 65535).min(data.len());
                let chunk = &data[index..end];
                let last = end == data.len();
                out.push(if last { 1 } else { 0 });
                let len = chunk.len() as u16;
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(&(!len).to_le_bytes());
                out.extend_from_slice(chunk);
                index = end;
            }
        }
        out.extend_from_slice(&adler32(data).to_be_bytes());
        out
    }

    fn adler32(data: &[u8]) -> u32 {
        let mut a: u32 = 1;
        let mut b: u32 = 0;
        for byte in data {
            a = (a + u32::from(*byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    #[test]
    fn in_process_decode_crops_and_scales_a_landscape_png() {
        let (w, h) = (8_u32, 4_u32);
        let rgba = vec![200_u8; (w * h * 4) as usize];
        let png = encode_rgba_png(w, h, &rgba);
        let out = square_png_in_process(&png, 2).unwrap();
        let decoded = image::load_from_memory(&out).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2, 2));
        assert!(square_png_in_process(b"not an image", 2).is_err());
    }

    #[test]
    fn png_encoder_writes_a_header() {
        let png = encode_rgba_png(2, 1, &[255, 0, 0, 255, 0, 0, 255, 255]);
        assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(&png[16..20], &2u32.to_be_bytes());
        assert_eq!(&png[20..24], &1u32.to_be_bytes());
    }

    #[cfg(feature = "ui")]
    #[test]
    fn downscale_cover_crops_a_landscape_png() {
        let mut pixels = Vec::new();
        for _y in 0..4 {
            for x in 0..8 {
                if x < 4 {
                    pixels.extend_from_slice(&[220, 20, 20, 255]);
                } else {
                    pixels.extend_from_slice(&[20, 20, 220, 255]);
                }
            }
        }
        let png = encode_rgba_png(8, 4, &pixels);
        let dir = std::env::temp_dir().join(format!(
            "lytt-art-scale-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("out.png");
        write_scaled_png(&dest, 2, &png).unwrap();
        let pixbuf = gtk::gdk_pixbuf::Pixbuf::from_file(&dest).unwrap();
        assert_eq!(pixbuf.width(), 2);
        assert_eq!(pixbuf.height(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "ui")]
    #[test]
    fn ensure_cached_does_not_touch_an_existing_file() {
        let dir = std::env::temp_dir().join(format!(
            "lytt-art-hit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let previous = std::env::var_os("LYTT_CACHE_DIR");
        // SAFETY: the test restores the variable before returning, and art
        // tests do not read this variable from another thread.
        unsafe { std::env::set_var("LYTT_CACHE_DIR", &dir) };
        let url = "https://example.com/does-not-exist-and-must-not-be-fetched.png";
        let path = cache_path(url, THUMB_PX);
        std::fs::write(&path, b"already").unwrap();
        let got = ensure_cached(url, THUMB_PX).unwrap();
        assert_eq!(got, path);
        assert_eq!(std::fs::read(&path).unwrap(), b"already");
        if let Some(previous) = previous {
            unsafe { std::env::set_var("LYTT_CACHE_DIR", previous) };
        } else {
            unsafe { std::env::remove_var("LYTT_CACHE_DIR") };
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mpris_art_uri_prefers_episode_then_show_and_needs_a_cached_file() {
        let dir = std::env::temp_dir().join(format!("lytt-arturi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ep = "https://example.com/ep.jpg";
        let show = "https://example.com/show.jpg";
        assert_eq!(cached_art_uri_in(&dir, ep, show), None);
        std::fs::write(dir.join(cache_file_name(show, THUMB_PX)), b"x").unwrap();
        let uri = cached_art_uri_in(&dir, ep, show).unwrap();
        assert!(uri.starts_with("file:///"), "{uri}");
        assert!(uri.ends_with(&cache_file_name(show, THUMB_PX)), "{uri}");
        std::fs::write(dir.join(cache_file_name(ep, LARGE_PX)), b"x").unwrap();
        let uri = cached_art_uri_in(&dir, ep, show).unwrap();
        assert!(uri.ends_with(&cache_file_name(ep, LARGE_PX)), "{uri}");
        assert_eq!(cached_art_uri_in(&dir, "", ""), None);
        assert_eq!(file_uri(Path::new("/a b/c")), "file:///a%20b/c");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
