//! `playr::spotify`: recognising Spotify links and reading the track list out of the embed
//! page. The test against the real Spotify is `#[ignore]`d.

mod common;

use common::finish;
use playr::spotify::{Entry, Kind, Playlist, parse_embed, parse_url, shorten_title};
use serde_json::{Value, json};

const ID: &str = "37i9dQZF1DXcBWIGoYBM5M";

mod links {
    use super::*;

    #[test]
    fn every_supported_link_form_yields_kind_and_id() {
        let cases = [
            (format!("https://open.spotify.com/playlist/{ID}"), Kind::Playlist),
            (format!("https://open.spotify.com/playlist/{ID}?si=a1b2c3"), Kind::Playlist),
            (format!("https://open.spotify.com/album/{ID}/"), Kind::Album),
            (format!("https://open.spotify.com/intl-pl/track/{ID}"), Kind::Track),
            (format!("https://open.spotify.com/embed/episode/{ID}"), Kind::Episode),
            (format!("https://open.spotify.com/intl-de/embed/show/{ID}#top"), Kind::Show),
            (format!("http://OPEN.SPOTIFY.COM/playlist/{ID}"), Kind::Playlist),
            (format!("  https://open.spotify.com/track/{ID}\n"), Kind::Track),
            (format!("spotify:playlist:{ID}"), Kind::Playlist),
            (format!("spotify:album:{ID}"), Kind::Album),
            (format!("spotify:episode:{ID}"), Kind::Episode),
            (format!("https://open.spotify.com/artist/{ID}"), Kind::Artist),
            (format!("https://open.spotify.com/intl-fr/artist/{ID}?si=z9"), Kind::Artist),
            (format!("https://open.spotify.com/embed/artist/{ID}"), Kind::Artist),
            (format!("spotify:artist:{ID}"), Kind::Artist),
            (format!("spotify:show:{ID}"), Kind::Show),
        ];
        let mut bad = Vec::new();
        for (url, kind) in &cases {
            let actual = parse_url(url);
            expect!(bad, actual == Some((*kind, ID.to_string())), "parse_url({url:?}) = {actual:?}, expected {kind:?}");
        }
        finish(bad);
    }

    #[test]
    fn other_hosts_kinds_and_malformed_ids_are_not_spotify_lists() {
        let cases = [
            ("other host", format!("https://spotify.com/playlist/{ID}")),
            ("look-alike host", format!("https://open.spotify.com.evil.example/playlist/{ID}")),
            ("spotify as a path", format!("https://evil.example/open.spotify.com/playlist/{ID}")),
            ("user pages are not lists", format!("https://open.spotify.com/user/{ID}")),
            ("artist id of 21 characters", format!("https://open.spotify.com/artist/{}", &ID[..21])),
            ("artist uri without an id", "spotify:artist:".to_string()),
            ("id of 21 characters", format!("https://open.spotify.com/playlist/{}", &ID[..21])),
            ("id of 23 characters", format!("https://open.spotify.com/playlist/{ID}x")),
            ("dash in the id", "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM-M".to_string()),
            ("no id", "https://open.spotify.com/playlist/".to_string()),
            ("only the host", "https://open.spotify.com".to_string()),
            ("only a market prefix", "https://open.spotify.com/intl-pl/".to_string()),
            ("user uri", "spotify:user:someone".to_string()),
            ("uri without an id", "spotify:playlist:".to_string()),
            ("no scheme", format!("open.spotify.com/playlist/{ID}")),
            ("empty", String::new()),
        ];
        let mut bad = Vec::new();
        for (case, url) in &cases {
            let actual = parse_url(url);
            expect!(bad, actual.is_none(), "{case}: parse_url({url:?}) = {actual:?}, expected None");
        }
        finish(bad);
    }
}

