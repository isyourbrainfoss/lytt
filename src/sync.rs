// SPDX-License-Identifier: GPL-3.0-or-later
//! Nextcloud GPodder Sync: subscriptions and play positions.
//!
//! The password is passed in or read from the keyring. It is never written to
//! SQLite, never formatted into an error, and never sent anywhere except the
//! `Authorization` header of the normalized server. Redirects are not followed.
//!
//! The first sync uploads every local subscription and pulls `since=0`. Remote
//! unsubscribes are ignored on that pass, so a login merges the two libraries.
//! Later syncs apply removals. A show that is playing is left until a later
//! sync, after playback has stopped.
//!
//! A remote PLAY for the episode loaded in the player, or for an episode that
//! is not in the library yet, is kept in `sync_remote_actions` and tried again
//! after a feed refresh and on the next sync. The server cursor still advances.

use crate::playback::should_mark_played;
use crate::secret;
use crate::store::{
    EpisodeSyncRow, PendingAction, PendingSub, Store, StoredRemote, SubOp, SyncAccount, SyncCursor,
};
use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BODY: u64 = 8 * 1024 * 1024;

static SYNCING: AtomicBool = AtomicBool::new(false);

struct SyncGuard;

impl Drop for SyncGuard {
    fn drop(&mut self) {
        SYNCING.store(false, Ordering::Release);
    }
}

fn try_begin() -> Option<SyncGuard> {
    if SYNCING.swap(true, Ordering::AcqRel) {
        None
    } else {
        Some(SyncGuard)
    }
}

/// Whole seconds, half up. Negative durations become 0.
pub fn whole_secs(ms: i64) -> i64 {
    if ms <= 0 {
        return 0;
    }
    ms.saturating_add(500) / 1000
}

/// UTC `YYYY-MM-DDTHH:MM:SS` with no zone, which is what AntennaPod sends.
pub fn format_action_timestamp(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let sod = unix.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}")
}

/// Parse a gPodder timestamp. A trailing fraction is ignored. `Z`, `+00:00`
/// and `+0000` are accepted. A leap second (`ss == 60`) rolls into the next
/// minute. `None` when the text is not a timestamp.
pub fn parse_action_timestamp(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.len() < 19 || !stamp_shape(raw) {
        return None;
    }
    let year: i32 = raw[0..4].parse().ok()?;
    let month: u32 = raw[5..7].parse().ok()?;
    let day: u32 = raw[8..10].parse().ok()?;
    let hour: u32 = raw[11..13].parse().ok()?;
    let minute: u32 = raw[14..16].parse().ok()?;
    let second: u32 = raw[17..19].parse().ok()?;
    if !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let mut rest = &raw[19..];
    if let Some(after) = rest.strip_prefix('.') {
        let digits = after.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        rest = &after[digits..];
    }
    let offset = parse_offset(rest)?;
    // POSIX time has no leap second. 23:59:60 is the same instant as the next
    // minute's 00:00:00.
    let extra = if second == 60 { 60 } else { 0 };
    let second = if second == 60 { 0 } else { second };
    let days = days_from_civil(year, month, day);
    Some(
        days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second) + extra
            - offset,
    )
}

fn stamp_shape(raw: &str) -> bool {
    let b = raw.as_bytes();
    let digit = |i: usize| b[i].is_ascii_digit();
    digit(0)
        && digit(1)
        && digit(2)
        && digit(3)
        && b[4] == b'-'
        && digit(5)
        && digit(6)
        && b[7] == b'-'
        && digit(8)
        && digit(9)
        && (b[10] == b'T' || b[10] == b't')
        && digit(11)
        && digit(12)
        && b[13] == b':'
        && digit(14)
        && digit(15)
        && b[16] == b':'
        && digit(17)
        && digit(18)
}

fn parse_offset(rest: &str) -> Option<i64> {
    if rest.is_empty() || rest.eq_ignore_ascii_case("Z") {
        return Some(0);
    }
    let (sign, digits) = if let Some(tail) = rest.strip_prefix('+') {
        (1_i64, tail)
    } else {
        let tail = rest.strip_prefix('-')?;
        (-1, tail)
    };
    let (hh, mm) = if digits.len() == 5 && digits.as_bytes().get(2) == Some(&b':') {
        (&digits[..2], &digits[3..5])
    } else if digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit()) {
        (&digits[..2], &digits[2..4])
    } else {
        return None;
    };
    let hh: i64 = hh.parse().ok()?;
    let mm: i64 = mm.parse().ok()?;
    if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) {
        return None;
    }
    Some(sign * (hh * 3600 + mm * 60))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Days since 1970-01-01. Howard Hinnant's `days_from_civil`.
fn days_from_civil(mut year: i32, month: u32, day: u32) -> i64 {
    if month <= 2 {
        year -= 1;
    }
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = (year - era * 400) as u32;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    i64::from(era) * 146_097 + i64::from(doe) - 719_468
}

fn civil_from_days(mut z: i64) -> (i32, u32, u32) {
    z += 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year as i32, month as u32, day as u32)
}

/// Host plus any Nextcloud subdirectory, without the scheme or the gPodder path.
pub fn server_label(server: &str) -> String {
    let mut text = server.trim();
    if let Some(rest) = strip_scheme(text) {
        text = rest;
    }
    let mut text = text.trim_end_matches('/').to_string();
    let lower = text.to_ascii_lowercase();
    const SUFFIX: &str = "/index.php/apps/gpoddersync";
    if lower.ends_with(SUFFIX) {
        text.truncate(text.len() - SUFFIX.len());
        text = text.trim_end_matches('/').to_string();
    }
    text
}

fn strip_scheme(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("https://") {
        Some(&text["https://".len()..])
    } else if lower.starts_with("http://") {
        Some(&text["http://".len()..])
    } else {
        None
    }
}

/// Accept a host, a URL, a trailing slash, `/index.php`, and the gPodder path.
/// Default scheme is `https`. A subdirectory install is kept.
pub fn normalize_server(input: &str) -> Result<String, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("Enter the server address".into());
    }
    let with_scheme = if strip_scheme(raw).is_some() {
        raw.to_string()
    } else if raw.contains("://") {
        return Err("Server address must be an http or https URL".into());
    } else {
        format!("https://{raw}")
    };
    let scheme = if with_scheme.to_ascii_lowercase().starts_with("https://") {
        "https"
    } else if with_scheme.to_ascii_lowercase().starts_with("http://") {
        "http"
    } else {
        return Err("Server address must be an http or https URL".into());
    };
    let rest = strip_scheme(&with_scheme).unwrap_or("");
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    if rest.contains('@') {
        return Err("Put the app password in the password field, not in the server address".into());
    }
    let mut path = rest.trim_end_matches('/').to_string();
    let lower = path.to_ascii_lowercase();
    if let Some(stripped) = lower
        .strip_suffix("/apps/gpoddersync")
        .map(|head| path.len() - (lower.len() - head.len()))
    {
        path.truncate(stripped);
        path = path.trim_end_matches('/').to_string();
    }
    let lower = path.to_ascii_lowercase();
    if let Some(head) = lower.strip_suffix("/index.php") {
        path.truncate(head.len());
        path = path.trim_end_matches('/').to_string();
    }
    if path.is_empty() || path.starts_with('/') {
        return Err("Enter the server address".into());
    }
    Ok(format!("{scheme}://{path}/index.php/apps/gpoddersync"))
}

