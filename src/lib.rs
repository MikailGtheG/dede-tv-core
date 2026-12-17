//! Dede TV virtual channels: deterministic schedule, no background transcoding.
//! Not a media player or network-facing server.
pub mod kodi;
pub mod media;
pub mod picker;
pub mod remote;
pub mod transport;
pub mod tv;
use rand::{seq::SliceRandom, Rng};
use rand_chacha::{rand_core::SeedableRng, ChaCha8Rng};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Video {
    pub path: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Slot {
    pub path: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Ad breaks of a channel: after every `interval_ms` of a film one spot,
/// picked at random by weight (1-10). The pick depends on the film and the
/// break only, so a cycle keeps its length and the schedule stays exact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdPlan {
    pub interval_ms: u64,
    pub spots: Vec<Spot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Spot {
    pub path: String,
    pub duration_ms: u64,
    pub weight: u8,
}

pub const MIN_AD_INTERVAL_MS: u64 = 60_000;
pub const MAX_AD_INTERVAL_MS: u64 = 6 * 3_600_000;
pub const MAX_SPOT_MS: u64 = 10 * 60_000;
pub const MAX_SPOTS: usize = 200;
/// No break in a film's last two minutes.
pub const AD_TAIL_MS: u64 = 120_000;
/// Breaks per film at most (a week of film at the shortest interval).
pub const MAX_BREAKS: u64 = 10_080;

/// Upper bound for one EPG query, independent of the requested window.
pub const MAX_SCHEDULE_SLOTS: usize = 5000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playback {
    pub path: String,
    pub position_ms: u64,
    pub next_transition_ms: u64,
    /// An ad spot plays.
    pub ad: bool,
    /// The film part ends at `next_transition_ms` before its file does:
    /// the player has to stop it there for the break.
    pub interrupt: bool,
}

#[derive(Debug)]
pub enum ScheduleError {
    InvalidChannel,
    InvalidPlaylist,
    NotFound,
    Database(rusqlite::Error),
    Serialization(serde_json::Error),
}
impl From<rusqlite::Error> for ScheduleError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}
impl From<serde_json::Error> for ScheduleError {
    fn from(error: serde_json::Error) -> Self {
        Self::Serialization(error)
    }
}
pub type Result<T> = std::result::Result<T, ScheduleError>;

fn valid_resume_channel(channel: &str) -> bool {
    let valid = if let Some(id) = channel.strip_prefix("pvr:") {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && id.parse::<u32>().is_ok_and(|n| n > 0)
    } else {
        let name = channel.strip_prefix("virtual:").unwrap_or(channel);
        !name.trim().is_empty()
            && name.len() <= 92
            && !name.starts_with("pvr:")
            && !name.starts_with("virtual:")
            && !name.chars().any(|c| {
                c.is_control()
                    || matches!(
                        c,
                        '\u{202a}'..='\u{202e}'
                            | '\u{2066}'..='\u{2069}'
                            | '\u{200e}'
                            | '\u{200f}'
                            | '\u{061c}'
                            | '\u{00ad}'
                            | '\u{200b}'..='\u{200d}'
                            | '\u{2060}'
                            | '\u{feff}'
                    )
            })
    };
    valid && channel.len() <= 100
}

pub struct VirtualChannels {
    db: Connection,
}

impl VirtualChannels {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS channels (
                name TEXT PRIMARY KEY,
                playlist TEXT NOT NULL,
                cycle_start_ms INTEGER NOT NULL,
                shuffle_seed INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )?;
        let has_ads: bool = db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('channels') WHERE name='ads'",
            [],
            |row| row.get::<_, i64>(0),
        )? > 0;
        if !has_ads {
            db.execute("ALTER TABLE channels ADD COLUMN ads TEXT", [])?;
        }
        Ok(Self { db })
    }

    /// Persist the selected live channel so startup can resume it.
    /// Values are logical channel identifiers; never use them as filesystem paths.
    pub fn set_last_channel(&self, channel: &str) -> Result<()> {
        // Reject invalid resume identifiers at the public library boundary,
        // not only in the CLI. Preserve valid legacy bare virtual names.
        if !valid_resume_channel(channel) {
            return Err(ScheduleError::InvalidChannel);
        }
        self.db.execute(
            "INSERT INTO settings(key,value) VALUES('last_channel',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [channel],
        )?;
        Ok(())
    }

    /// Returns None on fresh installation; startup decides its default channel.
    pub fn last_channel(&self) -> Result<Option<String>> {
        let found = self
            .db
            .query_row(
                "SELECT value FROM settings WHERE key='last_channel'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if found
            .as_deref()
            .is_some_and(|channel| !valid_resume_channel(channel))
        {
            return Err(ScheduleError::InvalidChannel);
        }
        Ok(found)
    }

    pub fn set_channel(&mut self, name: &str, videos: &[Video], now_ms: u64) -> Result<()> {
        // Reserve space for the `virtual:` resume prefix in settings (100 bytes).
        // A channel that cannot be resumed must not be accepted for creation.
        if name.trim().is_empty()
            || name.len() > 92
            || name.starts_with("pvr:")
            || name.starts_with("virtual:")
            || name.chars().any(|c| {
                c.is_control()
                    || matches!(
                        c,
                        '\u{202a}'..='\u{202e}'
                            | '\u{2066}'..='\u{2069}'
                            | '\u{200e}'
                            | '\u{200f}'
                            | '\u{061c}'
                            | '\u{00ad}'
                            | '\u{200b}'..='\u{200d}'
                            | '\u{2060}'
                            | '\u{feff}'
                    )
            })
        {
            return Err(ScheduleError::InvalidChannel);
        }
        if videos.is_empty()
            || videos.len() > crate::media::MAX_MEDIA_FILES
            || videos.iter().any(|v| {
                v.path.trim().is_empty()
                    || v.path.len() > 4096
                    || v.path.contains('\0')
                    || v.duration_ms == 0
            })
            || videos
                .iter()
                .map(|v| &v.path)
                .collect::<std::collections::HashSet<_>>()
                .len()
                != videos.len()
            || videos
                .iter()
                .try_fold(0u64, |a, v| a.checked_add(v.duration_ms))
                .is_none()
            || now_ms > i64::MAX as u64
        {
            return Err(ScheduleError::InvalidPlaylist);
        }
        let seed: i64 = rand::thread_rng().gen_range(0..=i64::MAX);
        let payload = serde_json::to_string(videos)?;
        self.db.execute(
            "INSERT INTO channels (name, playlist, cycle_start_ms, shuffle_seed)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(name) DO UPDATE SET
             playlist=excluded.playlist, cycle_start_ms=excluded.cycle_start_ms,
             shuffle_seed=excluded.shuffle_seed",
            params![name, payload, now_ms as i64, seed],
        )?;
        Ok(())
    }

    /// Ad breaks for an existing channel (None: none). The films keep their
    /// cycle start; the schedule shifts by the breaks from then on.
    pub fn set_ads(&self, name: &str, plan: Option<&AdPlan>) -> Result<()> {
        if !valid_resume_channel(&format!("virtual:{name}")) {
            return Err(ScheduleError::InvalidChannel);
        }
        if let Some(plan) = plan {
            if !valid_ad_plan(plan) {
                return Err(ScheduleError::InvalidPlaylist);
            }
        }
        let payload = plan.map(serde_json::to_string).transpose()?;
        let changed = self.db.execute(
            "UPDATE channels SET ads=?1 WHERE name=?2",
            params![payload, name],
        )?;
        if changed == 0 {
            return Err(ScheduleError::NotFound);
        }
        Ok(())
    }

    /// Return local channel names in a stable order for the TV channel picker.
    pub fn list_channels(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .db
            .prepare("SELECT name FROM channels ORDER BY name COLLATE NOCASE, name")?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        // A database can be modified outside this API. Never expose invalid
        // channel names to the TV picker or allow them to become resume IDs.
        if names
            .iter()
            .any(|name| !valid_resume_channel(&format!("virtual:{name}")))
        {
            return Err(ScheduleError::InvalidChannel);
        }
        Ok(names)
    }

    /// Remove a local channel and clear its remembered selection atomically.
    pub fn remove_channel(&mut self, name: &str) -> Result<bool> {
        // Apply the same identifier rules to deletion as creation and playback.
        // An externally supplied invalid name must never mutate channel state.
        if !valid_resume_channel(&format!("virtual:{name}")) {
            return Err(ScheduleError::InvalidChannel);
        }
        let tx = self.db.transaction()?;
        let changed = tx.execute("DELETE FROM channels WHERE name=?1", [name])?;
        if changed != 0 {
            tx.execute(
                "DELETE FROM settings WHERE key='last_channel' AND (value=?1 OR value=?2)",
                rusqlite::params![name, format!("virtual:{name}")],
            )?;
        }
        tx.commit()?;
        Ok(changed != 0)
    }

    pub fn current(&self, name: &str, now_ms: u64) -> Result<Playback> {
        let (videos, start_ms, seed, ads, total) = self.load(name)?;
        if now_ms > i64::MAX as u64 {
            return Err(ScheduleError::InvalidPlaylist);
        }
        let elapsed = now_ms.saturating_sub(start_ms);
        let cycle = elapsed / total;
        let mut position = elapsed % total;
        let playlist = shuffle_cycle(&videos, seed, cycle);
        for video in playlist {
            let length = film_length(&video, ads.as_ref(), seed);
            if position >= length {
                position -= length;
                continue;
            }
            for part in segments(&video, ads.as_ref(), seed) {
                if position < part.length_ms {
                    return Ok(Playback {
                        path: part.path,
                        position_ms: part.offset_ms + position,
                        next_transition_ms: now_ms
                            .max(start_ms)
                            .saturating_add(part.length_ms - position),
                        ad: part.ad,
                        interrupt: part.interrupt,
                    });
                }
                position -= part.length_ms;
            }
        }
        Err(ScheduleError::InvalidPlaylist)
    }

    /// Programme items overlapping `[from_ms, until_ms)`, for the EPG.
    /// Returns at most `MAX_SCHEDULE_SLOTS` items.
    /// Ad breaks stay inside their film's item.
    pub fn schedule(&self, name: &str, from_ms: u64, until_ms: u64) -> Result<Vec<Slot>> {
        let (videos, start_ms, seed, ads, total) = self.load(name)?;
        if from_ms > until_ms || until_ms > i64::MAX as u64 {
            return Err(ScheduleError::InvalidPlaylist);
        }
        let from_ms = from_ms.max(start_ms);
        let mut slots = Vec::new();
        if from_ms >= until_ms {
            return Ok(slots);
        }
        let mut cycle = (from_ms - start_ms) / total;
        let mut cycle_start = start_ms + cycle * total; // <= from_ms
        while cycle_start < until_ms && slots.len() < MAX_SCHEDULE_SLOTS {
            let mut item_start = cycle_start;
            for video in shuffle_cycle(&videos, seed, cycle) {
                let item_end = item_start.saturating_add(film_length(&video, ads.as_ref(), seed));
                if item_end > from_ms && item_start < until_ms {
                    slots.push(Slot {
                        path: video.path,
                        start_ms: item_start,
                        end_ms: item_end,
                    });
                    if slots.len() == MAX_SCHEDULE_SLOTS {
                        break;
                    }
                }
                item_start = item_end;
            }
            cycle += 1;
            cycle_start = cycle_start.saturating_add(total);
        }
        Ok(slots)
    }

    #[allow(clippy::type_complexity)]
    fn load(&self, name: &str) -> Result<(Vec<Video>, u64, u64, Option<AdPlan>, u64)> {
        // Direct playback and EPG callers must not bypass the picker name validation.
        if !valid_resume_channel(&format!("virtual:{name}")) {
            return Err(ScheduleError::InvalidChannel);
        }
        let row: Option<(String, i64, i64, Option<String>)> = self
            .db
            .query_row(
                "SELECT playlist, cycle_start_ms, shuffle_seed, ads FROM channels WHERE name=?1",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let (payload, start_ms, seed, ads) = row.ok_or(ScheduleError::NotFound)?;
        let ads: Option<AdPlan> = ads
            .map(|text| serde_json::from_str(&text))
            .transpose()
            .map_err(|_| ScheduleError::InvalidPlaylist)?;
        if ads.as_ref().is_some_and(|plan| !valid_ad_plan(plan)) {
            return Err(ScheduleError::InvalidPlaylist);
        }
        let videos: Vec<Video> =
            serde_json::from_str(&payload).map_err(|_| ScheduleError::InvalidPlaylist)?;
        // Revalidate persisted playlists: SQLite can be edited externally.
        // Duplicate paths can violate shuffle_cycle's uniqueness invariant.
        if videos.is_empty()
            || videos.len() > crate::media::MAX_MEDIA_FILES
            || videos.iter().any(|video| {
                video.path.trim().is_empty()
                    || video.path.len() > 4096
                    || video.path.contains('\0')
                    || video.duration_ms == 0
            })
            || videos
                .iter()
                .map(|video| &video.path)
                .collect::<std::collections::HashSet<_>>()
                .len()
                != videos.len()
            || start_ms < 0
            || seed < 0
        {
            return Err(ScheduleError::InvalidPlaylist);
        }
        let total = videos
            .iter()
            .try_fold(0u64, |a, v| {
                a.checked_add(film_length(v, ads.as_ref(), seed as u64))
            })
            .filter(|n| *n > 0)
            .ok_or(ScheduleError::InvalidPlaylist)?;
        Ok((videos, start_ms as u64, seed as u64, ads, total))
    }
}

fn valid_ad_plan(plan: &AdPlan) -> bool {
    (MIN_AD_INTERVAL_MS..=MAX_AD_INTERVAL_MS).contains(&plan.interval_ms)
        && !plan.spots.is_empty()
        && plan.spots.len() <= MAX_SPOTS
        && plan.spots.iter().all(|spot| {
            !spot.path.trim().is_empty()
                && spot.path.len() <= 4096
                && !spot.path.contains('\0')
                && (1..=MAX_SPOT_MS).contains(&spot.duration_ms)
                && (1..=10).contains(&spot.weight)
        })
}

/// A part of a film's programme item: film from `offset_ms`, or a spot.
struct Segment {
    path: String,
    offset_ms: u64,
    length_ms: u64,
    ad: bool,
    interrupt: bool,
}

/// FNV-1a: a hash that stays the same across Rust versions.
fn stable_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn pick_spot<'a>(plan: &'a AdPlan, seed: u64, film: &str, index: u64) -> &'a Spot {
    let total: u64 = plan.spots.iter().map(|spot| u64::from(spot.weight)).sum();
    let mut rng = ChaCha8Rng::seed_from_u64(
        seed ^ stable_hash(film) ^ index.wrapping_mul(0x9E37_79B9_7F4A_7C15),
    );
    let mut roll = rng.gen_range(0..total);
    for spot in &plan.spots {
        let weight = u64::from(spot.weight);
        if roll < weight {
            return spot;
        }
        roll -= weight;
    }
    &plan.spots[plan.spots.len() - 1]
}

