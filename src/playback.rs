// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure playback rules. Nothing here touches GTK, GStreamer or SQLite, so the
//! played-threshold and queue-advance behaviour can be tested on their own.
//!
//! An episode is played at 95% of its duration or when 30 seconds remain,
//! whichever comes first. Pressing play (position still zero, or a transport
//! action that only starts audio) never marks it played. Episodes shorter
//! than 30 seconds use the 95% mark only, because "30 seconds left" would
//! otherwise be true at the first instant.

pub const SKIP_BACK_DEFAULT_MS: i64 = 10_000;
pub const SKIP_FORWARD_DEFAULT_MS: i64 = 30_000;
pub const PLAYED_FRACTION: f64 = 0.95;
pub const PLAYED_REMAINING_MS: i64 = 30_000;
/// How often the UI writes the playhead while audio is moving.
pub const POSITION_FLUSH_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a paused pipeline may keep the audio device. After this the
/// device is released and the next play opens the URI again.
pub const PAUSED_SINK_RELEASE: std::time::Duration = std::time::Duration::from_secs(5 * 60);
pub const MIN_SPEED: f64 = 0.5;
pub const MAX_SPEED: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Play was pressed. This must not mark the episode played.
    Play,
    Pause,
    Stop,
    Seek(i64),
    Skip(i64),
    /// A periodic position sample while audio is running.
    Tick(i64),
    End,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Playhead {
    pub position_ms: i64,
    pub duration_ms: Option<i64>,
    pub played: bool,
    pub speed: f64,
}

impl Default for Playhead {
    fn default() -> Self {
        Self {
            position_ms: 0,
            duration_ms: None,
            played: false,
            speed: 1.0,
        }
    }
}

pub fn clamp_speed(speed: f64) -> f64 {
    if !speed.is_finite() {
        return 1.0;
    }
    speed.clamp(MIN_SPEED, MAX_SPEED)
}

pub fn should_mark_played(position_ms: i64, duration_ms: Option<i64>) -> bool {
    let Some(duration) = duration_ms else {
        return false;
    };
    if duration <= 0 || position_ms <= 0 {
        return false;
    }
    let at_fraction = (position_ms as f64) >= (duration as f64) * PLAYED_FRACTION;
    let remaining = duration.saturating_sub(position_ms);
    let at_tail = duration > PLAYED_REMAINING_MS && remaining <= PLAYED_REMAINING_MS;
    at_fraction || at_tail
}

/// Where to start an episode that is being loaded. The saved position is
/// kept, also when the episode is marked played near the end (95% or the
/// last 30 s) and the listener paused there: play then continues from the
/// pause. Only an episode that really reached its end starts again from 0.
/// The end of the stream stores position 0 (`Transport::End`); rows written
/// by older versions kept the duration as the position, so a played episode
/// whose position is exactly its duration also counts as finished.
pub fn resume_position(position_ms: i64, duration_ms: Option<i64>, played: bool) -> i64 {
    let position = position_ms.max(0);
    if played
        && let Some(duration) = duration_ms
        && duration > 0
        && position == duration
    {
        return 0;
    }
    position
}

/// Duration to show and to compare the position with. Never shorter than
/// the position, so elapsed time cannot be longer than the total.
pub fn effective_duration(duration_ms: Option<i64>, position_ms: i64) -> Option<i64> {
    match duration_ms {
        Some(duration) if duration > 0 => Some(duration.max(position_ms)),
        _ => None,
    }
}

/// MPRIS Next / Previous (steering wheel, headset) as AntennaPod does it by
/// default: skip inside the episode, never switch episodes. Returns the
/// relative jump in milliseconds.
pub fn steering_skip_ms(next: bool, skip_back_ms: i64, skip_forward_ms: i64) -> i64 {
    if next {
        skip_forward_ms.max(0)
    } else {
        -skip_back_ms.max(0)
    }
}

/// How long the app stays alive paused with its window hidden, so the lock
/// screen, the car or a headset can still resume it.
pub const HIDDEN_PAUSED_EXIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Whether a hidden, paused app has waited long enough to exit.
pub fn hidden_idle_exit(paused_for: std::time::Duration) -> bool {
    paused_for >= HIDDEN_PAUSED_EXIT
}

/// A stored position is never cut down to the stored duration. The duration
/// often comes from the feed (`itunes:duration`), and feeds are often shorter
/// than the audio (dynamic ads, VBR MP3, a replaced file). Cutting the
/// position to that value froze the saved position at the feed length, and a
/// later start then saw "at the end" and began again from 0.
pub fn clamp_position(position_ms: i64, _duration_ms: Option<i64>) -> i64 {
    position_ms.max(0)
}