fn page(entity: Option<Value>) -> String {
    let data = match entity {
        Some(e) => json!({ "props": { "pageProps": { "state": { "data": { "entity": e } } } } }),
        None => json!({ "props": { "pageProps": { "status": 404 } } }),
    };
    format!(
        "<!DOCTYPE html><html><head><script src=\"/x.js\"></script></head><body><div id=\"__next\"></div>\
         <script id=\"__NEXT_DATA__\" type=\"application/json\">{data}</script><script>var x=1;</script></body></html>"
    )
}

fn entry(title: &str, subtitle: &str, duration: Option<f64>) -> Entry {
    Entry { title: title.into(), subtitle: subtitle.into(), duration, audio: None }
}

mod embed_page {
    use super::*;

    #[test]
    fn reads_the_name_and_every_titled_track() {
        let entity = json!({
            "name": "Road Trip",
            "title": "not the name",
            "trackList": [
                { "title": "Song A", "subtitle": "Artist X, Artist Y", "duration": 215_000 },
                { "name": "Song B", "artists": [{ "name": "P" }, { "name": "Q" }], "duration": 0 },
                { "title": "  ", "subtitle": "a track without a title" },
                { "title": " Song C ", "subtitle": "Sub", "artists": [{ "name": "ignored" }], "duration": 2500 },
                { "title": "Song D" },
            ],
        });

        let list = parse_embed(&page(Some(entity))).expect("parse");

        assert_eq!(
            list,
            Playlist {
                name: "Road Trip".into(),
                entries: vec![
                    entry("Song A", "Artist X, Artist Y", Some(215.0)),
                    entry("Song B", "P, Q", None),
                    entry("Song C", "Sub", Some(2.5)),
                    entry("Song D", "", None),
                ],
                start: 0,
            }
        );
    }

    #[test]
    fn a_single_episode_page_is_a_list_of_one() {
        let entity = json!({ "title": "Episode 7", "subtitle": "The Show", "duration": 3_600_500 });

        let list = parse_embed(&page(Some(entity))).expect("parse");

        assert_eq!(list, Playlist { name: "Episode 7".into(), entries: vec![entry("Episode 7", "The Show", Some(3600.5))], start: 0 });
    }

    #[test]
    fn a_list_without_a_name_is_called_spotify() {
        let entity = json!({ "trackList": [{ "title": "Only" }] });

        let list = parse_embed(&page(Some(entity))).expect("parse");

        assert_eq!(list.name, "Spotify");
    }

    #[test]
    fn pages_without_a_usable_list_are_errors() {
        let marker = "<script id=\"__NEXT_DATA__\" type=\"application/json\">";
        let cases = [
            ("no data script", "<html><body>Log in</body></html>".to_string(), "Spotify sent a page without the track list".to_string()),
            ("cut off", format!("<html>{marker}{{\"props\": "), "Spotify sent a cut-off page".to_string()),
            ("private or removed", page(None), "Spotify's page has no playlist in it (is the link private or removed?)".to_string()),
            ("empty list", page(Some(json!({ "name": "Empty", "trackList": [] }))), "this Spotify list is empty".to_string()),
            ("only untitled tracks", page(Some(json!({ "name": "X", "trackList": [{ "subtitle": "s" }] }))), "this Spotify list is empty".to_string()),
        ];
        let mut bad = Vec::new();
        for (case, html, expected) in cases {
            let actual = parse_embed(&html);
            expect!(bad, actual == Err(expected.clone()), "{case}: {actual:?}, expected Err({expected:?})");
        }
        finish(bad);
    }

    #[test]
    fn unreadable_json_is_an_error() {
        let html = "<script id=\"__NEXT_DATA__\" type=\"application/json\">{not json}</script>";

        let err = parse_embed(html).expect_err("not json");

        assert!(err.starts_with("Spotify sent an unreadable list (") && err.ends_with(')'), "{err}");
    }
}

mod track_sound {
    use super::*;

    const SONG_A: &str = "spotify:track:4uLU6hMCjMI75M1A2tKUQC";
    const SONG_C: &str = "spotify:track:0VjIjW4GlUZAMYd2vXMi3b";
    const SONG_E: &str = "spotify:track:7ouMYWpwJ422jRcDASZB7P";