/// Breaks in a film: every `interval_ms`, none in the last two minutes, at
/// most `MAX_BREAKS` (bounds the work for absurd durations).
fn break_count(video: &Video, plan: &AdPlan) -> u64 {
    video
        .duration_ms
        .checked_sub(AD_TAIL_MS + 1)
        .map_or(0, |room| (room / plan.interval_ms).min(MAX_BREAKS))
}

fn segments(video: &Video, ads: Option<&AdPlan>, seed: u64) -> Vec<Segment> {
    let mut parts = Vec::new();
    let mut offset = 0;
    if let Some(plan) = ads {
        for index in 1..=break_count(video, plan) {
            let cut = index * plan.interval_ms;
            parts.push(Segment {
                path: video.path.clone(),
                offset_ms: offset,
                length_ms: cut - offset,
                ad: false,
                interrupt: true,
            });
            let spot = pick_spot(plan, seed, &video.path, index);
            parts.push(Segment {
                path: spot.path.clone(),
                offset_ms: 0,
                length_ms: spot.duration_ms,
                ad: true,
                interrupt: false,
            });
            offset = cut;
        }
    }
    parts.push(Segment {
        path: video.path.clone(),
        offset_ms: offset,
        length_ms: video.duration_ms - offset,
        ad: false,
        interrupt: false,
    });
    parts
}

