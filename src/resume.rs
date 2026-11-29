//! Where playback stopped for each opened target, kept across runs in `resume.redb` in playr's
//! data folder, so reopening something continues near where it left off.
//!
//! A single key–value table holds one record per (target, playlist entry); the schema version
//! is part of the table name, so an older schema found in the file is simply an empty store.
//! The file is opened lazily-tolerant: a missing, unreadable or corrupt database means no
//! resume points at all, never a failed start.

use std::path::Path;

use redb::{Database, ReadableDatabase, ReadableTable};

/// The only table. Bump the version inside the name when the record layout changes: the old
/// table is then not found and the store starts empty rather than misreading old bytes.
const RESUME_V1: redb::TableDefinition<&[u8], &[u8]> = redb::TableDefinition::new("RESUME_V1");
/// Settings kept with the resume points (such as "audio only"), by name.
const SETTINGS_V1: redb::TableDefinition<&str, bool> = redb::TableDefinition::new("SETTINGS_V1");

/// The setting name of "audio only" (play sound alone, without decoding the picture).
pub const AUDIO_ONLY: &str = "audio_only";
/// The Spotify window's "Native" tick: songs play in the Spotify app.
pub const SPOTIFY_NATIVE: &str = "spotify_native";

/// Separator between the target and the playlist entry inside a key.
const KEY_SEP: u8 = 0x1f;
/// The key suffix for a target that is not (being played as) a playlist.
const NO_ENTRY: &str = "-1";
/// Sentinel in the record for "the duration was not known".
const NO_DURATION: u32 = u32::MAX;
/// Length of a record: `at` (u64) + `position_cs` (u32) + `duration_cs` (u32), little-endian.
const RECORD_LEN: usize = 16;

/// A stored resume point: when it was written and where playback stood.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stored {
    /// Seconds since the Unix epoch when the point was recorded.
    pub at: u64,
    /// Seconds into the media.
    pub position: f64,
    /// Media length in seconds, when it was known when the point was recorded.
    pub duration: Option<f64>,
}

/// The resume-point database. All methods tolerate a degraded store: they do nothing rather
/// than fail, because a resume point is never worth an error to the user.
///
/// The player thread is the only writer of positions; the UI writes settings concurrently.
/// redb serialises writes through a single database lock, so no locking here.
pub struct ResumeStore {
    /// `None` when the file could not be opened or created: the store is absent.
    db: Option<Database>,
}