    fn heard(title: &str, subtitle: &str, duration: Option<f64>, audio: Option<&str>) -> Entry {
        Entry { title: title.into(), subtitle: subtitle.into(), duration, audio: audio.map(str::to_string) }
    }

    #[test]
    fn each_listed_track_carries_its_own_track_uri_and_tracks_without_one_carry_none() {
        let entity = json!({
            "name": "Mixed Bag",
            "trackList": [
                { "title": "Song A", "subtitle": "Artist A", "duration": 215_000, "uri": SONG_A },
                { "title": "Song B", "subtitle": "Artist B", "duration": 61_000 },
                { "title": "Song C", "artists": [{ "name": "P" }, { "name": "Q" }], "duration": 2_500, "uri": SONG_C },
                { "subtitle": "an untitled track", "uri": "spotify:track:1111111111111111111111" },
                { "title": "Song E", "subtitle": "Artist E", "uri": SONG_E },
            ],
        });

        let list = parse_embed(&page(Some(entity))).expect("parse");

        assert_eq!(
            list,
            Playlist {
                name: "Mixed Bag".into(),
                entries: vec![
                    heard("Song A", "Artist A", Some(215.0), Some(SONG_A)),
                    heard("Song B", "Artist B", Some(61.0), None),
                    heard("Song C", "P, Q", Some(2.5), Some(SONG_C)),
                    heard("Song E", "Artist E", None, Some(SONG_E)),
                ],
                start: 0,
            }
        );
    }