/// `https` and `http` compare equal, as do a trailing slash and none.
/// Empty text matches nothing, including another empty text.
pub fn urls_match(left: &str, right: &str) -> bool {
    let left = url_key(left);
    let right = url_key(right);
    !left.is_empty() && left == right
}

fn url_key(url: &str) -> String {
    let mut text = url.trim().to_ascii_lowercase();
    if let Some(rest) = text.strip_prefix("https://") {
        text = format!("http://{rest}");
    }
    while text.ends_with('/') {
        text.pop();
    }
    text
}

/// Episode currently loaded, plus the fields a remote PLAY is compared with.
pub struct LocalPlay {
    pub position_ms: i64,
    pub duration_ms: Option<i64>,
    pub updated_at: i64,
    pub loaded: bool,
}

pub enum PlayDecision {
    /// The player has this episode open. Leave it, and keep the action to retry.
    SkipLoaded,
    /// The local position is the same age or newer.
    KeepLocal,
    Apply {
        position_ms: i64,
        played: bool,
        /// Non-zero only when the episode does not already have a duration.
        duration_ms: i64,
    },
}

/// Remote PLAY wins only when its timestamp is strictly newer than
/// `position_updated_at`. Played uses the same 95% / 30-seconds-left rule as
/// local playback. Position 0 is not played.
pub fn resolve_remote_play(
    local: &LocalPlay,
    at: i64,
    position_secs: i64,
    total_secs: i64,
) -> PlayDecision {
    if local.loaded {
        return PlayDecision::SkipLoaded;
    }
    if at <= local.updated_at {
        return PlayDecision::KeepLocal;
    }
    let position_ms = position_secs.max(0).saturating_mul(1000);
    let remote_ms = (total_secs > 0).then_some(total_secs.saturating_mul(1000));
    let known = local.duration_ms.filter(|ms| *ms > 0);
    let duration = known.or(remote_ms);
    let played = should_mark_played(position_ms, duration);
    let duration_ms = if known.is_some() {
        0
    } else {
        remote_ms.unwrap_or(0)
    };
    PlayDecision::Apply {
        position_ms,
        played,
        duration_ms,
    }
}

/// Media URL, then guid inside the matching show, then a guid that occurs once.
pub fn match_episode<'a>(
    rows: &'a [EpisodeSyncRow],
    podcast: &str,
    episode: &str,
    guid: &str,
) -> Option<&'a EpisodeSyncRow> {
    EpisodeIndex::new(rows)
        .find(rows, podcast, episode, guid)
        .map(|index| &rows[index])
}

/// Lookup tables over one read of the library, so matching thousands of
/// remote actions is not a scan of every episode per action.
pub struct EpisodeIndex {
    by_url: HashMap<String, Vec<usize>>,
    by_guid: HashMap<String, Vec<usize>>,
}

impl EpisodeIndex {
    pub fn new(rows: &[EpisodeSyncRow]) -> Self {
        let mut by_url: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_guid: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, row) in rows.iter().enumerate() {
            let key = url_key(&row.audio_url);
            if !key.is_empty() {
                by_url.entry(key).or_default().push(index);
            }
            if !row.guid.is_empty() {
                by_guid.entry(row.guid.clone()).or_default().push(index);
            }
        }
        Self { by_url, by_guid }
    }

    /// Same order as [`match_episode`]: exact media URL, a loose media URL
    /// that is unique, the guid inside the show, then a guid that is unique.
    pub fn find(
        &self,
        rows: &[EpisodeSyncRow],
        podcast: &str,
        episode: &str,
        guid: &str,
    ) -> Option<usize> {
        if !episode.is_empty() {
            if let Some(found) = self.by_url.get(&url_key(episode)) {
                if let Some(&index) = found.iter().find(|&&i| rows[i].audio_url == episode) {
                    return Some(index);
                }
                if found.len() == 1 {
                    return Some(found[0]);
                }
            }
        }
        if guid.is_empty() {
            return None;
        }
        let found = self.by_guid.get(guid)?;
        let in_show: Vec<usize> = found
            .iter()
            .copied()
            .filter(|&i| {
                podcast.is_empty()
                    || rows[i].feed_url == podcast
                    || urls_match(&rows[i].feed_url, podcast)
            })
            .collect();
        match in_show.len() {
            1 => Some(in_show[0]),
            0 if found.len() == 1 => Some(found[0]),
            _ => None,
        }
    }
}

pub fn account_title(username: &str, server: &str) -> String {
    format!("{username}@{}", server_label(server))
}

pub fn status_subtitle(cursor: &SyncCursor, now: i64) -> String {
    let when = if cursor.last_unix <= 0 {
        "Last synced: not yet".to_string()
    } else {
        format!(
            "Last synced: {}",
            relative_ago(now.saturating_sub(cursor.last_unix))
        )
    };
    if cursor.error.is_empty() {
        when
    } else if cursor.last_unix <= 0 {
        cursor.error.clone()
    } else {
        format!("{when} · {}", cursor.error)
    }
}

fn relative_ago(secs: i64) -> String {
    if secs < 45 {
        return "just now".into();
    }
    if secs < 3600 {
        let n = (secs / 60).max(1);
        return if n == 1 {
            "1 minute ago".into()
        } else {
            format!("{n} minutes ago")
        };
    }
    if secs < 48 * 3600 {
        let n = (secs / 3600).max(1);
        return if n == 1 {
            "1 hour ago".into()
        } else {
            format!("{n} hours ago")
        };
    }
    let n = (secs / 86_400).max(1);
    if n == 1 {
        "1 day ago".into()
    } else {
        format!("{n} days ago")
    }
}

/// What one sync should do. The password is `None` when the worker should
/// read the keyring (or `LYTT_SYNC_PASSWORD`). This type has no `Debug` impl
/// so a log of it cannot print the password.
pub struct SyncOptions {
    pub password: Option<String>,
    pub push_only: bool,
    pub user_initiated: bool,
    pub loaded_episode_id: Option<i64>,
    pub playing_show_id: Option<i64>,
}

pub struct SyncReport {
    pub ok: bool,
    pub busy: bool,
    pub message: String,
    pub notify: bool,
    pub push_only: bool,
    /// New shows that still need a feed fetch: `(show id, feed url)`.
    pub added: Vec<(i64, String)>,
    pub removed_show_ids: Vec<i64>,
    pub lists_changed: bool,
}

impl SyncReport {
    fn busy(opts: &SyncOptions) -> Self {
        Self {
            ok: false,
            busy: true,
            message: "Sync already running".into(),
            notify: opts.user_initiated,
            push_only: opts.push_only,
            added: Vec::new(),
            removed_show_ids: Vec::new(),
            lists_changed: false,
        }
    }
}

/// Push pending changes, then pull, unless `push_only` is set.
/// One sync runs at a time. A second call returns [`SyncReport::busy`].
pub fn run(store: &Store, opts: SyncOptions) -> SyncReport {
    let Some(_guard) = try_begin() else {
        return SyncReport::busy(&opts);
    };
    let user_initiated = opts.user_initiated;
    let mut report = run_locked(store, &opts);
    if report.ok && user_initiated {
        report.notify = true;
    }
    report
}