impl ResumeStore {
    /// A store with no database behind it: every operation does nothing.
    pub fn absent() -> ResumeStore {
        ResumeStore { db: None }
    }
    /// Opens (creating, together with its parent folders, when missing) the database at
    /// `path`. Returns `None` when the file exists but cannot be opened — corrupt or
    /// unreadable — or a fresh database cannot be created; playback never depends on this.
    pub fn open(path: &Path) -> Option<ResumeStore> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // A create that fails on a missing file means an unwritable folder; one that fails on
        // an existing file means a corrupt or locked database. Either way: no resume points.
        Database::create(path).ok().map(|db| ResumeStore { db: Some(db) })
    }

    /// Records that `target` (trimmed; its playlist `entry` when it is one) stood at
    /// `position_secs` of `duration_secs` at time `at` (seconds since the Unix epoch).
    /// Replaces any earlier point for the same key; a degraded store ignores the call.
    pub fn record(&self, target: &str, entry: Option<usize>, position_secs: f64, duration_secs: Option<f64>, at: u64) {
        let Some(db) = &self.db else { return };
        let key = key(target, entry);
        let record = encode(at, position_secs, duration_secs);
        let Ok(txn) = db.begin_write() else { return };
        {
            let Ok(mut t) = txn.open_table(RESUME_V1) else { return };
            if let Err(e) = t.insert(&key[..], &record[..]) {
                eprintln!("cannot save the resume point: {e}");
                return;
            }
        }
        if let Err(e) = txn.commit() {
            eprintln!("cannot save the resume point: {e}");
        }
    }

    /// The stored point for `target` (trimmed; its playlist `entry` when it is one), passed
    /// through [`clamp_and_filter`] — so a point too near the start or the end comes back as
    /// `None` and playback starts at 0. A single unreadable record costs only that entry.
    pub fn lookup(&self, target: &str, entry: Option<usize>) -> Option<Stored> {
        let db = self.db.as_ref()?;
        let key = key(target, entry);
        let txn = db.begin_read().ok()?;
        let table = txn.open_table(RESUME_V1).ok()?;
        let value = table.get(&key[..]).ok().flatten()?;
        let stored = decode(value.value());
        // The tolerance rule is applied here so every reader (player and UI) sees the same
        // answer: None always means "start at 0", never "resume somewhere absurd".
        stored.filter(|s| clamp_and_filter(s.position, s.duration).is_some())
    }

    /// Removes the point of `target` (its playlist `entry` when it is one) alone; a degraded
    /// store does nothing.
    pub fn forget(&self, target: &str, entry: Option<usize>) {
        let Some(db) = &self.db else { return };
        let key = key(target, entry);
        let Ok(txn) = db.begin_write() else { return };
        {
            let Ok(mut t) = txn.open_table(RESUME_V1) else { return };
            if let Err(e) = t.remove(&key[..]) {
                eprintln!("cannot forget the resume point: {e}");
                return;
            }
        }
        if let Err(e) = txn.commit() {
            eprintln!("cannot forget the resume point: {e}");
        }
    }

    /// Removes every stored entry (all playlist entries) for `target`. A degraded store does
    /// nothing. Entries for other targets are kept.
    pub fn clear(&self, target: &str) {
        let Some(db) = &self.db else { return };
        let mut prefix = target.trim().as_bytes().to_vec();
        prefix.push(KEY_SEP);
        let Ok(txn) = db.begin_write() else { return };
        {
            let Ok(mut t) = txn.open_table(RESUME_V1) else { return };
            let stale: Vec<Vec<u8>> = match t.iter() {
                Ok(iter) => iter
                    .filter_map(|e| {
                        let (k, _) = e.ok()?;
                        k.value().starts_with(&prefix).then(|| k.value().to_vec())
                    })
                    .collect(),
                Err(e) => {
                    eprintln!("cannot clear the resume points: {e}");
                    return;
                }
            };
            for k in &stale {
                if let Err(e) = t.remove(&k[..]) {
                    eprintln!("cannot clear the resume points: {e}");
                    return;
                }
            }
        }
        if let Err(e) = txn.commit() {
            eprintln!("cannot clear the resume points: {e}");
        }
    }
}

impl ResumeStore {
    /// The stored on/off setting `name`; `None` when it was never set or the store is absent.
    pub fn flag(&self, name: &str) -> Option<bool> {
        let db = self.db.as_ref()?;
        let txn = db.begin_read().ok()?;
        let table = txn.open_table(SETTINGS_V1).ok()?;
        let value = table.get(name).ok().flatten()?;
        Some(value.value())
    }

    /// Stores the on/off setting `name`; a degraded store ignores the call.
    pub fn set_flag(&self, name: &str, on: bool) {
        let Some(db) = &self.db else { return };
        let Ok(txn) = db.begin_write() else { return };
        {
            let Ok(mut t) = txn.open_table(SETTINGS_V1) else { return };
            if let Err(e) = t.insert(name, on) {
                eprintln!("cannot save the setting {name}: {e}");
                return;
            }
        }
        if let Err(e) = txn.commit() {
            eprintln!("cannot save the setting {name}: {e}");
        }
    }
}

/// `resume.redb` in playr's data folder — the file [`ResumeStore::open`] is given in the app.
pub fn default_path() -> Option<std::path::PathBuf> {
    crate::youtube::data_dir().map(|d| d.join("resume.redb"))
}

/// The resume-point rule: a position is worth resuming from only when it is at least 5 s in
/// (`position < 5.0` counts as "not started"), finite and positive, and — when `duration` is
/// known and positive — not within the last 10 s of the end (that counts as "finished").
/// Returns the position to seek to, or `None` to start at 0.
pub fn clamp_and_filter(position: f64, duration: Option<f64>) -> Option<f64> {
    if !position.is_finite() || position < 5.0 {
        return None;
    }
    if let Some(d) = duration
        && d.is_finite()
        && d > 0.0
        && position >= d - 10.0
    {
        return None;
    }
    Some(position)
}

/// The store key: the trimmed target, then the separator, then the playlist entry index in
/// decimal, or `-1` when the target is not a playlist entry. Distinct entries of one playlist
/// get distinct keys, so resuming entry 3 does not resume entry 0.
fn key(target: &str, entry: Option<usize>) -> Vec<u8> {
    let mut k = target.trim().as_bytes().to_vec();
    k.push(KEY_SEP);
    k.extend_from_slice(entry.map_or_else(|| NO_ENTRY.to_string(), |i| i.to_string()).as_bytes());
    k
}

