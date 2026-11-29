//! Favourites and watch later: `playr::library` - the category and canonical form of a target,
//! `Entry::new`, the entry for and the end of what the player shows, `select` / `counts`, and
//! the `Library` store in `library.redb`.
//!
//! Every store lives in a fresh folder under Cargo's test temp directory. The one test that
//! needs playr's data folder runs in a copy of this binary whose `LOCALAPPDATA` /
//! `XDG_DATA_HOME` / `HOME` point into a private test folder, so the real data folder is never
//! read or written.

mod common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::finish;
use playr::library::{self, Category, Entry, Library, List, Order, canonical, counts, entry_for, select, spotify_item_markable, watched};
use playr::player::{State, Status};
use playr::spotify::{self, Playlist};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

/// A station of the built-in radio list (`src/radio.rs`, "Capital FM London").
const STATION: &str = "http://media-ice.musicradio.com/CapitalMP3";
/// The canonical addresses of two YouTube videos.
const YT_A: &str = "https://www.youtube.com/watch?v=aB3_-x9Zq0Y";
const YT_Z: &str = "https://www.youtube.com/watch?v=zZ9_-x8Yq1X";

fn fresh_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr-library").join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn entry(target: &str, title: &str, subtitle: &str, category: Category, thumb: Option<&str>, added: u64) -> Entry {
    Entry::new(target, title, subtitle, category, thumb.map(str::to_string), added)
}

/// The entries of `list`, sorted by target: the order after reopening is not part of the contract.
fn sorted(library: &Library, list: List) -> Vec<Entry> {
    let mut entries = library.entries(list).to_vec();
    entries.sort_by(|a, b| a.target.cmp(&b.target));
    entries
}

fn targets(entries: &[&Entry]) -> Vec<String> {
    entries.iter().map(|e| e.target.clone()).collect()
}

mod category_of_target {
    use super::*;

