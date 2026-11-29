//! Resume points: `playr::resume::ResumeStore` and the `Player` that continues a file where it
//! stopped, plus the persisted "audio only" setting.
//!
//! The player tests open the default audio device, so they run one at a time at volume zero.
//! Each runs its body in a fresh copy of this test binary whose data folder (`LOCALAPPDATA` /
//! `XDG_DATA_HOME` / `HOME`) is a private test folder, so the real `resume.redb` is never read
//! or written.

mod common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use common::{finish, fixture_bytes};
use playr::player::{Player, State, Status};
use playr::resume::{self, AUDIO_ONLY, ResumeStore, Stored, clamp_and_filter};

const CHILD: &str = "PLAYR_TEST_CHILD";
const DIR: &str = "PLAYR_TEST_DIR";

fn fresh_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr-resume").join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn store_in(test: &str) -> (ResumeStore, PathBuf) {
    let path = fresh_dir(test).join("resume.redb");
    (ResumeStore::open(&path).expect("a fresh store opens"), path)
}

/// The stored position rounded to the store's centisecond resolution, with its time and duration.
fn point(store: &ResumeStore, target: &str, entry: Option<usize>) -> Option<(u64, f64, Option<f64>)> {
    store.lookup(target, entry).map(|Stored { at, position, duration }| (at, (position * 100.0).round() / 100.0, duration))
}

mod store {
    use super::*;

    #[test]
    fn a_point_is_kept_per_trimmed_target_and_playlist_entry() {
        let (store, _) = store_in("per_entry");

        store.record("  D:\\films\\list.m3u \t", Some(3), 61.25, Some(1800.5), 1_800_000_003);
        store.record("D:\\films\\list.m3u", None, 72.5, Some(900.0), 1_800_000_004);
        store.record("D:\\films\\other.mkv", Some(3), 83.75, None, 1_800_000_005);

        assert_eq!(point(&store, "D:\\films\\list.m3u", Some(3)), Some((1_800_000_003, 61.25, Some(1800.5))));
        assert_eq!(point(&store, " D:\\films\\list.m3u ", None), Some((1_800_000_004, 72.5, Some(900.0))));
        assert_eq!(point(&store, "D:\\films\\other.mkv", Some(3)), Some((1_800_000_005, 83.75, None)));
        assert_eq!(point(&store, "D:\\films\\list.m3u", Some(4)), None, "an entry never recorded");
        assert_eq!(point(&store, "D:\\films\\other.mkv", None), None, "the target alone is not its entry 3");
    }

    #[test]
    fn recording_again_replaces_the_earlier_point() {
        let (store, _) = store_in("replace");
        store.record("song.flac", None, 30.0, Some(300.0), 11);

        store.record("song.flac", None, 95.5, Some(301.0), 22);

        assert_eq!(point(&store, "song.flac", None), Some((22, 95.5, Some(301.0))));
    }