/// Length of a film's programme item, breaks included, without building
/// its parts.
fn film_length(video: &Video, ads: Option<&AdPlan>, seed: u64) -> u64 {
    let Some(plan) = ads else {
        return video.duration_ms;
    };
    (1..=break_count(video, plan)).fold(video.duration_ms, |length, index| {
        length.saturating_add(pick_spot(plan, seed, &video.path, index).duration_ms)
    })
}

fn permutation(videos: &[Video], seed: u64, cycle: u64) -> Vec<Video> {
    let mut list = videos.to_vec();
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ cycle.wrapping_mul(0x9E3779B97F4A7C15));
    list.shuffle(&mut rng);
    list
}

fn shuffle_cycle(videos: &[Video], seed: u64, cycle: u64) -> Vec<Video> {
    if videos.len() == 1 {
        return videos.to_vec();
    }
    if videos.len() == 2 {
        // To prevent an immediate boundary repeat with two videos,
        // both cycles must keep the same deterministic pair order.
        return permutation(videos, seed, 0);
    }
    let mut current = permutation(videos, seed, cycle);
    if cycle > 0 {
        // The last element of the previous cycle is never modified by
        // boundary correction (the swap uses an interior element).
        let previous = permutation(videos, seed, cycle - 1);
        let previous_last = &previous[previous.len() - 1].path;
        if current[0].path == *previous_last {
            let middle = (1..current.len() - 1)
                .find(|&i| current[i].path != *previous_last)
                .expect("unique media paths");
            current.swap(0, middle);
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn v(name: &str, ms: u64) -> Video {
        Video {
            path: name.to_owned(),
            duration_ms: ms,
        }
    }
    fn plan(interval_ms: u64, spots: &[(&str, u64, u8)]) -> AdPlan {
        AdPlan {
            interval_ms,
            spots: spots
                .iter()
                .map(|(path, duration_ms, weight)| Spot {
                    path: (*path).to_owned(),
                    duration_ms: *duration_ms,
                    weight: *weight,
                })
                .collect(),
        }
    }

    #[test]
    fn ad_breaks_interrupt_the_film_and_it_continues_where_it_stopped() {
        let min = 60_000;
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("Kino", &[v("/m/film.mkv", 30 * min)], 0)
            .unwrap();
        s.set_ads(
            "Kino",
            Some(&plan(10 * min, &[("/m/.spots/a.mp4", 30_000, 5)])),
        )
        .unwrap();
        let at = |ms| s.current("Kino", ms).unwrap();
        let first = at(9 * min);
        assert_eq!(
            (first.path.as_str(), first.position_ms),
            ("/m/film.mkv", 9 * min)
        );
        assert!(first.interrupt && !first.ad);
        assert_eq!(first.next_transition_ms, 10 * min);
        let spot = at(10 * min + 10_000);
        assert_eq!(
            (spot.path.as_str(), spot.position_ms),
            ("/m/.spots/a.mp4", 10_000)
        );
        assert!(spot.ad && !spot.interrupt);
        assert_eq!(spot.next_transition_ms, 10 * min + 30_000);
        let back = at(10 * min + 30_000);
        assert_eq!(
            (back.path.as_str(), back.position_ms),
            ("/m/film.mkv", 10 * min)
        );
        // Second break at 20 min of film; none in the last two minutes.
        let last = at(21 * min);
        assert_eq!(
            (last.path.as_str(), last.position_ms),
            ("/m/film.mkv", 20 * min)
        );
        assert!(!last.interrupt);
        assert_eq!(last.next_transition_ms, 31 * min);
        // The guide shows one item for the film, breaks included.
        let slots = s.schedule("Kino", 0, 31 * min).unwrap();
        assert_eq!((slots[0].start_ms, slots[0].end_ms), (0, 31 * min));
        // Without ads the old schedule is back.
        s.set_ads("Kino", None).unwrap();
        assert_eq!(at(10 * min + 10_000).path, "/m/film.mkv");
    }

    #[test]
    fn film_length_matches_its_parts_and_breaks_are_bounded() {
        let ads = plan(60_000, &[("/s/a", 7_000, 3), ("/s/b", 11_000, 8)]);
        for ms in [1, AD_TAIL_MS, AD_TAIL_MS + 60_001, 7_200_000, 7_380_000] {
            let film = v("/m/f.mkv", ms);
            let parts: u64 = segments(&film, Some(&ads), 3)
                .iter()
                .map(|p| p.length_ms)
                .sum();
            assert_eq!(film_length(&film, Some(&ads), 3), parts, "{ms}");
        }
        // 7_380_000 ms: breaks at 1..=120 min, none at 121 (tail).
        assert_eq!(break_count(&v("/m/f.mkv", 7_380_000), &ads), 120);
        // A broken duration must not hang or overflow.
        let huge = v("/m/huge.mkv", u64::MAX / 2);
        assert_eq!(break_count(&huge, &ads), MAX_BREAKS);
        assert!(film_length(&huge, Some(&ads), 3) > u64::MAX / 2);
    }

    #[test]
    fn spots_are_picked_by_weight() {
        let min = 60_000;
        let mut s = VirtualChannels::open(":memory:").unwrap();
        let films: Vec<Video> = (0..200)
            .map(|i| v(&format!("/m/{i}.mkv"), 60 * min))
            .collect();
        s.set_channel("Kino", &films, 0).unwrap();
        s.set_ads(
            "Kino",
            Some(&plan(
                5 * min,
                &[("/s/rare", 1000, 1), ("/s/often", 1000, 9)],
            )),
        )
        .unwrap();
        let ads = s.load("Kino").unwrap().3.unwrap();
        let (mut rare, mut often) = (0, 0);
        for film in &films {
            for part in segments(film, Some(&ads), 7).iter().filter(|p| p.ad) {
                if part.path == "/s/rare" {
                    rare += 1;
                } else {
                    often += 1;
                }
            }
        }
        let share = rare as f64 / (rare + often) as f64;
        assert!((0.06..0.14).contains(&share), "{rare} / {often}");
    }

    #[test]
    fn invalid_ad_plans_and_unknown_channels_are_refused() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("Kino", &[v("/m/a.mkv", 1_000_000)], 0)
            .unwrap();
        for bad in [
            plan(30_000, &[("/s/a", 1000, 5)]),
            plan(600_000, &[]),
            plan(600_000, &[("/s/a", 1000, 0)]),
            plan(600_000, &[("/s/a", 1000, 11)]),
            plan(600_000, &[("/s/a", 0, 5)]),
            plan(600_000, &[("/s/a", MAX_SPOT_MS + 1, 5)]),
            plan(600_000, &[(" ", 1000, 5)]),
        ] {
            assert!(matches!(
                s.set_ads("Kino", Some(&bad)),
                Err(ScheduleError::InvalidPlaylist)
            ));
        }
        assert!(matches!(
            s.set_ads("Nowhere", Some(&plan(600_000, &[("/s/a", 1000, 5)]))),
            Err(ScheduleError::NotFound)
        ));
        // Re-adding the films keeps the breaks of the channel.
        s.set_ads("Kino", Some(&plan(600_000, &[("/s/a", 1000, 5)])))
            .unwrap();
        s.set_channel("Kino", &[v("/m/a.mkv", 2_000_000)], 0)
            .unwrap();
        assert!(s.load("Kino").unwrap().3.is_some());
    }

    #[test]
    fn older_databases_gain_the_ads_column() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("old.sqlite");
        let old = Connection::open(&db).unwrap();
        old.execute_batch(
            "CREATE TABLE channels (name TEXT PRIMARY KEY, playlist TEXT NOT NULL,
             cycle_start_ms INTEGER NOT NULL, shuffle_seed INTEGER NOT NULL);
             INSERT INTO channels VALUES ('Kino', '[{\"path\":\"/m/a.mkv\",\"duration_ms\":5000}]', 0, 1);",
        )
        .unwrap();
        drop(old);
        let s = VirtualChannels::open(&db).unwrap();
        assert_eq!(s.current("Kino", 1000).unwrap().position_ms, 1000);
        drop(s);
        VirtualChannels::open(&db).unwrap();
    }

    #[test]
    fn remembers_last_selected_channel_after_restart() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("last.sqlite");
        let s = VirtualChannels::open(&db).unwrap();
        assert_eq!(s.last_channel().unwrap(), None);
        s.set_last_channel("TRT 1").unwrap();
        drop(s);
        let s = VirtualChannels::open(&db).unwrap();
        assert_eq!(s.last_channel().unwrap().as_deref(), Some("TRT 1"));
        assert!(matches!(
            s.set_last_channel("bad\nname"),
            Err(ScheduleError::InvalidChannel)
        ));
        assert!(matches!(
            s.set_last_channel("   "),
            Err(ScheduleError::InvalidChannel)
        ));
        assert_eq!(s.last_channel().unwrap().as_deref(), Some("TRT 1"));
    }

    #[test]
    fn saved_channel_rejects_unresumable_identifiers_without_overwriting_selection() {
        let s = VirtualChannels::open(":memory:").unwrap();
        s.set_last_channel("pvr:1").unwrap();
        for invalid in [
            "pvr:0",
            "pvr:-1",
            "pvr:4294967296",
            "pvr:",
            "virtual:",
            "virtual:pvr:1",
            "virtual:virtual:News",
            "virtual:TRT\u{202e}1",
            "virtual:TRT\u{200b}1",
        ] {
            assert!(matches!(
                s.set_last_channel(invalid),
                Err(ScheduleError::InvalidChannel)
            ));
            assert_eq!(s.last_channel().unwrap().as_deref(), Some("pvr:1"));
        }
        s.set_last_channel("virtual:TRT 1").unwrap();
        s.set_last_channel("TRT 1").unwrap(); // legacy saved identity
    }

    #[test]
    fn corrupted_persisted_resume_identifier_is_rejected() {
        let s = VirtualChannels::open(":memory:").unwrap();
        s.set_last_channel("pvr:1").unwrap();
        for invalid in ["pvr:0", "virtual:", "bad\nname", "virtual:TRT\u{202e}1"] {
            s.db.execute(
                "UPDATE settings SET value=?1 WHERE key='last_channel'",
                [invalid],
            )
            .unwrap();
            assert!(matches!(
                s.last_channel(),
                Err(ScheduleError::InvalidChannel)
            ));
        }
        s.db.execute(
            "UPDATE settings SET value='virtual:TRT 1' WHERE key='last_channel'",
            [],
        )
        .unwrap();
        assert_eq!(s.last_channel().unwrap().as_deref(), Some("virtual:TRT 1"));
    }

    #[test]
    fn rejects_out_of_range_timestamps_without_overwriting_channel() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("Movies", &[v("original.mp4", 1000)], 100)
            .unwrap();
        assert!(matches!(
            s.set_channel("Movies", &[v("replacement.mp4", 1000)], i64::MAX as u64 + 1),
            Err(ScheduleError::InvalidPlaylist)
        ));
        assert_eq!(s.current("Movies", 500).unwrap().path, "original.mp4");
        assert!(matches!(
            s.current("Movies", i64::MAX as u64 + 1),
            Err(ScheduleError::InvalidPlaylist)
        ));
        assert_eq!(s.current("Movies", 500).unwrap().position_ms, 400);
    }

    #[test]
    fn position_advances_while_tuned_away() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("A", &[v("a.mp4", 1000)], 100).unwrap();
        assert_eq!(s.current("A", 350).unwrap().position_ms, 250);
        assert_eq!(s.current("A", 900).unwrap().position_ms, 800);
    }
    #[test]
    fn future_cycle_start_does_not_schedule_an_early_transition() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("A", &[v("a.mp4", 1000)], 5000).unwrap();
        let playback = s.current("A", 4000).unwrap();
        assert_eq!(playback.position_ms, 0);
        assert_eq!(playback.next_transition_ms, 6000);
    }
    #[test]
    fn persists_across_restart() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("test.sqlite");
        let mut s = VirtualChannels::open(&db).unwrap();
        s.set_channel("A", &[v("a", 1000)], 100).unwrap();
        drop(s);
        let s = VirtualChannels::open(&db).unwrap();
        assert_eq!(s.current("A", 1100).unwrap().position_ms, 0);
    }
    #[test]
    fn prevents_boundary_repeats_for_three_or_more() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("A", &[v("a", 100), v("b", 100), v("c", 100)], 0)
            .unwrap();
        for cycle in 1..200 {
            assert_ne!(
                s.current("A", cycle * 300 - 1).unwrap().path,
                s.current("A", cycle * 300).unwrap().path
            );
        }
    }
    #[test]
    fn handles_many_cycles_without_looping_over_each_cycle() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("A", &[v("a", 100), v("b", 100), v("c", 100)], 0)
            .unwrap();
        assert!(s.current("A", 9_000_000_000).is_ok());
    }
    #[test]
    fn rejects_oversized_playlists_before_persisting() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        let oversized = (0..=crate::media::MAX_MEDIA_FILES)
            .map(|i| v(&format!("{i}.mkv"), 1000))
            .collect::<Vec<_>>();
        assert!(matches!(
            s.set_channel("A", &oversized, 0),
            Err(ScheduleError::InvalidPlaylist)
        ));
        assert!(s.list_channels().unwrap().is_empty());
        assert!(matches!(
            s.set_channel("A", &[v(&"a".repeat(4097), 1000)], 0),
            Err(ScheduleError::InvalidPlaylist)
        ));
    }
    #[test]
    fn rejects_blank_media_path_before_persisting_or_playing() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        assert!(matches!(
            s.set_channel("Movies", &[v("   ", 1000)], 0),
            Err(ScheduleError::InvalidPlaylist)
        ));
        assert!(s.list_channels().unwrap().is_empty());

        s.set_channel("Movies", &[v("valid.mp4", 1000)], 0).unwrap();
        let corrupted = serde_json::to_string(&vec![v("   ", 1000)]).unwrap();
        s.db.execute(
            "UPDATE channels SET playlist=?1 WHERE name='Movies'",
            [corrupted],
        )
        .unwrap();
        assert!(matches!(
            s.current("Movies", 500),
            Err(ScheduleError::InvalidPlaylist)
        ));
    }

    #[test]
    fn rejects_nul_in_media_path_before_persisting_or_playing() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        assert!(matches!(
            s.set_channel("Movies", &[v("movie\0.mp4", 1000)], 0),
            Err(ScheduleError::InvalidPlaylist)
        ));
        assert!(s.list_channels().unwrap().is_empty());

        s.set_channel("Movies", &[v("valid.mp4", 1000)], 0).unwrap();
        let corrupted = serde_json::to_string(&vec![v("movie\0.mp4", 1000)]).unwrap();
        s.db.execute(
            "UPDATE channels SET playlist=?1 WHERE name='Movies'",
            [corrupted],
        )
        .unwrap();
        assert!(matches!(
            s.current("Movies", 500),
            Err(ScheduleError::InvalidPlaylist)
        ));
    }

    #[test]
    fn rejects_invalid_channel_data() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        assert!(matches!(
            s.set_channel("", &[v("a", 100)], 0),
            Err(ScheduleError::InvalidChannel)
        ));
        for invalid in [
            "   ",
            "bad\nname",
            "pvr:1",
            "virtual:News",
            "TRT\u{202e}1",
            "TV\u{200b}1",
            &"x".repeat(93),
        ] {
            assert!(matches!(
                s.set_channel(invalid, &[v("a", 100)], 0),
                Err(ScheduleError::InvalidChannel)
            ));
        }
        // Every accepted name must fit its persisted resume identity.
        let longest = "x".repeat(92);
        s.set_channel(&longest, &[v("a", 100)], 0).unwrap();
        s.set_last_channel(&format!("virtual:{longest}")).unwrap();
        assert!(matches!(
            s.set_channel("A", &[], 0),
            Err(ScheduleError::InvalidPlaylist)
        ));
        assert!(matches!(
            s.set_channel("A", &[v("a", 100), v("a", 100)], 0),
            Err(ScheduleError::InvalidPlaylist)
        ));
    }
    #[test]
    fn externally_corrupted_channel_names_are_not_exposed_to_picker() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("News", &[v("news.mp4", 1000)], 0).unwrap();
        s.db.execute(
            "UPDATE channels SET name='bad' || char(10) || 'name' WHERE name='News'",
            [],
        )
        .unwrap();
        assert!(matches!(
            s.list_channels(),
            Err(ScheduleError::InvalidChannel)
        ));
    }

    #[test]
    fn direct_playback_rejects_corrupted_channel_names() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("News", &[v("news.mp4", 1000)], 0).unwrap();
        s.db.execute(
            "UPDATE channels SET name='bad' || char(10) || 'name' WHERE name='News'",
            [],
        )
        .unwrap();
        assert!(matches!(
            s.current("bad\nname", 500),
            Err(ScheduleError::InvalidChannel)
        ));
        assert!(matches!(
            s.current("virtual:News", 500),
            Err(ScheduleError::InvalidChannel)
        ));
    }

    #[test]
    fn removal_rejects_invalid_names_without_changing_saved_selection() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("News", &[v("news.mp4", 1000)], 0).unwrap();
        s.set_last_channel("virtual:News").unwrap();
        for invalid in ["", "   ", "bad\nname", "pvr:1", "virtual:News"] {
            assert!(matches!(
                s.remove_channel(invalid),
                Err(ScheduleError::InvalidChannel)
            ));
        }
        assert_eq!(s.list_channels().unwrap(), vec!["News"]);
        assert_eq!(s.last_channel().unwrap().as_deref(), Some("virtual:News"));
    }

    #[test]
    fn channel_listing_and_removal_persist() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("channels.sqlite");
        let mut s = VirtualChannels::open(&db).unwrap();
        assert!(s.list_channels().unwrap().is_empty());
        s.set_channel("ZDF", &[v("z.mkv", 1000)], 0).unwrap();
        s.set_channel("Dede Film", &[v("d.mkv", 1000)], 0).unwrap();
        s.set_last_channel("virtual:Dede Film").unwrap();
        assert_eq!(s.list_channels().unwrap(), vec!["Dede Film", "ZDF"]);
        assert!(!s.remove_channel("not-found").unwrap());
        assert!(s.remove_channel("Dede Film").unwrap());
        assert_eq!(s.last_channel().unwrap(), None);
        assert!(matches!(
            s.current("Dede Film", 1),
            Err(ScheduleError::NotFound)
        ));
        drop(s);
        let s = VirtualChannels::open(&db).unwrap();
        assert_eq!(s.list_channels().unwrap(), vec!["ZDF"]);
    }

    #[test]
    fn corrupted_playlist_json_is_rejected_as_invalid_playlist() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("Movies", &[v("valid.mp4", 1000)], 0).unwrap();
        s.db.execute(
            "UPDATE channels SET playlist='not-json' WHERE name='Movies'",
            [],
        )
        .unwrap();
        assert!(matches!(
            s.current("Movies", 500),
            Err(ScheduleError::InvalidPlaylist)
        ));
    }

    #[test]
    fn corrupted_zero_duration_media_is_rejected_before_scheduling() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("Movies", &[v("valid.mp4", 1000)], 0).unwrap();
        // Simulate a damaged or externally modified database row. The
        // scheduler must not treat a zero-length entry as playable media.
        let corrupted =
            serde_json::to_string(&vec![v("zero.mp4", 0), v("valid.mp4", 1000)]).unwrap();
        s.db.execute(
            "UPDATE channels SET playlist=?1 WHERE name='Movies'",
            [corrupted],
        )
        .unwrap();
        assert!(matches!(
            s.current("Movies", 500),
            Err(ScheduleError::InvalidPlaylist)
        ));
    }

    #[test]
    fn corrupted_duplicate_media_paths_are_rejected_before_shuffle() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel(
            "Movies",
            &[v("a.mp4", 100), v("b.mp4", 100), v("c.mp4", 100)],
            0,
        )
        .unwrap();
        let corrupted = serde_json::to_string(&vec![
            v("same.mp4", 100),
            v("same.mp4", 100),
            v("other.mp4", 100),
        ])
        .unwrap();
        s.db.execute(
            "UPDATE channels SET playlist=?1 WHERE name='Movies'",
            [corrupted],
        )
        .unwrap();
        assert!(matches!(
            s.current("Movies", 300),
            Err(ScheduleError::InvalidPlaylist)
        ));
    }

    #[test]
    fn handles_two_item_cycle_boundaries() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("A", &[v("a", 100), v("b", 100)], 0).unwrap();
        for cycle in 1..100 {
            assert_ne!(
                s.current("A", cycle * 200 - 1).unwrap().path,
                s.current("A", cycle * 200).unwrap().path
            );
        }
    }

    #[test]
    fn future_cycle_start_keeps_playback_and_epg_transition_aligned() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("A", &[v("a.mp4", 1_000)], 5_000).unwrap();
        let play = s.current("A", 4_000).unwrap();
        let slots = s.schedule("A", 4_000, 7_000).unwrap();
        assert_eq!(play.position_ms, 0);
        assert_eq!(play.next_transition_ms, 6_000);
        assert_eq!(slots[0].start_ms, 5_000);
        assert_eq!(slots[0].end_ms, play.next_transition_ms);
    }

    #[test]
    fn schedule_matches_current_playback() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        let videos = [
            v("a.mp4", 700),
            v("b.mp4", 1100),
            v("c.mp4", 400),
            v("d.mp4", 900),
        ];
        s.set_channel("A", &videos, 1_000).unwrap();
        let slots = s.schedule("A", 5_000, 20_000).unwrap();
        assert!(slots[0].start_ms <= 5_000 && slots[0].end_ms > 5_000);
        assert!(slots.last().unwrap().end_ms >= 20_000);
        for pair in slots.windows(2) {
            assert_eq!(pair[0].end_ms, pair[1].start_ms);
        }
        for slot in &slots {
            for t in [slot.start_ms.max(5_000), (slot.start_ms + slot.end_ms) / 2] {
                let play = s.current("A", t).unwrap();
                assert_eq!(play.path, slot.path);
                assert_eq!(play.position_ms, t - slot.start_ms);
            }
        }
    }

    #[test]
    fn schedule_starts_at_channel_creation_and_is_bounded() {
        let mut s = VirtualChannels::open(":memory:").unwrap();
        s.set_channel("A", &[v("a.mp4", 1), v("b.mp4", 1)], 500)
            .unwrap();
        let slots = s.schedule("A", 0, 510).unwrap();
        assert_eq!(slots.first().unwrap().start_ms, 500);
        assert_eq!(slots.len(), 10);
        let many = s.schedule("A", 0, u32::MAX as u64).unwrap();
        assert_eq!(many.len(), MAX_SCHEDULE_SLOTS);
        assert!(s.schedule("A", 0, 400).unwrap().is_empty());
        assert!(s.schedule("A", 600, 500).is_err());
        assert!(matches!(
            s.schedule("B", 0, 1),
            Err(ScheduleError::NotFound)
        ));
    }
}