    #[test]
    fn a_listed_entry_whose_uri_is_not_a_track_uri_carries_none() {
        let cases = [
            ("episode", json!("spotify:episode:37i9dQZF1DXcBWIGoYBM5M")),
            ("album", json!("spotify:album:37i9dQZF1DXcBWIGoYBM5M")),
            ("id of 21 characters", json!("spotify:track:4uLU6hMCjMI75M1A2tKUQ")),
            ("id of 23 characters", json!("spotify:track:4uLU6hMCjMI75M1A2tKUQCx")),
            ("dash in the id", json!("spotify:track:4uLU6hMCjMI75M1A2tKU-C")),
            ("web link", json!("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC")),
            ("empty", json!("")),
            ("a number", json!(4_242)),
            ("null", Value::Null),
        ];
        let mut bad = Vec::new();
        for (case, uri) in cases {
            let entity = json!({ "name": "One", "trackList": [{ "title": "Song F", "subtitle": "Artist F", "duration": 99_000, "uri": uri }] });
            let actual = parse_embed(&page(Some(entity)));
            let expected = Playlist { name: "One".into(), entries: vec![heard("Song F", "Artist F", Some(99.0), None)], start: 0 };
            expect!(bad, actual == Ok(expected.clone()), "{case}: {actual:?}\n    expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_single_track_page_is_a_list_of_one_carrying_the_tracks_uri() {
        let entity = json!({ "type": "track", "name": "Jóga", "uri": SONG_C, "subtitle": "Björk", "duration": 305_000 });

        let list = parse_embed(&page(Some(entity))).expect("parse");

        assert_eq!(list, Playlist { name: "Jóga".into(), entries: vec![heard("Jóga", "Björk", Some(305.0), Some(SONG_C))], start: 0 });
    }

    #[test]
    fn a_single_episode_page_with_an_episode_uri_carries_no_sound_address() {
        let entity = json!({ "type": "episode", "title": "Episode 8", "subtitle": "The Show", "uri": "spotify:episode:5ZjE9Y6V2k4qkcRqNfFm1X", "duration": 1_800_250 });

        let list = parse_embed(&page(Some(entity))).expect("parse");

        assert_eq!(list, Playlist { name: "Episode 8".into(), entries: vec![heard("Episode 8", "The Show", Some(1800.25), None)], start: 0 });
    }
}

#[test]
fn entry_query_and_label_put_artist_and_title_together() {
    let song = entry("Jóga", "Björk", Some(305.0));
    let untitled_artist = entry("Lonely Title", "", None);

    assert_eq!(song.query(), "Björk Jóga");
    assert_eq!(song.label(), "Jóga — Björk");
    assert_eq!(untitled_artist.query(), "Lonely Title");
    assert_eq!(untitled_artist.label(), "Lonely Title");
}

mod search_queries {
    use super::*;

    #[test]
    fn shorten_title_drops_bracketed_parts_and_everything_from_the_first_bar() {
        let cases = [
            ("bracket and bar", "[Łagodny początek] LIST DO ŚWIĘTEGO MIKOŁAJA 2 | Wyciszająca bajka", "LIST DO ŚWIĘTEGO MIKOŁAJA 2"),
            ("nested brackets", "Bajka [o [smoku] i] zamku", "Bajka zamku"),
            ("two bracketed parts", "[S01] Odcinek [HD] pierwszy", "Odcinek pierwszy"),
            ("only the first bar counts", "Kołysanka | część 1 | część 2", "Kołysanka"),
            ("whitespace collapsed", "  Cicha\t  noc  ", "Cicha noc"),
            ("nothing to drop", "Jóga", "Jóga"),
            ("only a bracket", "[Zwiastun]", ""),
            ("bar first", "| Wyciszająca bajka", ""),
            ("bar inside brackets", "[a|b] Title", "Title"),
            ("empty", "", ""),
        ];
        let mut bad = Vec::new();
        for (case, title, expected) in cases {
            let actual = shorten_title(title);
            expect!(bad, actual == expected, "{case}: shorten_title({title:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn queries_go_from_the_full_query_to_the_short_show_and_title_without_repeats_or_a_bare_title() {
        let long = "[Łagodny początek] LIST DO ŚWIĘTEGO MIKOŁAJA 2 | Wyciszająca bajka";
        let show = "Zosia Cebulka - bajki do snu i zabawy";
        let cases: [(&str, Entry, Vec<String>); 7] = [
            ("long podcast title", entry(long, show, Some(862.0)), vec![format!("{show} {long}"), "Zosia Cebulka LIST DO ŚWIĘTEGO MIKOŁAJA 2".into()]),
            ("plain song", entry("Jóga", "Björk", Some(305.0)), vec!["Björk Jóga".into()]),
            ("artist with a dash, plain title", entry("Jóga", "Björk - Live", Some(305.0)), vec!["Björk - Live Jóga".into(), "Björk Jóga".into()]),
            ("dash only in the show", entry("Odcinek 3", "Radio - Rano - Wieczór", None), vec!["Radio - Rano - Wieczór Odcinek 3".into(), "Radio Odcinek 3".into()]),
            ("no subtitle", entry("Lonely Title", "", None), vec!["Lonely Title".into()]),
            ("no subtitle, long title", entry("[Zwiastun] Lonely Title | odcinek 1", "", None), vec!["[Zwiastun] Lonely Title | odcinek 1".into(), "Lonely Title".into()]),
            ("title is only a bracket", entry("[Zwiastun]", "Pora na bajkę", None), vec!["Pora na bajkę [Zwiastun]".into(), "Pora na bajkę".into()]),
        ];
        let mut bad = Vec::new();
        for (case, e, expected) in cases {
            let actual = e.queries();
            expect!(bad, actual == expected, "{case}: {actual:?}\n    expected {expected:?}");
        }
        finish(bad);
    }
}

#[test]
#[ignore = "needs the internet and Spotify"]
fn fetch_reads_a_public_playlist() {
    let list = playr::spotify::fetch("https://open.spotify.com/playlist/1PdmdWWClhyLiIkK1fZeuV", None).expect("fetch");

    assert!(list.entries.len() > 1, "{list:?}");
    assert!(list.entries.iter().all(|e| !e.title.is_empty()), "{list:?}");
}
