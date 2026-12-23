// SPDX-License-Identifier: GPL-3.0-or-later
//! SQLite library. WAL with `synchronous=FULL` so a flushed position survives
//! a kill. Each public method commits before it returns.

use crate::model::{Chapter, Episode, EpisodeRef, NowPlaying, ParsedFeed, Show};
use crate::playback::{self, Playhead, Transport};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, String>;

const SYNC_SERVER: &str = "sync_server";
const SYNC_USER: &str = "sync_user";
const SYNC_SUBS_SINCE: &str = "sync_subs_since";
const SYNC_ACTIONS_SINCE: &str = "sync_actions_since";
const SYNC_LAST_UNIX: &str = "sync_last_unix";
const SYNC_LAST_ERROR: &str = "sync_last_error";
const SYNC_BOOTSTRAPPED: &str = "sync_bootstrapped";
const SYNC_FAILURE_SEEN: &str = "sync_failure_seen";

/// How many unmatched remote actions to keep. Older rows are dropped.
pub const REMOTE_ACTION_CAP: i64 = 2000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncAccount {
    pub server: String,
    pub username: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubOp {
    Add,
    Remove,
}

impl SubOp {
    pub fn as_str(self) -> &'static str {
        match self {
            SubOp::Add => "add",
            SubOp::Remove => "remove",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "add" => Some(SubOp::Add),
            "remove" => Some(SubOp::Remove),
            _ => None,
        }
    }
}