/// Apply stored remote PLAYs that can now be matched. No network.
/// Returns whether a position changed. Does nothing if a sync is in progress.
pub fn retry_unmatched(store: &Store, loaded_episode_id: Option<i64>) -> Result<bool, String> {
    let Some(_guard) = try_begin() else {
        return Ok(false);
    };
    let actions = store.remote_actions()?;
    if actions.is_empty() {
        return Ok(false);
    }
    let mut rows = store.episode_sync_rows()?;
    let index = EpisodeIndex::new(&rows);
    let mut changed = false;
    for action in actions {
        if consider_action(store, &mut rows, &index, &action, loaded_episode_id)? == Effect::Applied
        {
            changed = true;
        }
    }
    Ok(changed)
}

/// Check the password with `GET subscriptions`, then save it and the account.
/// The account is not stored if the keyring write fails.
pub fn login(
    store: &Store,
    server_input: &str,
    username: &str,
    password: &str,
) -> Result<(), String> {
    let server = normalize_server(server_input)?;
    let username = username.trim();
    if username.is_empty() {
        return Err("Enter the username".into());
    }
    if password.is_empty() {
        return Err("Enter the app password".into());
    }
    let client = Client::new(&server, username, password);
    let _ = client.subscriptions(unix_now())?;
    secret::store_password(&server, username, password)?;
    if let Err(err) = store.set_sync_account(&server, username) {
        let _ = secret::delete_password(&server, username);
        return Err(err);
    }
    Ok(())
}

