//! `playr::spotify_audio` without the network: recognising track addresses, the reader that
//! cuts the header off Spotify's files, and the sign-in state read from the saved credentials.
//!
//! The sign-in state is kept for the whole process and read from playr's data folder, so each
//! test of it runs its body in a fresh copy of this test binary whose data folder
//! (`LOCALAPPDATA` / `XDG_DATA_HOME`) is a private one.

mod common;

use std::ffi::OsString;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

use common::finish;
use playr::spotify_audio::{LOGIN_PORT_ENV, PROXY_ENV,SignIn, Skipped, cancel_sign_in, is_track_uri, sign_out, signed_in, state, usable};
use std::io::Cursor;
use symphonia::core::io::MediaSource;

mod track_uris {
    use super::*;

    #[test]
    fn spotify_track_followed_by_22_letters_or_digits_is_a_track_uri() {
        let cases = [
            ("mixed", "spotify:track:4uLU6hMCjMI75M1A2tKUQC"),
            ("only digits", "spotify:track:0123456789012345678901"),
            ("only lower case", "spotify:track:abcdefghijklmnopqrstuv"),
            ("only upper case", "spotify:track:ABCDEFGHIJKLMNOPQRSTUV"),
        ];
        let mut bad = Vec::new();
        for (case, uri) in cases {
            expect!(bad, is_track_uri(uri), "{case}: is_track_uri({uri:?}) = false, expected true");
        }
        finish(bad);
    }

    #[test]
    fn other_kinds_lengths_characters_and_links_are_not_track_uris() {
        let cases = [
            ("id of 21 characters", "spotify:track:4uLU6hMCjMI75M1A2tKUQ"),
            ("id of 23 characters", "spotify:track:4uLU6hMCjMI75M1A2tKUQCx"),
            ("dash in the id", "spotify:track:4uLU6hMCjMI75M1A2tKU-C"),
            ("underscore in the id", "spotify:track:4uLU6hMCjMI75M1A2tKU_C"),
            ("non-ASCII letter in the id", "spotify:track:4uLU6hMCjMI75M1A2tKUQó"),
            ("space in the id", "spotify:track:4uLU6hMCjMI75M1A2t QC"),
            ("trailing space", "spotify:track:4uLU6hMCjMI75M1A2tKUQC "),
            ("leading space", " spotify:track:4uLU6hMCjMI75M1A2tKUQC"),
            ("album", "spotify:album:4uLU6hMCjMI75M1A2tKUQC"),
            ("episode", "spotify:episode:4uLU6hMCjMI75M1A2tKUQC"),
            ("upper-case prefix", "SPOTIFY:TRACK:4uLU6hMCjMI75M1A2tKUQC"),
            ("web link", "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC"),
            ("no id", "spotify:track:"),
            ("only the id", "4uLU6hMCjMI75M1A2tKUQC"),
            ("empty", ""),
        ];
        let mut bad = Vec::new();
        for (case, uri) in cases {
            expect!(bad, !is_track_uri(uri), "{case}: is_track_uri({uri:?}) = true, expected false");
        }
        finish(bad);
    }
}

mod refusals {
    use super::*;
    use playr::spotify_audio::{account_refusal, refusal};

    const PREMIUM_NEEDED: &str = "Spotify Premium is needed for Spotify's own sound";