/// Apply a transport action. `Play` leaves `played` untouched.
pub fn apply_transport(head: Playhead, action: Transport) -> Playhead {
    let mut next = head;
    next.speed = clamp_speed(next.speed);
    match action {
        Transport::Play | Transport::Pause | Transport::Stop => {}
        Transport::Seek(ms) | Transport::Tick(ms) => {
            next.position_ms = clamp_position(ms, head.duration_ms);
        }
        Transport::Skip(delta) => {
            next.position_ms =
                clamp_position(head.position_ms.saturating_add(delta), head.duration_ms);
        }
        Transport::End => {
            // Finished. Position 0 means the next start begins at the top.
            // A pause near the end keeps its position, so the two cases stay
            // apart.
            next.position_ms = 0;
            next.played = true;
        }
    }
    if !matches!(action, Transport::Play | Transport::Pause | Transport::Stop)
        && should_mark_played(next.position_ms, next.duration_ms)
    {
        next.played = true;
    }
    next
}

/// Next queue item after `current` finishes.
/// `queue` is the order before `current` is removed.
/// Playback that did not start from the queue does not auto-advance.
/// A sleep timer set to "end of episode" also stops here.
pub fn next_after_eos(
    queue: &[i64],
    current: i64,
    from_queue: bool,
    sleep_at_end: bool,
) -> Option<i64> {
    if sleep_at_end || !from_queue {
        return None;
    }
    let index = queue.iter().position(|id| *id == current)?;
    queue.get(index + 1).copied()
}

pub fn playback_status_name(playing: bool, has_media: bool) -> &'static str {
    if !has_media {
        "Stopped"
    } else if playing {
        "Playing"
    } else {
        "Paused"
    }
}

/// Suspend inhibit is held only while sound is actually moving. Buffering
/// leaves the pipeline in Playing but produces nothing, so the phone may sleep.
/// Downloads never call this.
pub fn should_inhibit(user_playing: bool, buffering: bool) -> bool {
    user_playing && !buffering
}

/// Audio device, independent of GStreamer. `Released` means the pipeline is
/// NULL and a resume has to open the URI and seek to the saved position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sink {
    Released,
    Paused,
    Playing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkEvent {
    Load,
    Play,
    Pause,
    /// Time spent continuously paused.
    PausedFor(std::time::Duration),
    Stop,
    End,
}

pub fn step_sink(state: Sink, event: SinkEvent) -> Sink {
    match event {
        SinkEvent::Stop | SinkEvent::End => Sink::Released,
        SinkEvent::Load => Sink::Paused,
        SinkEvent::Play => Sink::Playing,
        SinkEvent::Pause => match state {
            Sink::Released => Sink::Released,
            Sink::Paused | Sink::Playing => Sink::Paused,
        },
        SinkEvent::PausedFor(waited) => match state {
            Sink::Paused if waited >= PAUSED_SINK_RELEASE => Sink::Released,
            other => other,
        },
    }
}

/// A released device has no pipeline. Resuming seeks only after `open`.
pub fn resume_reopens(state: Sink) -> bool {
    matches!(state, Sink::Released)
}