/// Push if a password is available, delete the keyring item, and drop sync
/// settings. The library is kept. A keyring error is returned after the
/// local account is cleared, so logging out still works offline.
pub fn logout(store: &Store) -> Result<(), String> {
    let mut delete_error = None;
    if let Some(account) = store.sync_account()? {
        match secret::load_password(&account.server, &account.username) {
            Ok(Some(password)) if !password.is_empty() => {
                let _ = run(
                    store,
                    SyncOptions {
                        password: Some(password),
                        push_only: true,
                        user_initiated: false,
                        loaded_episode_id: None,
                        playing_show_id: None,
                    },
                );
            }
            Ok(_) => {}
            Err(err) => delete_error = Some(err),
        }
        if let Err(err) = secret::delete_password(&account.server, &account.username) {
            delete_error = Some(err);
        }
    }
    store.clear_sync_state()?;
    match delete_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn run_locked(store: &Store, opts: &SyncOptions) -> SyncReport {
    let account = match store.sync_account() {
        Ok(Some(account)) => account,
        Ok(None) => return fail(store, opts, "Not logged in to Nextcloud", None),
        Err(err) => return fail(store, opts, err, None),
    };
    let password = match resolve_password(&account, opts.password.as_deref()) {
        Ok(password) => password,
        Err(err) => return fail(store, opts, err, None),
    };
    let server = match normalize_server(&account.server) {
        Ok(server) => server,
        Err(err) => return fail(store, opts, err, None),
    };
    let client = Client::new(&server, &account.username, &password);
    let mut report = SyncReport {
        ok: false,
        busy: false,
        message: String::new(),
        notify: false,
        push_only: opts.push_only,
        added: Vec::new(),
        removed_show_ids: Vec::new(),
        lists_changed: false,
    };
    if let Err(err) = apply_deferred(store, opts.playing_show_id, &mut report) {
        return fail(store, opts, err, Some(report));
    }
    if let Err(err) = push_subs(store, &client) {
        return fail(store, opts, err, Some(report));
    }
    if !opts.push_only {
        match store.sync_bootstrapped() {
            Ok(false) => {
                if let Err(err) = store.queue_existing_progress() {
                    return fail(store, opts, err, Some(report));
                }
            }
            Ok(true) => {}
            Err(err) => return fail(store, opts, err, Some(report)),
        }
    }
    if let Err(err) = push_actions(store, &client) {
        return fail(store, opts, err, Some(report));
    }
    if !opts.push_only {
        let bootstrapped = match store.sync_bootstrapped() {
            Ok(value) => value,
            Err(err) => return fail(store, opts, err, Some(report)),
        };
        if let Err(err) = pull_subs(
            store,
            &client,
            bootstrapped,
            opts.playing_show_id,
            &mut report,
        ) {
            return fail(store, opts, err, Some(report));
        }
        if let Err(err) = pull_actions(
            store,
            &client,
            bootstrapped,
            opts.loaded_episode_id,
            &mut report,
        ) {
            return fail(store, opts, err, Some(report));
        }
        if !bootstrapped {
            if let Err(err) = store.set_sync_bootstrapped(true) {
                return fail(store, opts, err, Some(report));
            }
        }
    }
    succeed(store, report)
}

fn resolve_password(account: &SyncAccount, given: Option<&str>) -> Result<String, String> {
    if let Some(password) = given {
        if password.is_empty() {
            return Err("Enter the app password".into());
        }
        return Ok(password.to_string());
    }
    match secret::load_password(&account.server, &account.username)? {
        Some(password) if !password.is_empty() => Ok(password),
        _ => Err("No app password is saved. Log in again.".into()),
    }
}

fn succeed(store: &Store, mut report: SyncReport) -> SyncReport {
    let _ = store.set_sync_cursor(unix_now(), "", false);
    report.ok = true;
    report.message = "Synced".into();
    report.notify = false;
    report
}

fn fail(
    store: &Store,
    opts: &SyncOptions,
    message: impl Into<String>,
    partial: Option<SyncReport>,
) -> SyncReport {
    let message = message.into();
    let cursor = store.sync_cursor().unwrap_or(SyncCursor {
        last_unix: 0,
        error: String::new(),
        failure_seen: false,
    });
    let notify = opts.user_initiated || !cursor.failure_seen;
    let _ = store.set_sync_cursor(cursor.last_unix, &message, true);
    let mut report = partial.unwrap_or(SyncReport {
        ok: false,
        busy: false,
        message: String::new(),
        notify: false,
        push_only: opts.push_only,
        added: Vec::new(),
        removed_show_ids: Vec::new(),
        lists_changed: false,
    });
    report.ok = false;
    report.busy = false;
    report.message = message;
    report.notify = notify;
    report.push_only = opts.push_only;
    report
}

fn apply_deferred(
    store: &Store,
    playing_show_id: Option<i64>,
    report: &mut SyncReport,
) -> Result<(), String> {
    let deferred = store.deferred_unsubs()?;
    for (show_id, _feed) in deferred {
        if Some(show_id) == playing_show_id {
            continue;
        }
        let files = store.unsubscribe_remote(show_id)?;
        delete_files(&files);
        report.removed_show_ids.push(show_id);
        report.lists_changed = true;
    }
    Ok(())
}

fn push_subs(store: &Store, client: &Client) -> Result<(), String> {
    let pending = store.pending_subs()?;
    let bootstrapped = store.sync_bootstrapped()?;
    let (add, remove) = subscription_push(&pending, &store.feed_urls()?, bootstrapped);
    if add.is_empty() && remove.is_empty() {
        return Ok(());
    }
    client.push_subscriptions(&add, &remove)?;
    for sub in &pending {
        let sent = match sub.op {
            SubOp::Add => url_in(&add, &sub.feed_url),
            SubOp::Remove => url_in(&remove, &sub.feed_url),
        };
        if sent {
            store.ack_pending_sub(&sub.feed_url, sub.created_at)?;
        }
    }
    Ok(())
}

fn subscription_push(
    pending: &[PendingSub],
    local: &[(String, String)],
    bootstrapped: bool,
) -> (Vec<String>, Vec<String>) {
    let mut add = Vec::new();
    let mut remove = Vec::new();
    if bootstrapped {
        for sub in pending {
            match sub.op {
                SubOp::Add => push_unique(&mut add, sub.feed_url.clone()),
                SubOp::Remove => push_unique(&mut remove, sub.feed_url.clone()),
            }
        }
    } else {
        for (url, _) in local {
            let removed = pending
                .iter()
                .any(|sub| sub.op == SubOp::Remove && urls_match(&sub.feed_url, url));
            if !removed {
                push_unique(&mut add, url.clone());
            }
        }
        for sub in pending {
            match sub.op {
                SubOp::Add => push_unique(&mut add, sub.feed_url.clone()),
                SubOp::Remove => push_unique(&mut remove, sub.feed_url.clone()),
            }
        }
    }
    add.retain(|url| !url_in(&remove, url));
    (add, remove)
}

fn push_unique(urls: &mut Vec<String>, url: String) {
    if url.is_empty() || url_in(urls, &url) {
        return;
    }
    urls.push(url);
}

fn url_in(urls: &[String], url: &str) -> bool {
    urls.iter().any(|have| have == url || urls_match(have, url))
}

fn push_actions(store: &Store, client: &Client) -> Result<(), String> {
    let pending = store.pending_actions()?;
    if pending.is_empty() {
        return Ok(());
    }
    client.push_actions(&pending)?;
    for action in &pending {
        store.ack_pending_action(action.episode_id, action.updated_at)?;
    }
    Ok(())
}

fn pull_subs(
    store: &Store,
    client: &Client,
    bootstrapped: bool,
    playing_show_id: Option<i64>,
    report: &mut SyncReport,
) -> Result<(), String> {
    let since = if bootstrapped {
        store.sync_subs_since()?
    } else {
        0
    };
    let page = client.subscriptions(since)?;
    for url in &page.add {
        if url.is_empty() {
            continue;
        }
        let (id, is_new) = store.subscribe_remote(url)?;
        if is_new {
            report.added.push((id, url.clone()));
            report.lists_changed = true;
        }
    }
    // First sync is a merge: a show that exists only on this device stays.
    if bootstrapped {
        for url in &page.remove {
            remove_remote_feed(store, url, playing_show_id, report)?;
        }
    }
    store.set_sync_subs_since(page.timestamp)?;
    Ok(())
}

fn remove_remote_feed(
    store: &Store,
    url: &str,
    playing_show_id: Option<i64>,
    report: &mut SyncReport,
) -> Result<(), String> {
    let ids: Vec<i64> = store
        .shows()?
        .into_iter()
        .filter(|show| show.feed_url == url || urls_match(&show.feed_url, url))
        .map(|show| show.id)
        .collect();
    for id in ids {
        if Some(id) == playing_show_id {
            store.defer_unsub(id, url)?;
            continue;
        }
        let files = store.unsubscribe_remote(id)?;
        delete_files(&files);
        report.removed_show_ids.push(id);
        report.lists_changed = true;
    }
    Ok(())
}

fn pull_actions(
    store: &Store,
    client: &Client,
    bootstrapped: bool,
    loaded_episode_id: Option<i64>,
    report: &mut SyncReport,
) -> Result<(), String> {
    // One read of the library per pass. A first sync can bring thousands of
    // actions, and re-reading every episode for each one was quadratic.
    let mut rows = store.episode_sync_rows()?;
    let index = EpisodeIndex::new(&rows);
    let stored = store.remote_actions()?;
    for action in stored {
        if consider_action(store, &mut rows, &index, &action, loaded_episode_id)? == Effect::Applied
        {
            report.lists_changed = true;
        }
    }
    let since = if bootstrapped {
        store.sync_actions_since()?
    } else {
        0
    };
    let page = client.actions(since)?;
    let mut incoming: Vec<StoredRemote> = page
        .actions
        .iter()
        .filter_map(stored_from_incoming)
        .collect();
    incoming.sort_by_key(|action| action.timestamp_unix);
    let incoming = newest_per_episode(incoming);
    for action in incoming {
        if consider_action(store, &mut rows, &index, &action, loaded_episode_id)? == Effect::Applied
        {
            report.lists_changed = true;
        }
    }
    store.set_sync_actions_since(page.timestamp)?;
    store.trim_remote_actions()?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
    Applied,
    Held,
    Dropped,
}

/// AntennaPod sends a PLAY on every pause, so one episode can have many
/// actions. Only the newest per episode can win, so keep that one. Input must
/// be sorted by timestamp; output keeps that order.
fn newest_per_episode(actions: Vec<StoredRemote>) -> Vec<StoredRemote> {
    let key = |action: &StoredRemote| {
        if action.episode.is_empty() {
            format!("guid:{}|{}", url_key(&action.podcast), action.guid)
        } else {
            format!("url:{}", url_key(&action.episode))
        }
    };
    let mut last = HashMap::new();
    for (index, action) in actions.iter().enumerate() {
        if is_play(&action.action) {
            last.insert(key(action), index);
        }
    }
    actions
        .into_iter()
        .enumerate()
        .filter(|(index, action)| is_play(&action.action) && last.get(&key(action)) == Some(index))
        .map(|(_, action)| action)
        .collect()
}

fn consider_action(
    store: &Store,
    rows: &mut [EpisodeSyncRow],
    index: &EpisodeIndex,
    action: &StoredRemote,
    loaded_episode_id: Option<i64>,
) -> Result<Effect, String> {
    if !is_play(&action.action) {
        if action.id > 0 {
            store.delete_remote_action(action.id)?;
        }
        return Ok(Effect::Dropped);
    }
    let Some(index) = index.find(rows, &action.podcast, &action.episode, &action.guid) else {
        hold_unmatched(store, action)?;
        return Ok(Effect::Held);
    };
    let row = &mut rows[index];
    if Some(row.id) == loaded_episode_id {
        hold_unmatched(store, action)?;
        return Ok(Effect::Held);
    }
    let decision = resolve_remote_play(
        &LocalPlay {
            position_ms: row.position_ms,
            duration_ms: row.duration_ms,
            updated_at: row.updated_at,
            loaded: false,
        },
        action.timestamp_unix,
        action.position,
        action.total,
    );
    match decision {
        PlayDecision::SkipLoaded => {
            hold_unmatched(store, action)?;
            Ok(Effect::Held)
        }
        PlayDecision::KeepLocal => {
            if action.id > 0 {
                store.delete_remote_action(action.id)?;
            }
            Ok(Effect::Dropped)
        }
        PlayDecision::Apply {
            position_ms,
            played,
            duration_ms,
        } => {
            store.apply_remote_play(
                row.id,
                position_ms,
                played,
                action.timestamp_unix,
                duration_ms,
            )?;
            row.position_ms = position_ms;
            row.played = played;
            row.updated_at = action.timestamp_unix;
            if duration_ms > 0 {
                row.duration_ms = Some(duration_ms);
            }
            if action.id > 0 {
                store.delete_remote_action(action.id)?;
            }
            Ok(Effect::Applied)
        }
    }
}

fn hold_unmatched(store: &Store, action: &StoredRemote) -> Result<(), String> {
    if action.id == 0 {
        store.insert_remote_action(action)?;
    }
    Ok(())
}

fn stored_from_incoming(action: &IncomingAction) -> Option<StoredRemote> {
    let at = parse_action_timestamp(&action.timestamp)?;
    Some(StoredRemote {
        id: 0,
        podcast: action.podcast.clone(),
        episode: action.episode.clone(),
        guid: action.guid.clone(),
        action: action.action.clone(),
        timestamp: action.timestamp.clone(),
        timestamp_unix: at,
        position: action.position,
        started: action.started,
        total: action.total,
    })
}

fn is_play(action: &str) -> bool {
    action.eq_ignore_ascii_case("play")
}

fn delete_files(paths: &[String]) {
    for path in paths {
        if !path.is_empty() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

struct Client {
    agent: ureq::Agent,
    base: String,
    user: String,
    password: String,
}

impl Client {
    fn new(base: &str, user: &str, password: &str) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout_read(READ_TIMEOUT)
            .redirects(0)
            .build();
        Self {
            agent,
            base: base.trim_end_matches('/').to_string(),
            user: user.to_string(),
            password: password.to_string(),
        }
    }

    fn subscriptions(&self, since: i64) -> Result<SubPage, String> {
        let url = format!("{}/subscriptions?since={since}", self.base);
        let body = self.get(&url)?;
        serde_json::from_slice(&body)
            .map_err(|_| String::from("The server sent an unexpected response"))
    }

    fn push_subscriptions(&self, add: &[String], remove: &[String]) -> Result<(), String> {
        let body = serde_json::to_string(&SubPush { add, remove }).map_err(|e| e.to_string())?;
        let url = format!("{}/subscription_change/create", self.base);
        let bytes = self.post(&url, &body)?;
        let _: Stamp = serde_json::from_slice(&bytes)
            .map_err(|_| String::from("The server sent an unexpected response"))?;
        Ok(())
    }

    fn actions(&self, since: i64) -> Result<ActionPage, String> {
        let url = format!("{}/episode_action?since={since}", self.base);
        let body = self.get(&url)?;
        serde_json::from_slice(&body)
            .map_err(|_| String::from("The server sent an unexpected response"))
    }

    fn push_actions(&self, actions: &[PendingAction]) -> Result<(), String> {
        let body = serde_json::to_string(
            &actions
                .iter()
                .map(|action| OutAction {
                    podcast: &action.podcast,
                    episode: &action.episode_url,
                    guid: &action.guid,
                    action: "play",
                    timestamp: &action.timestamp,
                    position: action.position,
                    started: action.started,
                    total: action.total,
                })
                .collect::<Vec<_>>(),
        )
        .map_err(|e| e.to_string())?;
        let url = format!("{}/episode_action/create", self.base);
        let bytes = self.post(&url, &body)?;
        let _: Stamp = serde_json::from_slice(&bytes)
            .map_err(|_| String::from("The server sent an unexpected response"))?;
        Ok(())
    }

    fn get(&self, url: &str) -> Result<Vec<u8>, String> {
        let response = self
            .agent
            .get(url)
            .set("User-Agent", crate::net::USER_AGENT)
            .set("Accept", "application/json")
            .set("Authorization", &self.authorization())
            .call()
            .map_err(http_error)?;
        read_body(response)
    }

    fn post(&self, url: &str, body: &str) -> Result<Vec<u8>, String> {
        let response = self
            .agent
            .post(url)
            .set("User-Agent", crate::net::USER_AGENT)
            .set("Accept", "application/json")
            .set("Content-Type", "application/json")
            .set("Authorization", &self.authorization())
            .send_string(body)
            .map_err(http_error)?;
        read_body(response)
    }

    fn authorization(&self) -> String {
        format!(
            "Basic {}",
            base64(format!("{}:{}", self.user, self.password).as_bytes())
        )
    }
}

fn read_body(response: ureq::Response) -> Result<Vec<u8>, String> {
    let mut reader = response.into_reader().take(MAX_BODY.saturating_add(1));
    let mut body = Vec::new();
    reader.read_to_end(&mut body).map_err(|e| e.to_string())?;
    if body.len() as u64 > MAX_BODY {
        return Err(format!("response is larger than {MAX_BODY} bytes"));
    }
    Ok(body)
}

fn http_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, response) => match code {
            401 => "The app password was not accepted".into(),
            404 => "GPodder Sync app is not installed on this Nextcloud".into(),
            301 | 302 | 303 | 307 | 308 => {
                "The server redirected the sync request. Check the server address.".into()
            }
            _ => {
                let reason = response.status_text();
                format!("The server answered {code} {reason}")
            }
        },
        ureq::Error::Transport(transport) => {
            let detail = transport
                .message()
                .map(str::to_string)
                .unwrap_or_else(|| transport.kind().to_string());
            format!("Could not reach the server ({detail})")
        }
    }
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = (u32::from(data[i]) << 16) | (u32::from(data[i + 1]) << 8) | u32::from(data[i + 2]);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rest = data.len() - i;
    if rest == 1 {
        let n = u32::from(data[i]) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rest == 2 {
        let n = (u32::from(data[i]) << 16) | (u32::from(data[i + 1]) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

#[derive(Deserialize)]
struct SubPage {
    #[serde(default, deserialize_with = "empty_strings")]
    add: Vec<String>,
    #[serde(default, deserialize_with = "empty_strings")]
    remove: Vec<String>,
    #[serde(deserialize_with = "flex_i64")]
    timestamp: i64,
}

#[derive(Serialize)]
struct SubPush<'a> {
    add: &'a [String],
    remove: &'a [String],
}

#[derive(Deserialize)]
struct ActionPage {
    #[serde(default)]
    actions: Vec<IncomingAction>,
    #[serde(deserialize_with = "flex_i64")]
    timestamp: i64,
}

#[derive(Deserialize)]
struct IncomingAction {
    #[serde(default)]
    podcast: String,
    #[serde(default)]
    episode: String,
    #[serde(default)]
    timestamp: String,
    #[serde(default, deserialize_with = "empty_string")]
    guid: String,
    #[serde(default, deserialize_with = "flex_i64")]
    position: i64,
    #[serde(default, deserialize_with = "flex_i64")]
    started: i64,
    #[serde(default, deserialize_with = "flex_i64")]
    total: i64,
    #[serde(default)]
    action: String,
}

#[derive(Serialize)]
struct OutAction<'a> {
    podcast: &'a str,
    episode: &'a str,
    guid: &'a str,
    action: &'a str,
    timestamp: &'a str,
    position: i64,
    started: i64,
    total: i64,
}

#[derive(Deserialize)]
struct Stamp {
    #[serde(deserialize_with = "flex_i64")]
    #[allow(dead_code)]
    timestamp: i64,
}

fn flex_i64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    struct Num;
    impl Visitor<'_> for Num {
        type Value = i64;
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a number")
        }
        fn visit_i64<E: de::Error>(self, value: i64) -> Result<i64, E> {
            Ok(value)
        }
        fn visit_u64<E: de::Error>(self, value: u64) -> Result<i64, E> {
            Ok(value as i64)
        }
        fn visit_f64<E: de::Error>(self, value: f64) -> Result<i64, E> {
            if value.is_finite() {
                Ok(value.round() as i64)
            } else {
                Ok(0)
            }
        }
        fn visit_unit<E: de::Error>(self) -> Result<i64, E> {
            Ok(0)
        }
    }
    deserializer.deserialize_any(Num)
}