    #[test]
    fn only_a_denied_login_for_premium_or_bad_credentials_is_a_refusal() {
        let cases: [(&str, bool, &str, Option<String>); 9] = [
            ("premium required", true, "Login failed with reason: Premium account required", Some(PREMIUM_NEEDED.into())),
            (
                "bad credentials",
                true,
                "Login failed with reason: Bad credentials",
                Some("it refused the sign-in (Login failed with reason: Bad credentials)".into()),
            ),
            ("credentials not validated", true, "Could not validate credentials", Some("it refused the sign-in (Could not validate credentials)".into())),
            ("premium wins over bad credentials", true, "Bad credentials; Premium account required", Some(PREMIUM_NEEDED.into())),
            ("try another access point", true, "Login failed with reason: Try another access point", None),
            ("empty reason", true, "", None),
            ("premium required, not denied", false, "Premium account required", None),
            ("bad credentials, not denied", false, "Bad credentials", None),
            ("could not validate, not denied", false, "Could not validate credentials", None),
        ];
        let mut bad = Vec::new();
        for (case, denied, message, expected) in cases {
            let actual = refusal(denied, message);
            expect!(bad, actual == expected, "{case}: refusal({denied}, {message:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn any_account_type_but_premium_is_refused_and_a_missing_one_is_let_through() {
        let cases: [(&str, Option<&str>, Option<&str>); 5] = [
            ("free", Some("free"), Some(PREMIUM_NEEDED)),
            ("open", Some("open"), Some(PREMIUM_NEEDED)),
            ("empty", Some(""), Some(PREMIUM_NEEDED)),
            ("premium", Some("premium"), None),
            ("never arrived", None, None),
        ];
        let mut bad = Vec::new();
        for (case, kind, expected) in cases {
            let actual = account_refusal(kind);
            expect!(bad, actual == expected, "{case}: account_refusal({kind:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }
}

mod key_refusals {
    use super::*;
    use playr::spotify_audio::{KEYS_RECHECK, KEYS_REFUSED, key_refusal, keys_refusal_stands, sound_line};

    const DAY: u64 = 24 * 60 * 60;
    const WRITTEN: u64 = 1_700_000_000;

    #[test]
    fn a_refusal_is_rechecked_after_a_day() {
        assert_eq!(KEYS_RECHECK, std::time::Duration::from_secs(DAY));
    }

    #[test]
    fn a_refusal_stands_from_the_second_it_was_written_until_a_day_has_passed() {
        let cases: [(&str, u64, u64, bool); 13] = [
            ("the same second", WRITTEN, WRITTEN, true),
            ("1 s later", WRITTEN, WRITTEN + 1, true),
            ("a second short of a day", WRITTEN, WRITTEN + DAY - 1, true),
            ("exactly a day", WRITTEN, WRITTEN + DAY, false),
            ("a day and a second", WRITTEN, WRITTEN + DAY + 1, false),
            ("ten years later", WRITTEN, WRITTEN + 3650 * DAY, false),
            ("written 1 s in the future", WRITTEN, WRITTEN - 1, false),
            ("written a day in the future", WRITTEN, WRITTEN - DAY, false),
            ("both zero", 0, 0, true),
            ("both the largest time", u64::MAX, u64::MAX, true),
            ("a second before the largest time", u64::MAX - 1, u64::MAX, true),
            ("written at zero, now the largest time", 0, u64::MAX, false),
            ("written at the largest time, now zero", u64::MAX, 0, false),
        ];
        let mut bad = Vec::new();
        for (case, written, now, expected) in cases {
            let actual = std::panic::catch_unwind(|| keys_refusal_stands(written, now));
            expect!(bad, matches!(actual, Ok(a) if a == expected), "{case}: keys_refusal_stands({written}, {now}) = {actual:?}, expected Ok({expected})");
        }
        finish(bad);
    }

    #[test]
    fn only_spotifys_unavailable_audio_key_error_is_a_key_refusal() {
        // Messages as librespot words them: "<ErrorKind> { <AudioKeyError> }".
        let cases: [(&str, bool, &str, bool); 9] = [
            ("the refusal", true, "Service unavailable { audio key error }", true),
            ("unavailable for another reason", true, "Service unavailable { Early EOF from proxy }", false),
            ("unavailable, empty message", true, "", false),
            ("unavailable, a key timeout", true, "Service unavailable { audio key response timeout }", false),
            ("the refusal's words but aborted", false, "Operation aborted { audio key error }", false),
            ("key timeout", false, "Operation aborted { audio key response timeout }", false),
            ("channel dropped", false, "Operation aborted { other end of channel disconnected }", false),
            ("sequence not pending", false, "Operation aborted { sequence 7 not pending }", false),
            ("unexpected packet", false, "Not implemented { unexpected packet type 13 }", false),
        ];
        let mut bad = Vec::new();
        for (case, unavailable, message, expected) in cases {
            let actual = key_refusal(unavailable, message);
            expect!(bad, actual == expected, "{case}: key_refusal({unavailable}, {message:?}) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    #[test]
    fn the_windows_line_names_why_songs_leave_spotify_and_who_is_signed_in() {
        let refused = format!("{KEYS_REFUSED}, so songs play from YouTube (signed in as ola-słuchaczka).");
        let cases: [(&str, &str, bool, bool, String); 7] = [
            ("keys refused", "ola-słuchaczka", true, false, refused.clone()),
            ("keys refused while cooling down", "ola-słuchaczka", true, true, refused),
            (
                "cooling down",
                "ola-słuchaczka",
                false,
                true,
                "Spotify can't be reached; songs play from YouTube for a few minutes (signed in as ola-słuchaczka).".into(),
            ),
            ("neither", "ola-słuchaczka", false, false, "Songs play from Spotify (signed in as ola-słuchaczka).".into()),
            ("keys refused, no user name", "", true, false, format!("{KEYS_REFUSED}, so songs play from YouTube (signed in).")),
            ("cooling down, no user name", "", false, true, "Spotify can't be reached; songs play from YouTube for a few minutes (signed in).".into()),
            ("neither, no user name", "", false, false, "Songs play from Spotify (signed in).".into()),
        ];
        let mut bad = Vec::new();
        for (case, user, keys_refused, cooling_down, expected) in cases {
            let actual = sound_line(user, keys_refused, cooling_down);
            expect!(bad, actual == expected, "{case}: sound_line({user:?}, {keys_refused}, {cooling_down}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }
}

mod skipped {
    use super::*;

    const SKIP: u64 = 7;
    const LEN: u64 = 40;

    /// Byte `i` of the file is `100 + i`, so every position reads a different value.
    fn file() -> Vec<u8> {
        (0..LEN as u8).map(|i| 100 + i).collect()
    }

    fn view() -> Skipped<Cursor<Vec<u8>>> {
        Skipped::new(Cursor::new(file()), SKIP, LEN).expect("new")
    }

    fn next_byte(r: &mut impl Read) -> Option<u8> {
        let mut one = [0u8; 1];
        match r.read(&mut one).expect("read") {
            0 => None,
            _ => Some(one[0]),
        }
    }

    #[test]
    fn reading_starts_after_the_header_and_ends_with_the_last_byte() {
        let mut view = view();

        let mut all = Vec::new();
        view.read_to_end(&mut all).expect("read");

        assert_eq!(all, file()[SKIP as usize..].to_vec());
        assert_eq!(all.len(), 33);
    }

    #[test]
    fn the_length_is_the_files_without_its_header_and_the_view_is_seekable() {
        let view = view();

        assert_eq!((view.byte_len(), view.is_seekable()), (Some(33), true));
    }

    #[test]
    fn seeks_are_measured_from_the_start_of_the_view() {
        // (case, bytes read before the seek, seek, position it reports, byte read next:
        // file byte position + SKIP, i.e. 100 + 7 + position)
        let cases: [(&str, usize, SeekFrom, u64, Option<u8>); 9] = [
            ("start 0", 5, SeekFrom::Start(0), 0, Some(107)),
            ("start 10", 0, SeekFrom::Start(10), 10, Some(117)),
            ("start at the end", 0, SeekFrom::Start(33), 33, None),
            ("start past the end", 0, SeekFrom::Start(50), 50, None),
            ("end 0", 0, SeekFrom::End(0), 33, None),
            ("end -3", 0, SeekFrom::End(-3), 30, Some(137)),
            ("end -33 is the first byte", 4, SeekFrom::End(-33), 0, Some(107)),
            ("current +4", 5, SeekFrom::Current(4), 9, Some(116)),
            ("current -5 back to the first byte", 5, SeekFrom::Current(-5), 0, Some(107)),
        ];
        let mut bad = Vec::new();
        for (case, before, seek, expected_at, expected_next) in cases {
            let mut view = view();
            view.read_exact(&mut vec![0; before]).expect("read before the seek");
            let at = view.seek(seek);
            let next = next_byte(&mut view);
            expect!(bad, at.as_ref().ok() == Some(&expected_at), "{case}: seek = {at:?}, expected Ok({expected_at})");
            expect!(bad, next == expected_next, "{case}: next byte {next:?}, expected {expected_next:?}");
        }
        finish(bad);
    }

    #[test]
    fn the_current_position_is_reported_from_the_start_of_the_view() {
        let mut view = view();
        view.read_exact(&mut [0; 6]).expect("read");

        assert_eq!(view.stream_position().expect("position"), 6);
    }

    #[test]
    fn a_seek_before_the_start_is_an_error_and_leaves_the_position_alone() {
        let cases = [("end -34", 3, SeekFrom::End(-34)), ("current -4 after 3 bytes", 3, SeekFrom::Current(-4)), ("current -1 at the start", 0, SeekFrom::Current(-1))];
        let mut bad = Vec::new();
        for (case, before, seek) in cases {
            let mut view = view();
            view.read_exact(&mut vec![0; before]).expect("read before the seek");
            let err = view.seek(seek).map_err(|e| (e.kind(), e.to_string()));
            let next = next_byte(&mut view);
            let expected = Err((ErrorKind::InvalidInput, "seek before the start".to_string()));
            expect!(bad, err == expected, "{case}: {err:?}, expected {expected:?}");
            let expected_next = Some(107 + before as u8);
            expect!(bad, next == expected_next, "{case}: next byte {next:?}, expected {expected_next:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_seek_to_a_position_the_file_cannot_have_is_an_error_not_a_crash() {
        let mut view = view();
        view.read_exact(&mut [0; 2]).expect("read");

        // Position u64::MAX of the view is file position u64::MAX + 7, which no u64 holds.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            view.seek(SeekFrom::Start(u64::MAX)).map_err(|e| (e.kind(), e.to_string()))
        }));

        let expected: Result<u64, _> = Err((ErrorKind::InvalidInput, "seek past any possible end".to_string()));
        assert!(matches!(&result, Ok(r) if *r == expected), "got {result:?}, expected Ok({expected:?})");
        assert_eq!(next_byte(&mut view), Some(109));
    }

    #[test]
    fn a_file_shorter_than_its_header_is_refused() {
        let err = Skipped::new(Cursor::new(vec![1u8, 2, 3]), 4, 3).map(|_| ()).map_err(|e| (e.kind(), e.to_string()));

        assert_eq!(err, Err((ErrorKind::UnexpectedEof, "file shorter than its header".to_string())));
    }

    #[test]
    fn a_file_that_is_only_its_header_is_an_empty_view() {
        let mut view = Skipped::new(Cursor::new(vec![9u8, 8, 7, 6]), 4, 4).expect("new");

        let mut all = Vec::new();
        view.read_to_end(&mut all).expect("read");

        assert_eq!((view.byte_len(), all), (Some(0), Vec::<u8>::new()));
    }

    #[test]
    fn without_a_header_the_view_is_the_whole_file() {
        let mut view = Skipped::new(Cursor::new(file()), 0, LEN).expect("new");
        view.seek(SeekFrom::End(-1)).expect("seek");

        assert_eq!((view.byte_len(), next_byte(&mut view)), (Some(LEN), Some(139)));
    }
}

const CHILD: &str = "PLAYR_TEST_CHILD";
const DIR: &str = "PLAYR_TEST_DIR";

fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

/// A fresh, empty folder for `test`.
fn fresh_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr-spotify-audio").join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

/// Runs `test` alone in a copy of this binary whose data folder is `data` (or none), with
/// `env` added.
fn run_child(test: &str, dir: &Path, data: Option<&Path>, env: &[(&str, String)]) {
    let mut child = Command::new(std::env::current_exe().expect("test binary"));
    child.args([test, "--exact", "--nocapture", "--test-threads=1"]).env(CHILD, "1").env(DIR, dir).env_remove(PROXY_ENV);
    child.envs(env.iter().map(|(k, v)| (*k, v.as_str())));
    match data {
        Some(data) => child.env("LOCALAPPDATA", data).env("XDG_DATA_HOME", data),
        // Elsewhere than Windows the data folder falls back to one under HOME.
        None => child.env("LOCALAPPDATA", OsString::new()).env("XDG_DATA_HOME", OsString::new()).env("HOME", OsString::new()),
    };
    let out = child
        .output()
        .expect("start the child test");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{test} failed in the child process:\n{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok. 1 passed"), "{test} did not run in the child process:\n{stdout}");
}

fn test_dir() -> PathBuf {
    PathBuf::from(std::env::var_os(DIR).expect("PLAYR_TEST_DIR"))
}

/// Where the saved credentials go: `spotify/credentials.json` in playr's data folder, which in
/// a child is the test's private `appdata/playr`.
fn credentials_file() -> PathBuf {
    test_dir().join("appdata").join("playr").join("spotify").join("credentials.json")
}

/// Saves librespot's credentials file for `user` in the child's data folder: auth_type 1 is
/// stored Spotify credentials, auth_data is base64.
fn save_credentials(user: &str) -> PathBuf {
    let file = credentials_file();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, format!(r#"{{"username":"{user}","auth_type":1,"auth_data":"c2VjcmV0LWJsb2I="}}"#)).unwrap();
    file
}

/// A proxy for Spotify's traffic, run by the parent test process, that closes every connection
/// at once, so every connect fails without waiting. (A closed port would not do: on Windows a
/// refused local connect is retried for seconds, and the connects run into their timeout.)
fn closing_proxy() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the proxy");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || listener.incoming().for_each(drop));
    format!("http://127.0.0.1:{port}")
}

const TRACK: &str = "spotify:track:4uLU6hMCjMI75M1A2tKUQC";

/// (sign-in state, signed in, usable): the three read together so a swapped one shows.
fn readings() -> (SignIn, bool, bool) {
    (state(), signed_in(), usable())
}

#[cfg(windows)]
mod sign_in_state {
    use super::*;

    #[test]
    fn without_saved_credentials_nobody_is_signed_in_and_spotify_is_not_usable() {
        let test = "sign_in_state::without_saved_credentials_nobody_is_signed_in_and_spotify_is_not_usable";
        if !is_child() {
            let dir = fresh_dir("no_credentials");
            run_child(test, &dir, Some(&dir.join("appdata")), &[]);
            return;
        }

        assert_eq!(readings(), (SignIn::SignedOut, false, false));
    }

    #[test]
    fn saved_credentials_sign_in_their_user_and_signing_out_deletes_them() {
        let test = "sign_in_state::saved_credentials_sign_in_their_user_and_signing_out_deletes_them";
        if !is_child() {
            let dir = fresh_dir("saved_credentials");
            run_child(test, &dir, Some(&dir.join("appdata")), &[]);
            assert!(!credentials_file_in(&dir).exists(), "sign_out left the credentials behind");
            return;
        }
        let file = save_credentials("lista-tester");

        let before = readings();
        sign_out();
        let after = readings();

        assert_eq!(before, (SignIn::SignedIn { user: "lista-tester".into() }, true, true));
        assert_eq!(after, (SignIn::SignedOut, false, false));
        assert!(!file.exists(), "credentials still at {}", file.display());
    }

    fn credentials_file_in(dir: &Path) -> PathBuf {
        dir.join("appdata").join("playr").join("spotify").join("credentials.json")
    }

    #[test]
    fn cancelling_a_sign_in_when_none_is_waiting_changes_nothing() {
        let test = "sign_in_state::cancelling_a_sign_in_when_none_is_waiting_changes_nothing";
        if !is_child() {
            let dir = fresh_dir("cancel_nothing");
            run_child(test, &dir, Some(&dir.join("appdata")), &[]);
            return;
        }
        let file = save_credentials("anulowany");
        let before = readings();

        cancel_sign_in();

        assert_eq!(before, (SignIn::SignedIn { user: "anulowany".into() }, true, true));
        assert_eq!(readings(), before);
        assert!(file.exists(), "the saved credentials were deleted");
    }

    /// A free local port for the sign-in's redirect listener.
    fn free_port() -> String {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port().to_string()
    }

    fn wait_for_waiting() {
        let started = std::time::Instant::now();
        while state() != SignIn::Waiting {
            assert!(started.elapsed() < std::time::Duration::from_secs(10), "the sign-in never started waiting: {:?}", state());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn cancelling_a_waiting_sign_in_ends_it_as_cancelled_without_saving_anything() {
        let test = "sign_in_state::cancelling_a_waiting_sign_in_ends_it_as_cancelled_without_saving_anything";
        if !is_child() {
            let dir = fresh_dir("cancel_waiting");
            run_child(test, &dir, Some(&dir.join("appdata")), &[(LOGIN_PORT_ENV, free_port())]);
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(playr::spotify_audio::sign_in()).unwrap());
        wait_for_waiting();

        cancel_sign_in();
        let result = rx.recv_timeout(std::time::Duration::from_secs(10));

        assert_eq!(result, Ok(Err("sign-in cancelled".to_string())));
        assert_eq!(readings(), (SignIn::Failed("sign-in cancelled".into()), false, false));
        assert!(!credentials_file().exists(), "credentials were saved");
    }

    #[test]
    fn a_second_sign_in_while_one_waits_is_refused_at_once() {
        let test = "sign_in_state::a_second_sign_in_while_one_waits_is_refused_at_once";
        if !is_child() {
            let dir = fresh_dir("second_sign_in");
            run_child(test, &dir, Some(&dir.join("appdata")), &[(LOGIN_PORT_ENV, free_port())]);
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(playr::spotify_audio::sign_in()).unwrap());
        wait_for_waiting();

        let started = std::time::Instant::now();
        let second = playr::spotify_audio::sign_in();
        let took = started.elapsed();
        let still = state();
        cancel_sign_in();

        assert_eq!(second, Err("already waiting for the browser".to_string()));
        assert!(took < std::time::Duration::from_secs(1), "the second sign-in took {took:?}");
        assert_eq!(still, SignIn::Waiting);
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)), Ok(Err("sign-in cancelled".to_string())));
    }

    #[test]
    fn unreadable_saved_credentials_are_not_a_sign_in() {
        let test = "sign_in_state::unreadable_saved_credentials_are_not_a_sign_in";
        if !is_child() {
            let dir = fresh_dir("unreadable_credentials");
            run_child(test, &dir, Some(&dir.join("appdata")), &[]);
            return;
        }
        let file = credentials_file();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{not json").unwrap();

        assert_eq!(readings(), (SignIn::SignedOut, false, false));
    }

    #[test]
    fn without_a_data_folder_nobody_is_signed_in() {
        let test = "sign_in_state::without_a_data_folder_nobody_is_signed_in";
        if !is_child() {
            let dir = fresh_dir("no_data_folder");
            run_child(test, &dir, None, &[]);
            return;
        }

        assert_eq!(playr::youtube::data_dir(), None);
        assert_eq!(readings(), (SignIn::SignedOut, false, false));
    }
}

#[cfg(windows)]
mod opening {
    use super::*;
    use playr::spotify_audio::open;
    use std::sync::atomic::AtomicBool;

    fn open_err(uri: &str) -> String {
        match open(uri, &AtomicBool::new(false)) {
            Ok(_) => panic!("{uri} opened"),
            Err(e) => e,
        }
    }

    #[test]
    fn an_address_that_is_not_a_track_is_refused_before_anything_else() {
        let test = "opening::an_address_that_is_not_a_track_is_refused_before_anything_else";
        if !is_child() {
            let dir = fresh_dir("open_not_a_track");
            run_child(test, &dir, Some(&dir.join("appdata")), &[(PROXY_ENV, closing_proxy())]);
            return;
        }
        save_credentials("lista-tester");

        assert_eq!(open_err("spotify:episode:4uLU6hMCjMI75M1A2tKUQC"), "not a Spotify track: spotify:episode:4uLU6hMCjMI75M1A2tKUQC");
        assert_eq!(readings(), (SignIn::SignedIn { user: "lista-tester".into() }, true, true));
    }

    #[test]
    fn a_track_without_saved_credentials_is_not_signed_in() {
        let test = "opening::a_track_without_saved_credentials_is_not_signed_in";
        if !is_child() {
            let dir = fresh_dir("open_signed_out");
            run_child(test, &dir, Some(&dir.join("appdata")), &[(PROXY_ENV, closing_proxy())]);
            return;
        }

        assert_eq!(open_err(TRACK), "not signed in");
    }

    #[test]
    fn an_unreachable_spotify_keeps_the_sign_in_but_cools_down_until_signing_out() {
        let test = "opening::an_unreachable_spotify_keeps_the_sign_in_but_cools_down_until_signing_out";
        if !is_child() {
            let dir = fresh_dir("open_unreachable");
            run_child(test, &dir, Some(&dir.join("appdata")), &[(PROXY_ENV, closing_proxy())]);
            return;
        }
        let file = save_credentials("lista-tester");

        let err = open_err(TRACK);

        // The reason ends with librespot's own error text, which playr does not choose.
        assert!(err.starts_with("could not connect (") && err.ends_with(')'), "{err}");
        assert_eq!(readings(), (SignIn::SignedIn { user: "lista-tester".into() }, true, false));
        assert!(file.exists(), "an unreachable Spotify made playr forget the sign-in");
        sign_out();
        assert_eq!(readings(), (SignIn::SignedOut, false, false));
    }
}

#[cfg(windows)]
mod keys_marker {
    use super::*;
    use playr::spotify_audio::keys_refused;

    const MARKER: &str = "PLAYR_TEST_MARKER";
    const HOUR: u64 = 60 * 60;
    const DAY: u64 = 24 * HOUR;

    fn now() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
    }

    /// `spotify/keys-refused` in the data folder of the child running in `dir`.
    fn marker_in(dir: &Path) -> PathBuf {
        dir.join("appdata").join("playr").join("spotify").join("keys-refused")
    }

    enum Marker {
        Absent,
        Text(String),
        /// A folder where the file should be, so it cannot be read.
        Folder,
    }

    /// Puts the marker the parent described in `PLAYR_TEST_MARKER` into the child's data folder.
    fn place_marker() -> PathBuf {
        let file = marker_in(&test_dir());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let wanted = std::env::var(MARKER).expect("PLAYR_TEST_MARKER");
        if wanted == "folder" {
            std::fs::create_dir_all(&file).unwrap();
        } else if let Some(text) = wanted.strip_prefix("text:") {
            std::fs::write(&file, text).unwrap();
        }
        file
    }

    /// The child's (keys refused, usable, signed in), as `"<bool> <bool> <bool>"` in `result.txt`.
    fn write_readings() {
        let line = format!("{} {} {}", keys_refused(), usable(), signed_in());
        std::fs::write(test_dir().join("result.txt"), line).unwrap();
    }

    #[test]
    fn a_marker_younger_than_a_day_refuses_keys_and_anything_else_is_ignored() {
        let test = "keys_marker::a_marker_younger_than_a_day_refuses_keys_and_anything_else_is_ignored";
        if is_child() {
            if std::env::var_os("PLAYR_TEST_SIGNED_IN").is_some() {
                save_credentials("klucz-tester");
            }
            place_marker();
            write_readings();
            return;
        }
        let now = now();
        // (case, signed in, marker, expected keys_refused, usable, signed_in). The child starts
        // a moment after `now` is taken, so the rows near the day's end keep a minute's margin
        // on the side that time moves towards.
        let cases: Vec<(&str, bool, Marker, bool, bool, bool)> = vec![
            ("no marker", true, Marker::Absent, false, true, true),
            ("written now", true, Marker::Text(now.to_string()), true, false, true),
            ("written an hour ago", true, Marker::Text((now - HOUR).to_string()), true, false, true),
            ("a minute short of a day old", true, Marker::Text((now - DAY + 60).to_string()), true, false, true),
            ("exactly a day old", true, Marker::Text((now - DAY).to_string()), false, true, true),
            ("25 hours old", true, Marker::Text((now - 25 * HOUR).to_string()), false, true, true),
            ("an hour in the future", true, Marker::Text((now + HOUR).to_string()), false, true, true),
            ("written now amid spaces and a line end", true, Marker::Text(format!("  {now}\r\n")), true, false, true),
            ("letters", true, Marker::Text("abc".into()), false, true, true),
            ("empty", true, Marker::Text(String::new()), false, true, true),
            ("only spaces", true, Marker::Text("   ".into()), false, true, true),
            ("negative", true, Marker::Text("-5".into()), false, true, true),
            ("a fraction", true, Marker::Text(format!("{now}.5")), false, true, true),
            ("a number followed by words", true, Marker::Text(format!("{now} refused")), false, true, true),
            ("beyond the largest time", true, Marker::Text("99999999999999999999999".into()), false, true, true),
            ("a folder in its place", true, Marker::Folder, false, true, true),
            ("written now, not signed in", false, Marker::Text(now.to_string()), true, false, false),
        ];
        let mut bad = Vec::new();
        for (i, (case, signed, marker, refused, usable, signed_in)) in cases.into_iter().enumerate() {
            let dir = fresh_dir(&format!("keys_marker_{i}"));
            let wanted = match marker {
                Marker::Absent => "absent".to_string(),
                Marker::Text(t) => format!("text:{t}"),
                Marker::Folder => "folder".to_string(),
            };
            let mut env = vec![(MARKER, wanted)];
            if signed {
                env.push(("PLAYR_TEST_SIGNED_IN", "1".into()));
            }
            run_child(test, &dir, Some(&dir.join("appdata")), &env);
            let actual = std::fs::read_to_string(dir.join("result.txt")).unwrap_or_default();
            let expected = format!("{refused} {usable} {signed_in}");
            expect!(bad, actual == expected, "{case}: (keys_refused, usable, signed_in) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn signing_out_deletes_the_marker_and_lifts_the_refusal() {
        let test = "keys_marker::signing_out_deletes_the_marker_and_lifts_the_refusal";
        if !is_child() {
            let dir = fresh_dir("keys_sign_out");
            run_child(test, &dir, Some(&dir.join("appdata")), &[(MARKER, format!("text:{}", now()))]);
            assert!(!marker_in(&dir).exists(), "the marker outlived the child's sign-out");
            return;
        }
        save_credentials("klucz-tester");
        let marker = place_marker();
        let before = (keys_refused(), readings());

        sign_out();
        let after = (keys_refused(), readings(), marker.exists());

        assert_eq!(before, (true, (SignIn::SignedIn { user: "klucz-tester".into() }, true, false)));
        assert_eq!(after, (false, (SignIn::SignedOut, false, false), false));
    }

    #[test]
    fn signing_out_without_a_marker_creates_none() {
        let test = "keys_marker::signing_out_without_a_marker_creates_none";
        if !is_child() {
            let dir = fresh_dir("keys_sign_out_unmarked");
            run_child(test, &dir, Some(&dir.join("appdata")), &[(MARKER, "absent".into())]);
            return;
        }
        save_credentials("bez-znacznika");
        let marker = place_marker();

        sign_out();

        assert_eq!((keys_refused(), marker.exists(), readings()), (false, false, (SignIn::SignedOut, false, false)));
    }

    #[test]
    fn without_a_data_folder_keys_are_not_refused() {
        let test = "keys_marker::without_a_data_folder_keys_are_not_refused";
        if !is_child() {
            let dir = fresh_dir("keys_no_data_folder");
            run_child(test, &dir, None, &[]);
            return;
        }

        assert_eq!((playr::youtube::data_dir(), keys_refused()), (None, false));
    }
}

#[cfg(not(windows))]
#[test]
fn elsewhere_than_windows_keys_are_never_refused() {
    assert!(!playr::spotify_audio::keys_refused(), "keys_refused() is true where Spotify's own sound does not exist");
}

#[cfg(not(windows))]
#[test]
fn elsewhere_than_windows_spotify_sound_is_unavailable() {
    use std::sync::atomic::AtomicBool;

    let opened = playr::spotify_audio::open(TRACK, &AtomicBool::new(false)).map(|_| ());

    assert_eq!(readings(), (SignIn::Unavailable, false, false));
    assert_eq!(opened, Err("Spotify's own sound is available on Windows only".to_string()));
}