    #[test]
    fn each_kind_of_target_gets_its_category() {
        // (case, target, live, expected)
        let cases: [(&str, &str, bool, Category); 27] = [
            ("youtube watch page", "https://www.youtube.com/watch?v=dQw4w9WgXcQ", false, Category::YouTube),
            ("youtube short", "https://youtube.com/shorts/aB3_-x9Zq0Y", false, Category::YouTube),
            ("youtu.be short link", "https://youtu.be/aB3_-x9Zq0Y", false, Category::YouTube),
            ("youtube with whitespace around", "  https://youtu.be/aB3_-x9Zq0Y \t", false, Category::YouTube),
            ("youtube watch page without a valid id", "https://www.youtube.com/watch?v=short", false, Category::Url),
            ("spotify uri", "spotify:track:4uLU6hMCjMI75M1A2tKUQC", false, Category::Spotify),
            ("spotify uri in upper case", "SPOTIFY:TRACK:4uLU6hMCjMI75M1A2tKUQC", false, Category::Spotify),
            ("open.spotify.com track", "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC", false, Category::Spotify),
            ("open.spotify.com playlist", "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M", false, Category::Spotify),
            ("open.spotify.com episode over http", "http://open.spotify.com/episode/512ojhOuo1ktJprKbVcKyQ", false, Category::Spotify),
            ("open.spotify.com without a scheme", "open.spotify.com/album/1DFixLWuPkv3KT3TnV35m3", false, Category::Spotify),
            ("open.spotify.com in upper case", "HTTPS://OPEN.SPOTIFY.COM/TRACK/4uLU6hMCjMI75M1A2tKUQC", false, Category::Spotify),
            ("a host that only begins like open.spotify.com", "https://open.spotify.com.example.org/track/x", false, Category::Url),
            ("a host that only ends like open.spotify.com", "https://notopen.spotify.com/track/x", false, Category::Url),
            ("station of the radio list", STATION, false, Category::Radio),
            ("station of the radio list with whitespace around", " http://media-ice.musicradio.com/CapitalMP3 ", false, Category::Radio),
            ("live arbitrary address", "https://stream.example.net:8443/live.aac", true, Category::Radio),
            ("live local path", "D:\\captures\\tuner.ts", true, Category::Radio),
            ("http address", "http://media.example.org/talk.mp3", false, Category::Url),
            ("https address", "https://media.example.org/films/clip.mp4", false, Category::Url),
            ("https address in upper case", "HTTPS://MEDIA.EXAMPLE.ORG/CLIP.MP4", false, Category::Url),
            ("windows path", "D:\\music\\album\\song.flac", false, Category::File),
            ("relative path", "videos/holiday 2024.mkv", false, Category::File),
            ("unc path", "\\\\nas\\media\\film.mkv", false, Category::File),
            ("other scheme", "ftp://files.example.org/a.mp3", false, Category::File),
            ("a file named like a service", "spotify.mp3", false, Category::File),
            ("empty", "", false, Category::File),
        ];
        let mut bad = Vec::new();
        for (case, target, live, expected) in cases {
            let got = Category::of_target(target, live);
            expect!(bad, got == expected, "{case}: of_target({target:?}, {live}) = {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn youtube_and_spotify_win_over_live_and_live_wins_over_url_and_file() {
        // (case, target, expected with live = true)
        let cases: [(&str, &str, Category); 4] = [
            ("youtube over live", "https://www.youtube.com/watch?v=dQw4w9WgXcQ", Category::YouTube),
            ("spotify over live", "https://open.spotify.com/episode/512ojhOuo1ktJprKbVcKyQ", Category::Spotify),
            ("live over url", "http://media.example.org/talk.mp3", Category::Radio),
            ("live over file", "videos/holiday 2024.mkv", Category::Radio),
        ];
        let mut bad = Vec::new();
        for (case, target, expected) in cases {
            let got = Category::of_target(target, true);
            expect!(bad, got == expected, "{case}: of_target({target:?}, true) = {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn the_categories_are_files_radio_urls_youtube_spotify_in_that_order() {
        let labels: Vec<&str> = Category::ALL.iter().map(|c| c.label()).collect();

        assert_eq!(Category::ALL, [Category::File, Category::Radio, Category::Url, Category::YouTube, Category::Spotify]);
        assert_eq!(labels, ["Files", "Radio", "URLs", "YouTube", "Spotify"]);
    }
}

mod entry_new {
    use super::*;

    #[test]
    fn keeps_every_field_trims_title_and_subtitle_and_makes_the_target_canonical() {
        let got = entry("  https://youtu.be/aB3_-x9Zq0Y \t", "  Night Drive ", "\tSynth Channel  ", Category::YouTube, Some("https://i.ytimg.com/vi/aB3_-x9Zq0Y/mqdefault.jpg"), 1_800_000_042);

        assert_eq!(
            got,
            Entry {
                target: YT_A.to_string(),
                title: "Night Drive".to_string(),
                subtitle: "Synth Channel".to_string(),
                category: Category::YouTube,
                thumb: Some("https://i.ytimg.com/vi/aB3_-x9Zq0Y/mqdefault.jpg".to_string()),
                added: 1_800_000_042,
            }
        );
    }

    #[test]
    fn an_empty_or_blank_title_falls_back_to_the_last_segment_or_the_whole_target() {
        // (case, target, title, expected title)
        let cases: [(&str, &str, &str, &str); 10] = [
            ("windows path, empty title", "D:\\music\\album\\song.flac", "", "song.flac"),
            ("unix path, blank title", "/home/ann/videos/clip.mp4", "   ", "clip.mp4"),
            ("address, tab title", "https://media.example.org/radio/stream", "\t", "stream"),
            ("address with trailing slashes", "https://media.example.org/radio/stream//", "", "stream"),
            ("folder with a trailing backslash", "C:\\films\\", "", "films"),
            ("target with whitespace around", "  D:\\music\\b.mp3  ", "", "b.mp3"),
            ("no separator", "song.flac", "", "song.flac"),
            ("a spotify uri falls back on its canonical address", "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "", "4uLU6hMCjMI75M1A2tKUQC"),
            ("only separators", "///", "", "///"),
            ("a real title is kept", "D:\\music\\album\\song.flac", "My Song", "My Song"),
        ];
        let mut bad = Vec::new();
        for (case, target, title, expected) in cases {
            let got = Entry::new(target, title, "", Category::File, None, 7).title;
            expect!(bad, got == expected, "{case}: Entry::new({target:?}, {title:?}).title = {got:?}, expected {expected:?}");
        }
        finish(bad);
    }
}

mod canonical_form {
    use super::*;

    #[test]
    fn video_links_and_spotify_items_get_one_address_and_everything_else_is_trimmed() {
        // (case, target, expected)
        let cases: [(&str, &str, &str); 20] = [
            ("youtu.be", "https://youtu.be/aB3_-x9Zq0Y", YT_A),
            ("youtu.be with a start time", "http://youtu.be/aB3_-x9Zq0Y?t=5", YT_A),
            ("shorts", "https://youtube.com/shorts/aB3_-x9Zq0Y", YT_A),
            ("mobile watch page with a start time", "https://m.youtube.com/watch?v=aB3_-x9Zq0Y&t=30", YT_A),
            ("watch page with the id after another parameter", "https://www.youtube.com/watch?t=30&v=aB3_-x9Zq0Y", YT_A),
            ("the canonical address itself", YT_A, YT_A),
            ("whitespace around", " \thttps://youtu.be/aB3_-x9Zq0Y  ", YT_A),
            ("video in a list stays as given", "https://www.youtube.com/watch?v=aB3_-x9Zq0Y&list=PLx9Yt4Rk2", "https://www.youtube.com/watch?v=aB3_-x9Zq0Y&list=PLx9Yt4Rk2"),
            ("youtu.be in a list stays as given, trimmed", "  https://youtu.be/aB3_-x9Zq0Y?list=PLx9Yt4Rk2 ", "https://youtu.be/aB3_-x9Zq0Y?list=PLx9Yt4Rk2"),
            ("spotify link with ?si=", "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC?si=a1b2c3", "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC"),
            ("spotify link with an intl- prefix", "https://open.spotify.com/intl-pl/album/1DFixLWuPkv3KT3TnV35m3", "https://open.spotify.com/album/1DFixLWuPkv3KT3TnV35m3"),
            ("spotify link over http", "http://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M", "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M"),
            ("spotify track uri", "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC"),
            ("spotify episode uri", " spotify:episode:512ojhOuo1ktJprKbVcKyQ ", "https://open.spotify.com/episode/512ojhOuo1ktJprKbVcKyQ"),
            ("spotify show link", "https://open.spotify.com/show/2MAi0BvDc6GTFvKFPXnkCL", "https://open.spotify.com/show/2MAi0BvDc6GTFvKFPXnkCL"),
            ("spotify id of the wrong length stays as given", "https://open.spotify.com/track/short?si=x", "https://open.spotify.com/track/short?si=x"),
            ("radio station", STATION, STATION),
            ("windows path, trimmed", "  D:\\music\\a.mp3\t", "D:\\music\\a.mp3"),
            ("other address, trimmed", " https://media.example.org/a.mp4 ", "https://media.example.org/a.mp4"),
            ("blank", "   ", ""),
        ];
        let mut bad = Vec::new();
        for (case, target, expected) in cases {
            let got = canonical(target);
            expect!(bad, got == expected, "{case}: canonical({target:?}) = {got:?}, expected {expected:?}");
        }
        finish(bad);
    }
}

/// A status of `state` for `source` titled `title`; every other field at its default.
fn status(state: State, source: &str, title: &str) -> Status {
    Status { state, source: source.to_string(), title: title.to_string(), ..Status::default() }
}

fn playlist(name: &str, entries: usize) -> Arc<Playlist> {
    let entries = (0..entries)
        .map(|i| spotify::Entry { title: format!("Song {i}"), subtitle: format!("Artist {i}"), duration: Some(180.0 + i as f64), audio: None })
        .collect();
    Arc::new(Playlist { name: name.to_string(), entries, start: 0 })
}

mod entry_for_status {
    use super::*;

    #[test]
    fn a_playing_youtube_video_gets_its_canonical_address_title_and_picture() {
        let got = entry_for(&status(State::Playing, "https://youtu.be/aB3_-x9Zq0Y", "Night Drive"), 1_800_000_101);

        assert_eq!(
            got,
            Some(Entry {
                target: YT_A.to_string(),
                title: "Night Drive".to_string(),
                subtitle: String::new(),
                category: Category::YouTube,
                thumb: Some("https://i.ytimg.com/vi/aB3_-x9Zq0Y/mqdefault.jpg".to_string()),
                added: 1_800_000_101,
            })
        );
    }

    #[test]
    fn an_ended_file_gets_its_folder_as_subtitle_and_no_picture() {
        let got = entry_for(&status(State::Ended, "D:/films/holiday/clip.mkv", "clip"), 1_800_000_102);

        assert_eq!(
            got,
            Some(Entry {
                target: "D:/films/holiday/clip.mkv".to_string(),
                title: "clip".to_string(),
                subtitle: "D:/films/holiday".to_string(),
                category: Category::File,
                thumb: None,
                added: 1_800_000_102,
            })
        );
    }

    #[test]
    fn a_list_is_titled_by_its_name_and_other_kinds_get_neither_subtitle_nor_picture() {
        let spotify_list = Status { playlist: Some(playlist("Road Trip", 3)), entry: 1, ..status(State::Playing, "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M", "Song 1") };
        let live = Status { live: true, ..status(State::Playing, "https://stream.example.net/live.aac", "Night Jazz") };
        let address = status(State::Playing, "https://media.example.org/films/clip.mp4", "clip.mp4");
        // (case, status, expected (title, subtitle, category, thumb))
        let cases: [(&str, Status, (&str, &str, Category, Option<String>)); 3] = [
            ("spotify list", spotify_list, ("Road Trip", "", Category::Spotify, None)),
            ("live stream", live, ("Night Jazz", "", Category::Radio, None)),
            ("other address", address, ("clip.mp4", "", Category::Url, None)),
        ];
        let mut bad = Vec::new();
        for (case, status, expected) in cases {
            let got = entry_for(&status, 9).map(|e| (e.title, e.subtitle, e.category, e.thumb));
            let expected = Some((expected.0.to_string(), expected.1.to_string(), expected.2, expected.3));
            expect!(bad, got == expected, "{case}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn an_empty_title_falls_back_to_the_file_name() {
        let got = entry_for(&status(State::Playing, "D:/music/album/track07.flac", "  "), 3).map(|e| e.title);

        assert_eq!(got, Some("track07.flac".to_string()));
    }

    #[test]
    fn nothing_while_idle_loading_or_failed_or_without_a_source() {
        let cases = [
            ("idle", status(State::Idle, "D:/music/a.flac", "a")),
            ("loading", status(State::Loading, "D:/music/a.flac", "a")),
            ("failed", status(State::Failed, "D:/music/a.flac", "a")),
            ("playing a blank source", status(State::Playing, "  \t", "a")),
            ("ended with an empty source", status(State::Ended, "", "a")),
        ];
        let mut bad = Vec::new();
        for (case, status) in cases {
            let got = entry_for(&status, 1);
            expect!(bad, got.is_none(), "{case}: {got:?}, expected None");
        }
        finish(bad);
    }
}

mod watched_to_the_end {
    use super::*;

    #[test]
    fn an_ending_is_reported_once_and_again_after_something_else_was_shown() {
        let ended = status(State::Ended, "https://youtu.be/aB3_-x9Zq0Y", "Night Drive");
        let mut seen = None;

        let first = watched(&ended, &mut seen);
        let seen_after_first = seen.clone();
        let repeat = watched(&ended, &mut seen);
        let replay = watched(&status(State::Playing, "https://youtu.be/aB3_-x9Zq0Y", "Night Drive"), &mut seen);
        let seen_after_replay = seen.clone();
        let again = watched(&ended, &mut seen);

        let source = Some("https://youtu.be/aB3_-x9Zq0Y".to_string());
        assert_eq!((first, seen_after_first), (source.clone(), source.clone()));
        assert_eq!(repeat, None, "the same ending twice");
        assert_eq!((replay, seen_after_replay), (None, None));
        assert_eq!(again, source, "a new ending of the same source");
    }

    #[test]
    fn another_source_ending_is_reported_even_while_the_previous_ending_is_remembered() {
        let mut seen = Some("D:/music/a.flac".to_string());

        let got = watched(&status(State::Ended, "D:/music/b.flac", "b"), &mut seen);

        assert_eq!((got, seen), (Some("D:/music/b.flac".to_string()), Some("D:/music/b.flac".to_string())));
    }

    #[test]
    fn states_other_than_ended_and_a_blank_source_report_nothing_and_forget_the_ending() {
        let cases = [
            ("idle", status(State::Idle, "D:/music/a.flac", "a")),
            ("loading", status(State::Loading, "D:/music/a.flac", "a")),
            ("playing", status(State::Playing, "D:/music/a.flac", "a")),
            ("failed", status(State::Failed, "D:/music/a.flac", "a")),
            ("ended with a blank source", status(State::Ended, "  ", "a")),
        ];
        let mut bad = Vec::new();
        for (case, status) in cases {
            let mut seen = Some("D:/music/a.flac".to_string());
            let got = watched(&status, &mut seen);
            expect!(bad, (got.is_none(), seen.is_none()) == (true, true), "{case}: watched = {got:?}, seen = {seen:?}, expected (None, None)");
        }
        finish(bad);
    }

    #[test]
    fn a_list_counts_as_watched_only_when_its_last_entry_ends() {
        let source = "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M";
        // (case, entries, entry, expected)
        let cases: [(&str, usize, usize, bool); 5] = [
            ("first of three", 3, 0, false),
            ("second of three", 3, 1, false),
            ("last of three", 3, 2, true),
            ("only entry", 1, 0, true),
            ("an index past the end", 3, 5, true),
        ];
        let mut bad = Vec::new();
        for (case, entries, entry, expected) in cases {
            let ended = Status { playlist: Some(playlist("Road Trip", entries)), entry, ..status(State::Ended, source, "Song") };
            let got = watched(&ended, &mut None);
            let expected = expected.then(|| source.to_string());
            expect!(bad, got == expected, "{case}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn removing_the_watched_source_from_watch_later_leaves_the_favourite() {
        let mut library = Library::in_memory();
        let video = entry("https://youtu.be/aB3_-x9Zq0Y", "Night Drive", "", Category::YouTube, None, 51);
        library.add(List::Favourites, video.clone());
        library.add(List::Later, video.clone());

        let source = watched(&status(State::Ended, "https://youtu.be/aB3_-x9Zq0Y", "Night Drive"), &mut None).expect("the ending is reported");
        let removed = library.remove(List::Later, &source);

        assert_eq!(removed, true);
        assert_eq!((sorted(&library, List::Favourites), sorted(&library, List::Later)), (vec![video], vec![]));
    }
}

#[test]
fn a_spotify_item_is_markable_only_when_it_plays_and_does_not_open_a_page() {
    let got = [(true, false), (true, true), (false, false), (false, true)].map(|(playable, opens_page)| spotify_item_markable(playable, opens_page));

    assert_eq!(got, [true, false, false, false]);
}

mod select_and_counts {
    use super::*;

    fn sample() -> Vec<Entry> {
        vec![
            entry("D:\\music\\abba\\dancing.flac", "Dancing Queen", "ABBA Gold", Category::File, None, 300),
            entry(STATION, "Capital FM London", "Pop", Category::Radio, None, 500),
            entry(YT_A, "Żółw i zając", "Bajki Polskie", Category::YouTube, None, 100),
            entry("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC", "kayak trip", "Łódź Sounds", Category::Spotify, None, 400),
            entry(YT_Z, "Mars landing", "Space Channel", Category::YouTube, None, 200),
        ]
    }

    #[test]
    fn a_category_and_a_query_pick_the_matching_entries() {
        let entries = sample();
        // (case, category, query, expected targets in Newest order)
        let cases: [(&str, Option<Category>, &str, Vec<&str>); 13] = [
            (
                "no category and no query: everything",
                None,
                "",
                vec![STATION, "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC", "D:\\music\\abba\\dancing.flac", YT_Z, YT_A],
            ),
            ("one category", Some(Category::YouTube), "", vec![YT_Z, YT_A]),
            ("a category with no entries", Some(Category::Url), "", vec![]),
            ("blank query is no query", Some(Category::Radio), "  \t ", vec![STATION]),
            ("word in the title, other case", None, "QUEEN", vec!["D:\\music\\abba\\dancing.flac"]),
            ("words from title and subtitle", None, "dancing gold", vec!["D:\\music\\abba\\dancing.flac"]),
            ("one word missing excludes it", None, "dancing silver", vec![]),
            ("word only in the target", None, "musicradio", vec![STATION]),
            ("query without diacritics finds a title with them", None, "zolw zajac", vec![YT_A]),
            ("query with diacritics finds them too", None, "ŻÓŁW", vec![YT_A]),
            ("diacritics in the subtitle", None, "lodz", vec!["https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC"]),
            ("category filter rejects a matching entry of another category", Some(Category::File), "capital", vec![]),
            ("query and category together", Some(Category::YouTube), "channel", vec![YT_Z]),
        ];
        let mut bad = Vec::new();
        for (case, category, query, expected) in cases {
            let got = targets(&select(&entries, category, query, Order::Newest));
            expect!(bad, got == expected, "{case}: select({category:?}, {query:?}) = {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn newest_puts_the_latest_added_first() {
        let entries = sample();

        let added: Vec<u64> = select(&entries, None, "", Order::Newest).iter().map(|e| e.added).collect();

        assert_eq!(added, [500, 400, 300, 200, 100]);
    }

    #[test]
    fn title_order_ignores_case_and_polish_diacritics() {
        let entries = vec![
            entry("t1", "mars landing", "", Category::File, None, 1),
            entry("t2", "Łódź nocą", "", Category::File, None, 2),
            entry("t3", "Banana", "", Category::File, None, 3),
            entry("t4", "kayak trip", "", Category::File, None, 4),
            entry("t5", "apple", "", Category::File, None, 5),
            entry("t6", "Zebra", "", Category::File, None, 6),
        ];

        let titles: Vec<&str> = select(&entries, None, "", Order::Title).iter().map(|e| e.title.as_str()).collect();

        // "Łódź" sorts as "lodz": after "kayak", before "mars"; "Banana" before "kayak" despite case.
        assert_eq!(titles, ["apple", "Banana", "kayak trip", "Łódź nocą", "mars landing", "Zebra"]);
    }

    #[test]
    fn no_entries_select_nothing() {
        assert_eq!(select(&[], None, "", Order::Title), Vec::<&Entry>::new());
    }

    #[test]
    fn counts_are_per_category_in_category_all_order() {
        let mut entries = Vec::new();
        for (category, n) in [(Category::File, 1), (Category::Url, 2), (Category::YouTube, 3), (Category::Spotify, 4)] {
            for i in 0..n {
                entries.push(entry(&format!("{category:?}-{i}"), "", "", category, None, i));
            }
        }

        assert_eq!(counts(&entries), [1, 0, 2, 3, 4]);
        assert_eq!(counts(&[]), [0; 5]);
    }
}

mod store {
    use super::*;

    fn song() -> Entry {
        entry("D:\\music\\song.flac", "Song", "Album", Category::File, None, 1_800_000_011)
    }

    fn video() -> Entry {
        entry("https://youtu.be/aB3_-x9Zq0Y", "Night Drive", "Synth Channel", Category::YouTube, Some("https://i.ytimg.com/vi/aB3_-x9Zq0Y/mqdefault.jpg"), 1_800_000_022)
    }

    fn station() -> Entry {
        entry(STATION, "Capital FM London", "Pop", Category::Radio, None, 1_800_000_033)
    }

    fn open_in(test: &str) -> (Library, PathBuf) {
        let path = fresh_dir(test).join("nested").join("deeper").join("library.redb");
        (Library::open(&path), path)
    }

    /// The keys of a raw redb table, to see what reached the file.
    fn raw_keys(path: &Path, table: &str) -> Vec<String> {
        let db = Database::create(path).expect("open the store file directly");
        let txn = db.begin_read().unwrap();
        let def: TableDefinition<&str, &str> = TableDefinition::new(table);
        let Ok(t) = txn.open_table(def) else { return Vec::new() };
        let mut keys: Vec<String> = t.iter().unwrap().flatten().map(|(k, _)| k.value().to_string()).collect();
        keys.sort();
        keys
    }

    #[test]
    fn open_creates_the_folders_and_the_file_with_two_empty_lists() {
        let (library, path) = open_in("open_creates");

        assert!(path.is_file(), "{} was not created", path.display());
        assert!(library.is_persistent());
        assert_eq!((library.entries(List::Favourites), library.entries(List::Later)), (&[][..], &[][..]));
    }

    #[test]
    fn both_lists_survive_reopening_with_every_field() {
        let (mut library, path) = open_in("reopen");
        library.add(List::Favourites, song());
        library.add(List::Favourites, video());
        library.add(List::Later, station());
        drop(library);

        let library = Library::open(&path);

        assert!(library.is_persistent());
        assert_eq!(sorted(&library, List::Favourites), [song(), video()]);
        assert_eq!(sorted(&library, List::Later), [station()]);
    }

    #[test]
    fn the_lists_are_kept_in_tables_favourites_v1_and_later_v1_keyed_by_target() {
        let (mut library, path) = open_in("tables");
        library.add(List::Favourites, video());
        library.add(List::Later, station());
        drop(library);

        assert_eq!(raw_keys(&path, "FAVOURITES_V1"), [YT_A.to_string()], "the canonical address of https://youtu.be/aB3_-x9Zq0Y");
        assert_eq!(raw_keys(&path, "LATER_V1"), [STATION.to_string()]);
    }

    #[test]
    fn an_empty_or_blank_target_is_ignored() {
        let (mut library, path) = open_in("empty_target");

        library.add(List::Favourites, entry("", "Nothing", "", Category::File, None, 5));
        library.add(List::Later, entry("  \t ", "Blank", "", Category::File, None, 6));
        let in_memory = (library.entries(List::Favourites).to_vec(), library.entries(List::Later).to_vec());
        drop(library);
        let reopened = Library::open(&path);

        assert_eq!(in_memory, (vec![], vec![]));
        assert_eq!((reopened.entries(List::Favourites), reopened.entries(List::Later)), (&[][..], &[][..]));
    }

    #[test]
    fn adding_the_same_target_again_replaces_its_fields_but_keeps_when_it_was_added() {
        let (mut library, path) = open_in("re_add");
        library.add(List::Favourites, song());
        library.add(List::Favourites, video());

        library.add(List::Favourites, entry(" https://youtu.be/aB3_-x9Zq0Y ", "Night Drive (Live)", "Other Channel", Category::YouTube, None, 1_900_000_099));

        let expected = vec![
            song(),
            Entry {
                target: YT_A.to_string(),
                title: "Night Drive (Live)".to_string(),
                subtitle: "Other Channel".to_string(),
                category: Category::YouTube,
                thumb: None,
                added: 1_800_000_022,
            },
        ];
        assert_eq!(sorted(&library, List::Favourites), expected);
        drop(library);
        assert_eq!(sorted(&Library::open(&path), List::Favourites), expected, "after reopening");
    }

    #[test]
    fn remove_reports_whether_the_trimmed_target_was_there_and_the_removal_persists() {
        let (mut library, path) = open_in("remove");
        library.add(List::Favourites, song());
        library.add(List::Favourites, video());

        let first = library.remove(List::Favourites, "\thttps://youtu.be/aB3_-x9Zq0Y  ");
        let second = library.remove(List::Favourites, "https://youtu.be/aB3_-x9Zq0Y");
        let never = library.remove(List::Later, "D:\\music\\song.flac");

        assert_eq!((first, second, never), (true, false, false));
        assert_eq!(sorted(&library, List::Favourites), [song()]);
        drop(library);
        assert_eq!(sorted(&Library::open(&path), List::Favourites), [song()], "after reopening");
    }

    #[test]
    fn toggle_adds_when_absent_and_removes_when_present_and_persists_each_step() {
        let (mut library, path) = open_in("toggle");

        let on = library.toggle(List::Later, video());
        drop(library);
        let mut library = Library::open(&path);
        let after_on = sorted(&library, List::Later);
        let off = library.toggle(List::Later, video());
        drop(library);
        let after_off = sorted(&Library::open(&path), List::Later);

        assert_eq!((on, off), (true, false));
        assert_eq!(after_on, [video()]);
        assert_eq!(after_off, Vec::<Entry>::new());
    }

    #[test]
    fn toggle_with_a_blank_target_reports_not_in_the_list_and_stores_nothing() {
        let (mut library, path) = open_in("toggle_blank");

        let got = library.toggle(List::Favourites, entry("  \t", "Blank", "", Category::File, None, 8));
        let in_memory = library.entries(List::Favourites).to_vec();
        drop(library);

        assert_eq!(got, false);
        assert_eq!(in_memory, Vec::<Entry>::new());
        assert_eq!(raw_keys(&path, "FAVOURITES_V1"), Vec::<String>::new());
    }

    #[test]
    fn contains_and_remove_find_an_entry_by_any_address_of_the_same_video_or_spotify_item() {
        let (mut library, path) = open_in("canonical_lookup");
        library.add(List::Favourites, entry(YT_A, "Night Drive", "", Category::YouTube, None, 41));
        library.add(List::Later, entry("https://open.spotify.com/intl-de/track/4uLU6hMCjMI75M1A2tKUQC?si=a1b2c3", "Song", "", Category::Spotify, None, 42));

        let found = [
            library.contains(List::Favourites, "https://youtu.be/aB3_-x9Zq0Y"),
            library.contains(List::Favourites, "https://m.youtube.com/watch?v=aB3_-x9Zq0Y&t=30"),
            library.contains(List::Favourites, "https://www.youtube.com/shorts/aB3_-x9Zq0Y"),
            library.contains(List::Favourites, "https://www.youtube.com/watch?v=aB3_-x9Zq0Y&list=PLx9Yt4Rk2"),
            library.contains(List::Later, "spotify:track:4uLU6hMCjMI75M1A2tKUQC"),
            library.contains(List::Later, "https://open.spotify.com/album/4uLU6hMCjMI75M1A2tKUQC"),
        ];
        let removed = library.remove(List::Later, "spotify:track:4uLU6hMCjMI75M1A2tKUQC");
        drop(library);
        let reopened = Library::open(&path);

        // A link inside a list is the list, not the video; an album is not the track with that id.
        assert_eq!(found, [true, true, true, false, true, false]);
        assert_eq!(removed, true);
        assert_eq!(reopened.entries(List::Later), &[][..], "the removal reached the file");
        assert_eq!(targets(&reopened.entries(List::Favourites).iter().collect::<Vec<_>>()), [YT_A]);
    }

    #[test]
    fn stored_entries_without_title_subtitle_or_added_get_the_defaults() {
        let path = fresh_dir("missing_keys").join("library.redb");
        {
            let db = Database::create(&path).unwrap();
            let txn = db.begin_write().unwrap();
            {
                let def: TableDefinition<&str, &str> = TableDefinition::new("LATER_V1");
                let mut t = txn.open_table(def).unwrap();
                t.insert("https://media.example.org/talks/ep7.mp3", r#"{"category":"url"}"#).unwrap();
            }
            txn.commit().unwrap();
        }

        let library = Library::open(&path);

        assert_eq!(
            sorted(&library, List::Later),
            [Entry {
                target: "https://media.example.org/talks/ep7.mp3".to_string(),
                title: "ep7.mp3".to_string(),
                subtitle: String::new(),
                category: Category::Url,
                thumb: None,
                added: 0,
            }]
        );
    }

    #[test]
    fn contains_trims_the_target_and_looks_only_in_the_given_list() {
        let (mut library, _) = open_in("contains");
        library.add(List::Favourites, song());

        let got = [
            library.contains(List::Favourites, "  D:\\music\\song.flac\t"),
            library.contains(List::Later, "D:\\music\\song.flac"),
            library.contains(List::Favourites, "D:\\music\\other.flac"),
        ];

        assert_eq!(got, [true, false, false]);
    }

    #[test]
    fn the_two_lists_are_independent() {
        let (mut library, path) = open_in("independent");
        library.add(List::Favourites, song());
        library.add(List::Later, song());
        library.add(List::Later, station());

        let removed = library.remove(List::Later, &song().target);
        let toggled = library.toggle(List::Favourites, station());

        assert_eq!((removed, toggled), (true, true));
        let expected_favourites = vec![song(), station()];
        assert_eq!(sorted(&library, List::Favourites), expected_favourites);
        assert_eq!(sorted(&library, List::Later), [station()]);
        drop(library);
        let reopened = Library::open(&path);
        assert_eq!(sorted(&reopened, List::Favourites), expected_favourites, "after reopening");
        assert_eq!(sorted(&reopened, List::Later), [station()], "after reopening");
    }

    #[test]
    fn a_corrupt_file_gives_working_in_memory_lists_and_is_left_alone() {
        let path = fresh_dir("corrupt").join("library.redb");
        let garbage = b"definitely not a redb file".repeat(40);
        std::fs::write(&path, &garbage).unwrap();

        let mut library = Library::open(&path);
        library.add(List::Favourites, song());
        let toggled = library.toggle(List::Later, video());
        let removed = library.remove(List::Favourites, &song().target);

        assert!(!library.is_persistent());
        assert_eq!((toggled, removed), (true, true));
        assert_eq!((sorted(&library, List::Favourites), sorted(&library, List::Later)), (vec![], vec![video()]));
        assert_eq!(std::fs::read(&path).unwrap(), garbage, "the damaged file was changed");
    }

    #[test]
    fn a_file_held_by_another_library_gives_in_memory_lists_that_never_reach_the_file() {
        let (mut holder, path) = open_in("locked");
        holder.add(List::Favourites, song());

        let mut second = Library::open(&path);
        let second_started = sorted(&second, List::Favourites);
        second.add(List::Favourites, video());
        second.add(List::Later, station());
        let second_now = (sorted(&second, List::Favourites), sorted(&second, List::Later));
        let second_persistent = second.is_persistent();
        drop(second);
        let holder_now = sorted(&holder, List::Favourites);
        drop(holder);
        let reopened = Library::open(&path);

        assert!(!second_persistent);
        assert_eq!(second_started, Vec::<Entry>::new(), "the held file could not be read");
        assert_eq!(second_now, (vec![video()], vec![station()]));
        assert_eq!(holder_now, [song()]);
        assert_eq!((sorted(&reopened, List::Favourites), sorted(&reopened, List::Later)), (vec![song()], vec![]));
    }

    #[test]
    fn unreadable_stored_entries_are_skipped_and_a_stored_empty_title_falls_back() {
        let path = fresh_dir("unreadable").join("library.redb");
        {
            let db = Database::create(&path).unwrap();
            let txn = db.begin_write().unwrap();
            {
                let def: TableDefinition<&str, &str> = TableDefinition::new("FAVOURITES_V1");
                let mut t = txn.open_table(def).unwrap();
                t.insert("D:\\a\\not-json.mp3", "{ not json").unwrap();
                t.insert("D:\\a\\unknown-category.mp3", r#"{"title":"X","category":"tape","added":3}"#).unwrap();
                t.insert("D:\\a\\no-category.mp3", r#"{"title":"Y","added":4}"#).unwrap();
                t.insert("D:\\a\\untitled.mp3", r#"{"title":"  ","subtitle":"Demo","category":"file","added":9}"#).unwrap();
            }
            txn.commit().unwrap();
        }

        let library = Library::open(&path);

        assert!(library.is_persistent());
        assert_eq!(sorted(&library, List::Favourites), [entry("D:\\a\\untitled.mp3", "untitled.mp3", "Demo", Category::File, None, 9)]);
    }
}

// ---------------------------------------------------------------------------------------------
// The data folder, in a child process with a private data folder.

const CHILD: &str = "PLAYR_TEST_CHILD";
const DIR: &str = "PLAYR_TEST_DIR";

/// In the test process: runs `test` alone in a copy of this binary whose data folder is inside
/// `dir`, and returns false. In that copy: returns true, and the caller runs the test body.
fn in_child(test: &str, dir: &Path) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let data: OsString = dir.join("appdata").into_os_string();
    let out = Command::new(std::env::current_exe().expect("test binary"))
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env(DIR, dir)
        .env("LOCALAPPDATA", &data)
        .env("XDG_DATA_HOME", &data)
        .env("HOME", dir.join("home"))
        .output()
        .expect("start the child test");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{test} failed in the child process:\n{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok. 1 passed"), "{test} did not run in the child process:\n{stdout}");
    false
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

#[test]
fn in_memory_and_default_libraries_work_and_write_nothing_to_the_data_folder() {
    let test = "in_memory_and_default_libraries_work_and_write_nothing_to_the_data_folder";
    if !in_child(test, &fresh_dir("in_memory")) {
        return;
    }
    let dir = PathBuf::from(std::env::var_os(DIR).expect("PLAYR_TEST_DIR"));
    let appdata = dir.join("appdata");
    assert_eq!(library::default_path(), Some(appdata.join("playr").join("library.redb")), "the private data folder is not in effect");
    let song = entry("D:\\music\\song.flac", "Song", "Album", Category::File, None, 11);
    let video = entry("https://youtu.be/aB3_-x9Zq0Y", "Night Drive", "", Category::YouTube, None, 22);

    let mut memory = Library::in_memory();
    memory.add(List::Favourites, song.clone());
    let toggled = memory.toggle(List::Later, video.clone());
    let mut default = Library::default();
    default.add(List::Later, song.clone());
    let removed = default.remove(List::Later, &song.target);

    assert_eq!((memory.is_persistent(), default.is_persistent()), (false, false));
    assert_eq!((toggled, removed), (true, true));
    assert_eq!((sorted(&memory, List::Favourites), sorted(&memory, List::Later)), (vec![song], vec![video]));
    assert_eq!(sorted(&default, List::Later), Vec::<Entry>::new());
    assert_eq!(files_under(&dir), Vec::<PathBuf>::new(), "an in-memory library wrote to disk");
}
