//! Decisions the window makes, taken out of the UI code: what ⏮ does, and which History
//! entries can be clicked.

use playr::controls::{Back, RESTART_AFTER_SECS, SpaceKey, VolumeKey, back_action, history_item_enabled, space_key, volume_key};
use playr::spotify_app::Playback;
use playr::spotify_remote::label;

#[test]
fn back_restarts_a_seekable_entry_past_three_seconds_else_goes_to_the_previous_entry() {
    assert_eq!(RESTART_AFTER_SECS, 3.0);
    let just_past = 3.0 + 1e-9;
    let cases = [
        ("exactly 3 s, later entry", 3.0, true, 2, Back::Previous),
        ("just past 3 s, later entry", just_past, true, 2, Back::Restart),
        ("just past 3 s, first entry", just_past, true, 0, Back::Restart),
        ("exactly 3 s, first entry", 3.0, true, 0, Back::Disabled),
        ("early in a later entry", 2.5, true, 1, Back::Previous),
        ("start of the first entry", 0.0, true, 0, Back::Disabled),
        ("not seekable, late, later entry", 40.0, false, 3, Back::Previous),
        ("not seekable, late, first entry", 40.0, false, 0, Back::Disabled),
        ("position unknown (NaN), later entry", f64::NAN, true, 1, Back::Previous),
    ];
    let mut bad = Vec::new();
    for (case, position, seekable, entry, expected) in cases {
        let actual = back_action(position, seekable, entry);
        if actual != expected {
            bad.push(format!("{case}: back_action({position}, {seekable}, {entry}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn a_history_entry_is_disabled_only_for_a_local_file_known_to_be_gone() {
    let cases = [
        ("address, even if reported gone", "https://radio.example/live", Some(false), true),
        ("upper-case scheme", "HTTP://radio.example/live", Some(false), true),
        ("address after spaces", "  https://radio.example/live", Some(false), true),
        ("file that exists", "C:\\Music\\a.mp3", Some(true), true),
        ("file not checked yet", "C:\\Music\\a.mp3", None, true),
        ("file that is gone", "C:\\Music\\a.mp3", Some(false), false),
        ("file URL that is gone", "file:///C:/Music/a.mp3", Some(false), false),
    ];
    let mut bad = Vec::new();
    for (case, target, exists, expected) in cases {
        let actual = history_item_enabled(target, exists);
        if actual != expected {
            bad.push(format!("{case}: history_item_enabled({target:?}, {exists:?}) = {actual}, expected {expected}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn the_window_title_is_only_playr_while_via_is_on_or_nothing_plays() {
    let cases = [
        ("nothing playing, via off", "", false, "playr"),
        ("nothing playing, via on", "", true, "playr"),
        ("a title, via off", "Video", false, "Video — playr"),
        ("a title, via on", "Video", true, "playr"),
        ("a title with other letters, via off", "Żółw: część 2", false, "Żółw: część 2 — playr"),
        ("a title with other letters, via on", "Żółw: część 2", true, "playr"),
    ];
    let mut bad = Vec::new();
    for (case, title, via_on, expected) in cases {
        let actual = playr::ui::window_title(title, via_on);
        if actual != expected {
            bad.push(format!("{case}: window_title({title:?}, {via_on}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn the_window_title_is_for_the_spotify_cards_song_when_shown_else_for_what_playr_plays() {
    // (case, the Spotify card's song as (title, artists) or no card, playr's title, via on, expected)
    let cases: [(&str, Option<(&str, &str)>, &str, bool, &str); 9] = [
        ("card, playr has a title too", Some(("Jóga", "Björk, Guest Two")), "Video", false, "Jóga — Björk, Guest Two — playr"),
        ("card, playr has a title too, via on", Some(("Jóga", "Björk, Guest Two")), "Video", true, "playr"),
        ("card, playr idle", Some(("Jóga", "Björk, Guest Two")), "", false, "Jóga — Björk, Guest Two — playr"),
        ("card with a song without artists", Some(("Jóga", "")), "", false, "Jóga — playr"),
        ("card with a song without artists, via on", Some(("Jóga", "")), "", true, "playr"),
        ("no card, playr's title", None, "Video", false, "Video — playr"),
        ("no card, playr's title, via on", None, "Video", true, "playr"),
        ("no card, nothing playing", None, "", false, "playr"),
        ("no card, nothing playing, via on", None, "", true, "playr"),
    ];
    let mut bad = Vec::new();
    for (case, song, playr_title, via_on, expected) in cases {
        let spotify = song.map(|(title, by)| {
            label(&Playback {
                id: "dev+77".into(),
                device: "PLAYR-TEST-PC".into(),
                playing: true,
                progress_ms: 61_000,
                duration_ms: 238_000,
                title: title.into(),
                by: by.into(),
                album: "Homogenic".into(),
                volume: Some(64),
            })
        });
        let actual = playr::ui::title_for(spotify.as_deref(), playr_title, via_on);
        if actual != expected {
            bad.push(format!("{case}: title_for({spotify:?}, {playr_title:?}, {via_on}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn a_volume_key_steps_the_spotify_cards_volume_by_5_percent_or_else_playrs_by_a_twentieth() {
    use VolumeKey::{Playr, Spotify, SpotifyFixed};
    // (case, the card's volume (None: no card; Some(None): it cannot be set), playr's volume, up, expected)
    let cases: [(&str, Option<Option<u8>>, f32, bool, VolumeKey); 20] = [
        ("card at 64, up", Some(Some(64)), 0.3, true, Spotify(69)),
        ("card at 64, down", Some(Some(64)), 0.3, false, Spotify(59)),
        ("card at 0, up", Some(Some(0)), 0.3, true, Spotify(5)),
        ("card at 0, down", Some(Some(0)), 0.3, false, Spotify(0)),
        ("card at 3, down", Some(Some(3)), 0.3, false, Spotify(0)),
        ("card at 5, down", Some(Some(5)), 0.3, false, Spotify(0)),
        ("card at 95, up", Some(Some(95)), 0.3, true, Spotify(100)),
        ("card at 98, up", Some(Some(98)), 0.3, true, Spotify(100)),
        ("card at 100, up", Some(Some(100)), 0.3, true, Spotify(100)),
        ("card at 100, down", Some(Some(100)), 0.3, false, Spotify(95)),
        ("card whose volume cannot be set, up", Some(None), 0.3, true, SpotifyFixed),
        ("card whose volume cannot be set, down", Some(None), 0.3, false, SpotifyFixed),
        ("no card, up", None, 0.3, true, Playr(0.35)),
        ("no card, down", None, 0.3, false, Playr(0.25)),
        ("no card, silent, down", None, 0.0, false, Playr(0.0)),
        ("no card, silent, up", None, 0.0, true, Playr(0.05)),
        ("no card, 0.03, down", None, 0.03, false, Playr(0.0)),
        ("no card, 0.98, up", None, 0.98, true, Playr(1.0)),
        ("no card, loudest, up", None, 1.0, true, Playr(1.0)),
        ("no card, loudest, down", None, 1.0, false, Playr(0.95)),
    ];
    let mut bad = Vec::new();
    for (case, spotify, playr, up, expected) in cases {
        let actual = volume_key(spotify, playr, up);
        // 0.3 + 0.05 is not the f32 nearest to 0.35: playr's volume is compared within a millionth.
        let same = match (actual, expected) {
            (Playr(a), Playr(e)) => (a - e).abs() < 1e-6,
            (a, e) => a == e,
        };
        if !same {
            bad.push(format!("{case}: volume_key({spotify:?}, {playr}, {up}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn space_goes_to_the_spotify_card_once_per_press_and_to_playr_without_a_card() {
    // (case, card shown, key repeat, expected)
    let cases = [
        ("card, a fresh press", true, false, SpaceKey::Spotify),
        ("card, the key held", true, true, SpaceKey::Nothing),
        ("no card, a fresh press", false, false, SpaceKey::Playr),
        ("no card, the key held", false, true, SpaceKey::Playr),
    ];
    let mut bad = Vec::new();
    for (case, card, repeat, expected) in cases {
        let actual = space_key(card, repeat);
        if actual != expected {
            bad.push(format!("{case}: space_key({card}, {repeat}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