    #[test]
    fn a_point_too_near_the_start_or_the_end_reads_back_as_none() {
        let (store, _) = store_in("filtered");
        let cases = [
            ("under 5 s", 4.5, Some(300.0), false),
            ("5 s", 5.0, Some(300.0), true),
            ("6 s before the end", 294.0, Some(300.0), false),
            ("11 s before the end", 289.0, Some(300.0), true),
            ("late, length unknown", 2000.0, None, true),
        ];
        for (case, position, duration, _) in cases {
            store.record(case, None, position, duration, 1);
        }
        let mut bad = Vec::new();
        for (case, position, duration, kept) in cases {
            let got = point(&store, case, None);
            let expected = kept.then_some((1, position, duration));
            expect!(bad, got == expected, "{case}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn forget_removes_one_entry_of_a_target_and_nothing_else() {
        let (store, _) = store_in("forget");
        store.record("show.m3u", Some(1), 41.0, None, 1);
        store.record("show.m3u", Some(2), 42.0, None, 2);
        store.record("show.m3u", None, 43.0, None, 3);
        store.record("film.mkv", None, 44.0, None, 4);

        store.forget(" show.m3u ", Some(1));

        assert_eq!(point(&store, "show.m3u", Some(1)), None);
        assert_eq!(point(&store, "show.m3u", Some(2)), Some((2, 42.0, None)));
        assert_eq!(point(&store, "show.m3u", None), Some((3, 43.0, None)));
        assert_eq!(point(&store, "film.mkv", None), Some((4, 44.0, None)));
    }

    #[test]
    fn forgetting_a_point_that_was_never_recorded_changes_nothing() {
        let (store, _) = store_in("forget_missing");
        store.record("film.mkv", None, 44.0, None, 4);

        store.forget("film.mkv", Some(0));
        store.forget("never.mkv", None);

        assert_eq!(point(&store, "film.mkv", None), Some((4, 44.0, None)));
    }

    #[test]
    fn clear_removes_every_entry_of_a_target_and_keeps_targets_that_merely_begin_like_it() {
        let (store, _) = store_in("clear");
        store.record("a.m3u", None, 51.0, None, 1);
        store.record("a.m3u", Some(0), 52.0, None, 2);
        store.record("a.m3u", Some(7), 53.0, None, 3);
        store.record("a.m3u8", Some(0), 54.0, None, 4);
        store.record("a.m3u.bak", None, 55.0, None, 5);
        store.record("b.m3u", Some(0), 56.0, None, 6);

        store.clear("\ta.m3u ");

        let remaining: Vec<(&str, Option<usize>, Option<(u64, f64, Option<f64>)>)> = [
            ("a.m3u", None),
            ("a.m3u", Some(0)),
            ("a.m3u", Some(7)),
            ("a.m3u8", Some(0)),
            ("a.m3u.bak", None),
            ("b.m3u", Some(0)),
        ]
        .into_iter()
        .map(|(t, e)| (t, e, point(&store, t, e)))
        .collect();
        assert_eq!(
            remaining,
            [
                ("a.m3u", None, None),
                ("a.m3u", Some(0), None),
                ("a.m3u", Some(7), None),
                ("a.m3u8", Some(0), Some((4, 54.0, None))),
                ("a.m3u.bak", None, Some((5, 55.0, None))),
                ("b.m3u", Some(0), Some((6, 56.0, None))),
            ]
        );
    }

    #[test]
    fn points_and_settings_survive_reopening_the_file() {
        let (store, path) = store_in("reopen");
        store.record("song.flac", Some(2), 123.45, Some(300.5), 1_800_000_777);
        store.set_flag(AUDIO_ONLY, true);
        drop(store);

        let store = ResumeStore::open(&path).expect("reopen");

        assert_eq!(point(&store, "song.flac", Some(2)), Some((1_800_000_777, 123.45, Some(300.5))));
        assert_eq!(store.flag(AUDIO_ONLY), Some(true));
    }

    #[test]
    fn a_setting_reads_back_what_was_set_last_and_settings_are_independent() {
        let (store, _) = store_in("flags");
        assert_eq!(AUDIO_ONLY, "audio_only");
        assert_eq!(store.flag(AUDIO_ONLY), None, "never set");

        store.set_flag(AUDIO_ONLY, true);
        store.set_flag("other_setting", false);
        let first = (store.flag(AUDIO_ONLY), store.flag("other_setting"));
        store.set_flag(AUDIO_ONLY, false);
        store.set_flag("other_setting", true);
        let second = (store.flag(AUDIO_ONLY), store.flag("other_setting"));

        assert_eq!(first, (Some(true), Some(false)));
        assert_eq!(second, (Some(false), Some(true)));
    }

    #[test]
    fn a_corrupt_file_opens_as_no_store() {
        let path = fresh_dir("corrupt").join("resume.redb");
        std::fs::write(&path, b"definitely not a redb file".repeat(40)).unwrap();

        assert!(ResumeStore::open(&path).is_none());
    }

    #[test]
    fn an_absent_store_finds_nothing_and_ignores_every_write() {
        let store = ResumeStore::absent();

        store.record("song.flac", None, 60.0, Some(300.0), 1);
        store.set_flag(AUDIO_ONLY, true);
        store.forget("song.flac", None);
        store.clear("song.flac");

        assert_eq!((store.lookup("song.flac", None), store.flag(AUDIO_ONLY)), (None, None));
    }

    #[test]
    fn clamp_and_filter_keeps_positions_from_5_s_to_10_s_before_a_known_end() {
        let cases: [(&str, f64, Option<f64>, Option<f64>); 16] = [
            ("4.99 s is not started", 4.99, Some(100.0), None),
            ("5 s is started", 5.0, Some(100.0), Some(5.0)),
            ("mid-way", 42.5, Some(100.0), Some(42.5)),
            ("10.1 s before the end", 89.9, Some(100.0), Some(89.9)),
            ("exactly 10 s before the end is the last 10 s", 90.0, Some(100.0), None),
            ("5 s before the end", 95.0, Some(100.0), None),
            ("past the end", 120.0, Some(100.0), None),
            ("no duration", 95.0, None, Some(95.0)),
            ("zero duration is unknown", 95.0, Some(0.0), Some(95.0)),
            ("NaN duration is unknown", 95.0, Some(f64::NAN), Some(95.0)),
            ("a clip shorter than 15 s is always near its end", 6.0, Some(14.0), None),
            ("NaN position", f64::NAN, Some(100.0), None),
            ("infinite position", f64::INFINITY, None, None),
            ("minus infinite position", f64::NEG_INFINITY, None, None),
            ("zero position", 0.0, None, None),
            ("negative position", -7.0, None, None),
        ];
        let mut bad = Vec::new();
        for (case, position, duration, expected) in cases {
            let got = clamp_and_filter(position, duration);
            expect!(bad, got == expected, "{case}: clamp_and_filter({position}, {duration:?}) = {got:?}, expected {expected:?}");
        }
        finish(bad);
    }
}

// ---------------------------------------------------------------------------------------------
// The player, in a child process with a private data folder.

static AUDIO_DEVICE: Mutex<()> = Mutex::new(());

fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

/// In the test process: runs `test` alone in a copy of this binary whose data folder is inside
/// `dir`, and returns false. In that copy: returns true, and the caller runs the test body.
fn in_child(test: &str, dir: &Path) -> bool {
    if is_child() {
        return true;
    }
    let _device = AUDIO_DEVICE.lock().unwrap_or_else(|p| p.into_inner());
    let out = child_command(test, dir).output().expect("start the child test");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{test} failed in the child process:\n{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok. 1 passed"), "{test} did not run in the child process:\n{stdout}");
    false
}

/// A copy of this binary that runs `test` alone with its data folder inside `dir`.
fn child_command(test: &str, dir: &Path) -> Command {
    let data: OsString = dir.join("appdata").into_os_string();
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env(DIR, dir)
        .env("LOCALAPPDATA", &data)
        .env("XDG_DATA_HOME", &data)
        .env("HOME", dir.join("home"));
    command
}

fn test_dir() -> PathBuf {
    PathBuf::from(std::env::var_os(DIR).expect("PLAYR_TEST_DIR"))
}

/// The private `resume.redb`; fails when the data folder is not the test's own.
fn private_store_path() -> PathBuf {
    let path = test_dir().join("appdata").join("playr").join("resume.redb");
    assert_eq!(resume::default_path(), Some(path.clone()), "the private data folder is not in effect");
    path
}

/// A player keeping its resume points in the data folder's `resume.redb`, as the app does.
fn start() -> Player {
    let player = Player::with_files(Box::new(|| {}), None, resume::default_path());
    player.shared.audio.set_volume(0.0);
    player
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .flat_map(|e| {
            let path = e.path();
            if path.is_dir() { files_under(&path) } else { vec![path] }
        })
        .collect()
}

fn wait_for<T>(player: &Player, what: &str, timeout: Duration, mut probe: impl FnMut(&Status) -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        let status = player.shared.status();
        if let Some(value) = probe(&status) {
            return value;
        }
        assert!(
            started.elapsed() < timeout,
            "timed out after {timeout:?} waiting for {what}; position {:.3}, status {status:?}",
            player.shared.position()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The position once a paused player's clock has stopped moving (a device callback that was
/// already running may still finish after the pause): unchanged for 100 ms.
fn settled_position(player: &Player) -> f64 {
    let started = Instant::now();
    let mut last = player.shared.position();
    let mut unchanged_since = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(10));
        let now = player.shared.position();
        if now != last {
            last = now;
            unchanged_since = Instant::now();
        } else if unchanged_since.elapsed() >= Duration::from_millis(100) {
            return now;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "the clock kept moving after pause, at {now:.3}");
    }
}

fn open(player: &Player, target: &str) -> Status {
    player.open(target);
    wait_for(player, &format!("{target} to load"), Duration::from_secs(20), |s| {
        (s.source == target && !matches!(s.state, State::Idle | State::Loading)).then(|| s.clone())
    })
}

fn wait_for_position(player: &Player, at_least: f64) -> f64 {
    wait_for(player, &format!("position {at_least}"), Duration::from_secs(15), |_| {
        let p = player.shared.position();
        (p >= at_least).then_some(p)
    })
}

fn continued_notes(status: &Status) -> Vec<String> {
    status.notes.iter().filter(|n| n.starts_with("Continued from")).cloned().collect()
}

fn note_for(secs: f64) -> String {
    let whole = secs as u64;
    format!("Continued from {}:{:02} (Home: from the start)", whole / 60, whole % 60)
}

/// A mono 16-bit 44.1 kHz WAV of a quiet 440 Hz tone, `secs` long.
fn write_wav(path: &Path, secs: u32) -> String {
    const RATE: u32 = 44_100;
    let samples = RATE * secs;
    let mut bytes = Vec::with_capacity(44 + samples as usize * 2);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(samples * 2).to_le_bytes());
    for n in 0..samples {
        let v = (f64::from(n) * 440.0 * std::f64::consts::TAU / f64::from(RATE)).sin() * 3000.0;
        bytes.extend_from_slice(&(v as i16).to_le_bytes());
    }
    std::fs::write(path, bytes).expect("write wav");
    path.to_str().expect("utf-8 path").to_string()
}

#[test]
fn stopping_a_file_played_past_5_s_and_opening_it_again_continues_from_there() {
    let test = "stopping_a_file_played_past_5_s_and_opening_it_again_continues_from_there";
    if !in_child(test, &fresh_dir("player_stop")) {
        return;
    }
    private_store_path();
    let long = write_wav(&test_dir().join("forty.wav"), 40);
    let player = start();
    let first = open(&player, &long);
    assert_eq!((first.state, first.seekable, first.duration.map(f64::round)), (State::Playing, true, Some(40.0)), "{first:?}");
    assert_eq!(continued_notes(&first), Vec::<String>::new(), "a file never played starts at 0");
    player.seek(12.3);
    wait_for_position(&player, 12.5);
    player.toggle_pause();
    let held = settled_position(&player);

    player.stop();
    wait_for(&player, "idle", Duration::from_secs(15), |s| (s.state == State::Idle).then_some(()));
    let again = open(&player, &long);
    let note = note_for(held);
    let resumed = wait_for(&player, &note, Duration::from_secs(10), |s| continued_notes(s).contains(&note).then(|| player.shared.position()));

    assert_eq!(again.state, State::Playing, "{again:?}");
    assert!((12.5..13.5).contains(&held), "stopped at {held}");
    assert!((held - 0.05..held + 1.0).contains(&resumed), "stopped at {held:.3}, continued at {resumed:.3}");
    assert_eq!(continued_notes(&player.shared.status()), [note]);
}

#[test]
fn a_file_replaced_by_another_open_continues_from_where_it_was_when_opened_again() {
    let test = "a_file_replaced_by_another_open_continues_from_where_it_was_when_opened_again";
    if !in_child(test, &fresh_dir("player_replace")) {
        return;
    }
    private_store_path();
    let long = write_wav(&test_dir().join("forty.wav"), 40);
    let other = test_dir().join("sine.wav");
    std::fs::write(&other, fixture_bytes("sine.wav")).unwrap();
    let other = other.to_str().unwrap().to_string();
    let player = start();
    open(&player, &long);
    player.seek(20.2);
    let before = wait_for_position(&player, 20.4);

    let replacing = open(&player, &other);
    let again = open(&player, &long);
    let resumed = wait_for(&player, "the continued note", Duration::from_secs(10), |s| {
        (!continued_notes(s).is_empty()).then(|| (player.shared.position(), continued_notes(s)))
    });

    assert_eq!((replacing.state, again.state), (State::Playing, State::Playing));
    assert_eq!(continued_notes(&replacing), Vec::<String>::new(), "the other file was never played");
    // Playback ran on for a moment between reading `before` and the replacing open.
    assert!((before - 0.05..before + 1.5).contains(&resumed.0), "was at {before:.3} when replaced, continued at {:.3}", resumed.0);
    let allowed = [note_for(before), note_for(before + 1.0)];
    assert!(resumed.1.len() == 1 && allowed.contains(&resumed.1[0]), "notes {:?}, expected one of {allowed:?}", resumed.1);
}

/// Waits until a dropped Player's thread has let go of the store file.
fn wait_until_store_is_free(path: &Path) {
    let started = Instant::now();
    while ResumeStore::open(path).is_none() {
        assert!(started.elapsed() < Duration::from_secs(10), "the store stayed locked after the player was dropped");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_file_playing_when_the_player_quits_continues_from_there_in_the_next_player() {
    let test = "a_file_playing_when_the_player_quits_continues_from_there_in_the_next_player";
    if !in_child(test, &fresh_dir("player_quit")) {
        return;
    }
    let store_path = private_store_path();
    let long = write_wav(&test_dir().join("forty.wav"), 40);
    let first = start();
    open(&first, &long);
    first.seek(17.3);
    wait_for_position(&first, 17.5);
    first.toggle_pause();
    let held = settled_position(&first);

    drop(first);
    wait_until_store_is_free(&store_path);
    let second = start();
    open(&second, &long);
    let note = note_for(held);
    let resumed = wait_for(&second, &note, Duration::from_secs(10), |s| continued_notes(s).contains(&note).then(|| second.shared.position()));

    assert!((17.5..18.5).contains(&held), "quit at {held}");
    assert!((held - 0.05..held + 1.0).contains(&resumed), "quit at {held:.3}, continued at {resumed:.3}");
}

#[test]
fn a_file_played_to_the_end_starts_at_the_beginning_next_time() {
    let test = "a_file_played_to_the_end_starts_at_the_beginning_next_time";
    if !in_child(test, &fresh_dir("player_end")) {
        return;
    }
    private_store_path();
    let other = test_dir().join("sine.wav");
    std::fs::write(&other, fixture_bytes("sine.wav")).unwrap();
    let other = other.to_str().unwrap().to_string();
    let player = start();
    let mut bad = Vec::new();
    for (case, stop_after_end) in [("stopped after the end", true), ("replaced after the end", false)] {
        let long = write_wav(&test_dir().join(format!("{}.wav", case.replace(' ', "_"))), 30);
        open(&player, &long);
        player.seek(12.2);
        wait_for_position(&player, 12.4);
        player.stop();
        wait_for(&player, "idle", Duration::from_secs(15), |s| (s.state == State::Idle).then_some(()));
        open(&player, &long);
        // The point exists: without the end, the file would continue from it.
        wait_for(&player, "the continued note", Duration::from_secs(10), |s| (!continued_notes(s).is_empty()).then_some(()));

        player.seek(28.5);
        wait_for(&player, "the end", Duration::from_secs(15), |s| (s.state == State::Ended).then_some(()));
        if stop_after_end {
            player.stop();
            wait_for(&player, "idle", Duration::from_secs(15), |s| (s.state == State::Idle).then_some(()));
        } else {
            open(&player, &other);
        }
        let reopened = open(&player, &long);
        // Past the open by the time playback has moved: a resume would have noted and sought by now.
        wait_for_position(&player, 0.3);
        let status = player.shared.status();
        let at = player.shared.position();

        expect!(bad, reopened.state == State::Playing, "{case}: {reopened:?}");
        expect!(bad, continued_notes(&status).is_empty(), "{case}: notes {:?}", status.notes);
        expect!(bad, at < 3.0, "{case}: started at {at:.3}, not at the beginning");
    }
    finish(bad);
}

#[test]
fn audio_only_is_remembered_for_the_next_player_and_leaves_the_picture_out_of_a_video_file() {
    let test = "audio_only_is_remembered_for_the_next_player_and_leaves_the_picture_out_of_a_video_file";
    if !in_child(test, &fresh_dir("player_audio_only")) {
        return;
    }
    let store_path = private_store_path();
    let video = test_dir().join("h264_aac.mp4");
    std::fs::write(&video, fixture_bytes("h264_aac.mp4")).unwrap();
    let video = video.to_str().unwrap().to_string();
    let stored_flag = || {
        wait_until_store_is_free(&store_path);
        ResumeStore::open(&store_path).expect("the store is free").flag(AUDIO_ONLY)
    };

    let first = start();
    let initially = first.shared.audio_only();
    first.set_audio_only(true);
    let sound_only = open(&first, &video);
    drop(first);
    let after_on = stored_flag();

    let second = start();
    let carried_on = second.shared.audio_only();
    second.set_audio_only(false);
    let with_picture = open(&second, &video);
    drop(second);
    let after_off = stored_flag();

    let third = start();
    let carried_off = third.shared.audio_only();

    assert_eq!(initially, false, "a fresh data folder starts with audio only off");
    assert_eq!((sound_only.state, sound_only.video, sound_only.has_audio), (State::Playing, None, true), "{sound_only:?}");
    assert_eq!((after_on, carried_on), (Some(true), true));
    assert_eq!((with_picture.state, with_picture.video, with_picture.has_audio), (State::Playing, Some((320, 240)), true), "{with_picture:?}");
    assert_eq!((after_off, carried_off), (Some(false), false));
}

#[test]
fn player_new_keeps_audio_only_and_resume_points_in_memory_and_writes_nothing_to_the_data_folder() {
    let test = "player_new_keeps_audio_only_and_resume_points_in_memory_and_writes_nothing_to_the_data_folder";
    if !in_child(test, &fresh_dir("player_new_in_memory")) {
        return;
    }
    let store_path = private_store_path();
    let video = test_dir().join("h264_aac.mp4");
    std::fs::write(&video, fixture_bytes("h264_aac.mp4")).unwrap();
    let video = video.to_str().unwrap().to_string();
    let long = write_wav(&test_dir().join("forty.wav"), 40);

    let first = Player::new(Box::new(|| {}));
    first.shared.audio.set_volume(0.0);
    first.set_audio_only(true);
    let on_in_memory = first.shared.audio_only();
    let sound_only = open(&first, &video);
    open(&first, &long);
    first.seek(12.3);
    wait_for_position(&first, 12.5);
    first.stop();
    wait_for(&first, "idle", Duration::from_secs(15), |s| (s.state == State::Idle).then_some(()));
    let reopened = open(&first, &long);
    wait_for_position(&first, 0.3);
    let reopened_notes = continued_notes(&first.shared.status());
    drop(first);

    let second = Player::new(Box::new(|| {}));
    let carried = second.shared.audio_only();
    drop(second);

    assert_eq!(on_in_memory, true, "audio only applies to the running player");
    assert_eq!((sound_only.video, sound_only.has_audio), (None, true), "{sound_only:?}");
    assert_eq!(reopened.state, State::Playing, "{reopened:?}");
    assert_eq!(reopened_notes, Vec::<String>::new(), "Player::new keeps no resume points");
    assert_eq!(carried, false, "a new Player::new starts with audio only off");
    assert!(!store_path.exists(), "Player::new wrote {}", store_path.display());
    assert_eq!(files_under(&test_dir().join("appdata")), Vec::<PathBuf>::new(), "Player::new wrote to the data folder");
}

#[test]
fn a_stored_point_whose_seek_fails_is_given_up_and_playback_starts_at_the_beginning_without_a_note() {
    let test = "a_stored_point_whose_seek_fails_is_given_up_and_playback_starts_at_the_beginning_without_a_note";
    if !in_child(test, &fresh_dir("player_failed_resume_seek")) {
        return;
    }
    let store_path = private_store_path();
    let stretched = test_dir().join("stretched.m4a");
    std::fs::write(&stretched, stretched_dash_audio()).unwrap();
    let stretched = stretched.to_str().unwrap().to_string();
    {
        let mut demux = playr::demux::open_path(Path::new(&stretched)).expect("open the stretched file");
        assert_eq!(demux.info().duration.map(f64::round), Some(60.0), "test precondition: the index promises 60 s");
        assert_eq!(demux.seek(25.0), Err("seek position is past the end".to_string()), "test precondition: the seek fails");
        assert_eq!(demux.seek(0.0), Ok(0.0), "test precondition: the start can still be sought after the failed seek");
    }
    // 25 s of a 60 s file: a point the resume rule keeps.
    ResumeStore::open(&store_path).expect("the store").record(&stretched, None, 25.0, Some(60.0), 1_800_000_888);
    let player = start();

    let status = open(&player, &stretched);
    // The state turns Playing before the resume runs, so the failed seek's 25 s can be read
    // for a moment before the fallback to 0: wait for the outcome, which must then stay there.
    let started = Instant::now();
    let mut below_since_start = false;
    let at = loop {
        let p = player.shared.position();
        if p < 2.0 {
            below_since_start = true;
            if p >= 0.3 {
                break p;
            }
        } else {
            assert!(!below_since_start, "playback went back to {p:.3} after starting near 0; {:?}", player.shared.status());
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "playback is at {p:.3}, not playing from the beginning; {:?}",
            player.shared.status()
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let after = player.shared.status();
    drop(player);
    let kept = ResumeStore::open(&store_path).expect("the store").lookup(&stretched, None);

    assert_eq!((status.state, status.duration.map(f64::round)), (State::Playing, Some(60.0)), "{status:?}");
    assert_eq!((after.state, continued_notes(&after)), (State::Playing, vec![]), "{after:?}");
    assert!((0.3..2.0).contains(&at), "playback is at {at:.3}");
    assert_eq!(kept, None, "the unreachable 25 s point is still stored");
}

/// dash_audio.m4a (12 s of sound) with the subsegment durations of its `sidx` index multiplied
/// by 5: the file now claims 60 s, so a seek beyond the 12 s that are there fails.
fn stretched_dash_audio() -> Vec<u8> {
    let mut m4a = fixture_bytes("dash_audio.m4a");
    let at = m4a.windows(4).position(|w| w == b"sidx").expect("a sidx box") + 4;
    // Full box header (4), reference_ID (4), timescale (4), earliest time and first offset
    // (8 + 8 in version 1, 4 + 4 in version 0), reserved (2), then the reference count.
    let count_at = at + 12 + if m4a[at] == 1 { 16 } else { 8 } + 2;
    let count = u16::from_be_bytes([m4a[count_at], m4a[count_at + 1]]) as usize;
    assert!(count > 0, "test precondition: the sidx box lists subsegments");
    for r in 0..count {
        // Each reference: type and size (4), subsegment duration (4), SAP fields (4).
        let field = count_at + 2 + r * 12 + 4;
        let duration = u32::from_be_bytes(m4a[field..field + 4].try_into().unwrap());
        m4a[field..field + 4].copy_from_slice(&(duration * 5).to_be_bytes());
    }
    m4a
}

const PHASE: &str = "PLAYR_TEST_PHASE";

#[test]
fn a_point_is_saved_every_10_s_so_a_process_that_ends_without_stopping_leaves_one() {
    let test = "a_point_is_saved_every_10_s_so_a_process_that_ends_without_stopping_leaves_one";
    if !is_child() {
        let dir = fresh_dir("player_periodic");
        {
            let _device = AUDIO_DEVICE.lock().unwrap_or_else(|p| p.into_inner());
            let out = child_command(test, &dir).env(PHASE, "play").output().expect("start the playing child");
            let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && stdout.contains("PLAYED AND EXITING"), "the playing child failed:\n{stdout}\n{stderr}");
        }
        assert!(!in_child(test, &dir));
        return;
    }
    let long = test_dir().join("forty.wav");
    let exit_file = test_dir().join("position_at_exit.txt");
    if std::env::var(PHASE).as_deref() == Ok("play") {
        private_store_path();
        let long = write_wav(&long, 40);
        let player = start();
        open(&player, &long);
        player.seek(12.3);
        // More than 10 s of playing since the open, so one periodic save has happened.
        let at_exit = wait_for(&player, "11.5 s of playing", Duration::from_secs(30), |_| {
            let p = player.shared.position();
            (p >= 24.0).then_some(p)
        });
        std::fs::write(&exit_file, at_exit.to_string()).unwrap();
        println!("PLAYED AND EXITING");
        // Ends the process with the player still running: no Stop, no Quit, no drop.
        std::process::exit(0);
    }
    private_store_path();
    let at_exit: f64 = std::fs::read_to_string(&exit_file).expect("the playing child wrote its position").parse().unwrap();
    let player = start();

    open(&player, long.to_str().unwrap());
    let (resumed, notes) = wait_for(&player, "the continued note", Duration::from_secs(10), |s| {
        (!continued_notes(s).is_empty()).then(|| (player.shared.position(), continued_notes(s)))
    });

    // The last periodic save came about 10 s after the open, near 22.3 s; the process ended at
    // `at_exit` (>= 24 s) without saving.
    assert!((21.0..at_exit - 1.0).contains(&resumed), "exited at {at_exit:.3}, continued at {resumed:.3}");
    // The note names the stored second, which may be the one before the position read here.
    let allowed = [note_for(resumed), note_for(resumed - 1.0)];
    assert!(notes.len() == 1 && allowed.contains(&notes[0]), "notes {notes:?}, expected one of {allowed:?}");
}

#[test]
fn a_stored_point_of_an_unseekable_stream_is_neither_used_nor_dropped() {
    let test = "a_stored_point_of_an_unseekable_stream_is_neither_used_nor_dropped";
    if !in_child(test, &fresh_dir("player_unseekable")) {
        return;
    }
    let store_path = private_store_path();
    let server = common::http::RadioServer::start(fixture_bytes("radio.mp3"));
    let url = server.url("/stream");
    ResumeStore::open(&store_path).expect("the store").record(&url, None, 20.0, None, 1_800_000_555);
    let player = start();

    let status = open(&player, &url);
    wait_for_position(&player, 0.5);
    let notes = continued_notes(&player.shared.status());
    let at = player.shared.position();
    drop(player);

    assert_eq!((status.state, status.seekable, status.live), (State::Playing, false, true), "{status:?}");
    assert_eq!(notes, Vec::<String>::new());
    assert!(at < 5.0, "the stream played from {at:.3}");
    let kept = ResumeStore::open(&store_path).expect("the store").lookup(&url, None);
    assert_eq!(kept, Some(Stored { at: 1_800_000_555, position: 20.0, duration: None }));
}

#[test]
fn in_a_playlist_each_entry_continues_from_its_own_point() {
    let test = "in_a_playlist_each_entry_continues_from_its_own_point";
    if !in_child(test, &fresh_dir("player_playlist")) {
        return;
    }
    private_store_path();
    let dir = test_dir();
    write_wav(&dir.join("one.wav"), 40);
    write_wav(&dir.join("two.wav"), 40);
    let pls = dir.join("evening.pls");
    std::fs::write(&pls, "[playlist]\nFile1=one.wav\nTitle1=One\nFile2=two.wav\nTitle2=Two\nNumberOfEntries=2\n").unwrap();
    let pls = pls.to_str().unwrap().to_string();
    let player = start();
    let open_entry = |index: usize| {
        player.open_entry(pls.clone(), index);
        wait_for(&player, &format!("entry {index}"), Duration::from_secs(20), |s| {
            (s.source == pls && s.entry == index && s.state == State::Playing).then(|| s.clone())
        })
    };
    open_entry(1);
    player.seek(15.3);
    wait_for_position(&player, 15.5);
    player.toggle_pause();
    let held = settled_position(&player);
    player.stop();
    wait_for(&player, "idle", Duration::from_secs(15), |s| (s.state == State::Idle).then_some(()));

    let first = open_entry(0);
    wait_for_position(&player, 0.3);
    let first_notes = continued_notes(&player.shared.status());
    let first_at = player.shared.position();
    let second = open_entry(1);
    let note = note_for(held);
    let resumed = wait_for(&player, &note, Duration::from_secs(10), |s| continued_notes(s).contains(&note).then(|| player.shared.position()));

    assert_eq!((first.title.as_str(), second.title.as_str()), ("One", "Two"));
    assert_eq!(first_notes, Vec::<String>::new(), "entry 0 has no point of its own");
    assert!(first_at < 3.0, "entry 0 started at {first_at:.3}");
    assert!((held - 0.05..held + 1.0).contains(&resumed), "entry 1 stopped at {held:.3}, continued at {resumed:.3}");
}

#[test]
fn a_stored_point_past_the_end_of_a_file_that_got_shorter_starts_at_the_beginning_without_a_note() {
    let test = "a_stored_point_past_the_end_of_a_file_that_got_shorter_starts_at_the_beginning_without_a_note";
    if !in_child(test, &fresh_dir("player_point_past_end")) {
        return;
    }
    let store_path = private_store_path();
    let short = test_dir().join("sine.wav");
    std::fs::write(&short, fixture_bytes("sine.wav")).unwrap();
    let short = short.to_str().unwrap().to_string();
    // Recorded when the file at this path was 60 s long; the file there now lasts 3 s, so 30 s
    // is past its end and within the last 10 s of the duration now known.
    ResumeStore::open(&store_path).expect("the store").record(&short, None, 30.0, Some(60.0), 1_800_000_667);
    let player = start();

    let status = open(&player, &short);
    let at = wait_for_position(&player, 0.3);
    let after = player.shared.status();

    assert_eq!(status.duration.map(f64::round), Some(3.0), "{status:?}");
    assert_eq!(continued_notes(&after), Vec::<String>::new(), "{after:?}");
    assert!(at < 2.0, "playback is at {at:.3}, not at the beginning");
}

#[test]
fn a_video_file_without_sound_keeps_its_picture_under_audio_only() {
    let test = "a_video_file_without_sound_keeps_its_picture_under_audio_only";
    if !in_child(test, &fresh_dir("player_video_only")) {
        return;
    }
    private_store_path();
    let video = test_dir().join("dash_video.mp4");
    std::fs::write(&video, fixture_bytes("dash_video.mp4")).unwrap();
    let player = start();
    player.set_audio_only(true);

    let status = open(&player, video.to_str().unwrap());

    assert!(player.shared.audio_only());
    assert_eq!((status.state, status.video, status.has_audio), (State::Playing, Some((160, 120)), false), "{status:?}");
}

#[test]
fn an_open_followed_at_once_by_a_seek_goes_to_the_seek_not_to_the_stored_point() {
    let test = "an_open_followed_at_once_by_a_seek_goes_to_the_seek_not_to_the_stored_point";
    if !in_child(test, &fresh_dir("player_open_with_seek")) {
        return;
    }
    let store_path = private_store_path();
    let long = write_wav(&test_dir().join("forty.wav"), 40);
    ResumeStore::open(&store_path).expect("the store").record(&long, None, 20.0, Some(40.0), 1_800_000_777);
    let player = start();

    // Both commands are queued before the pipeline handles the open, as a quality switch does.
    player.open(long.clone());
    player.seek(7.0);
    let status = wait_for(&player, "the file to load", Duration::from_secs(20), |s| {
        (s.source == long && !matches!(s.state, State::Idle | State::Loading)).then(|| s.clone())
    });
    let at = wait_for_position(&player, 7.2);
    let notes = continued_notes(&player.shared.status());

    assert_eq!(status.state, State::Playing, "{status:?}");
    assert_eq!(notes, Vec::<String>::new(), "the stored point was used although the open brought its own seek");
    assert!(at < 9.0, "playback is at {at:.3}, not near the seek to 7 s");
}