fn empty_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn empty_strings<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(episode: &str, guid: &str, action: &str, at: i64) -> StoredRemote {
        StoredRemote {
            id: 0,
            podcast: "https://feeds.example.com/a.xml".into(),
            episode: episode.into(),
            guid: guid.into(),
            action: action.into(),
            timestamp: format_action_timestamp(at),
            timestamp_unix: at,
            position: at,
            started: 0,
            total: 100,
        }
    }

    #[test]
    fn keeps_only_the_newest_play_per_episode() {
        let kept = newest_per_episode(vec![
            remote("https://cdn.example.com/1.mp3", "g1", "PLAY", 1),
            remote("https://cdn.example.com/2.mp3", "g2", "PLAY", 2),
            remote("http://cdn.example.com/1.mp3", "g1", "play", 3),
            remote("https://cdn.example.com/2.mp3", "g2", "DOWNLOAD", 4),
            remote("", "g3", "PLAY", 5),
            remote("", "g3", "PLAY", 6),
        ]);
        let got: Vec<(String, i64)> = kept
            .iter()
            .map(|action| (action.guid.clone(), action.timestamp_unix))
            .collect();
        assert_eq!(
            got,
            vec![("g2".into(), 2), ("g1".into(), 3), ("g3".into(), 6)]
        );
    }
    use crate::model::{ParsedEpisode, ParsedFeed};
    use crate::store::{PlayNote, coalesce_sub};

    #[test]
    fn timestamps_epoch_offset_and_leap() {
        assert_eq!(parse_action_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_action_timestamp("1970-01-01T00:00:00"), Some(0));
        assert_eq!(parse_action_timestamp("1970-01-01T00:00:00+00:00"), Some(0));
        assert_eq!(parse_action_timestamp("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(parse_action_timestamp("1970-01-01T01:00:00+0100"), Some(0));
        assert_eq!(parse_action_timestamp("1969-12-31T23:00:00-01:00"), Some(0));
        assert_eq!(parse_action_timestamp("1970-01-01T00:00:00.500Z"), Some(0));
        assert_eq!(format_action_timestamp(0), "1970-01-01T00:00:00");
        assert_eq!(
            parse_action_timestamp("1972-06-30T23:59:60Z"),
            parse_action_timestamp("1972-07-01T00:00:00Z")
        );
        assert_eq!(parse_action_timestamp("1970-13-01T00:00:00Z"), None);
        assert_eq!(parse_action_timestamp("nope"), None);
        for day in (0..20_000).step_by(17) {
            let unix = day * 86_400 + 3661;
            let text = format_action_timestamp(unix);
            assert_eq!(parse_action_timestamp(&text), Some(unix), "{text}");
        }
    }

    #[test]
    fn server_url_normalises() {
        let base = "https://cloud.example.com/index.php/apps/gpoddersync";
        assert_eq!(normalize_server("cloud.example.com").unwrap(), base);
        assert_eq!(
            normalize_server("https://cloud.example.com/").unwrap(),
            base
        );
        assert_eq!(
            normalize_server("https://cloud.example.com/index.php").unwrap(),
            base
        );
        assert_eq!(
            normalize_server("https://cloud.example.com/index.php/apps/gpoddersync/").unwrap(),
            base
        );
        assert_eq!(
            normalize_server("HTTP://cloud.example.com/index.php/apps/gpoddersync?x=1").unwrap(),
            "http://cloud.example.com/index.php/apps/gpoddersync"
        );
        assert_eq!(
            normalize_server("http://127.0.0.1:8089").unwrap(),
            "http://127.0.0.1:8089/index.php/apps/gpoddersync"
        );
        assert_eq!(
            normalize_server("https://example.com/nextcloud").unwrap(),
            "https://example.com/nextcloud/index.php/apps/gpoddersync"
        );
        assert!(normalize_server("").is_err());
        assert!(normalize_server("ftp://files.example.com").is_err());
        assert!(normalize_server("https://user:secret@cloud.example.com").is_err());
        let err = normalize_server("https://user:secret@cloud.example.com").unwrap_err();
        assert!(!err.contains("secret"));
        assert_eq!(
            server_label("https://cloud.example.com/index.php/apps/gpoddersync"),
            "cloud.example.com"
        );
        assert_eq!(
            account_title(
                "lytt",
                "https://cloud.example.com/index.php/apps/gpoddersync"
            ),
            "lytt@cloud.example.com"
        );
    }

    #[test]
    fn feed_urls_ignore_scheme_and_slash() {
        assert!(urls_match(
            "https://feeds.example.com/a.xml",
            "http://feeds.example.com/a.xml/"
        ));
        assert!(!urls_match("", ""));
        assert!(!urls_match(
            "https://feeds.example.com/a.xml",
            "https://feeds.example.com/b.xml"
        ));
        assert_eq!(whole_secs(1499), 1);
        assert_eq!(whole_secs(1500), 2);
        assert_eq!(whole_secs(0), 0);
        assert_eq!(whole_secs(-20), 0);
    }

    #[test]
    fn action_json_both_directions() {
        let played = r#"{"podcast":"https://feeds.example.com/a.xml","episode":"https://cdn.example.com/e.mp3","timestamp":"2026-12-02T20:00:00+00:00","guid":"g1","position":120,"started":0,"total":3600,"action":"PLAY"}"#;
        let page: ActionPage = serde_json::from_str(&format!(
            r#"{{"actions":[{played}],"timestamp":42,"extra":true}}"#
        ))
        .unwrap();
        assert_eq!(page.timestamp, 42);
        assert!(is_play(&page.actions[0].action));
        assert_eq!(page.actions[0].position, 120);
        assert_eq!(page.actions[0].guid, "g1");
        assert_eq!(
            parse_action_timestamp(&page.actions[0].timestamp),
            parse_action_timestamp("2026-12-02T20:00:00Z")
        );

        let loose: ActionPage = serde_json::from_str(
            r#"{"actions":[{"podcast":"p","episode":"e","timestamp":"1970-01-01T00:00:00Z","guid":null,"position":120.0,"started":null,"total":3600,"action":"play"}],"timestamp":10.0}"#,
        )
        .unwrap();
        assert_eq!(loose.actions[0].position, 120);
        assert_eq!(loose.actions[0].started, 0);
        assert_eq!(loose.actions[0].guid, "");
        assert!(is_play(&loose.actions[0].action));

        let other: IncomingAction = serde_json::from_str(
            r#"{"action":"download","position":1,"timestamp":"1970-01-01T00:00:00"}"#,
        )
        .unwrap();
        assert!(!is_play(&other.action));
        assert!(!is_play("DELETE"));
        assert!(!is_play("new"));
        assert!(is_play("Play"));

        let json = serde_json::to_string(&OutAction {
            podcast: "https://feeds.example.com/a.xml",
            episode: "https://cdn.example.com/e.mp3",
            guid: "g1",
            action: "play",
            timestamp: "2026-12-02T20:00:00",
            position: 120,
            started: 0,
            total: 3600,
        })
        .unwrap();
        assert!(json.contains("\"action\":\"play\""));
        assert!(json.contains("\"guid\":\"g1\""));
        assert!(json.contains("\"timestamp\":\"2026-12-02T20:00:00\""));
        assert!(!json.contains("+00:00"));
        assert!(!json.contains("PLAY"));
        let back: IncomingAction = serde_json::from_str(&json).unwrap();
        assert_eq!(back.position, 120);
        assert_eq!(back.total, 3600);
    }

    fn row(
        id: i64,
        guid: &str,
        audio: &str,
        feed: &str,
        position_ms: i64,
        duration_ms: Option<i64>,
        updated_at: i64,
    ) -> EpisodeSyncRow {
        EpisodeSyncRow {
            id,
            show_id: 1,
            guid: guid.into(),
            audio_url: audio.into(),
            feed_url: feed.into(),
            position_ms,
            duration_ms,
            played: false,
            updated_at,
        }
    }

    #[test]
    fn matches_url_then_guid() {
        let rows = vec![
            row(
                1,
                "g1",
                "https://cdn.example.com/e.mp3",
                "https://feeds.example.com/a.xml",
                0,
                None,
                0,
            ),
            row(
                2,
                "g2",
                "https://cdn.example.com/f.mp3",
                "https://feeds.example.com/a.xml",
                0,
                None,
                0,
            ),
            row(
                3,
                "g1",
                "https://cdn.example.com/other.mp3",
                "https://feeds.example.com/b.xml",
                0,
                None,
                0,
            ),
        ];
        assert_eq!(
            match_episode(
                &rows,
                "https://feeds.example.com/a.xml",
                "http://cdn.example.com/e.mp3/",
                "nope"
            )
            .map(|row| row.id),
            Some(1)
        );
        assert_eq!(
            match_episode(&rows, "http://feeds.example.com/b.xml/", "", "g1").map(|row| row.id),
            Some(3)
        );
        assert_eq!(
            match_episode(&rows, "", "", "g2").map(|row| row.id),
            Some(2)
        );
        assert!(match_episode(&rows, "", "", "g1").is_none());
    }

    #[test]
    fn remote_play_conflict() {
        let local = LocalPlay {
            position_ms: 10_000,
            duration_ms: Some(3_600_000),
            updated_at: 100,
            loaded: false,
        };
        match resolve_remote_play(&local, 101, 120, 3600) {
            PlayDecision::Apply {
                position_ms,
                played,
                ..
            } => {
                assert_eq!(position_ms, 120_000);
                assert!(!played);
            }
            other => panic!(
                "expected apply, got skip/keep {}",
                matches!(other, PlayDecision::KeepLocal)
            ),
        }
        assert!(matches!(
            resolve_remote_play(&local, 100, 500, 3600),
            PlayDecision::KeepLocal
        ));
        assert!(matches!(
            resolve_remote_play(&local, 50, 500, 3600),
            PlayDecision::KeepLocal
        ));
        let loaded = LocalPlay {
            loaded: true,
            ..local
        };
        assert!(matches!(
            resolve_remote_play(&loaded, 200, 500, 3600),
            PlayDecision::SkipLoaded
        ));
        match resolve_remote_play(&local, 200, 3500, 3600) {
            PlayDecision::Apply { played, .. } => assert!(played),
            _ => panic!("95% or the last 30s should mark played"),
        }
        match resolve_remote_play(&local, 200, 3570, 3600) {
            PlayDecision::Apply { played, .. } => assert!(played),
            _ => panic!("30s from the end should mark played"),
        }
        match resolve_remote_play(&local, 200, 0, 3600) {
            PlayDecision::Apply {
                position_ms,
                played,
                ..
            } => {
                assert_eq!(position_ms, 0);
                assert!(!played);
            }
            _ => panic!("position 0 is not played"),
        }
        let short = LocalPlay {
            duration_ms: Some(20_000),
            ..local
        };
        match resolve_remote_play(&short, 200, 10, 20) {
            PlayDecision::Apply { played, .. } => assert!(!played),
            _ => panic!("a short episode uses the 95% rule only"),
        }
        match resolve_remote_play(&short, 200, 19, 20) {
            PlayDecision::Apply { played, .. } => assert!(played),
            _ => panic!("95% of a short episode is played"),
        }
    }

    #[test]
    fn status_line_relative_time() {
        let cursor = SyncCursor {
            last_unix: 0,
            error: String::new(),
            failure_seen: false,
        };
        assert_eq!(status_subtitle(&cursor, 10), "Last synced: not yet");
        let cursor = SyncCursor {
            last_unix: 1_000,
            error: String::new(),
            failure_seen: false,
        };
        assert_eq!(status_subtitle(&cursor, 1_010), "Last synced: just now");
        assert_eq!(
            status_subtitle(&cursor, 1_000 + 120),
            "Last synced: 2 minutes ago"
        );
        assert_eq!(
            status_subtitle(&cursor, 1_000 + 7200),
            "Last synced: 2 hours ago"
        );
        assert_eq!(
            status_subtitle(&cursor, 1_000 + 3 * 86_400),
            "Last synced: 3 days ago"
        );
        let cursor = SyncCursor {
            last_unix: 1_000,
            error: "offline".into(),
            failure_seen: true,
        };
        assert_eq!(
            status_subtitle(&cursor, 1_010),
            "Last synced: just now · offline"
        );
    }

    fn temp_store(label: &str) -> (std::path::PathBuf, Store) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("lytt-sync-{label}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        (dir, store)
    }

    fn sample_feed(guid: &str, audio: &str, duration_ms: Option<i64>) -> ParsedFeed {
        ParsedFeed {
            title: "Show".into(),
            description: String::new(),
            site_url: String::new(),
            image_url: String::new(),
            author: String::new(),
            episodes: vec![ParsedEpisode {
                guid: guid.into(),
                title: "Episode".into(),
                description: String::new(),
                audio_url: audio.into(),
                mime: "audio/mpeg".into(),
                duration_ms,
                published: 1,
                image_url: String::new(),
                chapters_url: String::new(),
                chapters: Vec::new(),
            }],
        }
    }

    #[test]
    fn pending_changes_coalesce() {
        assert_eq!(coalesce_sub(None, SubOp::Add), Some(SubOp::Add));
        assert_eq!(coalesce_sub(Some(SubOp::Add), SubOp::Remove), None);
        assert_eq!(coalesce_sub(Some(SubOp::Remove), SubOp::Add), None);
        assert_eq!(coalesce_sub(Some(SubOp::Add), SubOp::Add), Some(SubOp::Add));

        let (dir, store) = temp_store("queue");
        let feed = "https://feeds.example.com/coalesce.xml";
        store.subscribe(feed, "Show").unwrap();
        assert!(store.pending_subs().unwrap().is_empty());

        store
            .set_sync_account(
                "https://cloud.example.com/index.php/apps/gpoddersync",
                "lytt",
            )
            .unwrap();
        let id = store.subscribe(feed, "Show").unwrap();
        let pending = store.pending_subs().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].op, SubOp::Add);
        store
            .ack_pending_sub(&pending[0].feed_url, pending[0].created_at)
            .unwrap();
        store.unsubscribe(id).unwrap();
        assert_eq!(store.pending_subs().unwrap()[0].op, SubOp::Remove);
        store.subscribe(feed, "Show").unwrap();
        assert!(
            store.pending_subs().unwrap().is_empty(),
            "remove then add of a feed that was never pushed cancels"
        );

        let id = store.subscribe(feed, "Show").unwrap();
        store
            .apply_feed(
                id,
                &sample_feed("g", "https://cdn.example.com/e.mp3", Some(3_600_000)),
            )
            .unwrap();
        let episode = store.episodes_for_show(id).unwrap()[0].id;
        store.save_position(episode, 120_000, false, 1.0).unwrap();
        store.note_play(episode, PlayNote::Position).unwrap();
        store.save_position(episode, 180_000, false, 1.0).unwrap();
        store.note_play(episode, PlayNote::Position).unwrap();
        let actions = store.pending_actions().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].position, 180);
        store.mark_played(episode, true).unwrap();
        let actions = store.pending_actions().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].position, 3600);
        assert_eq!(actions[0].total, 3600);
        store.mark_played(episode, false).unwrap();
        let actions = store.pending_actions().unwrap();
        assert_eq!(actions[0].position, 0);

        let bare = store
            .subscribe("https://feeds.example.com/nodur.xml", "Bare")
            .unwrap();
        store
            .apply_feed(
                bare,
                &sample_feed("gb", "https://cdn.example.com/b.mp3", None),
            )
            .unwrap();
        let bare_ep = store.episodes_for_show(bare).unwrap()[0].id;
        store.mark_played(bare_ep, true).unwrap();
        let bare_action = store
            .pending_actions()
            .unwrap()
            .into_iter()
            .find(|action| action.episode_id == bare_ep)
            .unwrap();
        assert_eq!((bare_action.position, bare_action.total), (1, 1));
        store.trim_remote_actions().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn basic_auth_token_does_not_use_the_url() {
        assert_eq!(base64(b"lytt:secret"), "bHl0dDpzZWNyZXQ=");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
    }

    /// Two devices, one Nextcloud. Set `LYTT_NC_URL`, `LYTT_NC_USER` and
    /// `LYTT_NC_PASS`. Skipped when any of them is missing so CI stays green.
    #[test]
    fn two_devices_round_trip() {
        let url = std::env::var("LYTT_NC_URL").ok().filter(|v| !v.is_empty());
        let user = std::env::var("LYTT_NC_USER").ok().filter(|v| !v.is_empty());
        let pass = std::env::var("LYTT_NC_PASS").ok().filter(|v| !v.is_empty());
        let (Some(url), Some(user), Some(pass)) = (url, user, pass) else {
            eprintln!(
                "skipped two_devices_round_trip (LYTT_NC_URL, LYTT_NC_USER, LYTT_NC_PASS unset)"
            );
            return;
        };
        let server = normalize_server(&url).expect("server url");
        let suffix = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let feed_a = format!("https://feeds.example.com/lytt-{suffix}-a.xml");
        let feed_b = format!("https://feeds.example.com/lytt-{suffix}-b.xml");
        let audio = format!("https://cdn.example.com/lytt-{suffix}.mp3");
        let guid = format!("guid-{suffix}");
        let cleanup = Cleanup {
            server: server.clone(),
            user: user.clone(),
            pass: pass.clone(),
            feeds: vec![feed_a.clone(), feed_b.clone()],
        };

        let (dir_a, device_a) = temp_store("dev-a");
        device_a.set_sync_account(&server, &user).unwrap();
        let show_a = device_a.subscribe(&feed_a, "A").unwrap();
        let show_b = device_a.subscribe(&feed_b, "B").unwrap();
        device_a
            .apply_feed(show_a, &sample_feed(&guid, &audio, Some(3_600_000)))
            .unwrap();
        let episode_a = device_a.episodes_for_show(show_a).unwrap()[0].id;
        device_a
            .save_position(episode_a, 120_000, false, 1.0)
            .unwrap();
        device_a.note_play(episode_a, PlayNote::Position).unwrap();
        let report = run(
            &device_a,
            SyncOptions {
                password: Some(pass.clone()),
                push_only: false,
                user_initiated: true,
                loaded_episode_id: None,
                playing_show_id: None,
            },
        );
        println!("device A first sync: ok={} {}", report.ok, report.message);
        assert!(report.ok, "{}", report.message);
        let _ = show_b;

        let (dir_b, device_b) = temp_store("dev-b");
        device_b.set_sync_account(&server, &user).unwrap();
        let report = run(
            &device_b,
            SyncOptions {
                password: Some(pass.clone()),
                push_only: false,
                user_initiated: true,
                loaded_episode_id: None,
                playing_show_id: None,
            },
        );
        println!(
            "device B first sync: ok={} added={} {}",
            report.ok,
            report.added.len(),
            report.message
        );
        assert!(report.ok, "{}", report.message);
        assert!(
            has_feed(&device_b, &feed_a),
            "B should subscribe to A's show"
        );
        assert!(
            has_feed(&device_b, &feed_b),
            "B should subscribe to A's other show"
        );
        let b_show = show_id(&device_b, &feed_a);
        device_b
            .apply_feed(b_show, &sample_feed(&guid, &audio, Some(3_600_000)))
            .unwrap();
        let applied = retry_unmatched(&device_b, None).unwrap();
        println!("device B retry unmatched: applied={applied}");
        assert!(applied, "the PLAY should match once the episode exists");
        let b_episode = device_b.episodes_for_show(b_show).unwrap()[0].clone();
        assert_eq!(b_episode.position_ms, 120_000);
        assert!(!b_episode.played);

        std::thread::sleep(Duration::from_millis(1100));
        device_b
            .save_position(b_episode.id, 240_000, false, 1.0)
            .unwrap();
        device_b
            .note_play(b_episode.id, PlayNote::Position)
            .unwrap();
        let b_other = show_id(&device_b, &feed_b);
        device_b.unsubscribe(b_other).unwrap();
        let report = run(
            &device_b,
            SyncOptions {
                password: Some(pass.clone()),
                push_only: false,
                user_initiated: true,
                loaded_episode_id: None,
                playing_show_id: None,
            },
        );
        println!("device B second sync: ok={} {}", report.ok, report.message);
        assert!(report.ok, "{}", report.message);

        let report = run(
            &device_a,
            SyncOptions {
                password: Some(pass.clone()),
                push_only: false,
                user_initiated: true,
                loaded_episode_id: None,
                playing_show_id: None,
            },
        );
        println!("device A second sync: ok={} {}", report.ok, report.message);
        assert!(report.ok, "{}", report.message);
        assert!(has_feed(&device_a, &feed_a));
        assert!(
            !has_feed(&device_a, &feed_b),
            "A should drop the show B unsubscribed"
        );
        let a_episode = device_a.episodes_for_show(show_a).unwrap();
        let a_episode = a_episode
            .into_iter()
            .find(|episode| episode.audio_url == audio)
            .expect("episode still on A");
        assert_eq!(a_episode.position_ms, 240_000);
        assert!(!a_episode.played);
        println!("two_devices_round_trip: positions and subscriptions matched");

        drop(cleanup);
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    fn has_feed(store: &Store, feed: &str) -> bool {
        store
            .shows()
            .unwrap()
            .iter()
            .any(|show| show.feed_url == feed || urls_match(&show.feed_url, feed))
    }

    fn show_id(store: &Store, feed: &str) -> i64 {
        store
            .shows()
            .unwrap()
            .into_iter()
            .find(|show| show.feed_url == feed || urls_match(&show.feed_url, feed))
            .unwrap()
            .id
    }

    struct Cleanup {
        server: String,
        user: String,
        pass: String,
        feeds: Vec<String>,
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let client = Client::new(&self.server, &self.user, &self.pass);
            match client.push_subscriptions(&[], &self.feeds) {
                Ok(()) => println!("cleanup: removed {} test feeds", self.feeds.len()),
                Err(err) => println!("cleanup: {err}"),
            }
        }
    }
}