/// Queue order after dropping `dragged` onto `onto`: dragging down lands
/// after the target, dragging up lands before it.
pub fn move_in_order(ids: &[i64], dragged: i64, onto: i64) -> Vec<i64> {
    let mut out = ids.to_vec();
    let (Some(from), Some(to)) = (
        ids.iter().position(|id| *id == dragged),
        ids.iter().position(|id| *id == onto),
    ) else {
        return out;
    };
    let item = out.remove(from);
    out.insert(to, item);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_press_does_not_mark_played() {
        let started = Playhead {
            position_ms: 0,
            duration_ms: Some(1_200_000),
            played: false,
            speed: 1.0,
        };
        let after = apply_transport(started, Transport::Play);
        assert!(!after.played);
        assert_eq!(after.position_ms, 0);
    }

    #[test]
    fn long_episode_marks_at_95_percent_before_the_30_second_tail() {
        // 20 minutes. 95% is 19:00 (60s left). 30s left is later.
        let duration = Some(1_200_000);
        assert!(!should_mark_played(0, duration));
        assert!(!should_mark_played(1_139_999, duration));
        assert!(should_mark_played(1_140_000, duration));
        let head = Playhead {
            position_ms: 0,
            duration_ms: duration,
            played: false,
            speed: 1.0,
        };
        assert!(!apply_transport(head, Transport::Tick(60_000)).played);
        assert!(apply_transport(head, Transport::Tick(1_140_000)).played);
    }

    #[test]
    fn shortish_episode_marks_when_30_seconds_remain() {
        // 5 minutes. 30s left is at 4:30. 95% is 4:45, so the tail wins.
        let duration = Some(300_000);
        assert!(!should_mark_played(269_999, duration));
        assert!(should_mark_played(270_000, duration));
    }

    #[test]
    fn episode_shorter_than_30_seconds_uses_only_95_percent() {
        let duration = Some(20_000);
        assert!(!should_mark_played(0, duration));
        assert!(!should_mark_played(1_000, duration));
        assert!(!should_mark_played(18_999, duration));
        assert!(should_mark_played(19_000, duration));
    }

    #[test]
    fn unknown_duration_is_not_marked_until_the_end() {
        let head = Playhead {
            position_ms: 50_000,
            duration_ms: None,
            played: false,
            speed: 1.0,
        };
        assert!(!apply_transport(head, Transport::Tick(50_000)).played);
        assert!(apply_transport(head, Transport::End).played);
    }

    #[test]
    fn queue_advances_only_when_this_item_was_started_from_the_queue() {
        let queue = [1, 2, 3];
        assert_eq!(next_after_eos(&queue, 2, true, false), Some(3));
        assert_eq!(next_after_eos(&queue, 3, true, false), None);
        assert_eq!(next_after_eos(&queue, 2, false, false), None);
        assert_eq!(next_after_eos(&queue, 1, true, true), None);
        assert_eq!(next_after_eos(&queue, 9, true, false), None);
    }

    #[test]
    fn skip_stays_inside_the_episode() {
        let head = Playhead {
            position_ms: 5_000,
            duration_ms: Some(20_000),
            played: false,
            speed: 1.0,
        };
        let back = apply_transport(head, Transport::Skip(-10_000));
        assert_eq!(back.position_ms, 0);
        assert!(!back.played);
        // Not cut to the duration: the stored duration may be a short feed value.
        let forward = apply_transport(head, Transport::Skip(30_000));
        assert_eq!(forward.position_ms, 35_000);
    }

    #[test]
    fn speed_is_clamped() {
        assert_eq!(clamp_speed(0.1), 0.5);
        assert_eq!(clamp_speed(1.25), 1.25);
        assert_eq!(clamp_speed(4.0), 2.0);
        assert_eq!(clamp_speed(f64::NAN), 1.0);
    }

    #[test]
    fn finished_or_played_episode_starts_from_zero() {
        let hour = Some(3_600_000);
        // Played by hand: marking played resets the position to 0.
        assert_eq!(resume_position(0, hour, true), 0);
        // Finished at the end of the stream: older versions stored the duration.
        assert_eq!(resume_position(3_600_000, hour, true), 0);
        assert_eq!(resume_position(-5, None, false), 0);
    }

    #[test]
    fn paused_near_the_end_resumes_there() {
        let hour = Some(3_600_000);
        // Marked played automatically in the last 30 s, paused there.
        assert_eq!(resume_position(3_590_000, hour, true), 3_590_000);
        assert_eq!(resume_position(3_590_000, hour, false), 3_590_000);
        // Past 95 %.
        assert_eq!(resume_position(3_430_000, hour, true), 3_430_000);
        // Played flag mid-episode (marked played elsewhere, then moved back).
        assert_eq!(resume_position(600_000, hour, true), 600_000);
        // Ordinary resume keeps the position.
        assert_eq!(resume_position(600_000, hour, false), 600_000);
        // Unknown duration keeps it too.
        assert_eq!(resume_position(600_000, None, false), 600_000);
    }

    #[test]
    fn position_past_a_short_feed_duration_is_kept() {
        // Feed says 40 min, audio is 60 min. 50 min in must survive a save
        // and a restart.
        let feed = Some(2_400_000);
        let head = Playhead {
            position_ms: 0,
            duration_ms: feed,
            played: false,
            speed: 1.0,
        };
        let saved = apply_transport(head, Transport::Tick(3_000_000));
        assert_eq!(saved.position_ms, 3_000_000);
        assert_eq!(clamp_position(3_000_000, feed), 3_000_000);
        assert_eq!(resume_position(3_000_000, feed, saved.played), 3_000_000);
        // Exactly at the feed length and played: indistinguishable from an old
        // finished row, which stored the duration. Starts from 0.
        assert_eq!(resume_position(2_400_000, feed, true), 0);
        assert_eq!(resume_position(2_400_001, feed, true), 2_400_001);
        let seek = apply_transport(head, Transport::Seek(3_100_000));
        assert_eq!(seek.position_ms, 3_100_000);
    }

    #[test]
    fn end_of_stream_resets_the_position_for_the_next_start() {
        let head = Playhead {
            position_ms: 3_590_000,
            duration_ms: Some(3_600_000),
            played: true,
            speed: 1.0,
        };
        let end = apply_transport(head, Transport::End);
        assert!(end.played);
        assert_eq!(end.position_ms, 0);
        assert_eq!(
            resume_position(end.position_ms, end.duration_ms, end.played),
            0
        );
    }

    #[test]
    fn auto_mark_played_keeps_the_position() {
        let head = Playhead {
            position_ms: 0,
            duration_ms: Some(3_600_000),
            played: false,
            speed: 1.0,
        };
        let near_end = apply_transport(head, Transport::Tick(3_585_000));
        assert!(near_end.played);
        assert_eq!(near_end.position_ms, 3_585_000);
        let paused = apply_transport(near_end, Transport::Pause);
        assert_eq!(paused.position_ms, 3_585_000);
        let played_again = apply_transport(paused, Transport::Play);
        assert_eq!(played_again.position_ms, 3_585_000);
    }

    #[test]
    fn shown_duration_is_never_shorter_than_the_position() {
        assert_eq!(
            effective_duration(Some(2_400_000), 3_000_000),
            Some(3_000_000)
        );
        assert_eq!(
            effective_duration(Some(3_600_000), 3_000_000),
            Some(3_600_000)
        );
        assert_eq!(effective_duration(Some(0), 3_000_000), None);
        assert_eq!(effective_duration(None, 3_000_000), None);
    }

    #[test]
    fn steering_buttons_skip_inside_the_episode() {
        assert_eq!(steering_skip_ms(true, 10_000, 30_000), 30_000);
        assert_eq!(steering_skip_ms(false, 10_000, 30_000), -10_000);
        assert_eq!(steering_skip_ms(false, 15_000, 45_000), -15_000);
        assert_eq!(steering_skip_ms(true, -1, -1), 0);
    }

    #[test]
    fn hidden_paused_app_waits_thirty_minutes() {
        use std::time::Duration;
        assert!(!hidden_idle_exit(Duration::from_secs(0)));
        assert!(!hidden_idle_exit(Duration::from_secs(29 * 60 + 59)));
        assert!(hidden_idle_exit(Duration::from_secs(30 * 60)));
    }

    #[test]
    fn paused_sink_releases_after_five_minutes_and_resume_reopens() {
        use std::time::Duration;
        assert_eq!(step_sink(Sink::Released, SinkEvent::Load), Sink::Paused);
        assert_eq!(step_sink(Sink::Paused, SinkEvent::Play), Sink::Playing);
        assert_eq!(step_sink(Sink::Playing, SinkEvent::Pause), Sink::Paused);
        assert_eq!(
            step_sink(
                Sink::Paused,
                SinkEvent::PausedFor(Duration::from_secs(5 * 60 - 1))
            ),
            Sink::Paused
        );
        assert_eq!(
            step_sink(Sink::Paused, SinkEvent::PausedFor(PAUSED_SINK_RELEASE)),
            Sink::Released
        );
        // Playing or already released ignores the pause clock.
        assert_eq!(
            step_sink(
                Sink::Playing,
                SinkEvent::PausedFor(Duration::from_secs(10 * 60))
            ),
            Sink::Playing
        );
        assert_eq!(
            step_sink(Sink::Released, SinkEvent::PausedFor(PAUSED_SINK_RELEASE)),
            Sink::Released
        );
        assert_eq!(step_sink(Sink::Released, SinkEvent::Pause), Sink::Released);
        assert_eq!(step_sink(Sink::Playing, SinkEvent::Stop), Sink::Released);
        assert_eq!(step_sink(Sink::Paused, SinkEvent::End), Sink::Released);
        assert_eq!(step_sink(Sink::Released, SinkEvent::Play), Sink::Playing);
        assert!(resume_reopens(Sink::Released));
        assert!(!resume_reopens(Sink::Paused));
        assert!(!resume_reopens(Sink::Playing));
    }

    #[test]
    fn inhibit_only_while_sound_is_moving() {
        assert!(should_inhibit(true, false));
        assert!(!should_inhibit(true, true));
        assert!(!should_inhibit(false, false));
        assert!(!should_inhibit(false, true));
    }

    #[test]
    fn drop_reorders_queue() {
        let ids = [1, 2, 3, 4];
        assert_eq!(move_in_order(&ids, 1, 3), vec![2, 3, 1, 4]);
        assert_eq!(move_in_order(&ids, 4, 2), vec![1, 4, 2, 3]);
        assert_eq!(move_in_order(&ids, 2, 2), vec![1, 2, 3, 4]);
        assert_eq!(move_in_order(&ids, 9, 2), vec![1, 2, 3, 4]);
    }
}