/// Add then remove (or the other way) of a feed that has not been pushed yet
/// leaves nothing to send. A repeated op stays as that op.
pub fn coalesce_sub(existing: Option<SubOp>, incoming: SubOp) -> Option<SubOp> {
    match existing {
        Some(prev) if prev != incoming => None,
        _ => Some(incoming),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSub {
    pub feed_url: String,
    pub op: SubOp,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingAction {
    pub episode_id: i64,
    pub episode_url: String,
    pub guid: String,
    pub podcast: String,
    pub position: i64,
    pub started: i64,
    pub total: i64,
    pub timestamp: String,
    pub timestamp_unix: i64,
    pub updated_at: i64,
}

/// Most played/in-progress episodes offered on a device's first sync.
const BOOTSTRAP_ACTION_CAP: i64 = 2000;

/// Why a play action is being queued. `Played` sends position = duration so
/// other apps treat it as finished. `Unplayed` sends position 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayNote {
    Position,
    Played,
    Unplayed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpisodeSyncRow {
    pub id: i64,
    pub show_id: i64,
    pub guid: String,
    pub audio_url: String,
    pub feed_url: String,
    pub position_ms: i64,
    pub duration_ms: Option<i64>,
    pub played: bool,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRemote {
    pub id: i64,
    pub podcast: String,
    pub episode: String,
    pub guid: String,
    pub action: String,
    pub timestamp: String,
    pub timestamp_unix: i64,
    pub position: i64,
    pub started: i64,
    pub total: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncCursor {
    pub last_unix: i64,
    pub error: String,
    pub failure_seen: bool,
}

const EPISODE_SQL: &str = "\
SELECT e.id, e.show_id, e.guid, e.title, e.description, e.audio_url, e.mime, \
e.duration_ms, e.published, e.image_url, e.played, e.position_ms, e.local_path, \
s.title, e.chapters_url, s.image_url \
FROM episodes e JOIN shows s ON s.id = e.show_id";

/// List rows. No description, guid, mime, or chapters URL.
const EPISODE_LIST_SQL: &str = "\
SELECT e.id, e.show_id, e.title, e.audio_url, e.duration_ms, e.published, \
e.image_url, e.played, e.position_ms, e.local_path, s.title, s.image_url \
FROM episodes e JOIN shows s ON s.id = e.show_id";

/// List columns plus the description, for searching inside one show.
const EPISODE_SEARCH_SQL: &str = "\
SELECT e.id, e.show_id, e.title, e.audio_url, e.duration_ms, e.published, \
e.image_url, e.played, e.position_ms, e.local_path, s.title, s.image_url, e.description \
FROM episodes e JOIN shows s ON s.id = e.show_id";

/// The words of a search query, lowercased. Empty for a blank query.
pub fn search_terms(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

/// Whether every term is in the title or in the plain-text description.
pub fn episode_matches(title: &str, description: &str, terms: &[String]) -> bool {
    let title = title.to_lowercase();
    let mut notes: Option<String> = None;
    terms.iter().all(|term| {
        if title.contains(term.as_str()) {
            return true;
        }
        let notes =
            notes.get_or_insert_with(|| crate::model::plain_text(description).to_lowercase());
        notes.contains(term.as_str())
    })
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<Mutex<Connection>>,
    path: PathBuf,
}

impl Store {
    pub fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let path = data_dir.join(crate::paths::DB_FILE);
        let conn = Connection::open(&path).map_err(|e| e.to_string())?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| e.to_string())?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|e| e.to_string())?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|e| e.to_string())?;
        migrate(&conn)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(conn)),
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn journal_mode(&self) -> Result<String> {
        let conn = self.lock();
        conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(|e| e.to_string())
    }

    /// `PRAGMA synchronous`: 2 is FULL.
    pub fn synchronous_level(&self) -> Result<i64> {
        let conn = self.lock();
        conn.query_row("PRAGMA synchronous", [], |row| row.get(0))
            .map_err(|e| e.to_string())
    }

    pub fn subscribe(&self, feed_url: &str, title: &str) -> Result<i64> {
        self.subscribe_with_art(feed_url, title, "")
    }

    /// Subscribe, keeping `image_url` when the show does not have one yet.
    /// Apple Podcasts search passes `artworkUrl600` here so a feed with no
    /// `<image>` still has a cover. Queues a sync add when an account is set.
    pub fn subscribe_with_art(&self, feed_url: &str, title: &str, image_url: &str) -> Result<i64> {
        let id = self.insert_show(feed_url, title, image_url)?;
        self.queue_sub(feed_url, SubOp::Add)?;
        Ok(id)
    }

    /// Subscribe because the server said so. Does not queue a change to send
    /// back. `true` when this device did not already have the feed.
    pub fn subscribe_remote(&self, feed_url: &str) -> Result<(i64, bool)> {
        if let Some(id) = self.find_show_id(feed_url)? {
            return Ok((id, false));
        }
        let id = self.insert_show(feed_url, feed_url, "")?;
        Ok((id, true))
    }

    fn insert_show(&self, feed_url: &str, title: &str, image_url: &str) -> Result<i64> {
        let title = if title.is_empty() { feed_url } else { title };
        let conn = self.lock();
        conn.execute(
            "INSERT INTO shows (title, feed_url, image_url) VALUES (?1, ?2, ?3) \
             ON CONFLICT(feed_url) DO UPDATE SET \
               title = CASE \
                 WHEN shows.title = shows.feed_url THEN excluded.title ELSE shows.title END, \
               image_url = CASE \
                 WHEN shows.image_url = '' THEN excluded.image_url ELSE shows.image_url END",
            params![title, feed_url, image_url],
        )
        .map_err(|e| e.to_string())?;
        conn.query_row(
            "SELECT id FROM shows WHERE feed_url = ?1",
            params![feed_url],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())
    }

    /// Exact feed URL, then a match that ignores http/https and a trailing slash.
    fn find_show_id(&self, feed_url: &str) -> Result<Option<i64>> {
        let exact = {
            let conn = self.lock();
            conn.query_row(
                "SELECT id FROM shows WHERE feed_url = ?1",
                params![feed_url],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
        };
        if exact.is_some() {
            return Ok(exact);
        }
        Ok(self
            .shows()?
            .into_iter()
            .find(|show| crate::sync::urls_match(&show.feed_url, feed_url))
            .map(|show| show.id))
    }

    pub fn unsubscribe(&self, show_id: i64) -> Result<()> {
        self.remove_show(show_id, true)?;
        Ok(())
    }

    /// Remove a show the server dropped. Does not queue a remove to send back.
    /// Returns downloaded file paths the caller should delete.
    pub fn unsubscribe_remote(&self, show_id: i64) -> Result<Vec<String>> {
        self.remove_show(show_id, false)
    }

    fn remove_show(&self, show_id: i64, queue: bool) -> Result<Vec<String>> {
        let show = self.show(show_id)?;
        let files = self
            .downloads_for_show(show_id)?
            .into_iter()
            .map(|(_, path)| path)
            .collect::<Vec<_>>();
        {
            let conn = self.lock();
            conn.execute("DELETE FROM shows WHERE id = ?1", params![show_id])
                .map_err(|e| e.to_string())?;
            conn.execute(
                "DELETE FROM sync_deferred_unsub WHERE show_id = ?1",
                params![show_id],
            )
            .map_err(|e| e.to_string())?;
        }
        if let Some(show) = show {
            self.delete_remote_for_feed(&show.feed_url)?;
            if queue {
                self.queue_sub(&show.feed_url, SubOp::Remove)?;
            }
        }
        Ok(files)
    }

    pub fn apply_feed(&self, show_id: i64, feed: &ParsedFeed) -> Result<()> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        if !feed.title.is_empty() {
            tx.execute(
                "UPDATE shows SET title = ?1, site_url = ?2, description = ?3, \
                 image_url = CASE WHEN ?4 = '' THEN image_url ELSE ?4 END, \
                 author = ?5, last_refresh = ?6 WHERE id = ?7",
                params![
                    feed.title,
                    feed.site_url,
                    feed.description,
                    feed.image_url,
                    feed.author,
                    unix_now(),
                    show_id
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        for episode in &feed.episodes {
            let guid = if episode.guid.is_empty() {
                if episode.audio_url.is_empty() {
                    continue;
                }
                episode.audio_url.clone()
            } else {
                episode.guid.clone()
            };
            tx.execute(
                "INSERT INTO episodes (show_id, guid, title, description, audio_url, mime, \
                 duration_ms, published, image_url, chapters_url) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
                 ON CONFLICT(show_id, guid) DO UPDATE SET \
                   title = excluded.title, \
                   description = excluded.description, \
                   audio_url = excluded.audio_url, \
                   mime = excluded.mime, \
                   duration_ms = CASE \
                     WHEN excluded.audio_url != episodes.audio_url \
                       THEN COALESCE(excluded.duration_ms, episodes.duration_ms) \
                     WHEN episodes.duration_measured = 1 THEN episodes.duration_ms \
                     ELSE COALESCE(excluded.duration_ms, episodes.duration_ms) END, \
                   duration_measured = CASE WHEN excluded.audio_url != episodes.audio_url \
                     THEN 0 ELSE episodes.duration_measured END, \
                   published = excluded.published, \
                   image_url = CASE WHEN excluded.image_url = '' THEN episodes.image_url \
                                    ELSE excluded.image_url END, \
                   chapters_url = CASE WHEN excluded.chapters_url = '' THEN episodes.chapters_url \
                                       ELSE excluded.chapters_url END",
                params![
                    show_id,
                    guid,
                    episode.title,
                    episode.description,
                    episode.audio_url,
                    episode.mime,
                    episode.duration_ms,
                    episode.published,
                    episode.image_url,
                    episode.chapters_url,
                ],
            )
            .map_err(|e| e.to_string())?;
            if !episode.chapters.is_empty() {
                let id: i64 = tx
                    .query_row(
                        "SELECT id FROM episodes WHERE show_id = ?1 AND guid = ?2",
                        params![show_id, guid],
                        |row| row.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                replace_chapters_tx(&tx, id, &episode.chapters)?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn show(&self, id: i64) -> Result<Option<Show>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, title, feed_url, site_url, description, image_url, author \
             FROM shows WHERE id = ?1",
            params![id],
            map_show,
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn shows(&self) -> Result<Vec<Show>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, title, feed_url, site_url, description, image_url, author \
                 FROM shows ORDER BY title COLLATE NOCASE",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], map_show).map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn episode_exists(&self, id: i64) -> Result<bool> {
        let conn = self.lock();
        conn.query_row("SELECT 1 FROM episodes WHERE id = ?1", params![id], |_| {
            Ok(())
        })
        .optional()
        .map(|row| row.is_some())
        .map_err(|e| e.to_string())
    }

    pub fn episode_count(&self, show_id: i64) -> Result<i64> {
        let conn = self.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM episodes WHERE show_id = ?1",
            params![show_id],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())
    }

    pub fn episode(&self, id: i64) -> Result<Option<Episode>> {
        let conn = self.lock();
        conn.query_row(
            &format!("{EPISODE_SQL} WHERE e.id = ?1"),
            params![id],
            map_episode,
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn episodes_for_show(&self, show_id: i64) -> Result<Vec<Episode>> {
        self.query_episodes(
            &format!("{EPISODE_SQL} WHERE e.show_id = ?1 ORDER BY e.published DESC, e.id DESC"),
            &[show_id],
        )
    }

    /// Episodes of one show, newest first, without show notes.
    pub fn episodes_for_show_list(&self, show_id: i64) -> Result<Vec<EpisodeRef>> {
        self.query_episode_refs(
            &format!(
                "{EPISODE_LIST_SQL} WHERE e.show_id = ?1 ORDER BY e.published DESC, e.id DESC"
            ),
            &[show_id],
        )
    }

    /// Episodes of one show that match every word of `query`, newest first.
    ///
    /// A word matches when it is in the title or in the plain text of the
    /// description (tags removed, entities decoded), ignoring case. Words may
    /// match in different places, so one can be in the title and another in
    /// the description. A blank query returns the full list.
    ///
    /// Descriptions are read here only. Opening a show keeps using
    /// [`Self::episodes_for_show_list`], which never reads them.
    pub fn search_episodes_for_show(&self, show_id: i64, query: &str) -> Result<Vec<EpisodeRef>> {
        let terms = search_terms(query);
        if terms.is_empty() {
            return self.episodes_for_show_list(show_id);
        }
        let conn = self.lock();
        let mut stmt = conn
            .prepare(&format!(
                "{EPISODE_SEARCH_SQL} WHERE e.show_id = ?1 ORDER BY e.published DESC, e.id DESC"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([show_id], |row| {
                Ok((map_episode_ref(row)?, row.get::<_, String>(12)?))
            })
            .map_err(|e| e.to_string())?;
        let mut hits = Vec::new();
        for row in rows {
            let (episode, description) = row.map_err(|e| e.to_string())?;
            if episode_matches(&episode.title, &description, &terms) {
                hits.push(episode);
            }
        }
        Ok(hits)
    }

    /// Show with the most episodes. Counts rows; it does not read descriptions.
    /// Used by `LYTT_BENCH` so the timed open is not warmed by a full scan.
    pub fn largest_show_id(&self) -> Result<Option<i64>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT show_id FROM episodes GROUP BY show_id \
             ORDER BY COUNT(*) DESC, show_id LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    /// Newest episode of a show, id only.
    pub fn newest_episode_id(&self, show_id: i64) -> Result<Option<i64>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id FROM episodes WHERE show_id = ?1 \
             ORDER BY published DESC, id DESC LIMIT 1",
            params![show_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    /// Started and not yet played.
    pub fn continue_list(&self) -> Result<Vec<Episode>> {
        self.query_episodes(&format!("{EPISODE_SQL} {}", CONTINUE_WHERE), &[])
    }

    pub fn continue_list_refs(&self) -> Result<Vec<EpisodeRef>> {
        self.query_episode_refs(&format!("{EPISODE_LIST_SQL} {CONTINUE_WHERE}"), &[])
    }

    /// Unplayed episodes that have not been started, newest first.
    pub fn new_list(&self) -> Result<Vec<Episode>> {
        let (rows, _) = self.new_list_limited(i64::MAX)?;
        Ok(rows)
    }

    /// Every unplayed, unstarted episode, without show notes and without a page cap.
    pub fn new_list_refs(&self) -> Result<Vec<EpisodeRef>> {
        self.query_episode_refs(&format!("{EPISODE_LIST_SQL} {NEW_WHERE}"), &[])
    }

    /// Newest unplayed episodes, plus whether another page exists.
    /// `limit` rows are returned. One extra row is fetched only to set the flag.
    pub fn new_list_limited(&self, limit: i64) -> Result<(Vec<Episode>, bool)> {
        let limit = limit.max(0);
        let mut rows = self.query_episodes(
            &format!("{EPISODE_SQL} {NEW_WHERE} LIMIT ?1"),
            &[limit.saturating_add(1)],
        )?;
        let more = rows.len() as i64 > limit;
        if more {
            rows.truncate(limit as usize);
        }
        Ok((rows, more))
    }

    pub fn downloads(&self) -> Result<Vec<Episode>> {
        self.query_episodes(&format!("{EPISODE_SQL} {DOWNLOADS_WHERE}"), &[])
    }

    pub fn downloads_refs(&self) -> Result<Vec<EpisodeRef>> {
        self.query_episode_refs(&format!("{EPISODE_LIST_SQL} {DOWNLOADS_WHERE}"), &[])
    }

    pub fn chapters(&self, episode_id: i64) -> Result<Vec<Chapter>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT start_ms, title, url FROM chapters WHERE episode_id = ?1 \
                 ORDER BY start_ms, id",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![episode_id], |row| {
                Ok(Chapter {
                    start_ms: row.get(0)?,
                    title: row.get(1)?,
                    url: row.get(2)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn replace_chapters(&self, episode_id: i64, chapters: &[Chapter]) -> Result<()> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        replace_chapters_tx(&tx, episode_id, chapters)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn set_local_path(&self, episode_id: i64, path: Option<&str>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE episodes SET local_path = ?1 WHERE id = ?2",
            params![path, episode_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Store the duration GStreamer measured for the stream. It replaces the
    /// feed duration, which is often wrong, and marks the row so a later feed
    /// refresh does not put the feed value back. Returns whether it changed.
    pub fn set_duration(&self, episode_id: i64, duration_ms: i64) -> Result<bool> {
        if duration_ms <= 0 {
            return Ok(false);
        }
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE episodes SET duration_ms = ?1, duration_measured = 1 WHERE id = ?2 AND (duration_measured = 0 OR duration_ms IS NULL OR duration_ms != ?1)",
                params![duration_ms, episode_id],
            )
            .map_err(|e| e.to_string())?;
        Ok(changed > 0)
    }

    /// Mark every episode of a show played. Returns how many changed.
    pub fn mark_show_played(&self, show_id: i64) -> Result<usize> {
        let ids = {
            let conn = self.lock();
            let ids = {
                let mut stmt = conn
                    .prepare("SELECT id FROM episodes WHERE show_id = ?1 AND played = 0")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map(params![show_id], |row| row.get::<_, i64>(0))
                    .map_err(|e| e.to_string())?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?
            };
            conn.execute(
                "UPDATE episodes SET played = 1, position_ms = 0, position_updated_at = ?1 \
                 WHERE show_id = ?2 AND played = 0",
                params![unix_now(), show_id],
            )
            .map_err(|e| e.to_string())?;
            ids
        };
        if !ids.is_empty() && self.sync_account()?.is_some() {
            // One statement, not one write per episode: a show can have
            // thousands, and this runs on the GTK thread.
            self.queue_played_actions(show_id)?;
        }
        Ok(ids.len())
    }

    /// Shows whose last successful refresh is older than `max_age_secs`
    /// (or that were never refreshed).
    pub fn shows_needing_refresh(&self, max_age_secs: i64) -> Result<Vec<Show>> {
        let cutoff = unix_now() - max_age_secs.max(0);
        let stale: std::collections::HashSet<i64> = {
            let conn = self.lock();
            let mut stmt = conn
                .prepare("SELECT id FROM shows WHERE last_refresh <= ?1")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![cutoff], |row| row.get::<_, i64>(0))
                .map_err(|e| e.to_string())?;
            rows.collect::<std::result::Result<_, _>>()
                .map_err(|e| e.to_string())?
        };
        Ok(self
            .shows()?
            .into_iter()
            .filter(|show| stale.contains(&show.id))
            .collect())
    }

    /// Downloaded files of one show, as (episode id, path).
    pub fn downloads_for_show(&self, show_id: i64) -> Result<Vec<(i64, String)>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, local_path FROM episodes \
                 WHERE show_id = ?1 AND local_path IS NOT NULL AND local_path != ''",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![show_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn mark_played(&self, episode_id: i64, played: bool) -> Result<()> {
        {
            let conn = self.lock();
            conn.execute(
                // Either way the episode starts from the top next time, and it
                // leaves Continue. The timestamp is what sync compares.
                "UPDATE episodes SET played = ?1, position_ms = 0, position_updated_at = ?2 \
                 WHERE id = ?3",
                params![i64::from(played), unix_now(), episode_id],
            )
            .map_err(|e| e.to_string())?;
        }
        self.note_play(
            episode_id,
            if played {
                PlayNote::Played
            } else {
                PlayNote::Unplayed
            },
        )
    }

    /// Write the playhead and the "what was I listening to" row.
    /// Returns whether this sample crossed the played threshold.
    pub fn record(
        &self,
        episode_id: i64,
        action: Transport,
        from_queue: bool,
        speed: f64,
    ) -> Result<bool> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let (position_ms, duration_ms, played): (i64, Option<i64>, bool) = tx
            .query_row(
                "SELECT position_ms, duration_ms, played FROM episodes WHERE id = ?1",
                params![episode_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, i64>(2)? != 0,
                    ))
                },
            )
            .map_err(|e| e.to_string())?;
        let head = Playhead {
            position_ms,
            duration_ms,
            played,
            speed,
        };
        let next = playback::apply_transport(head, action);
        let speed = playback::clamp_speed(speed);
        tx.execute(
            // The timestamp moves only when something changed. Sync compares
            // it with other devices, and reopening the saved episode at
            // startup must not make a stale position look new.
            "UPDATE episodes SET position_ms = ?1, played = ?2, \
             position_updated_at = CASE WHEN position_ms != ?1 OR played != ?2 \
               THEN ?3 ELSE position_updated_at END \
             WHERE id = ?4",
            params![
                next.position_ms,
                i64::from(next.played),
                unix_now(),
                episode_id
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE playback_state SET episode_id = ?1, position_ms = ?2, speed = ?3, \
             from_queue = ?4, updated_at = ?5 WHERE id = 1",
            params![
                episode_id,
                next.position_ms,
                speed,
                i64::from(from_queue),
                unix_now()
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(!played && next.played)
    }

    /// Write an absolute position without treating it as a play press.
    pub fn save_position(
        &self,
        episode_id: i64,
        position_ms: i64,
        from_queue: bool,
        speed: f64,
    ) -> Result<bool> {
        self.record(episode_id, Transport::Tick(position_ms), from_queue, speed)
    }

    pub fn now_playing(&self) -> Result<NowPlaying> {
        let conn = self.lock();
        conn.query_row(
            "SELECT episode_id, position_ms, speed, from_queue FROM playback_state WHERE id = 1",
            [],
            |row| {
                Ok(NowPlaying {
                    episode_id: row.get(0)?,
                    position_ms: row.get(1)?,
                    speed: row.get(2)?,
                    from_queue: row.get::<_, i64>(3)? != 0,
                })
            },
        )
        .map_err(|e| e.to_string())
    }

    pub fn queue(&self) -> Result<Vec<Episode>> {
        self.query_episodes(
            &format!(
                "{EPISODE_SQL} JOIN queue_items q ON q.episode_id = e.id \
                 ORDER BY q.sort_index, q.episode_id"
            ),
            &[],
        )
    }

    pub fn queue_ids(&self) -> Result<Vec<i64>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT episode_id FROM queue_items ORDER BY sort_index, episode_id")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| row.get(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn queue_add(&self, episode_id: i64) -> Result<()> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let next: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(sort_index), -1) + 1 FROM queue_items",
                [],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO queue_items (episode_id, sort_index) VALUES (?1, ?2) \
             ON CONFLICT(episode_id) DO NOTHING",
            params![episode_id, next],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Insert `episode_id` immediately after `after`. `after = None` puts it
    /// at the front (play this next when nothing current is queued).
    pub fn queue_add_next(&self, episode_id: i64, after: Option<i64>) -> Result<()> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM queue_items WHERE episode_id = ?1",
            params![episode_id],
        )
        .map_err(|e| e.to_string())?;
        let after_sort: Option<i64> = match after {
            Some(id) => tx
                .query_row(
                    "SELECT sort_index FROM queue_items WHERE episode_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?,
            None => None,
        };
        let insert_at = if let Some(sort) = after_sort {
            tx.execute(
                "UPDATE queue_items SET sort_index = sort_index + 1 WHERE sort_index > ?1",
                params![sort],
            )
            .map_err(|e| e.to_string())?;
            sort + 1
        } else {
            tx.execute("UPDATE queue_items SET sort_index = sort_index + 1", [])
                .map_err(|e| e.to_string())?;
            0
        };
        tx.execute(
            "INSERT INTO queue_items (episode_id, sort_index) VALUES (?1, ?2)",
            params![episode_id, insert_at],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn queue_remove(&self, episode_id: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM queue_items WHERE episode_id = ?1",
            params![episode_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn queue_reorder(&self, ids: &[i64]) -> Result<()> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM queue_items", [])
            .map_err(|e| e.to_string())?;
        for (index, id) in ids.iter().enumerate() {
            tx.execute(
                "INSERT INTO queue_items (episode_id, sort_index) VALUES (?1, ?2)",
                params![id, index as i64],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Mark `current` played, drop it from the queue, and return the following
    /// item when this episode was started from the queue.
    pub fn complete_and_next(
        &self,
        current: i64,
        from_queue: bool,
        sleep_at_end: bool,
    ) -> Result<Option<i64>> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let mut ids = Vec::new();
        {
            let mut stmt = tx
                .prepare("SELECT episode_id FROM queue_items ORDER BY sort_index, episode_id")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| row.get(0))
                .map_err(|e| e.to_string())?;
            for id in rows {
                ids.push(id.map_err(|e| e.to_string())?);
            }
        }
        let next = playback::next_after_eos(&ids, current, from_queue, sleep_at_end);
        tx.execute(
            "UPDATE episodes SET played = 1, position_updated_at = ?1 WHERE id = ?2",
            params![unix_now(), current],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM queue_items WHERE episode_id = ?1",
            params![current],
        )
        .map_err(|e| e.to_string())?;
        // Keep the finished episode as now-playing when nothing follows, so a
        // later launch still opens it. Advancing copies the next episode's
        // own saved position.
        if let Some(next_id) = next {
            let position_ms: i64 = tx
                .query_row(
                    "SELECT position_ms FROM episodes WHERE id = ?1",
                    params![next_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            tx.execute(
                "UPDATE playback_state SET episode_id = ?1, position_ms = ?2, \
                 from_queue = 1, updated_at = ?3 WHERE id = 1",
                params![next_id, position_ms, unix_now()],
            )
            .map_err(|e| e.to_string())?;
        } else {
            tx.execute(
                "UPDATE playback_state SET episode_id = ?1, from_queue = 0, \
                 updated_at = ?2 WHERE id = 1",
                params![current, unix_now()],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(next)
    }

    /// `(feed_url, title)` in title order, for OPML export.
    pub fn feed_urls(&self) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT feed_url, title FROM shows ORDER BY title COLLATE NOCASE")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Blurred now-playing backdrop. On unless the preference is `0` or
    /// `LYTT_NO_BLUR` is set. The environment variable wins.
    pub fn blur_enabled(&self) -> bool {
        if std::env::var_os("LYTT_NO_BLUR").is_some() {
            return false;
        }
        match self.setting("blur_background") {
            Ok(Some(value)) => value != "0",
            _ => true,
        }
    }

    pub fn set_blur_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting("blur_background", if enabled { "1" } else { "0" })
    }

    /// "Save episodes while streaming". Off unless the preference is `1`.
    pub fn keep_streams_enabled(&self) -> bool {
        matches!(self.setting("keep_streams"), Ok(Some(value)) if value == "1")
    }

    pub fn set_keep_streams_enabled(&self, enabled: bool) -> Result<()> {
        self.set_setting("keep_streams", if enabled { "1" } else { "0" })
    }

    pub fn skip_back_ms(&self) -> i64 {
        self.setting("skip_back_ms")
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(playback::SKIP_BACK_DEFAULT_MS)
    }

    pub fn skip_forward_ms(&self) -> i64 {
        self.setting("skip_forward_ms")
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(playback::SKIP_FORWARD_DEFAULT_MS)
    }

    /// Demo library for screenshots. Not used on a normal launch.
    pub fn seed_demo(&self) -> Result<()> {
        if !self.shows()?.is_empty() {
            return Ok(());
        }
        let show_a = self.subscribe("https://example.com/news.xml", "Morning News")?;
        let show_b = self.subscribe("https://example.com/stories.xml", "Long Stories")?;
        let mut harbour = demo_episode("news-2", "Harbour weather", 0, 900_000, 1_700_100_000);
        harbour.image_url = demo_cover("harbour.png");
        let feed_a = ParsedFeed {
            title: "Morning News".into(),
            description: "A short daily news show.".into(),
            site_url: "https://example.com/news".into(),
            image_url: demo_cover("news.png"),
            author: "Ada".into(),
            episodes: vec![
                demo_episode("news-1", "City council notes", 0, 1_800_000, 1_700_000_000),
                harbour,
                demo_episode("news-3", "Market open", 0, 600_000, 1_700_200_000),
            ],
        };
        let mut started = demo_episode("story-1", "The long way home", 0, 2_400_000, 1_699_000_000);
        started.image_url = demo_cover("home.png");
        started.chapters = vec![
            Chapter {
                start_ms: 0,
                title: "Cold open".into(),
                url: String::new(),
            },
            Chapter {
                start_ms: 180_000,
                title: "The road".into(),
                url: String::new(),
            },
            Chapter {
                start_ms: 900_000,
                title: "Letters".into(),
                url: String::new(),
            },
        ];
        let feed_b = ParsedFeed {
            title: "Long Stories".into(),
            description: "One story, told slowly.".into(),
            site_url: "https://example.com/stories".into(),
            image_url: String::new(),
            author: "Nils".into(),
            episodes: vec![
                started,
                demo_episode("story-2", "Winter market", 0, 1_500_000, 1_698_000_000),
            ],
        };
        self.apply_feed(show_a, &feed_a)?;
        self.apply_feed(show_b, &feed_b)?;
        let eps = self.episodes_for_show(show_b)?;
        let story = eps.iter().find(|e| e.guid == "story-1").unwrap();
        let winter = eps.iter().find(|e| e.guid == "story-2").unwrap();
        let news = self.episodes_for_show(show_a)?;
        self.save_position(story.id, 420_000, false, 1.0)?;
        self.queue_add(story.id)?;
        self.queue_add(winter.id)?;
        if let Some(first) = news.first() {
            self.queue_add(first.id)?;
            let dest = crate::paths::downloads_dir().join(format!("{}.wav", first.id));
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&dest, b"RIFF");
            self.set_local_path(first.id, Some(&dest.to_string_lossy()))?;
        }
        Ok(())
    }

    pub fn sync_account(&self) -> Result<Option<SyncAccount>> {
        let server = self.setting(SYNC_SERVER)?.unwrap_or_default();
        let username = self.setting(SYNC_USER)?.unwrap_or_default();
        if server.is_empty() || username.is_empty() {
            return Ok(None);
        }
        Ok(Some(SyncAccount { server, username }))
    }

    /// Remember the server and user, and start the next sync as a merge.
    /// The password is not stored here.
    pub fn set_sync_account(&self, server: &str, username: &str) -> Result<()> {
        self.set_setting(SYNC_SERVER, server)?;
        self.set_setting(SYNC_USER, username)?;
        self.set_setting(SYNC_SUBS_SINCE, "0")?;
        self.set_setting(SYNC_ACTIONS_SINCE, "0")?;
        self.set_setting(SYNC_BOOTSTRAPPED, "0")?;
        self.set_setting(SYNC_LAST_UNIX, "0")?;
        self.set_setting(SYNC_LAST_ERROR, "")?;
        self.set_setting(SYNC_FAILURE_SEEN, "0")?;
        Ok(())
    }

    pub fn clear_sync_state(&self) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM settings WHERE key IN \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                SYNC_SERVER,
                SYNC_USER,
                SYNC_SUBS_SINCE,
                SYNC_ACTIONS_SINCE,
                SYNC_LAST_UNIX,
                SYNC_LAST_ERROR,
                SYNC_BOOTSTRAPPED,
                SYNC_FAILURE_SEEN,
            ],
        )
        .map_err(|e| e.to_string())?;
        conn.execute("DELETE FROM sync_pending_subs", [])
            .map_err(|e| e.to_string())?;
        conn.execute("DELETE FROM sync_pending_actions", [])
            .map_err(|e| e.to_string())?;
        conn.execute("DELETE FROM sync_remote_actions", [])
            .map_err(|e| e.to_string())?;
        conn.execute("DELETE FROM sync_deferred_unsub", [])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn sync_bootstrapped(&self) -> Result<bool> {
        Ok(self.setting(SYNC_BOOTSTRAPPED)?.as_deref() == Some("1"))
    }

    pub fn set_sync_bootstrapped(&self, value: bool) -> Result<()> {
        self.set_setting(SYNC_BOOTSTRAPPED, if value { "1" } else { "0" })
    }

    pub fn sync_subs_since(&self) -> Result<i64> {
        Ok(self
            .setting(SYNC_SUBS_SINCE)?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0))
    }

    pub fn set_sync_subs_since(&self, unix: i64) -> Result<()> {
        self.set_setting(SYNC_SUBS_SINCE, &unix.to_string())
    }

    pub fn sync_actions_since(&self) -> Result<i64> {
        Ok(self
            .setting(SYNC_ACTIONS_SINCE)?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0))
    }

    pub fn set_sync_actions_since(&self, unix: i64) -> Result<()> {
        self.set_setting(SYNC_ACTIONS_SINCE, &unix.to_string())
    }

    pub fn sync_cursor(&self) -> Result<SyncCursor> {
        let last_unix = self
            .setting(SYNC_LAST_UNIX)?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let error = self.setting(SYNC_LAST_ERROR)?.unwrap_or_default();
        let failure_seen = self.setting(SYNC_FAILURE_SEEN)?.as_deref() == Some("1");
        Ok(SyncCursor {
            last_unix,
            error,
            failure_seen,
        })
    }

    pub fn set_sync_cursor(&self, last_unix: i64, error: &str, failure_seen: bool) -> Result<()> {
        self.set_setting(SYNC_LAST_UNIX, &last_unix.to_string())?;
        self.set_setting(SYNC_LAST_ERROR, error)?;
        self.set_setting(SYNC_FAILURE_SEEN, if failure_seen { "1" } else { "0" })
    }

    /// Queue a PLAY action when an account is configured. One row per episode;
    /// a later note replaces the earlier one.
    pub fn note_play(&self, episode_id: i64, kind: PlayNote) -> Result<()> {
        if self.sync_account()?.is_none() {
            return Ok(());
        }
        let Some(episode) = self.episode(episode_id)? else {
            return Ok(());
        };
        if episode.audio_url.is_empty() {
            return Ok(());
        }
        let Some(show) = self.show(episode.show_id)? else {
            return Ok(());
        };
        let total_known = crate::sync::whole_secs(episode.duration_ms.unwrap_or(0));
        let (position, total) = match kind {
            PlayNote::Position => (crate::sync::whole_secs(episode.position_ms), total_known),
            PlayNote::Played => {
                if total_known > 0 {
                    (total_known, total_known)
                } else {
                    // No duration yet. 1/1 is the whole episode, so the other
                    // app's played rule still trips.
                    (1, 1)
                }
            }
            PlayNote::Unplayed => (0, total_known),
        };
        let now = unix_now();
        let stamp = crate::sync::format_action_timestamp(now);
        let conn = self.lock();
        conn.execute(
            "INSERT INTO sync_pending_actions \
             (episode_id, episode_url, guid, podcast, position, started, total, \
              timestamp, timestamp_unix, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8, ?8) \
             ON CONFLICT(episode_id) DO UPDATE SET \
               episode_url = excluded.episode_url, \
               guid = excluded.guid, \
               podcast = excluded.podcast, \
               position = excluded.position, \
               started = excluded.started, \
               total = excluded.total, \
               timestamp = excluded.timestamp, \
               timestamp_unix = excluded.timestamp_unix, \
               updated_at = excluded.updated_at",
            params![
                episode_id,
                episode.audio_url,
                episode.guid,
                show.feed_url,
                position,
                total,
                stamp,
                now,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Pending PLAY (position = total) for every played episode of a show,
    /// in one statement. Used after "mark all played".
    fn queue_played_actions(&self, show_id: i64) -> Result<()> {
        let now = unix_now();
        let stamp = crate::sync::format_action_timestamp(now);
        let conn = self.lock();
        conn.execute(
            "INSERT INTO sync_pending_actions \
             (episode_id, episode_url, guid, podcast, position, started, total, \
              timestamp, timestamp_unix, updated_at) \
             SELECT e.id, e.audio_url, e.guid, s.feed_url, \
               MAX(COALESCE(e.duration_ms, 0) / 1000, 1), 0, \
               MAX(COALESCE(e.duration_ms, 0) / 1000, 1), ?1, ?2, ?2 \
             FROM episodes e JOIN shows s ON s.id = e.show_id \
             WHERE e.show_id = ?3 AND e.played = 1 AND e.audio_url != '' \
             ON CONFLICT(episode_id) DO UPDATE SET \
               position = excluded.position, started = 0, total = excluded.total, \
               timestamp = excluded.timestamp, timestamp_unix = excluded.timestamp_unix, \
               updated_at = excluded.updated_at",
            params![stamp, now, show_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// First sync on this device: offer what was listened to before sync was
    /// set up, with the time it happened, so a newer position elsewhere still
    /// wins. In-progress episodes, plus the most recent played ones (capped).
    /// Rows already pending are left alone.
    pub fn queue_existing_progress(&self) -> Result<usize> {
        let conn = self.lock();
        let count = conn
            .execute(
                "INSERT INTO sync_pending_actions \
                 (episode_id, episode_url, guid, podcast, position, started, total, \
                  timestamp, timestamp_unix, updated_at) \
                 SELECT id, audio_url, guid, feed_url, pos, 0, tot, \
                   strftime('%Y-%m-%dT%H:%M:%S', at, 'unixepoch'), at, at FROM ( \
                   SELECT e.id AS id, e.audio_url AS audio_url, e.guid AS guid, \
                     s.feed_url AS feed_url, e.position_updated_at AS at, \
                     CASE WHEN e.played = 1 THEN MAX(COALESCE(e.duration_ms, 0) / 1000, 1) \
                          ELSE e.position_ms / 1000 END AS pos, \
                     CASE WHEN e.played = 1 THEN MAX(COALESCE(e.duration_ms, 0) / 1000, 1) \
                          ELSE COALESCE(e.duration_ms, 0) / 1000 END AS tot \
                   FROM episodes e JOIN shows s ON s.id = e.show_id \
                   WHERE e.audio_url != '' AND e.position_updated_at > 0 \
                     AND ((e.played = 0 AND e.position_ms >= 1000) OR e.played = 1) \
                   ORDER BY e.position_updated_at DESC LIMIT ?1 \
                 ) WHERE true \
                 ON CONFLICT(episode_id) DO NOTHING",
                params![BOOTSTRAP_ACTION_CAP],
            )
            .map_err(|e| e.to_string())?;
        Ok(count)
    }

    pub fn pending_subs(&self) -> Result<Vec<PendingSub>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT feed_url, op, created_at FROM sync_pending_subs ORDER BY created_at, feed_url",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let (feed_url, op, created_at) = row.map_err(|e| e.to_string())?;
            let Some(op) = SubOp::parse(&op) else {
                continue;
            };
            out.push(PendingSub {
                feed_url,
                op,
                created_at,
            });
        }
        Ok(out)
    }

    pub fn pending_actions(&self) -> Result<Vec<PendingAction>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT episode_id, episode_url, guid, podcast, position, started, total, \
                 timestamp, timestamp_unix, updated_at FROM sync_pending_actions \
                 ORDER BY updated_at, episode_id",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PendingAction {
                    episode_id: row.get(0)?,
                    episode_url: row.get(1)?,
                    guid: row.get(2)?,
                    podcast: row.get(3)?,
                    position: row.get(4)?,
                    started: row.get(5)?,
                    total: row.get(6)?,
                    timestamp: row.get(7)?,
                    timestamp_unix: row.get(8)?,
                    updated_at: row.get(9)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    /// Drop a pending row only if it is still the one that was pushed.
    pub fn ack_pending_sub(&self, feed_url: &str, created_at: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM sync_pending_subs WHERE feed_url = ?1 AND created_at = ?2",
            params![feed_url, created_at],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn ack_pending_action(&self, episode_id: i64, updated_at: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM sync_pending_actions WHERE episode_id = ?1 AND updated_at = ?2",
            params![episode_id, updated_at],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn queue_sub(&self, feed_url: &str, op: SubOp) -> Result<()> {
        if feed_url.is_empty() || self.sync_account()?.is_none() {
            return Ok(());
        }
        let existing = {
            let conn = self.lock();
            let value: Option<String> = conn
                .query_row(
                    "SELECT op FROM sync_pending_subs WHERE feed_url = ?1",
                    params![feed_url],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            value.and_then(|op| SubOp::parse(&op))
        };
        let conn = self.lock();
        match coalesce_sub(existing, op) {
            None => {
                conn.execute(
                    "DELETE FROM sync_pending_subs WHERE feed_url = ?1",
                    params![feed_url],
                )
                .map_err(|e| e.to_string())?;
            }
            Some(next) => {
                conn.execute(
                    "INSERT INTO sync_pending_subs (feed_url, op, created_at) \
                     VALUES (?1, ?2, ?3) \
                     ON CONFLICT(feed_url) DO UPDATE SET \
                       op = excluded.op, created_at = excluded.created_at",
                    params![feed_url, next.as_str(), unix_now()],
                )
                .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Hold a server-side unsubscribe until this show is no longer playing.
    pub fn defer_unsub(&self, show_id: i64, feed_url: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO sync_deferred_unsub (show_id, feed_url) VALUES (?1, ?2) \
             ON CONFLICT(show_id) DO UPDATE SET feed_url = excluded.feed_url",
            params![show_id, feed_url],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn deferred_unsubs(&self) -> Result<Vec<(i64, String)>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT show_id, feed_url FROM sync_deferred_unsub ORDER BY show_id")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn episode_sync_rows(&self) -> Result<Vec<EpisodeSyncRow>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT e.id, e.show_id, e.guid, e.audio_url, s.feed_url, e.position_ms, \
                 e.duration_ms, e.played, e.position_updated_at \
                 FROM episodes e JOIN shows s ON s.id = e.show_id",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(EpisodeSyncRow {
                    id: row.get(0)?,
                    show_id: row.get(1)?,
                    guid: row.get(2)?,
                    audio_url: row.get(3)?,
                    feed_url: row.get(4)?,
                    position_ms: row.get(5)?,
                    duration_ms: row.get(6)?,
                    played: row.get::<_, i64>(7)? != 0,
                    updated_at: row.get(8)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    /// Write a remote play position. Does not touch `playback_state`, so it
    /// cannot start or move the episode loaded in the player.
    pub fn apply_remote_play(
        &self,
        episode_id: i64,
        position_ms: i64,
        played: bool,
        updated_at: i64,
        duration_ms: i64,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE episodes SET position_ms = ?1, played = ?2, position_updated_at = ?3, \
             duration_ms = CASE \
               WHEN (duration_ms IS NULL OR duration_ms = 0) AND ?4 > 0 THEN ?4 \
               ELSE duration_ms END \
             WHERE id = ?5",
            params![
                position_ms.max(0),
                i64::from(played),
                updated_at,
                duration_ms,
                episode_id
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn insert_remote_action(&self, action: &StoredRemote) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT OR IGNORE INTO sync_remote_actions \
             (podcast, episode, guid, action, timestamp, timestamp_unix, position, started, total) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                action.podcast,
                action.episode,
                action.guid,
                action.action,
                action.timestamp,
                action.timestamp_unix,
                action.position,
                action.started,
                action.total,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn remote_actions(&self) -> Result<Vec<StoredRemote>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, podcast, episode, guid, action, timestamp, timestamp_unix, \
                 position, started, total FROM sync_remote_actions \
                 ORDER BY timestamp_unix, id",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(StoredRemote {
                    id: row.get(0)?,
                    podcast: row.get(1)?,
                    episode: row.get(2)?,
                    guid: row.get(3)?,
                    action: row.get(4)?,
                    timestamp: row.get(5)?,
                    timestamp_unix: row.get(6)?,
                    position: row.get(7)?,
                    started: row.get(8)?,
                    total: row.get(9)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn delete_remote_action(&self, id: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM sync_remote_actions WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn delete_remote_for_feed(&self, feed_url: &str) -> Result<()> {
        let ids: Vec<i64> = self
            .remote_actions()?
            .into_iter()
            .filter(|row| {
                row.podcast == feed_url || crate::sync::urls_match(&row.podcast, feed_url)
            })
            .map(|row| row.id)
            .collect();
        let conn = self.lock();
        for id in ids {
            conn.execute("DELETE FROM sync_remote_actions WHERE id = ?1", params![id])
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn trim_remote_actions(&self) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM sync_remote_actions WHERE id IN ( \
               SELECT id FROM sync_remote_actions \
               ORDER BY timestamp_unix ASC, id ASC \
               LIMIT MAX(0, (SELECT COUNT(*) FROM sync_remote_actions) - ?1) \
             )",
            params![REMOTE_ACTION_CAP],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn query_episodes(&self, sql: &str, args: &[i64]) -> Result<Vec<Episode>> {
        self.query_mapped(sql, args, map_episode)
    }

    fn query_episode_refs(&self, sql: &str, args: &[i64]) -> Result<Vec<EpisodeRef>> {
        self.query_mapped(sql, args, map_episode_ref)
    }

    fn query_mapped<T>(
        &self,
        sql: &str,
        args: &[i64],
        map: fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), map)
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    /// `EXPLAIN QUERY PLAN` detail lines, for tests.
    pub fn query_plan(&self, sql: &str) -> Result<String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let mut plan = String::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let detail: String = row.get(3).map_err(|e| e.to_string())?;
            plan.push_str(&detail);
            plan.push('\n');
        }
        Ok(plan)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

fn demo_cover(file: &str) -> String {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("data/demo")
        .join(file);
    if path.is_file() {
        crate::model::file_uri(&path)
    } else {
        String::new()
    }
}

fn demo_episode(
    guid: &str,
    title: &str,
    position: i64,
    duration: i64,
    published: i64,
) -> crate::model::ParsedEpisode {
    let _ = position;
    crate::model::ParsedEpisode {
        guid: guid.into(),
        title: title.into(),
        description: format!("{title} — demo episode for screenshots."),
        audio_url: format!("https://example.com/{guid}.mp3"),
        mime: "audio/mpeg".into(),
        duration_ms: Some(duration),
        published,
        image_url: String::new(),
        chapters_url: String::new(),
        chapters: Vec::new(),
    }
}

const CONTINUE_WHERE: &str = "\
WHERE e.position_ms > 0 AND e.played = 0 \
ORDER BY e.position_updated_at DESC, e.id DESC";

const NEW_WHERE: &str = "\
WHERE e.played = 0 AND e.position_ms = 0 \
ORDER BY e.published DESC, e.id DESC";

const DOWNLOADS_WHERE: &str = "\
WHERE e.local_path IS NOT NULL AND e.local_path != '' \
ORDER BY e.title COLLATE NOCASE";

fn map_show(row: &rusqlite::Row<'_>) -> rusqlite::Result<Show> {
    Ok(Show {
        id: row.get(0)?,
        title: row.get(1)?,
        feed_url: row.get(2)?,
        site_url: row.get(3)?,
        description: row.get(4)?,
        image_url: row.get(5)?,
        author: row.get(6)?,
    })
}

fn map_episode(row: &rusqlite::Row<'_>) -> rusqlite::Result<Episode> {
    let local: Option<String> = row.get(12)?;
    Ok(Episode {
        id: row.get(0)?,
        show_id: row.get(1)?,
        guid: row.get(2)?,
        title: row.get(3)?,
        description: row.get(4)?,
        audio_url: row.get(5)?,
        mime: row.get(6)?,
        duration_ms: row.get(7)?,
        published: row.get(8)?,
        image_url: row.get(9)?,
        played: row.get::<_, i64>(10)? != 0,
        position_ms: row.get(11)?,
        local_path: local.filter(|p| !p.is_empty()),
        show_title: row.get(13)?,
        chapters_url: row.get(14)?,
        show_image_url: row.get(15)?,
    })
}

fn map_episode_ref(row: &rusqlite::Row<'_>) -> rusqlite::Result<EpisodeRef> {
    let local: Option<String> = row.get(9)?;
    Ok(EpisodeRef {
        id: row.get(0)?,
        show_id: row.get(1)?,
        title: row.get(2)?,
        audio_url: row.get(3)?,
        duration_ms: row.get(4)?,
        published: row.get(5)?,
        image_url: row.get(6)?,
        played: row.get::<_, i64>(7)? != 0,
        position_ms: row.get(8)?,
        local_path: local.filter(|path| !path.is_empty()),
        show_title: row.get(10)?,
        show_image_url: row.get(11)?,
    })
}

fn replace_chapters_tx(
    tx: &rusqlite::Transaction<'_>,
    episode_id: i64,
    chapters: &[Chapter],
) -> Result<()> {
    tx.execute(
        "DELETE FROM chapters WHERE episode_id = ?1",
        params![episode_id],
    )
    .map_err(|e| e.to_string())?;
    for chapter in chapters {
        tx.execute(
            "INSERT INTO chapters (episode_id, start_ms, title, url) VALUES (?1, ?2, ?3, ?4)",
            params![episode_id, chapter.start_ms, chapter.title, chapter.url],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS shows (
            id INTEGER PRIMARY KEY,
            title TEXT NOT NULL,
            feed_url TEXT NOT NULL UNIQUE,
            site_url TEXT NOT NULL DEFAULT '',
            description TEXT NOT NULL DEFAULT '',
            image_url TEXT NOT NULL DEFAULT '',
            author TEXT NOT NULL DEFAULT '',
            last_refresh INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS episodes (
            id INTEGER PRIMARY KEY,
            show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
            guid TEXT NOT NULL,
            title TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            audio_url TEXT NOT NULL DEFAULT '',
            mime TEXT NOT NULL DEFAULT '',
            duration_ms INTEGER,
            published INTEGER NOT NULL DEFAULT 0,
            image_url TEXT NOT NULL DEFAULT '',
            played INTEGER NOT NULL DEFAULT 0,
            position_ms INTEGER NOT NULL DEFAULT 0,
            position_updated_at INTEGER NOT NULL DEFAULT 0,
            local_path TEXT,
            chapters_url TEXT NOT NULL DEFAULT '',
            UNIQUE(show_id, guid)
        );
        CREATE TABLE IF NOT EXISTS chapters (
            id INTEGER PRIMARY KEY,
            episode_id INTEGER NOT NULL REFERENCES episodes(id) ON DELETE CASCADE,
            start_ms INTEGER NOT NULL,
            title TEXT NOT NULL,
            url TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS queue_items (
            episode_id INTEGER PRIMARY KEY REFERENCES episodes(id) ON DELETE CASCADE,
            sort_index INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS playback_state (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            episode_id INTEGER REFERENCES episodes(id) ON DELETE SET NULL,
            position_ms INTEGER NOT NULL DEFAULT 0,
            speed REAL NOT NULL DEFAULT 1.0,
            from_queue INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_pending_subs (
            feed_url TEXT PRIMARY KEY,
            op TEXT NOT NULL CHECK (op IN ('add', 'remove')),
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_pending_actions (
            episode_id INTEGER PRIMARY KEY REFERENCES episodes(id) ON DELETE CASCADE,
            episode_url TEXT NOT NULL,
            guid TEXT NOT NULL DEFAULT '',
            podcast TEXT NOT NULL,
            position INTEGER NOT NULL,
            started INTEGER NOT NULL,
            total INTEGER NOT NULL,
            timestamp TEXT NOT NULL,
            timestamp_unix INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sync_remote_actions (
            id INTEGER PRIMARY KEY,
            podcast TEXT NOT NULL,
            episode TEXT NOT NULL,
            guid TEXT NOT NULL DEFAULT '',
            action TEXT NOT NULL,
            timestamp TEXT NOT NULL,
            timestamp_unix INTEGER NOT NULL,
            position INTEGER NOT NULL DEFAULT 0,
            started INTEGER NOT NULL DEFAULT 0,
            total INTEGER NOT NULL DEFAULT 0,
            UNIQUE (podcast, episode, guid, timestamp_unix, action)
        );
        CREATE TABLE IF NOT EXISTS sync_deferred_unsub (
            show_id INTEGER PRIMARY KEY,
            feed_url TEXT NOT NULL
        );
        INSERT OR IGNORE INTO playback_state (id) VALUES (1);
        ",
    )
    .map_err(|e| e.to_string())?;
    ensure_column(conn, "shows", "image_url", "TEXT NOT NULL DEFAULT ''")?;
    ensure_column(conn, "episodes", "image_url", "TEXT NOT NULL DEFAULT ''")?;
    // 1 once GStreamer measured the duration of the current audio file.
    ensure_column(
        conn,
        "episodes",
        "duration_measured",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    // Startup lists. Partial indexes match the WHERE clauses in continue_list,
    // new_list and downloads. A steady-state open only reads sqlite_master.
    // EXPLAIN QUERY PLAN is checked in the unit test.
    ensure_index(
        conn,
        "episodes_show_published",
        "CREATE INDEX episodes_show_published ON episodes (show_id, published DESC, id DESC)",
    )?;
    ensure_index(
        conn,
        "episodes_continue",
        "CREATE INDEX episodes_continue ON episodes (position_updated_at DESC, id DESC) \
         WHERE played = 0 AND position_ms > 0",
    )?;
    ensure_index(
        conn,
        "episodes_new",
        "CREATE INDEX episodes_new ON episodes (published DESC, id DESC) \
         WHERE played = 0 AND position_ms = 0",
    )?;
    ensure_index(
        conn,
        "episodes_local_path",
        "CREATE INDEX episodes_local_path ON episodes (local_path) \
         WHERE local_path IS NOT NULL AND local_path != ''",
    )?;
    ensure_index(
        conn,
        "queue_sort",
        "CREATE INDEX queue_sort ON queue_items (sort_index, episode_id)",
    )?;
    ensure_index(
        conn,
        "chapters_episode",
        "CREATE INDEX chapters_episode ON chapters (episode_id, start_ms)",
    )?;
    Ok(())
}

fn ensure_index(conn: &Connection, name: &str, sql: &str) -> Result<()> {
    let exists = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1",
            params![name],
            |_| Ok(1i64),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .is_some();
    if exists {
        return Ok(());
    }
    conn.execute(sql, []).map_err(|e| e.to_string())?;
    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let name: String = row.get(1).map_err(|e| e.to_string())?;
        if name == column {
            return Ok(());
        }
    }
    conn.execute(
        &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
        [],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Move a Podcast GTK data directory to `new_dir` when Lytt has no directory yet.
///
/// Renames `podcast-gtk.db`, `podcast-gtk.db-wal` and `podcast-gtk.db-shm` to
/// `lytt.db` (and the same suffixes). Episode `local_path` values that sit
/// inside the old directory are rewritten to the new one. Returns whether a
/// directory was moved. A later call is a no-op once `new_dir` exists, except
/// when the database file still has the old name (a move that stopped halfway).
pub fn migrate_legacy_library(new_dir: &Path, legacy_dir: &Path) -> Result<bool> {
    if new_dir.exists() {
        let stale = new_dir.join(crate::paths::LEGACY_DB_FILE);
        if stale.exists() {
            rename_legacy_db(new_dir)?;
            rewrite_download_paths(&new_dir.join(crate::paths::DB_FILE), legacy_dir, new_dir)?;
            return Ok(true);
        }
        return Ok(false);
    }
    if !legacy_dir.is_dir() {
        return Ok(false);
    }
    if let Some(parent) = new_dir.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::rename(legacy_dir, new_dir).map_err(|e| e.to_string())?;
    rename_legacy_db(new_dir)?;
    rewrite_download_paths(&new_dir.join(crate::paths::DB_FILE), legacy_dir, new_dir)?;
    Ok(true)
}

fn rename_legacy_db(dir: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let from = dir.join(format!("{}{suffix}", crate::paths::LEGACY_DB_FILE));
        let to = dir.join(format!("{}{suffix}", crate::paths::DB_FILE));
        if from.exists() {
            std::fs::rename(&from, &to).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Rewrite absolute download paths after the data directory itself has moved.
fn rewrite_download_paths(db: &Path, legacy_dir: &Path, new_dir: &Path) -> Result<()> {
    if !db.is_file() {
        return Ok(());
    }
    let from = path_prefix(legacy_dir);
    let to = path_prefix(new_dir);
    if from.is_empty() || from == to {
        return Ok(());
    }
    let conn = Connection::open(db).map_err(|e| e.to_string())?;
    let has_episodes: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'episodes'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .is_some();
    if !has_episodes {
        return Ok(());
    }
    // Prefix match without LIKE, so `_` and `%` in a path are literal.
    conn.execute(
        "UPDATE episodes \
         SET local_path = ?2 || substr(local_path, length(?1) + 1) \
         WHERE local_path = ?1 \
            OR substr(local_path, 1, length(?1) + 1) = ?1 || '/'",
        params![from, to],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn path_prefix(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.trim_end_matches('/').to_string()
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ParsedEpisode, ParsedFeed};

    #[test]
    fn adds_image_url_when_an_older_database_has_no_column() {
        let dir = std::env::temp_dir().join(format!(
            "lytt-migrate-art-{}-{}",
            std::process::id(),
            unix_now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join(crate::paths::DB_FILE)).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE shows (
                    id INTEGER PRIMARY KEY,
                    title TEXT NOT NULL,
                    feed_url TEXT NOT NULL UNIQUE,
                    site_url TEXT NOT NULL DEFAULT '',
                    description TEXT NOT NULL DEFAULT '',
                    author TEXT NOT NULL DEFAULT '',
                    last_refresh INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE episodes (
                    id INTEGER PRIMARY KEY,
                    show_id INTEGER NOT NULL,
                    guid TEXT NOT NULL,
                    title TEXT NOT NULL,
                    description TEXT NOT NULL DEFAULT '',
                    audio_url TEXT NOT NULL DEFAULT '',
                    mime TEXT NOT NULL DEFAULT '',
                    duration_ms INTEGER,
                    published INTEGER NOT NULL DEFAULT 0,
                    played INTEGER NOT NULL DEFAULT 0,
                    position_ms INTEGER NOT NULL DEFAULT 0,
                    position_updated_at INTEGER NOT NULL DEFAULT 0,
                    local_path TEXT,
                    chapters_url TEXT NOT NULL DEFAULT '',
                    UNIQUE(show_id, guid)
                );
                ",
            )
            .unwrap();
        }
        let store = Store::open(&dir).unwrap();
        let show = store
            .subscribe_with_art(
                "https://example.com/legacy.xml",
                "Legacy",
                "https://example.com/art.jpg",
            )
            .unwrap();
        let saved = store.shows().unwrap().into_iter().next().unwrap();
        assert_eq!(saved.id, show);
        assert_eq!(saved.image_url, "https://example.com/art.jpg");
        let feed = ParsedFeed {
            title: "Legacy".into(),
            description: String::new(),
            site_url: String::new(),
            image_url: String::new(),
            author: String::new(),
            episodes: vec![ParsedEpisode {
                guid: "one".into(),
                title: "One".into(),
                description: String::new(),
                audio_url: "https://example.com/one.mp3".into(),
                mime: "audio/mpeg".into(),
                duration_ms: Some(1_000),
                published: 1,
                image_url: "https://example.com/ep.jpg".into(),
                chapters_url: String::new(),
                chapters: Vec::new(),
            }],
        };
        store.apply_feed(show, &feed).unwrap();
        let episode = store.episodes_for_show(show).unwrap().remove(0);
        assert_eq!(episode.image_url, "https://example.com/ep.jpg");
        assert_eq!(episode.show_image_url, "https://example.com/art.jpg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moves_a_podcast_gtk_library_and_rewrites_download_paths() {
        let base = std::env::temp_dir().join(format!(
            "lytt-migrate-{}-{}",
            std::process::id(),
            unix_now()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let legacy = base.join("podcast-gtk");
        let downloads = legacy.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let episode = downloads.join("ep.mp3");
        std::fs::write(&episode, b"audio").unwrap();
        let db_path = legacy.join(crate::paths::LEGACY_DB_FILE);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE episodes (
                    id INTEGER PRIMARY KEY,
                    local_path TEXT
                );",
            )
            .unwrap();
            let kept = episode.to_string_lossy().to_string();
            let other = base.join("unrelated").join("podcast-gtk").join("nope.mp3");
            conn.execute(
                "INSERT INTO episodes (id, local_path) VALUES (1, ?1), (2, ?2), (3, NULL)",
                params![kept, other.to_string_lossy().to_string()],
            )
            .unwrap();
        }
        // Sidecars are renamed with the database. Opening SQLite afterwards may
        // checkpoint a real WAL, so this checks the rename itself.
        std::fs::write(legacy.join("podcast-gtk.db-wal"), b"wal").unwrap();
        std::fs::write(legacy.join("podcast-gtk.db-shm"), b"shm").unwrap();
        let staging = base.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::rename(&legacy, &staging).unwrap();
        // Put the directory back under its legacy name after proving the rename
        // helper, then run the full move.
        rename_legacy_db(&staging).unwrap();
        assert!(staging.join("lytt.db").is_file());
        assert_eq!(std::fs::read(staging.join("lytt.db-wal")).unwrap(), b"wal");
        assert_eq!(std::fs::read(staging.join("lytt.db-shm")).unwrap(), b"shm");
        assert!(!staging.join("podcast-gtk.db").exists());
        std::fs::rename(staging.join("lytt.db"), staging.join("podcast-gtk.db")).unwrap();
        std::fs::rename(
            staging.join("lytt.db-wal"),
            staging.join("podcast-gtk.db-wal"),
        )
        .unwrap();
        std::fs::rename(
            staging.join("lytt.db-shm"),
            staging.join("podcast-gtk.db-shm"),
        )
        .unwrap();
        std::fs::rename(&staging, &legacy).unwrap();

        let new_dir = base.join("lytt");
        assert!(migrate_legacy_library(&new_dir, &legacy).unwrap());
        assert!(!legacy.exists());
        assert!(new_dir.join("lytt.db").is_file());
        assert!(!new_dir.join("podcast-gtk.db").exists());
        assert!(!new_dir.join("podcast-gtk.db-wal").exists());
        assert!(!new_dir.join("podcast-gtk.db-shm").exists());
        // A second call does not move anything and does not need the old directory.
        assert!(!migrate_legacy_library(&new_dir, &legacy).unwrap());

        let conn = Connection::open(new_dir.join("lytt.db")).unwrap();
        let moved: String = conn
            .query_row("SELECT local_path FROM episodes WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        let expected = new_dir.join("downloads").join("ep.mp3");
        assert_eq!(moved, expected.to_string_lossy());
        assert!(expected.is_file());
        let untouched: String = conn
            .query_row("SELECT local_path FROM episodes WHERE id = 2", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(untouched.contains("unrelated"));
        assert!(!untouched.contains("/lytt/"));
        let missing: Option<String> = conn
            .query_row("SELECT local_path FROM episodes WHERE id = 3", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(missing.is_none());

        let blocked = base.join("blocked");
        std::fs::create_dir_all(blocked.join("lytt")).unwrap();
        let still = blocked.join("podcast-gtk");
        std::fs::create_dir_all(&still).unwrap();
        std::fs::write(still.join("keep"), b"k").unwrap();
        assert!(!migrate_legacy_library(&blocked.join("lytt"), &still).unwrap());
        assert!(still.join("keep").is_file());

        let absent = base.join("no-such-legacy");
        let fresh = base.join("fresh-lytt");
        assert!(!migrate_legacy_library(&fresh, &absent).unwrap());
        assert!(!fresh.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn list_queries_use_the_startup_indexes() {
        let dir =
            std::env::temp_dir().join(format!("lytt-plan-{}-{}", std::process::id(), unix_now()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let show = store
            .subscribe("https://example.com/plan.xml", "Plan")
            .unwrap();
        let episodes = (0..5)
            .map(|index| ParsedEpisode {
                guid: format!("g{index}"),
                title: format!("Episode {index}"),
                description: String::new(),
                audio_url: format!("https://example.com/{index}.mp3"),
                mime: "audio/mpeg".into(),
                duration_ms: Some(3_600_000),
                published: 1_700_000_000 + index,
                image_url: String::new(),
                chapters_url: String::new(),
                chapters: Vec::new(),
            })
            .collect();
        store
            .apply_feed(
                show,
                &ParsedFeed {
                    title: "Plan".into(),
                    description: String::new(),
                    site_url: String::new(),
                    image_url: String::new(),
                    author: String::new(),
                    episodes,
                },
            )
            .unwrap();
        let eps = store.episodes_for_show(show).unwrap();
        store.save_position(eps[0].id, 600_000, false, 1.0).unwrap();
        store.queue_add(eps[1].id).unwrap();
        store
            .set_local_path(eps[2].id, Some("/tmp/lytt-plan.mp3"))
            .unwrap();
        store
            .replace_chapters(
                eps[2].id,
                &[crate::model::Chapter {
                    start_ms: 1_000,
                    title: "Intro".into(),
                    url: String::new(),
                }],
            )
            .unwrap();

        let (page, more) = store.new_list_limited(2).unwrap();
        assert_eq!(page.len(), 2);
        assert!(more);
        assert!(page.iter().all(|episode| episode.position_ms == 0));

        let show_plan = store
            .query_plan(
                "SELECT e.id FROM episodes e JOIN shows s ON s.id = e.show_id \
                 WHERE e.show_id = 1 ORDER BY e.published DESC, e.id DESC",
            )
            .unwrap();
        assert!(show_plan.contains("episodes_show_published"), "{show_plan}");
        let continue_plan = store
            .query_plan(
                "SELECT e.id FROM episodes e JOIN shows s ON s.id = e.show_id \
                 WHERE e.position_ms > 0 AND e.played = 0 \
                 ORDER BY e.position_updated_at DESC, e.id DESC",
            )
            .unwrap();
        assert!(
            continue_plan.contains("episodes_continue"),
            "{continue_plan}"
        );
        let new_plan = store
            .query_plan(
                "SELECT e.id FROM episodes e JOIN shows s ON s.id = e.show_id \
                 WHERE e.played = 0 AND e.position_ms = 0 \
                 ORDER BY e.published DESC, e.id DESC",
            )
            .unwrap();
        assert!(new_plan.contains("episodes_new"), "{new_plan}");
        let download_plan = store
            .query_plan(
                "SELECT e.id FROM episodes e JOIN shows s ON s.id = e.show_id \
                 WHERE e.local_path IS NOT NULL AND e.local_path != '' \
                 ORDER BY e.title COLLATE NOCASE",
            )
            .unwrap();
        assert!(
            download_plan.contains("episodes_local_path"),
            "{download_plan}"
        );
        let queue_plan = store
            .query_plan(
                "SELECT e.id FROM episodes e JOIN shows s ON s.id = e.show_id \
                 JOIN queue_items q ON q.episode_id = e.id \
                 ORDER BY q.sort_index, q.episode_id",
            )
            .unwrap();
        assert!(queue_plan.contains("queue_sort"), "{queue_plan}");
        let chapter_plan = store
            .query_plan("SELECT start_ms FROM chapters WHERE episode_id = 1 ORDER BY start_ms, id")
            .unwrap();
        assert!(chapter_plan.contains("chapters_episode"), "{chapter_plan}");

        // Indexes already exist, so this open does not create them again.
        let _again = Store::open(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn light_list_matches_full_episode_order() {
        let dir =
            std::env::temp_dir().join(format!("lytt-light-{}-{}", std::process::id(), unix_now()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let show = store
            .subscribe("https://example.com/light.xml", "Light")
            .unwrap();
        let notes = "<p>Hello &amp; welcome. &#160; Long notes.</p>".repeat(30);
        let episodes = (0..6)
            .map(|index| ParsedEpisode {
                guid: format!("g{index}"),
                title: format!("Episode {index}"),
                description: notes.clone(),
                audio_url: format!("https://example.com/{index}.mp3"),
                mime: "audio/mpeg".into(),
                duration_ms: Some(3_600_000),
                published: 1_700_000_000 + index,
                image_url: format!("https://example.com/{index}.jpg"),
                chapters_url: String::new(),
                chapters: Vec::new(),
            })
            .collect();
        store
            .apply_feed(
                show,
                &ParsedFeed {
                    title: "Light Show".into(),
                    description: "show notes".into(),
                    site_url: "https://example.com".into(),
                    image_url: "https://example.com/show.jpg".into(),
                    author: "Ada".into(),
                    episodes,
                },
            )
            .unwrap();
        let full = store.episodes_for_show(show).unwrap();
        let light = store.episodes_for_show_list(show).unwrap();
        assert_eq!(full.len(), 6);
        assert_eq!(store.episode_count(show).unwrap(), 6);
        assert!(store.episode_exists(full[0].id).unwrap());
        assert!(!store.episode_exists(full[0].id + 100_000).unwrap());
        assert_eq!(store.show(show).unwrap().unwrap().title, "Light Show");
        assert!(store.show(show + 50).unwrap().is_none());
        assert_eq!(
            full.iter().map(|episode| episode.id).collect::<Vec<_>>(),
            light.iter().map(|episode| episode.id).collect::<Vec<_>>()
        );
        for (episode, row) in full.iter().zip(&light) {
            assert_eq!(row, &EpisodeRef::from_episode(episode));
            assert!(episode.description.contains("welcome"));
        }
        // Newest first: the highest published value is index 5.
        assert_eq!(light[0].title, "Episode 5");
        assert_eq!(light[0].show_title, "Light Show");
        assert_eq!(light[0].show_image_url, "https://example.com/show.jpg");

        store
            .save_position(full[1].id, 600_000, false, 1.0)
            .unwrap();
        store
            .set_local_path(full[2].id, Some("/tmp/lytt-light.mp3"))
            .unwrap();
        let full_new = store.new_list().unwrap();
        let light_new = store.new_list_refs().unwrap();
        assert_eq!(ids_of(&full_new), ids_of_ref(&light_new));
        let full_continue = store.continue_list().unwrap();
        let light_continue = store.continue_list_refs().unwrap();
        assert_eq!(ids_of(&full_continue), ids_of_ref(&light_continue));
        assert_eq!(light_continue.len(), 1);
        let full_downloads = store.downloads().unwrap();
        let light_downloads = store.downloads_refs().unwrap();
        assert_eq!(ids_of(&full_downloads), ids_of_ref(&light_downloads));
        assert_eq!(
            light_downloads[0].local_path.as_deref(),
            Some("/tmp/lytt-light.mp3")
        );

        assert!(!EPISODE_LIST_SQL.to_lowercase().contains("description"));
        let plan = store
            .query_plan(&format!(
                "{EPISODE_LIST_SQL} WHERE e.show_id = {show} ORDER BY e.published DESC, e.id DESC"
            ))
            .unwrap();
        assert!(plan.contains("episodes_show_published"), "{plan}");
        let new_plan = store
            .query_plan(&format!("{EPISODE_LIST_SQL} {NEW_WHERE}"))
            .unwrap();
        assert!(new_plan.contains("episodes_new"), "{new_plan}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ids_of(episodes: &[Episode]) -> Vec<i64> {
        episodes.iter().map(|episode| episode.id).collect()
    }

    fn ids_of_ref(episodes: &[EpisodeRef]) -> Vec<i64> {
        episodes.iter().map(|episode| episode.id).collect()
    }

    fn store_with_show(tag: &str, count: i64) -> (Store, i64, Vec<Episode>) {
        let dir =
            std::env::temp_dir().join(format!("lytt-{tag}-{}-{}", std::process::id(), unix_now()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let show = store
            .subscribe(&format!("https://example.com/{tag}.xml"), tag)
            .unwrap();
        let episodes = (0..count)
            .map(|index| ParsedEpisode {
                guid: format!("g{index}"),
                title: format!("Episode {index}"),
                description: String::new(),
                audio_url: format!("https://example.com/{index}.mp3"),
                mime: "audio/mpeg".into(),
                duration_ms: Some(3_600_000),
                published: 1_700_000_000 + index,
                image_url: String::new(),
                chapters_url: String::new(),
                chapters: Vec::new(),
            })
            .collect();
        store
            .apply_feed(
                show,
                &ParsedFeed {
                    title: tag.into(),
                    description: String::new(),
                    site_url: String::new(),
                    image_url: String::new(),
                    author: String::new(),
                    episodes,
                },
            )
            .unwrap();
        let eps = store.episodes_for_show(show).unwrap();
        (store, show, eps)
    }

    #[test]
    fn first_sync_offers_earlier_progress_once() {
        let (store, show, eps) = store_with_show("sync-boot", 4);
        store.save_position(eps[0].id, 125_400, false, 1.0).unwrap();
        store.mark_played(eps[1].id, true).unwrap();
        // Nothing is queued while logged out.
        assert!(store.pending_actions().unwrap().is_empty());
        store
            .set_sync_account("https://cloud.example.com", "kristian")
            .unwrap();
        assert_eq!(store.queue_existing_progress().unwrap(), 2);
        let pending = store.pending_actions().unwrap();
        let in_progress = pending.iter().find(|a| a.episode_id == eps[0].id).unwrap();
        assert_eq!((in_progress.position, in_progress.total), (125, 3600));
        let at = store
            .episode_sync_rows()
            .unwrap()
            .into_iter()
            .find(|row| row.id == eps[0].id)
            .unwrap()
            .updated_at;
        assert!(at > 0);
        assert_eq!(in_progress.timestamp_unix, at);
        assert_eq!(
            in_progress.timestamp,
            crate::sync::format_action_timestamp(at)
        );
        let played = pending.iter().find(|a| a.episode_id == eps[1].id).unwrap();
        assert_eq!((played.position, played.total), (3600, 3600));
        assert_eq!(store.queue_existing_progress().unwrap(), 0);

        // Mark all played queues every newly played episode in one go.
        assert_eq!(store.mark_show_played(show).unwrap(), 3);
        let pending = store.pending_actions().unwrap();
        assert_eq!(pending.len(), 4);
        assert!(
            pending
                .iter()
                .all(|a| a.position == 3600 && a.total == 3600)
        );
    }

    #[test]
    fn reopening_an_episode_keeps_its_position_time() {
        let (store, _show, eps) = store_with_show("sync-reopen", 1);
        let id = eps[0].id;
        store.save_position(id, 60_000, false, 1.0).unwrap();
        let stamp = |store: &Store| {
            store
                .episode_sync_rows()
                .unwrap()
                .into_iter()
                .find(|row| row.id == id)
                .unwrap()
                .updated_at
        };
        let conn_set = |at: i64| {
            store
                .lock()
                .execute(
                    "UPDATE episodes SET position_updated_at = ?1 WHERE id = ?2",
                    params![at, id],
                )
                .unwrap();
        };
        conn_set(1_000);
        store.record(id, Transport::Play, false, 1.0).unwrap();
        assert_eq!(stamp(&store), 1_000, "a plain reopen is not a new position");
        store.save_position(id, 61_000, false, 1.0).unwrap();
        assert!(stamp(&store) > 1_000, "a moved position is new");
    }

    #[test]
    fn marking_played_resets_position_both_ways() {
        let (store, _, eps) = store_with_show("mark", 2);
        let id = eps[0].id;
        store.save_position(id, 600_000, false, 1.0).unwrap();
        store.mark_played(id, true).unwrap();
        let episode = store.episode(id).unwrap().unwrap();
        assert!(episode.played);
        assert_eq!(episode.position_ms, 0);
        store.save_position(id, 60_000, false, 1.0).unwrap();
        store.mark_played(id, false).unwrap();
        let episode = store.episode(id).unwrap().unwrap();
        assert!(!episode.played);
        assert_eq!(episode.position_ms, 0);
    }

    #[test]
    fn mark_show_played_counts_only_unplayed() {
        let (store, show, eps) = store_with_show("markall", 3);
        store.mark_played(eps[0].id, true).unwrap();
        store.save_position(eps[1].id, 90_000, false, 1.0).unwrap();
        assert_eq!(store.mark_show_played(show).unwrap(), 2);
        assert_eq!(store.mark_show_played(show).unwrap(), 0);
        for episode in store.episodes_for_show(show).unwrap() {
            assert!(episode.played);
            assert_eq!(episode.position_ms, 0);
        }
    }

    #[test]
    fn stale_shows_and_show_downloads() {
        let (store, show, eps) = store_with_show("stale", 2);
        // Just refreshed by apply_feed.
        assert!(store.shows_needing_refresh(1800).unwrap().is_empty());
        assert_eq!(store.shows_needing_refresh(0).unwrap().len(), 1);
        assert_eq!(store.shows_needing_refresh(0).unwrap()[0].id, show);
        assert!(store.downloads_for_show(show).unwrap().is_empty());
        store
            .set_local_path(eps[1].id, Some("/tmp/lytt-stale.mp3"))
            .unwrap();
        assert_eq!(
            store.downloads_for_show(show).unwrap(),
            vec![(eps[1].id, "/tmp/lytt-stale.mp3".to_string())]
        );
    }

    fn search_fixture() -> (std::path::PathBuf, Store, i64, i64) {
        let dir = std::env::temp_dir().join(format!(
            "lytt-search-{}-{}-{:?}",
            std::process::id(),
            unix_now(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let show = store
            .subscribe("https://example.com/search.xml", "Search")
            .unwrap();
        let other = store
            .subscribe("https://example.com/other.xml", "Other")
            .unwrap();
        let ep = |guid: &str, title: &str, description: &str, published: i64| ParsedEpisode {
            guid: guid.into(),
            title: title.into(),
            description: description.into(),
            audio_url: format!("https://example.com/{guid}.mp3"),
            mime: "audio/mpeg".into(),
            duration_ms: Some(1_800_000),
            published,
            image_url: String::new(),
            chapters_url: String::new(),
            chapters: Vec::new(),
        };
        let feed = |title: &str, episodes: Vec<ParsedEpisode>| ParsedFeed {
            title: title.into(),
            description: String::new(),
            site_url: String::new(),
            image_url: String::new(),
            author: String::new(),
            episodes,
        };
        store
            .apply_feed(
                show,
                &feed(
                    "Search",
                    vec![
                        ep("a", "Interview with Ada", "<p>A talk about engines.</p>", 50),
                        ep(
                            "b",
                            "Blue Monday",
                            "<div class=\"notes\"><p>Guests talk about <a href=\"https://span.example/x\">rain</a> &amp; snow in Troms&oslash;.</p></div>",
                            40,
                        ),
                        ep("c", "Vær og vind", "<p>Om bl&aring;bær og ØL.</p>", 30),
                        ep("d", "Plain", "Nothing special here", 20),
                        ep("e", "Ocean story", "<p>Whales and <b>deep</b> water.</p>", 10),
                    ],
                ),
            )
            .unwrap();
        store
            .apply_feed(
                other,
                &feed(
                    "Other",
                    vec![ep("x", "Interview elsewhere", "<p>rain</p>", 60)],
                ),
            )
            .unwrap();
        (dir, store, show, other)
    }

    fn search_titles(episodes: &[EpisodeRef]) -> Vec<String> {
        episodes.iter().map(|e| e.title.clone()).collect()
    }

    #[test]
    fn search_matches_titles_and_descriptions() {
        let (dir, store, show, _) = search_fixture();
        let found = store.search_episodes_for_show(show, "interview").unwrap();
        assert_eq!(search_titles(&found), vec!["Interview with Ada"]);
        // Case-insensitive, and the description is searched too.
        let found = store.search_episodes_for_show(show, "WHALES").unwrap();
        assert_eq!(search_titles(&found), vec!["Ocean story"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_ignores_html_tags_and_attributes() {
        let (dir, store, show, _) = search_fixture();
        for query in ["div", "href", "span.example", "<p>", "class"] {
            let found = store.search_episodes_for_show(show, query).unwrap();
            assert!(found.is_empty(), "{query}: {:?}", search_titles(&found));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_decodes_html_entities() {
        let (dir, store, show, _) = search_fixture();
        let found = store.search_episodes_for_show(show, "tromsø").unwrap();
        assert_eq!(search_titles(&found), vec!["Blue Monday"]);
        let found = store.search_episodes_for_show(show, "rain &").unwrap();
        assert_eq!(search_titles(&found), vec!["Blue Monday"]);
        let found = store.search_episodes_for_show(show, "blåbær").unwrap();
        assert_eq!(search_titles(&found), vec!["Vær og vind"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_requires_every_word_across_title_and_description() {
        let (dir, store, show, _) = search_fixture();
        // "blue" is in the title, "snow" only in the description.
        let found = store
            .search_episodes_for_show(show, "  Snow   BLUE ")
            .unwrap();
        assert_eq!(search_titles(&found), vec!["Blue Monday"]);
        let found = store.search_episodes_for_show(show, "blue whales").unwrap();
        assert!(found.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_is_case_insensitive_for_norwegian_letters() {
        let (dir, store, show, _) = search_fixture();
        let found = store.search_episodes_for_show(show, "VÆR").unwrap();
        assert_eq!(search_titles(&found), vec!["Vær og vind"]);
        let found = store.search_episodes_for_show(show, "øl").unwrap();
        assert_eq!(search_titles(&found), vec!["Vær og vind"]);
        let found = store.search_episodes_for_show(show, "BLÅBÆR").unwrap();
        assert_eq!(search_titles(&found), vec!["Vær og vind"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_without_matches_is_empty_and_blank_query_is_the_full_list() {
        let (dir, store, show, _) = search_fixture();
        assert!(
            store
                .search_episodes_for_show(show, "zzzz-no-such-word")
                .unwrap()
                .is_empty()
        );
        let all = store.episodes_for_show_list(show).unwrap();
        assert_eq!(all.len(), 5);
        assert_eq!(store.search_episodes_for_show(show, "   ").unwrap(), all);
        assert_eq!(store.search_episodes_for_show(show, "").unwrap(), all);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_stays_inside_one_show_and_keeps_newest_first() {
        let (dir, store, show, other) = search_fixture();
        let found = store.search_episodes_for_show(show, "rain").unwrap();
        assert_eq!(search_titles(&found), vec!["Blue Monday"]);
        let found = store.search_episodes_for_show(other, "interview").unwrap();
        assert_eq!(search_titles(&found), vec!["Interview elsewhere"]);
        // "e" hits several episodes; they must come newest first.
        let found = store.search_episodes_for_show(show, "e").unwrap();
        let all = store.episodes_for_show_list(show).unwrap();
        let expected: Vec<i64> = all
            .iter()
            .filter(|e| found.iter().any(|f| f.id == e.id))
            .map(|e| e.id)
            .collect();
        assert_eq!(found.iter().map(|e| e.id).collect::<Vec<_>>(), expected);
        assert!(found.len() >= 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn duration_feed(guid: &str, audio: &str, duration_ms: Option<i64>) -> ParsedFeed {
        ParsedFeed {
            title: "Durations".into(),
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

    fn temp_store(name: &str) -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!(
            "lytt-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        (dir, store)
    }

    #[test]
    fn measured_duration_replaces_a_short_feed_duration_and_survives_refresh() {
        let (dir, store) = temp_store("measured-duration");
        let show = store
            .subscribe("https://example.com/d.xml", "Durations")
            .unwrap();
        let feed = duration_feed("d1", "https://example.com/d1.mp3", Some(2_400_000));
        store.apply_feed(show, &feed).unwrap();
        let id = store.episodes_for_show(show).unwrap()[0].id;
        // GStreamer measures 60 min where the feed said 40.
        assert!(store.set_duration(id, 3_600_000).unwrap());
        assert_eq!(
            store.episode(id).unwrap().unwrap().duration_ms,
            Some(3_600_000)
        );
        // Same value again: nothing changes.
        assert!(!store.set_duration(id, 3_600_000).unwrap());
        assert!(!store.set_duration(id, 0).unwrap());
        // A feed refresh with the short value keeps the measured one.
        store.apply_feed(show, &feed).unwrap();
        assert_eq!(
            store.episode(id).unwrap().unwrap().duration_ms,
            Some(3_600_000)
        );
        // A replaced audio file takes the new feed duration.
        let replaced = duration_feed("d1", "https://example.com/d1-v2.mp3", Some(2_500_000));
        store.apply_feed(show, &replaced).unwrap();
        assert_eq!(
            store.episode(id).unwrap().unwrap().duration_ms,
            Some(2_500_000)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn feed_refresh_still_updates_an_unmeasured_duration() {
        let (dir, store) = temp_store("feed-duration");
        let show = store
            .subscribe("https://example.com/d.xml", "Durations")
            .unwrap();
        store
            .apply_feed(
                show,
                &duration_feed("d1", "https://example.com/d1.mp3", Some(2_400_000)),
            )
            .unwrap();
        let id = store.episodes_for_show(show).unwrap()[0].id;
        store
            .apply_feed(
                show,
                &duration_feed("d1", "https://example.com/d1.mp3", Some(2_460_000)),
            )
            .unwrap();
        assert_eq!(
            store.episode(id).unwrap().unwrap().duration_ms,
            Some(2_460_000)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn position_past_a_short_feed_duration_survives_save_and_reopen() {
        let (dir, store) = temp_store("short-duration-position");
        let show = store
            .subscribe("https://example.com/d.xml", "Durations")
            .unwrap();
        store
            .apply_feed(
                show,
                &duration_feed("d1", "https://example.com/d1.mp3", Some(2_400_000)),
            )
            .unwrap();
        let id = store.episodes_for_show(show).unwrap()[0].id;
        // 50 minutes in, while the feed says 40.
        store.save_position(id, 3_000_000, false, 1.0).unwrap();
        assert_eq!(store.episode(id).unwrap().unwrap().position_ms, 3_000_000);
        assert_eq!(store.now_playing().unwrap().position_ms, 3_000_000);
        drop(store);
        let store = Store::open(&dir).unwrap();
        let saved = store.episode(id).unwrap().unwrap();
        assert_eq!(saved.position_ms, 3_000_000);
        assert_eq!(
            playback::resume_position(saved.position_ms, saved.duration_ms, saved.played),
            3_000_000
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pause_near_the_end_keeps_the_position_across_reopen() {
        let (dir, store) = temp_store("pause-near-end");
        let show = store
            .subscribe("https://example.com/d.xml", "Durations")
            .unwrap();
        store
            .apply_feed(
                show,
                &duration_feed("d1", "https://example.com/d1.mp3", Some(3_600_000)),
            )
            .unwrap();
        let id = store.episodes_for_show(show).unwrap()[0].id;
        // Periodic save 15 s before the end marks it played but keeps the position.
        assert!(store.save_position(id, 3_585_000, false, 1.0).unwrap());
        store.record(id, Transport::Pause, false, 1.0).unwrap();
        drop(store);
        let store = Store::open(&dir).unwrap();
        let saved = store.episode(id).unwrap().unwrap();
        assert!(saved.played);
        assert_eq!(saved.position_ms, 3_585_000);
        assert_eq!(store.now_playing().unwrap().episode_id, Some(id));
        assert_eq!(
            playback::resume_position(saved.position_ms, saved.duration_ms, saved.played),
            3_585_000
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn end_of_stream_stores_zero_so_the_next_start_is_from_the_top() {
        let (dir, store) = temp_store("eos-zero");
        let show = store
            .subscribe("https://example.com/d.xml", "Durations")
            .unwrap();
        store
            .apply_feed(
                show,
                &duration_feed("d1", "https://example.com/d1.mp3", Some(3_600_000)),
            )
            .unwrap();
        let id = store.episodes_for_show(show).unwrap()[0].id;
        store.save_position(id, 3_585_000, false, 1.0).unwrap();
        store.record(id, Transport::End, false, 1.0).unwrap();
        let saved = store.episode(id).unwrap().unwrap();
        assert!(saved.played);
        assert_eq!(saved.position_ms, 0);
        assert_eq!(store.now_playing().unwrap().position_ms, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn periodic_saves_move_the_position_forward_while_playing() {
        let (dir, store) = temp_store("periodic-save");
        let show = store
            .subscribe("https://example.com/d.xml", "Durations")
            .unwrap();
        store
            .apply_feed(
                show,
                &duration_feed("d1", "https://example.com/d1.mp3", Some(3_600_000)),
            )
            .unwrap();
        let id = store.episodes_for_show(show).unwrap()[0].id;
        // Simulated 5 s flushes over 25 minutes, as during background playback.
        for step in 1..=300 {
            store.save_position(id, step * 5_000, false, 1.0).unwrap();
        }
        drop(store);
        // Killed without a clean shutdown: the last flush is what is restored.
        let store = Store::open(&dir).unwrap();
        assert_eq!(store.episode(id).unwrap().unwrap().position_ms, 1_500_000);
        assert_eq!(store.now_playing().unwrap().position_ms, 1_500_000);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