/// Packs a record: `at` and the position and duration as centiseconds (the resolution a resume
/// point needs), little-endian, with [`NO_DURATION`] for an unknown duration. Durations too
/// large for the field count as unknown.
fn encode(at: u64, position_secs: f64, duration_secs: Option<f64>) -> [u8; RECORD_LEN] {
    let position_cs = (position_secs * 100.0).round().clamp(0.0, u32::MAX as f64) as u32;
    let duration_cs = duration_secs.filter(|d| d.is_finite() && *d > 0.0).map_or(NO_DURATION, |d| {
        (d * 100.0).round().clamp(0.0, u32::MAX as f64) as u32
    });
    let mut out = [0u8; RECORD_LEN];
    out[..8].copy_from_slice(&at.to_le_bytes());
    out[8..12].copy_from_slice(&position_cs.to_le_bytes());
    out[12..16].copy_from_slice(&duration_cs.to_le_bytes());
    out
}

/// Reads back what [`encode`] wrote. Anything of the wrong length decodes as nothing: one
/// damaged record costs one entry, never the store.
fn decode(bytes: &[u8]) -> Option<Stored> {
    if bytes.len() != RECORD_LEN {
        return None;
    }
    let at = u64::from_le_bytes(bytes[..8].try_into().ok()?);
    let position_cs = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let duration_cs = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    Some(Stored {
        at,
        position: position_cs as f64 / 100.0,
        duration: (duration_cs != NO_DURATION).then(|| duration_cs as f64 / 100.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path under the system temp folder that no earlier run of this test left behind.
    fn temp_path(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("playr-resume-test-{}-{name}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn clamp_and_filter_drops_the_start_the_end_and_the_nonsense() {
        let cases: &[(&str, f64, Option<f64>, Option<f64>)] = &[
            ("below 5 s is not started", 4.99, Some(600.0), None),
            ("exactly 5 s is started", 5.0, Some(600.0), Some(5.0)),
            ("no duration keeps a late position", 590.0, None, Some(590.0)),
            ("within 10 s of the end is finished", 590.0, Some(600.0), None),
            ("10 s before the end is kept", 589.99, Some(600.0), Some(589.99)),
            ("past the end is finished", 601.0, Some(600.0), None),
            ("zero duration counts as unknown", 590.0, Some(0.0), Some(590.0)),
            ("negative duration counts as unknown", 100.0, Some(-5.0), Some(100.0)),
            ("negative position is nonsense", -1.0, None, None),
            ("zero position is nonsense", 0.0, None, None),
            ("NaN is nonsense", f64::NAN, None, None),
            ("infinite position is nonsense", f64::INFINITY, None, None),
            ("infinite duration counts as unknown", 300.0, Some(f64::INFINITY), Some(300.0)),
        ];
        let mut bad = Vec::new();
        for (case, position, duration, expected) in cases {
            let got = clamp_and_filter(*position, *duration);
            match (got, expected) {
                (Some(g), Some(e)) if (g - e).abs() < 1e-9 => {}
                (None, None) => {}
                _ => bad.push(format!("{case}: got {got:?}, expected {expected:?}")),
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    #[test]
    fn a_recorded_point_is_read_back_with_its_time_and_duration() {
        let store = ResumeStore::open(&temp_path("roundtrip")).expect("open a fresh store");

        store.record("C:\\music\\song.flac", None, 123.456, Some(300.5), 1_700_000_000);

        let stored = store.lookup("C:\\music\\song.flac", None).expect("the point comes back");
        assert_eq!(stored.at, 1_700_000_000);
        assert!((stored.position - 123.45).abs() < 0.011, "position {:?}", stored.position);
        assert!((stored.duration.unwrap() - 300.5).abs() < 0.011, "duration {:?}", stored.duration);
    }

    #[test]
    fn the_target_is_trimmed_so_a_replay_with_spaces_around_it_finds_the_point() {
        let store = ResumeStore::open(&temp_path("trim")).expect("open a fresh store");

        store.record("  song.flac\t", None, 60.0, Some(300.0), 1);

        assert!(store.lookup("song.flac", None).is_some(), "the trimmed target finds the point");
        assert!(store.lookup("  song.flac ", None).is_some());
    }

    #[test]
    fn playlist_entries_get_distinct_points_and_a_non_playlist_target_is_separate() {
        let store = ResumeStore::open(&temp_path("entries")).expect("open a fresh store");

        store.record("list.pls", None, 10.0, Some(300.0), 1);
        store.record("list.pls", Some(0), 20.0, Some(300.0), 2);
        store.record("list.pls", Some(1), 30.0, Some(300.0), 3);

        assert!((store.lookup("list.pls", Some(0)).unwrap().position - 20.0).abs() < 0.011);
        assert!((store.lookup("list.pls", Some(1)).unwrap().position - 30.0).abs() < 0.011);
        assert!((store.lookup("list.pls", None).unwrap().position - 10.0).abs() < 0.011);
        assert_eq!(store.lookup("list.pls", Some(2)), None, "an entry never recorded has no point");
    }

    #[test]
    fn re_recording_replaces_the_earlier_point() {
        let store = ResumeStore::open(&temp_path("replace")).expect("open a fresh store");
        store.record("song.flac", None, 30.0, Some(300.0), 1);

        store.record("song.flac", None, 90.0, Some(300.0), 2);

        let stored = store.lookup("song.flac", None).unwrap();
        assert!((stored.position - 90.0).abs() < 0.011, "{stored:?}");
        assert_eq!(stored.at, 2);
    }

    #[test]
    fn a_point_near_the_start_or_end_reads_back_as_none() {
        let store = ResumeStore::open(&temp_path("filter")).expect("open a fresh store");

        store.record("short.flac", None, 3.0, Some(300.0), 1);
        store.record("end.flac", None, 295.0, Some(300.0), 2);
        store.record("unknown-length.flac", None, 30.0, None, 3);

        assert_eq!(store.lookup("short.flac", None), None, "a 3 s point is not worth resuming");
        assert_eq!(store.lookup("end.flac", None), None, "a point 5 s from the end means finished");
        assert!(store.lookup("unknown-length.flac", None).is_some(), "without a duration the 5 s rule alone applies");
    }

    #[test]
    fn clear_removes_every_entry_of_one_target_and_keeps_the_others() {
        let store = ResumeStore::open(&temp_path("clear")).expect("open a fresh store");
        store.record("gone.flac", None, 30.0, Some(300.0), 1);
        store.record("gone.pls", Some(0), 30.0, Some(300.0), 2);
        store.record("gone.pls", Some(1), 40.0, Some(300.0), 3);
        store.record("kept.flac", None, 50.0, Some(300.0), 4);

        store.clear(" gone.pls ");

        assert_eq!(store.lookup("gone.pls", Some(0)), None);
        assert_eq!(store.lookup("gone.pls", Some(1)), None);
        assert!(store.lookup("gone.flac", None).is_some(), "another target is untouched");
        assert!(store.lookup("kept.flac", None).is_some(), "another target is untouched");
    }

    #[test]
    fn a_corrupt_file_opens_as_no_store_and_a_missing_file_is_created() {
        let corrupt = temp_path("corrupt");
        std::fs::write(&corrupt, b"this is not a redb database at all").unwrap();
        assert!(ResumeStore::open(&corrupt).is_none(), "a corrupt file means no store, never a panic");

        let folder = std::env::temp_dir().join(format!("playr-resume-test-{}-deep", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let nested = folder.join("missing").join("resume.redb");
        let store = ResumeStore::open(&nested).expect("a missing file in a missing folder is created");
        store.record("song.flac", None, 30.0, Some(300.0), 1);
        drop(store);
        let found = ResumeStore::open(&nested).expect("reopen").lookup("song.flac", None);
        let _ = std::fs::remove_dir_all(&folder);
        assert!(found.is_some());
    }

    #[test]
    fn a_damaged_record_costs_only_its_own_entry() {
        let path = temp_path("damaged_record");
        let store = ResumeStore::open(&path).expect("open a fresh store");
        store.record("good.flac", None, 30.0, Some(300.0), 1);
        let good_key = key("good.flac", None);
        store.record("bad.flac", None, 30.0, Some(300.0), 2);
        let bad_key = key("bad.flac", None);

        // Write a truncated record behind the store's back, the way an older or damaged
        // schema would have left it.
        let db = store.db.as_ref().unwrap();
        let txn = db.begin_write().unwrap();
        {
            let mut t = txn.open_table(RESUME_V1).unwrap();
            t.insert(&bad_key[..], &b"short"[..]).unwrap();
        }
        txn.commit().unwrap();

        assert_eq!(store.lookup("bad.flac", None), None, "an unreadable record is no point");
        assert!(store.lookup("good.flac", None).is_some(), "the other records are untouched");
        assert!(good_key != bad_key);
    }
}
