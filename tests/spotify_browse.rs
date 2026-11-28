//! `playr::spotify_browse`: the Spotify window's model and network, and `Kind::Artist` links in
//! `playr::spotify`.
//!
//! The answers in `tests/fixtures/spotify/*.json` were captured from Spotify's pathfinder
//! service; expected values below are read off those files by hand. Network tests run against
//! a local server in a fresh copy of this binary (see `run_child`), because the redirecting
//! environment variables, the cached token and the "hashes refreshed once" flag belong to the
//! whole process. The test against the real Spotify is `#[ignore]`d.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{finish, fixture};
use playr::spotify_browse::{
    self as sb, Channel, Filter, Item, Kind, Listing, Query, RECENT_LIMIT, Recent, call, channel_from, chunk_urls, fetch, fetch_image, item_of,
    iso_day, main_script, operation, parse_artist, parse_episodes, parse_in_channel, parse_search, parse_token, query_for, recent_path,
    refresh_hashes, request_body, scan_hashes,
};
use serde_json::{Value, json};

const CHILD: &str = "PLAYR_TEST_CHILD";
const CASE: &str = "PLAYR_TEST_CASE";
const DIR: &str = "PLAYR_TEST_DIR";

const BOH: &str = "0OdUWJ0sBjDrqHygGUXeCF";
const JRE: &str = "4rOoJ6Egrf8K2IrywzwOMk";
const TOKEN_PATH: &str = "/embed/track/4cOdK2wGLETKBW3PvgPWqT";
const FULL_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// 2100-01-01 in milliseconds: a token that never expires during a test.
const FAR_FUTURE_MS: u64 = 4_102_444_800_000;

fn answer(name: &str) -> String {
    std::fs::read_to_string(fixture(&format!("spotify/{name}.json"))).expect("read fixture")
}

fn chan(kind: Kind, id: &str, name: &str) -> Channel {
    Channel { kind, id: id.into(), name: name.into() }
}

fn boh() -> Channel {
    chan(Kind::Artist, BOH, "Band of Horses")
}

fn jre() -> Channel {
    chan(Kind::Show, JRE, "The Joe Rogan Experience")
}

fn uris(listing: &Listing) -> Vec<String> {
    listing.items.iter().map(|i| i.uri.clone()).collect()
}

fn spotify_uris(kind: &str, ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| format!("spotify:{kind}:{id}")).collect()
}

fn item(kind: Kind, id: &str, title: &str, subtitle: &str) -> Item {
    Item {
        kind,
        id: id.into(),
        uri: format!("spotify:{}:{id}", kind.path()),
        title: title.into(),
        subtitle: subtitle.into(),
        duration: None,
        released: None,
        image: None,
        channel: None,
        playable: true,
    }
}

fn scdn(hash: &str) -> Option<String> {
    Some(format!("https://i.scdn.co/image/{hash}"))
}

fn search_vars(term: &str, offset: usize, limit: usize) -> Value {
    json!({
        "searchTerm": term,
        "offset": offset,
        "limit": limit,
        "numberOfTopResults": 20,
        "includeAudiobooks": false,
        "includePreReleases": false,
        "includeAuthors": false,
    })
}

fn default_hash(op: &str) -> &'static str {
    sb::DEFAULT_HASHES.iter().find(|(name, _)| *name == op).map(|(_, h)| *h).expect("a default hash")
}

mod searching {
    use super::*;

    #[test]
    fn a_search_of_everything_lists_artists_podcasts_songs_albums_playlists_episodes_in_that_order_without_more() {
        let listing = parse_search(&answer("searchDesktop"), Filter::All, 0).expect("parse");

        let mut expected = spotify_uris("artist", &[BOH, "6ltzsmQQbmdoHHbLZ4ZN25", "4ddt8PPvmWrI9mJQy1VrIG"]);
        expected.extend(spotify_uris("show", &["7nAzyzFJpXeHkh4lTFjDiy", "6DWTiZflnEL8I2YaF7sEe3", "6q09jbDYqM5VWfQtEzpxJ5"]));
        expected.extend(spotify_uris("track", &["5lRzWDEe7UuedU2QPsFg0K", "0dssTLrqY79Klk6jx2RXCj", "60eA3QITW5G2D7Woc11uKc"]));
        expected.extend(spotify_uris("album", &["7ik4rjxOnmwnAWWzjj5ni3", "0zWsqSsamm615uHbVj7uiZ", "6oDxFhDxCrSxiPgy6Xlact"]));
        expected.extend(spotify_uris("playlist", &["2VTAlM3fjGky6WaDbPhO3K", "37i9dQZF1E4tcQYL2Wtnge", "4TkC9kCUjsSWkMK6Uimmf8"]));
        expected.extend(spotify_uris("episode", &["7iywt4zwLy1U3Pllns65ls", "69lDjG3QslTlPrMQI1rxDi", "1W7rDJ045PCD3rnUMpMOA2"]));
        assert_eq!(uris(&listing), expected);
        // Every section's totalCount is above its 3 items; a search of everything still has no more.
        assert!(!listing.more, "a search of everything has no further page");
        assert_eq!(listing.channel, None);
        let mut podcast = item(Kind::Show, "6q09jbDYqM5VWfQtEzpxJ5", "NIEWYDANE POLSKIE", "NIEWYDANE POLSKIE");
        podcast.image = scdn("ab67656300005f1f8d0e48f4a73daf13a9030c4b");
        assert_eq!(listing.items[5], podcast, "the trailing space of the title is dropped");
    }

    #[test]
    fn a_search_of_everything_keeps_the_first_of_items_with_the_same_uri() {
        let artist = |name: &str| json!({ "data": { "uri": format!("spotify:artist:{BOH}"), "profile": { "name": name } } });
        let track = json!({ "item": { "data": { "uri": "spotify:track:5lRzWDEe7UuedU2QPsFg0K", "name": "The Funeral" } } });
        let text = json!({ "data": { "searchV2": {
            "artists": { "items": [artist("First Name"), artist("Second Name")], "totalCount": 2 },
            "tracksV2": { "items": [track.clone(), track], "totalCount": 2 },
        } } })
        .to_string();

        let listing = parse_search(&text, Filter::All, 0).expect("parse");

        assert_eq!(uris(&listing), [format!("spotify:artist:{BOH}"), "spotify:track:5lRzWDEe7UuedU2QPsFg0K".to_string()]);
        assert_eq!(listing.items[0].title, "First Name");
        assert!(!listing.more);
    }

    #[test]
    fn a_search_of_one_kind_reads_its_section_and_has_more_only_while_have_plus_the_page_is_under_the_total() {
        let episodes: Vec<String> = serde_json::from_str::<Value>(&answer("searchEpisodes")).unwrap()["data"]["searchV2"]["episodes"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["data"]["uri"].as_str().unwrap().to_string())
            .collect();
        let tracks = spotify_uris("track", &["5lRzWDEe7UuedU2QPsFg0K", "60eA3QITW5G2D7Woc11uKc", "0dssTLrqY79Klk6jx2RXCj"]);
        let artists = spotify_uris("artist", &[BOH, "4ddt8PPvmWrI9mJQy1VrIG", "6ltzsmQQbmdoHHbLZ4ZN25"]);
        let albums = spotify_uris("album", &["7ik4rjxOnmwnAWWzjj5ni3", "0zWsqSsamm615uHbVj7uiZ", "6oDxFhDxCrSxiPgy6Xlact"]);
        let playlists = spotify_uris("playlist", &["2VTAlM3fjGky6WaDbPhO3K", "37i9dQZF1E4tcQYL2Wtnge", "4TkC9kCUjsSWkMK6Uimmf8"]);
        let podcasts = spotify_uris("show", &[JRE, "2MAi0BvDc6GTFvKFPXnkCL", "1LMmQF9PH8LjYrktU0Oq5Y"]);
        // (case, fixture, filter, have, items, more); totals: tracks 5, artists 101, albums 131,
        // playlists 202, podcasts 682, episodes 1000 (50 on the page).
        let cases: [(&str, &str, Filter, usize, &Vec<String>, bool); 10] = [
            ("songs, first page", "searchTracks", Filter::Tracks, 0, &tracks, true),
            ("songs, 1 + 3 < 5", "searchTracks", Filter::Tracks, 1, &tracks, true),
            ("songs, 2 + 3 = 5", "searchTracks", Filter::Tracks, 2, &tracks, false),
            ("artists, 97 + 3 < 101", "searchArtists", Filter::Artists, 97, &artists, true),
            ("artists, 98 + 3 = 101", "searchArtists", Filter::Artists, 98, &artists, false),
            ("albums", "searchAlbums", Filter::Albums, 10, &albums, true),
            ("playlists, 199 + 3 = 202", "searchPlaylists", Filter::Playlists, 199, &playlists, false),
            ("podcasts", "searchPodcasts", Filter::Podcasts, 20, &podcasts, true),
            ("episodes, 949 + 50 < 1000", "searchEpisodes", Filter::Episodes, 949, &episodes, true),
            ("episodes, 950 + 50 = 1000", "searchEpisodes", Filter::Episodes, 950, &episodes, false),
        ];
        let mut bad = Vec::new();
        for (case, file, filter, have, items, more) in cases {
            match parse_search(&answer(file), filter, have) {
                Ok(listing) => {
                    expect!(bad, &uris(&listing) == items, "{case}: items {:?}\n    expected {items:?}", uris(&listing));
                    expect!(bad, listing.more == more, "{case}: more = {}, expected {more}", listing.more);
                    expect!(bad, listing.channel.is_none(), "{case}: channel {:?}", listing.channel);
                }
                Err(e) => bad.push(format!("{case}: {e}")),
            }
        }
        assert_eq!(episodes.len(), 50);
        finish(bad);
    }

    #[test]
    fn songs_of_a_search_carry_their_artists_duration_cover_and_first_artist() {
        let listing = parse_search(&answer("searchTracks"), Filter::Tracks, 0).expect("parse");

        let mut funeral = item(Kind::Track, "5lRzWDEe7UuedU2QPsFg0K", "The Funeral", "Band of Horses");
        funeral.duration = Some(322.173);
        funeral.image = scdn("ab67616d00001e02024bdaecebd5e9d3b6a0949e");
        funeral.channel = Some(boh());
        let mut heartbroken = item(Kind::Track, "60eA3QITW5G2D7Woc11uKc", "Heartbroken (feat. Jessie Murph & Polo G)", "Diplo, Jessie Murph, Polo G");
        heartbroken.duration = Some(204.325);
        heartbroken.image = scdn("ab67616d00001e027a863713ed21193f3cf07e45");
        heartbroken.channel = Some(chan(Kind::Artist, "5fMUXHkw8R8eOP2RNVYEZX", "Diplo"));
        let mut dancing = item(Kind::Track, "0dssTLrqY79Klk6jx2RXCj", "When The World Was At War We Kept Dancing", "Lana Del Rey");
        dancing.duration = Some(275.616);
        dancing.image = scdn("ab67616d00001e0295e2fd1accb339fa14878190");
        dancing.channel = Some(chan(Kind::Artist, "00FQb4jTyendYWaN8pK0wa", "Lana Del Rey"));
        assert_eq!(listing.items, vec![funeral, heartbroken, dancing]);
    }

    #[test]
    fn artists_albums_playlists_podcasts_and_episodes_of_a_search_are_read_with_their_fields() {
        let first = |file: &str, filter: Filter, at: usize| parse_search(&answer(file), filter, 0).expect("parse").items[at].clone();

        let mut artist = item(Kind::Artist, BOH, "Band of Horses", "Artist");
        artist.image = scdn("ab676161000051742cb57b092374b2f975ee9adc");
        let mut album = item(Kind::Album, "0zWsqSsamm615uHbVj7uiZ", "Cease To Begin", "Album · Band of Horses · 2007");
        album.image = scdn("ab67616d00001e022b87b0858c3bbf5261698326");
        album.channel = Some(boh());
        let mut playlist = item(Kind::Playlist, "2VTAlM3fjGky6WaDbPhO3K", "Band of Horses - best of", "Playlist · Mat Arnell");
        playlist.image = Some(
            "https://mosaic.scdn.co/300/ab67616d00001e02024bdaecebd5e9d3b6a0949eab67616d00001e022b87b0858c3bbf5261698326ab67616d00001e02462bb48f3d752ff0af12b414ab67616d00001e028bdedcb3d7502a89e9783d85"
                .into(),
        );
        let mut radio = item(Kind::Playlist, "37i9dQZF1E4tcQYL2Wtnge", "Band of Horses Radio", "Playlist · Spotify");
        radio.image = Some(format!("https://pickasso.spotifycdn.com/image/ab67c0de0000deef/dt/v1/img/radio/artist/{BOH}/en"));
        let mut podcast = item(Kind::Show, "1LMmQF9PH8LjYrktU0Oq5Y", "JRE Clips", "Joe Rogan");
        podcast.image = scdn("ab67656300005f1fd94d14c9783a25282b382057");
        let mut episode = item(Kind::Episode, "54AhCUVHXD9ShHB9K4ouLb", "#2584 - Mike Baker", "The Joe Rogan Experience");
        episode.duration = Some(9719.871);
        // 2026-11-20T18:00:00Z: 20 777 days after 1970-01-01.
        episode.released = Some(20_777 * 86_400);
        episode.image = scdn("ab67656300005f1f04d7bf05a216adfba1b32a34");
        episode.channel = Some(jre());

        assert_eq!(first("searchArtists", Filter::Artists, 0), artist);
        assert_eq!(first("searchAlbums", Filter::Albums, 1), album);
        assert_eq!(first("searchPlaylists", Filter::Playlists, 0), playlist);
        assert_eq!(first("searchPlaylists", Filter::Playlists, 1), radio);
        assert_eq!(first("searchPodcasts", Filter::Podcasts, 2), podcast);
        assert_eq!(first("searchEpisodes", Filter::Episodes, 0), episode);
    }

    #[test]
    fn an_empty_or_missing_section_has_nothing_and_no_more() {
        let empty = json!({ "data": { "searchV2": { "tracksV2": { "items": [], "totalCount": 100 } } } }).to_string();

        let page = parse_search(&empty, Filter::Tracks, 0).expect("parse");
        let other_section = parse_search(&empty, Filter::Albums, 0).expect("parse");

        assert_eq!(page, Listing { channel: None, items: Vec::new(), more: false });
        assert_eq!(other_section, Listing { channel: None, items: Vec::new(), more: false });
    }

    #[test]
    fn paging_counts_every_result_of_the_page_including_the_ones_left_out_and_repeats() {
        let track = |id: &str| json!({ "item": { "data": { "uri": format!("spotify:track:{id}"), "name": format!("Song {id}") } } });
        let user = json!({ "item": { "data": { "uri": "spotify:user:someone", "name": "Someone" } } });
        let text = json!({ "data": { "searchV2": { "tracksV2": {
            "items": [track("1111111111111111111111"), user, track("1111111111111111111111")],
            "totalCount": 5,
        } } } })
        .to_string();

        // 3 results on the page: 2 + 3 = 5 is not under 5 (counting only the 1 kept would be).
        let listing = parse_search(&text, Filter::Tracks, 2).expect("parse");

        assert_eq!(uris(&listing), ["spotify:track:1111111111111111111111"]);
        assert!(!listing.more);
    }

    #[test]
    fn a_page_of_only_skipped_results_ends_paging_even_under_the_total() {
        let user = |n: u32| json!({ "item": { "data": { "uri": format!("spotify:user:someone{n}"), "name": "Someone" } } });
        let genre = json!({ "data": { "uri": "spotify:genre:0JQ5DAqbMKFNr6gDrHHVKL", "name": "Comedy" } });
        let text = json!({ "data": { "searchV2": { "tracksV2": { "items": [user(1), genre, user(2)], "totalCount": 100 } } } }).to_string();

        // 10 + 3 < 100, but nothing was kept: the next page would start at the same offset again.
        let listing = parse_search(&text, Filter::Tracks, 10).expect("parse");

        assert_eq!(listing, Listing { channel: None, items: Vec::new(), more: false });
    }

    #[test]
    fn unreadable_and_error_answers_are_errors() {
        let cases = [
            ("errors from pathfinder", r#"{"errors":[{"message":"Invalid query hash"}]}"#, "Spotify sent an answer with Invalid query hash"),
            ("no data", "{}", "Spotify sent an answer with no results in it"),
            ("null data", r#"{"data":null}"#, "Spotify sent an answer with no results in it"),
            ("data without searchV2", r#"{"data":{}}"#, "Spotify sent an answer without search results"),
        ];
        let mut bad = Vec::new();
        for (case, text, expected) in cases {
            let actual = parse_search(text, Filter::Tracks, 0);
            expect!(bad, actual == Err(expected.to_string()), "{case}: {actual:?}, expected Err({expected:?})");
        }
        finish(bad);

        let not_json = parse_search("<html>", Filter::All, 0).expect_err("not JSON");
        // serde_json's own wording follows inside the parentheses.
        assert!(not_json.starts_with("Spotify sent an unreadable answer (") && not_json.ends_with(')'), "{not_json}");
    }
}

mod artist_page {
    use super::*;

    #[test]
    fn an_artist_page_lists_the_top_tracks_then_the_popular_releases_and_names_the_artist() {
        let listing = parse_artist(&answer("queryArtistOverview")).expect("parse");

        let mut expected = spotify_uris(
            "track",
            &[
                "5lRzWDEe7UuedU2QPsFg0K",
                "2IvNxLl01CTAfCOA103Tgx",
                "766EIreId79ZFBkiDO1Ial",
                "7fgOmdonXZap1Kuz7hs3O1",
                "4DQ32rPL5URDxsm8RW1CfI",
                "6iYZuHW7IAUTvUpvRTVQZA",
                "2NFEpYfse5ycWOj80d37jP",
                "7kDhGzc1hgkQQyzpvBmKcX",
                "74Ce6AExI71YEqAFz9UkMr",
                "5t6CC8sf3ffzDozMcboqBx",
            ],
        );
        expected.extend(spotify_uris(
            "album",
            &[
                "7ik4rjxOnmwnAWWzjj5ni3",
                "0zWsqSsamm615uHbVj7uiZ",
                "6oDxFhDxCrSxiPgy6Xlact",
                "4xBayAng8qIv3227mj3xjN",
                "08fkw9uDP2KET6cPIl74Xo",
                "7aXRvfGlrAyi8ALrvQBWTR",
                "3Ed5gXhHQZGZDq3LurjY2l",
                "3X8cTQz5QuQyD3vlge6gX1",
                "5Dw1GPGxKN6LfNoiFj3LJY",
                "5XGwgWYQQK8tHwoNuLMCP9",
            ],
        ));
        assert_eq!(uris(&listing), expected);
        assert_eq!(listing.channel, Some(boh()));
        assert!(!listing.more);

        // The cover sources of a top track have no widths: the first is taken.
        let mut top = item(Kind::Track, "5lRzWDEe7UuedU2QPsFg0K", "The Funeral", "Band of Horses");
        top.duration = Some(322.173);
        top.image = scdn("ab67616d00001e02024bdaecebd5e9d3b6a0949e");
        top.channel = Some(boh());
        // Releases list no artists, so the subtitle drops them and there is no channel.
        let mut album = item(Kind::Album, "7ik4rjxOnmwnAWWzjj5ni3", "Everything All The Time", "Album · 2006");
        album.image = scdn("ab67616d00001e02024bdaecebd5e9d3b6a0949e");
        let mut single = item(Kind::Album, "3X8cTQz5QuQyD3vlge6gX1", "The Funeral (2025 Edit)", "Single · 2025");
        single.image = scdn("ab67616d00001e024d060e0307ce8382d1cf914a");
        assert_eq!(listing.items[0], top);
        assert_eq!(listing.items[10], album);
        assert_eq!(listing.items[17], single);
    }

    #[test]
    fn an_artist_page_lists_a_release_also_among_the_top_tracks_wrappers_only_once() {
        let release = |name: &str| json!({ "uri": "spotify:album:2222222222222222222222", "name": name, "type": "ALBUM" });
        let text = json!({ "data": { "artistUnion": {
            "__typename": "Artist",
            "uri": "spotify:artist:3333333333333333333333",
            "profile": { "name": " Zażółć Band " },
            "discography": {
                "topTracks": { "items": [{ "track": { "uri": "spotify:track:4444444444444444444444", "name": "Hit" } }] },
                "popularReleasesAlbums": { "items": [release("Kept"), release("Repeat")] },
            },
        } } })
        .to_string();

        let listing = parse_artist(&text).expect("parse");

        assert_eq!(uris(&listing), ["spotify:track:4444444444444444444444", "spotify:album:2222222222222222222222"]);
        assert_eq!(listing.items[1].title, "Kept");
        assert_eq!(listing.channel, Some(chan(Kind::Artist, "3333333333333333333333", "Zażółć Band")));
    }

    #[test]
    fn a_missing_artist_is_an_error() {
        let cases = [
            ("NotFound", answer("missing_artist"), "Spotify has no such artist"),
            ("no artistUnion", r#"{"data":{}}"#.to_string(), "Spotify has no such artist"),
            ("artist without a uri", r#"{"data":{"artistUnion":{"__typename":"Artist","profile":{"name":"X"}}}}"#.to_string(), "Spotify sent an artist without an address"),
            ("pathfinder error", r#"{"errors":[{"message":"boom"}]}"#.to_string(), "Spotify sent an answer with boom"),
        ];
        let mut bad = Vec::new();
        for (case, text, expected) in cases {
            let actual = parse_artist(&text);
            expect!(bad, actual == Err(expected.to_string()), "{case}: {actual:?}, expected Err({expected:?})");
        }
        finish(bad);
    }
}

mod podcast_page {
    use super::*;

    fn page(items: Value, next: Value, total: u64) -> String {
        json!({ "data": { "podcastUnionV2": {
            "__typename": "Podcast",
            "uri": format!("spotify:show:{JRE}"),
            "name": "The Joe Rogan Experience",
            "episodesV2": { "items": items, "pagingInfo": { "nextOffset": next }, "totalCount": total },
        } } })
        .to_string()
    }

    fn bare_episode(id: &str) -> Value {
        json!({ "entity": { "data": { "uri": format!("spotify:episode:{id}"), "name": format!("Episode {id}") } } })
    }

    #[test]
    fn a_podcast_page_lists_its_episodes_in_order_with_the_show_as_channel_and_the_day_released() {
        let listing = parse_episodes(&answer("queryPodcastEpisodes"), 0).expect("parse");

        let episode = |id: &str, title: &str, ms: f64, days: i64, cover: &str| {
            let mut e = item(Kind::Episode, id, title, "The Joe Rogan Experience");
            e.duration = Some(ms / 1000.0);
            e.released = Some(days * 86_400);
            e.image = scdn(cover);
            e.channel = Some(jre());
            e
        };
        // 2026-11-27, -26 and -25 are 20 784, 20 783 and 20 782 days after 1970-01-01.
        let expected = vec![
            episode("5occfu31yAPibi0GNjQBNT", "#2588 - Deric Poston & Ehsan Ahmad", 10_379_774.0, 20_784, "ab67656300005f1fe606616f9cbb2f67d159b93c"),
            episode("4IlvSDUr1sckRqj6o31gt6", "#2587 - Anthony Kim", 7_833_065.0, 20_783, "ab67656300005f1f069c8a80bf3ba27af19c196f"),
            episode("1qp98JhxYmyQCXDZPuiOOu", "#2586 - Jocko Willink", 9_054_612.0, 20_782, "ab67656300005f1f0fa3e0139b3b5e3634949ca6"),
        ];
        assert_eq!(listing, Listing { channel: Some(jre()), items: expected, more: true });
    }

    #[test]
    fn more_needs_a_next_offset_a_non_empty_page_and_have_plus_the_page_under_the_total() {
        let two = || json!([bare_episode("5555555555555555555555"), bare_episode("6666666666666666666666")]);
        let cases = [
            ("next offset, 10 + 2 < 13", page(two(), json!(12), 13), 10, true),
            ("next offset, 11 + 2 = 13", page(two(), json!(13), 13), 11, false),
            ("null next offset", page(two(), Value::Null, 900), 0, false),
            ("empty page with a next offset", page(json!([]), json!(4), 900), 0, false),
            (
                "only entries that are skipped, 0 + 2 < 900",
                page(json!([{ "entity": { "data": { "uri": "spotify:user:someone", "name": "U" } } }, { "entity": { "data": { "name": "no uri" } } }]), json!(2), 900),
                0,
                false,
            ),
            ("fixture, 2787 + 3 = 2790", answer("queryPodcastEpisodes"), 2787, false),
        ];
        let mut bad = Vec::new();
        for (case, text, have, more) in cases {
            match parse_episodes(&text, have) {
                Ok(listing) => expect!(bad, listing.more == more, "{case}: more = {}, expected {more}", listing.more),
                Err(e) => bad.push(format!("{case}: {e}")),
            }
        }
        finish(bad);
    }

    #[test]
    fn an_episode_without_its_show_gets_the_podcast_as_channel_and_subtitle() {
        let listing = parse_episodes(&page(json!([bare_episode("5555555555555555555555")]), Value::Null, 1), 0).expect("parse");

        let mut expected = item(Kind::Episode, "5555555555555555555555", "Episode 5555555555555555555555", "The Joe Rogan Experience");
        expected.channel = Some(jre());
        assert_eq!(listing.items, vec![expected]);
    }

    #[test]
    fn a_missing_podcast_is_an_error() {
        let cases = [
            ("NotFound", r#"{"data":{"podcastUnionV2":{"__typename":"NotFound"}}}"#, "Spotify has no such podcast"),
            ("no podcastUnionV2", r#"{"data":{}}"#, "Spotify has no such podcast"),
            ("podcast without a uri", r#"{"data":{"podcastUnionV2":{"__typename":"Podcast","name":"X"}}}"#, "Spotify sent a podcast without an address"),
        ];
        let mut bad = Vec::new();
        for (case, text, expected) in cases {
            let actual = parse_episodes(text, 0);
            expect!(bad, actual == Err(expected.to_string()), "{case}: {actual:?}, expected Err({expected:?})");
        }
        finish(bad);
    }
}

mod in_channel {
    use super::*;

    fn fixture_episodes_of(show: &str) -> Vec<String> {
        serde_json::from_str::<Value>(&answer("searchEpisodes")).unwrap()["data"]["searchV2"]["episodes"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["data"]["podcastV2"]["data"]["uri"] == format!("spotify:show:{show}"))
            .map(|e| e["data"]["uri"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_search_in_an_artist_keeps_only_songs_with_that_artist_among_their_artists() {
        let jessie = chan(Kind::Artist, "2yLzlEFtIS0Q9UkyBZdQA7", "Jessie Murph");
        let nobody = chan(Kind::Artist, "7777777777777777777777", "Nobody");

        let first_artist = parse_in_channel(&answer("searchTracks"), &boh()).expect("parse");
        let second_artist = parse_in_channel(&answer("searchTracks"), &jessie).expect("parse");
        let absent = parse_in_channel(&answer("searchTracks"), &nobody).expect("parse");

        assert_eq!(uris(&first_artist), ["spotify:track:5lRzWDEe7UuedU2QPsFg0K"]);
        assert_eq!((first_artist.channel, first_artist.more), (Some(boh()), false));
        assert_eq!(uris(&second_artist), ["spotify:track:60eA3QITW5G2D7Woc11uKc"]);
        assert_eq!(second_artist.channel, Some(jessie));
        assert_eq!(absent, Listing { channel: Some(nobody), items: Vec::new(), more: false });
    }

    #[test]
    fn a_search_in_a_podcast_keeps_only_episodes_of_that_show() {
        let other = chan(Kind::Show, "1zshmCswPYrIxlPa3ppR2n", "Other Show");

        let rogan = parse_in_channel(&answer("searchEpisodes"), &jre()).expect("parse");
        let other_show = parse_in_channel(&answer("searchEpisodes"), &other).expect("parse");
        let on_a_song_answer = parse_in_channel(&answer("searchTracks"), &jre()).expect("parse");

        assert_eq!(rogan.items.len(), 32);
        assert_eq!(uris(&rogan), fixture_episodes_of(JRE));
        assert_eq!((rogan.channel, rogan.more), (Some(jre()), false));
        assert_eq!(uris(&other_show), ["spotify:episode:3YW8pFsYdWlGChuAhVuoNp", "spotify:episode:63afBmU1wTCD7U7GalqZJQ"]);
        assert_eq!(on_a_song_answer.items, Vec::new());
    }
}

mod navigation {
    use super::*;
    use playr::browse::{Arrival, Back};
    use playr::spotify_browse::Nav;

    const SHARED_ID: &str = "1A2b3C4d5E6f7G8h9I0jKl";

    fn songs() -> Query {
        Query::Search { text: "horses".into(), filter: Filter::Tracks }
    }

    fn listing(items: Vec<Item>, more: bool) -> Listing {
        Listing { channel: None, items, more }
    }

    #[test]
    fn a_next_page_keeps_a_song_and_an_album_sharing_an_id_and_drops_a_repeated_uri() {
        let song = item(Kind::Track, SHARED_ID, "The Song", "Artist");
        let album = item(Kind::Album, SHARED_ID, "The Album", "Album · Artist");
        let mut nav = Nav::default();
        let first = nav.ask(songs(), false, Back::Clear);
        nav.arrived(first.id, Ok(listing(vec![song.clone()], true)));

        let next = nav.ask(songs(), true, Back::Keep);
        let arrival = nav.arrived(next.id, Ok(listing(vec![album.clone(), song.clone()], false)));

        assert_eq!(next.have, 1);
        assert_eq!(arrival, Arrival::More);
        let view = nav.view.as_ref().expect("a list is shown");
        assert_eq!(view.listing.items, vec![song, album]);
        assert!(!view.listing.more);
    }

    #[test]
    fn a_channel_opened_from_search_results_leads_back_to_them_but_not_one_opened_from_a_channel() {
        let results = listing(vec![item(Kind::Artist, BOH, "Band of Horses", "Artist")], false);
        let artist = Query::Channel { channel: boh() };
        let show = Query::Channel { channel: jre() };

        let mut from_results = Nav::default();
        let r = from_results.ask(songs(), false, Back::Clear);
        from_results.arrived(r.id, Ok(results.clone()));
        let r = from_results.ask(artist.clone(), false, Back::FromResults);
        let arrival = from_results.arrived(r.id, Ok(listing(Vec::new(), false)));

        let mut from_channel = Nav::default();
        let r = from_channel.ask(artist.clone(), false, Back::Clear);
        from_channel.arrived(r.id, Ok(listing(Vec::new(), false)));
        let r = from_channel.ask(show.clone(), false, Back::FromResults);
        from_channel.arrived(r.id, Ok(listing(Vec::new(), false)));

        assert_eq!(arrival, Arrival::New);
        let back = from_results.back.as_ref().expect("a way back to the results");
        assert_eq!((&back.query, &back.listing), (&songs(), &results));
        assert_eq!(from_results.view.as_ref().map(|v| &v.query), Some(&artist));
        assert_eq!(from_channel.back, None);
        assert_eq!(from_channel.view.as_ref().map(|v| &v.query), Some(&show));
    }
}

mod items {
    use super::*;

    fn sources(widths: &[Option<u64>]) -> Value {
        json!(widths.iter().enumerate().map(|(n, w)| json!({ "url": format!("https://img.example/{n}"), "width": w })).collect::<Vec<_>>())
    }

    fn track_with_cover(cover: Value) -> Value {
        json!({ "uri": "spotify:track:1234567890123456789012", "name": "T", "albumOfTrack": { "coverArt": { "sources": cover } } })
    }

    #[test]
    fn every_wrapper_around_an_item_is_unwrapped() {
        let data = json!({ "uri": "spotify:show:8888888888888888888888", "name": "Show Name", "publisher": { "name": "Pub" } });
        let cases = [
            ("item.data", json!({ "item": { "data": data } })),
            ("data", json!({ "data": data })),
            ("track", json!({ "track": data })),
            ("entity.data", json!({ "entity": { "data": data } })),
            ("bare", data.clone()),
        ];
        let expected = item(Kind::Show, "8888888888888888888888", "Show Name", "Pub");
        let mut bad = Vec::new();
        for (case, wrapper) in cases {
            let actual = item_of(&wrapper);
            expect!(bad, actual.as_ref() == Some(&expected), "{case}: {actual:?}");
        }
        finish(bad);
    }

    #[test]
    fn users_genres_unknown_kinds_unparseable_uris_and_nameless_entries_are_skipped() {
        let cases = [
            ("user", json!({ "uri": "spotify:user:someone", "name": "Someone" })),
            ("genre", json!({ "uri": "spotify:genre:0JQ5DAqbMKFNr6gDrHHVKL", "name": "Comedy" })),
            ("audiobook", json!({ "uri": "spotify:audiobook:1234567890123456789012", "name": "Book" })),
            ("no id", json!({ "uri": "spotify:track", "name": "T" })),
            ("empty id", json!({ "uri": "spotify:track:", "name": "T" })),
            ("extra part", json!({ "uri": "spotify:track:1234567890123456789012:x", "name": "T" })),
            ("web link instead of a uri", json!({ "uri": "https://open.spotify.com/track/1234567890123456789012", "name": "T" })),
            ("no uri", json!({ "name": "T" })),
            ("song without a name", json!({ "uri": "spotify:track:1234567890123456789012", "name": "  " })),
            ("artist without a name", json!({ "uri": "spotify:artist:1234567890123456789012", "profile": {} })),
            ("episode without a name", json!({ "uri": "spotify:episode:1234567890123456789012" })),
        ];
        let mut bad = Vec::new();
        for (case, v) in cases {
            let actual = item_of(&v);
            expect!(bad, actual.is_none(), "{case}: {actual:?}, expected None");
        }
        finish(bad);
    }

    #[test]
    fn album_subtitle_is_type_artists_and_year_dropping_missing_parts() {
        let artists = json!({ "items": [
            { "uri": "spotify:artist:1111111111111111111111", "profile": { "name": "First" } },
            { "uri": "spotify:artist:2222222222222222222222", "profile": { "name": "Second" } },
        ] });
        let album = |extra: Value| {
            let mut v = json!({ "uri": "spotify:album:9999999999999999999999", "name": "Record" });
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            item_of(&v).map(|i| i.subtitle)
        };
        let cases = [
            ("everything, compilation type", json!({ "type": "COMPILATION", "artists": artists, "date": { "year": 2019 } }), "Compilation · First, Second · 2019"),
            ("EP keeps its capitals", json!({ "type": "EP", "artists": artists, "date": { "year": 2019 } }), "EP · First, Second · 2019"),
            ("no type", json!({ "artists": artists, "date": { "year": 1999 } }), "Album · First, Second · 1999"),
            ("no year", json!({ "type": "single", "artists": artists }), "Single · First, Second"),
            ("no artists", json!({ "type": "Album", "date": { "year": 2006 } }), "Album · 2006"),
            ("nothing", json!({}), "Album"),
        ];
        let mut bad = Vec::new();
        for (case, extra, expected) in cases {
            let actual = album(extra);
            expect!(bad, actual.as_deref() == Some(expected), "{case}: {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn an_album_s_channel_is_its_first_artist() {
        let v = json!({ "uri": "spotify:album:9999999999999999999999", "name": "Record", "artists": { "items": [
            { "uri": "spotify:artist:1111111111111111111111", "profile": { "name": "First" } },
            { "uri": "spotify:artist:2222222222222222222222", "profile": { "name": "Second" } },
        ] } });

        assert_eq!(item_of(&v).and_then(|i| i.channel), Some(chan(Kind::Artist, "1111111111111111111111", "First")));
    }

    #[test]
    fn a_song_s_channel_is_its_first_entry_that_is_an_artist() {
        let v = json!({ "uri": "spotify:track:1234567890123456789012", "name": "T", "artists": { "items": [
            { "uri": "spotify:user:someone", "profile": { "name": "A User" } },
            { "profile": { "name": "No Address" } },
            { "uri": "spotify:artist:3333333333333333333333", "profile": { "name": "Real Artist" } },
            { "uri": "spotify:artist:4444444444444444444444", "profile": { "name": "Second Artist" } },
        ] } });

        assert_eq!(item_of(&v).and_then(|i| i.channel), Some(chan(Kind::Artist, "3333333333333333333333", "Real Artist")));
    }

    #[test]
    fn an_item_with_only_an_underscore_uri_is_read_by_it() {
        let v = json!({ "_uri": "spotify:episode:5555555555555555555555", "name": "Only Underscore" });

        assert_eq!(item_of(&v), Some(item(Kind::Episode, "5555555555555555555555", "Only Underscore", "")));
    }

    #[test]
    fn a_podcast_without_a_publisher_is_subtitled_podcast() {
        let v = json!({ "uri": "spotify:show:6666666666666666666666", "name": "No Publisher" });

        assert_eq!(item_of(&v), Some(item(Kind::Show, "6666666666666666666666", "No Publisher", "Podcast")));
    }

    #[test]
    fn playlist_subtitle_names_the_owner_by_name_or_display_name() {
        let playlist = |owner: Value| {
            item_of(&json!({ "uri": "spotify:playlist:9999999999999999999999", "name": "Mix", "ownerV2": { "data": owner } })).map(|i| i.subtitle)
        };
        let cases = [
            ("name", json!({ "name": "Owner Name", "displayName": "ignored" }), "Playlist · Owner Name"),
            ("display name only", json!({ "displayName": "Display Owner" }), "Playlist · Display Owner"),
            ("blank name", json!({ "name": "  " }), "Playlist"),
            ("no owner", json!({}), "Playlist"),
        ];
        let mut bad = Vec::new();
        for (case, owner, expected) in cases {
            let actual = playlist(owner);
            expect!(bad, actual.as_deref() == Some(expected), "{case}: {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn the_picture_is_the_source_closest_to_300_wide_and_the_first_when_none_has_a_width() {
        let cases = [
            ("320 is closer than 640 and 160", sources(&[Some(640), Some(160), Some(320)]), Some("https://img.example/2")),
            ("280 is closer than 330", sources(&[Some(330), Some(280)]), Some("https://img.example/1")),
            ("no widths", sources(&[None, None, None]), Some("https://img.example/0")),
            ("only the second has a width", sources(&[None, Some(1000)]), Some("https://img.example/1")),
            ("no sources", json!([]), None),
            (
                "a source without an address is passed over",
                json!([{ "url": "", "width": 300 }, { "width": 300 }, { "url": "https://img.example/kept", "width": 640 }]),
                Some("https://img.example/kept"),
            ),
        ];
        let mut bad = Vec::new();
        for (case, cover, expected) in cases {
            let actual = item_of(&track_with_cover(cover)).and_then(|i| i.image);
            expect!(bad, actual.as_deref() == expected, "{case}: {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn playable_comes_from_playability_and_defaults_to_true() {
        let track = |playability: Option<Value>| {
            let mut v = json!({ "uri": "spotify:track:1234567890123456789012", "name": "T" });
            if let Some(p) = playability {
                v["playability"] = p;
            }
            item_of(&v).map(|i| i.playable)
        };

        assert_eq!(track(Some(json!({ "playable": false, "reason": "NOT_AVAILABLE" }))), Some(false));
        assert_eq!(track(Some(json!({ "playable": true }))), Some(true));
        assert_eq!(track(Some(json!({ "reason": "PLAYABLE" }))), Some(true));
        assert_eq!(track(None), Some(true));
    }

    #[test]
    fn a_song_without_a_duration_or_with_zero_has_none() {
        let track = |duration: Value| item_of(&json!({ "uri": "spotify:track:1234567890123456789012", "name": "T", "duration": duration })).and_then(|i| i.duration);

        assert_eq!(track(json!({ "totalMilliseconds": 0 })), None);
        assert_eq!(track(json!({})), None);
        assert_eq!(track(json!({ "totalMilliseconds": 1500 })), Some(1.5));
    }

    #[test]
    fn url_is_the_open_spotify_page_and_only_artists_and_podcasts_are_channels() {
        let cases = [
            (Kind::Track, "https://open.spotify.com/track/1A2b3C4d5E6f7G8h9I0jKl", false),
            (Kind::Artist, "https://open.spotify.com/artist/1A2b3C4d5E6f7G8h9I0jKl", true),
            (Kind::Album, "https://open.spotify.com/album/1A2b3C4d5E6f7G8h9I0jKl", false),
            (Kind::Playlist, "https://open.spotify.com/playlist/1A2b3C4d5E6f7G8h9I0jKl", false),
            (Kind::Show, "https://open.spotify.com/show/1A2b3C4d5E6f7G8h9I0jKl", true),
            (Kind::Episode, "https://open.spotify.com/episode/1A2b3C4d5E6f7G8h9I0jKl", false),
        ];
        let mut bad = Vec::new();
        for (kind, url, is_channel) in cases {
            let i = item(kind, "1A2b3C4d5E6f7G8h9I0jKl", "Named Thing", "sub");
            let expected = is_channel.then(|| chan(kind, "1A2b3C4d5E6f7G8h9I0jKl", "Named Thing"));
            expect!(bad, i.url() == url, "{kind:?}: url {:?}, expected {url:?}", i.url());
            expect!(bad, i.as_channel() == expected, "{kind:?}: as_channel {:?}, expected {expected:?}", i.as_channel());
        }
        finish(bad);
    }

    #[test]
    fn a_channel_has_its_page_and_uri() {
        let show = chan(Kind::Show, JRE, "");

        assert_eq!(show.url(), format!("https://open.spotify.com/show/{JRE}"));
        assert_eq!(show.uri(), format!("spotify:show:{JRE}"));
        assert_eq!(boh().url(), format!("https://open.spotify.com/artist/{BOH}"));
        assert_eq!(boh().uri(), format!("spotify:artist:{BOH}"));
    }
}

mod queries {
    use super::*;

    #[test]
    fn query_for_is_none_for_blank_input() {
        for input in ["", "   ", "\t\n "] {
            assert_eq!(query_for(input, Filter::Albums), None, "{input:?}");
        }
    }

    #[test]
    fn query_for_opens_artist_and_podcast_links_with_no_name_yet() {
        let cases = [
            (format!("https://open.spotify.com/artist/{BOH}"), Kind::Artist, BOH),
            (format!("  https://open.spotify.com/intl-pl/artist/{BOH}?si=abc  "), Kind::Artist, BOH),
            (format!("spotify:artist:{BOH}"), Kind::Artist, BOH),
            (format!("https://open.spotify.com/show/{JRE}"), Kind::Show, JRE),
            (format!("https://open.spotify.com/embed/show/{JRE}"), Kind::Show, JRE),
            (format!("spotify:show:{JRE}"), Kind::Show, JRE),
        ];
        let mut bad = Vec::new();
        for (input, kind, id) in cases {
            let expected = Query::Channel { channel: chan(kind, id, "") };
            let actual = query_for(&input, Filter::Tracks);
            expect!(bad, actual.as_ref() == Some(&expected), "{input:?}: {actual:?}, expected {expected:?}");
            let from = channel_from(input.trim());
            expect!(bad, from == Some(chan(kind, id, "")), "channel_from({input:?}) = {from:?}");
        }
        finish(bad);
    }

    #[test]
    fn query_for_searches_anything_else_trimmed_with_the_filter_given() {
        let cases = [
            ("words", "  band of horses  ", "band of horses", Filter::Podcasts),
            ("track link", "https://open.spotify.com/track/5lRzWDEe7UuedU2QPsFg0K", "https://open.spotify.com/track/5lRzWDEe7UuedU2QPsFg0K", Filter::All),
            ("album link", "spotify:album:7ik4rjxOnmwnAWWzjj5ni3", "spotify:album:7ik4rjxOnmwnAWWzjj5ni3", Filter::Episodes),
            ("playlist link", "https://open.spotify.com/playlist/2VTAlM3fjGky6WaDbPhO3K", "https://open.spotify.com/playlist/2VTAlM3fjGky6WaDbPhO3K", Filter::Tracks),
            ("artist link with a short id", "https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeC", "https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeC", Filter::Artists),
        ];
        let mut bad = Vec::new();
        for (case, input, text, filter) in cases {
            let expected = Query::Search { text: text.into(), filter };
            let actual = query_for(input, filter);
            expect!(bad, actual.as_ref() == Some(&expected), "{case}: {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn artist_link_is_the_artist_of_an_artist_link_and_none_for_anything_else() {
        let cases = [
            (format!("https://open.spotify.com/artist/{BOH}"), Some(chan(Kind::Artist, BOH, ""))),
            (format!(" https://open.spotify.com/intl-de/artist/{BOH}?si=q1 "), Some(chan(Kind::Artist, BOH, ""))),
            (format!("spotify:artist:{BOH}"), Some(chan(Kind::Artist, BOH, ""))),
            (format!("https://open.spotify.com/show/{JRE}"), None),
            (format!("spotify:show:{JRE}"), None),
            ("https://open.spotify.com/track/5lRzWDEe7UuedU2QPsFg0K".to_string(), None),
            ("band of horses".to_string(), None),
            (String::new(), None),
        ];
        let mut bad = Vec::new();
        for (input, expected) in cases {
            let actual = sb::artist_link(&input);
            expect!(bad, actual == expected, "artist_link({input:?}) = {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn channel_from_is_none_for_links_to_anything_but_an_artist_or_a_podcast() {
        let cases = [
            "https://open.spotify.com/track/5lRzWDEe7UuedU2QPsFg0K",
            "spotify:album:7ik4rjxOnmwnAWWzjj5ni3",
            "https://open.spotify.com/playlist/2VTAlM3fjGky6WaDbPhO3K",
            "spotify:episode:5occfu31yAPibi0GNjQBNT",
            "spotify:user:someone",
            "band of horses",
            "",
        ];
        for input in cases {
            assert_eq!(channel_from(input), None, "{input:?}");
        }
    }

    #[test]
    fn a_search_of_everything_asks_search_desktop_for_5_of_each_kind_from_the_start() {
        let query = Query::Search { text: "  band of horses ".into(), filter: Filter::All };

        let (op, vars) = operation(&query, 7);

        let mut expected = search_vars("band of horses", 0, 5);
        expected["numberOfTopResults"] = json!(5);
        expected["includeLocalConcertsField"] = json!(false);
        expected["includeArtistHasConcertsField"] = json!(false);
        assert_eq!((op, vars), ("searchDesktop", expected));
    }

    #[test]
    fn a_search_of_one_kind_asks_its_operation_for_10_after_the_results_shown() {
        let cases = [
            (Filter::Tracks, "searchTracks"),
            (Filter::Artists, "searchArtists"),
            (Filter::Albums, "searchAlbums"),
            (Filter::Playlists, "searchPlaylists"),
            (Filter::Podcasts, "searchPodcasts"),
            (Filter::Episodes, "searchEpisodes"),
        ];
        let mut bad = Vec::new();
        for (filter, expected_op) in cases {
            let actual = operation(&Query::Search { text: "jóga ".into(), filter }, 23);
            let expected = (expected_op, search_vars("jóga", 23, 10));
            expect!(bad, actual == expected, "{filter:?}: {actual:?}\n    expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn channel_pages_and_searches_in_a_channel_ask_their_operation_with_their_variables() {
        let cases = [
            (
                "artist page, whatever is shown",
                Query::Channel { channel: chan(Kind::Artist, BOH, "") },
                14,
                ("queryArtistOverview", json!({ "uri": format!("spotify:artist:{BOH}"), "locale": "", "includePrerelease": false })),
            ),
            (
                "podcast page, 10 after the episodes shown",
                Query::Channel { channel: jre() },
                30,
                ("queryPodcastEpisodes", json!({ "uri": format!("spotify:show:{JRE}"), "offset": 30, "limit": 10 })),
            ),
            (
                "in an artist: 50 songs of the name and the trimmed text",
                Query::InChannel { channel: boh(), text: "  funeral ".into() },
                12,
                ("searchTracks", search_vars("Band of Horses funeral", 0, 50)),
            ),
            (
                "in a podcast: 50 episodes of the name and the text",
                Query::InChannel { channel: jre(), text: "mike baker".into() },
                12,
                ("searchEpisodes", search_vars("The Joe Rogan Experience mike baker", 0, 50)),
            ),
        ];
        let mut bad = Vec::new();
        for (case, query, have, expected) in cases {
            let actual = operation(&query, have);
            expect!(bad, actual == expected, "{case}: {actual:?}\n    expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn request_body_is_the_persisted_query_json() {
        let variables = json!({ "uri": "spotify:show:x", "offset": 4, "limit": 10 });

        let body = request_body("queryPodcastEpisodes", "ab12cd", &variables);

        let parsed: Value = serde_json::from_str(&body).expect("the body is JSON");
        assert_eq!(
            parsed,
            json!({
                "variables": { "uri": "spotify:show:x", "offset": 4, "limit": 10 },
                "operationName": "queryPodcastEpisodes",
                "extensions": { "persistedQuery": { "version": 1, "sha256Hash": "ab12cd" } },
            })
        );
    }
}

mod dates {
    use super::*;

    #[test]
    fn iso_day_is_the_start_of_the_utc_day_in_unix_seconds() {
        let cases = [
            ("time of day dropped", "2026-11-27T18:00:00Z", 1_795_737_600),
            ("leap day", "2024-02-29", 1_709_164_800),
            ("leap day of a 400th year", "2000-02-29T00:00:00Z", 951_782_400),
            ("the epoch", "1970-01-01", 0),
            ("the day before the epoch", "1969-12-31T23:59:59Z", -86_400),
            ("before the epoch", "1969-07-20", -14_256_000),
            ("after February of a year that is not leap (1900)", "1900-03-01", -2_203_891_200),
            ("end of February", "2026-02-28", 1_772_236_800),
            ("start of March", "2026-03-01", 1_772_323_200),
        ];
        let mut bad = Vec::new();
        for (case, iso, expected) in cases {
            let actual = iso_day(iso);
            expect!(bad, actual == Some(expected), "{case}: iso_day({iso:?}) = {actual:?}, expected {expected}");
        }
        finish(bad);
    }

    #[test]
    fn iso_day_is_none_for_what_is_not_a_date() {
        let cases = ["", "2026-11", "2026-13-01", "2026-00-10", "2026-01-32", "2026-01-00", "2026/11/27", "abcd-ef-gh", "2026-1-5T00:00", " 2026-11-27", "2026-11-2x"];
        let mut bad = Vec::new();
        for iso in cases {
            let actual = iso_day(iso);
            expect!(bad, actual.is_none(), "iso_day({iso:?}) = {actual:?}, expected None");
        }
        finish(bad);
    }

    #[test]
    fn iso_day_is_none_for_a_day_past_the_end_of_its_month() {
        let cases = ["2026-02-30", "2026-04-31", "2025-02-29", "1900-02-29"];
        let mut bad = Vec::new();
        for iso in cases {
            let actual = iso_day(iso);
            expect!(bad, actual.is_none(), "iso_day({iso:?}) = {actual:?}, expected None");
        }
        finish(bad);
    }
}

mod web_player {
    use super::*;

    const HASH_A: &str = "b02683192a98dde7966b5e6655a79eeb62713eab703eda9902c932818dd52751";
    const HASH_B: &str = "0195d9f61b43606d490bca64c3456e3593528cea6cc05c7e822c7c42beed0f4e";

    #[test]
    fn scan_hashes_finds_every_named_query_with_a_sha256() {
        let js = format!(
            r#"var a=new s.l("searchTracks","query","{HASH_A}",null),b=new s.l("searchPodcasts","query","{HASH_B}",null);"#
        );

        let found = scan_hashes(&js);

        let expected: std::collections::HashMap<String, String> =
            [("searchTracks".to_string(), HASH_A.to_string()), ("searchPodcasts".to_string(), HASH_B.to_string())].into();
        assert_eq!(found, expected);
    }

    #[test]
    fn scan_hashes_passes_over_malformed_definitions() {
        let cases = [
            ("63 hex digits", format!(r#"("searchTracks","query","{}")"#, &HASH_A[..63])),
            ("65 hex digits", format!(r#"("searchTracks","query","{HASH_A}a")"#)),
            ("a digit that is not hex", format!(r#"("searchTracks","query","g{}")"#, &HASH_A[1..])),
            ("hash at the end without a closing quote", format!(r#"("searchTracks","query","{HASH_A}"#)),
            ("dash in the name", format!(r#"("search-Tracks","query","{HASH_A}")"#)),
            ("empty name", format!(r#"("","query","{HASH_A}")"#)),
            ("a mutation", format!(r#"("addToLibrary","mutation","{HASH_A}")"#)),
            ("nothing", String::new()),
        ];
        let mut bad = Vec::new();
        for (case, js) in cases {
            let found = scan_hashes(&js);
            expect!(bad, found.is_empty(), "{case}: {found:?}");
        }
        finish(bad);
    }

    #[test]
    fn main_script_is_the_absolute_https_web_player_script() {
        let html = concat!(
            r#"<link rel="stylesheet" href="https://open.spotifycdn.com/cdn/build/web-player/web-player.11aa22bb.css">"#,
            r#"<script src="https://open.spotifycdn.com/cdn/build/web-player/vendor~web-player.33cc44dd.js"></script>"#,
            r#"<script src="https://open.spotifycdn.com/cdn/build/web-player/web-player.4f1d2c3a.js"></script>"#,
        );

        assert_eq!(
            main_script(html, "https://open.spotify.com/search").as_deref(),
            Some("https://open.spotifycdn.com/cdn/build/web-player/web-player.4f1d2c3a.js")
        );
    }

    #[test]
    fn main_script_reads_a_script_address_against_the_page_address() {
        let script = |src: &str| format!(r#"<script src="{src}"></script>"#);
        let cases = [
            (
                "plain http taken as is",
                script("http://cdn.example/build/web-player/web-player.4f1d2c3a.js"),
                "https://open.spotify.com/search",
                "http://cdn.example/build/web-player/web-player.4f1d2c3a.js",
            ),
            (
                "root-relative: the page's scheme, host and port",
                script("/cdn/build/web-player/web-player.4f1d2c3a.js"),
                "http://127.0.0.1:5555/web/search",
                "http://127.0.0.1:5555/cdn/build/web-player/web-player.4f1d2c3a.js",
            ),
            (
                "protocol-relative: the page's scheme",
                script("//open.spotifycdn.com/cdn/build/web-player/web-player.4f1d2c3a.js"),
                "https://open.spotify.com/search",
                "https://open.spotifycdn.com/cdn/build/web-player/web-player.4f1d2c3a.js",
            ),
            (
                "relative: the page's folder",
                script("cdn/web-player/web-player.4f1d2c3a.js"),
                "https://open.spotify.com/intl-pl/search",
                "https://open.spotify.com/intl-pl/cdn/web-player/web-player.4f1d2c3a.js",
            ),
        ];
        let mut bad = Vec::new();
        for (case, html, page, expected) in cases {
            let actual = main_script(&html, page);
            expect!(bad, actual.as_deref() == Some(expected), "{case}: {actual:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn main_script_is_none_without_a_web_player_script() {
        let cases = [
            ("stylesheet only", r#"<link href="https://open.spotifycdn.com/cdn/build/web-player/web-player.4f1d2c3a.css">"#),
            ("vendor script only", r#"<script src="https://open.spotifycdn.com/cdn/build/web-player/vendor~web-player.4f1d2c3a.js"></script>"#),
            ("no scripts", "<html><body>Log in</body></html>"),
        ];
        for (case, html) in cases {
            assert_eq!(main_script(html,"https://open.spotify.com/search"), None, "{case}");
        }
    }

    #[test]
    fn chunk_urls_try_every_8_hex_hash_mapped_to_the_chunk_number_next_to_the_script() {
        let script = "https://cdn.example/build/web-player/web-player.4f1d2c3a.js";
        let js = concat!(
            r#"names={77:"xpui-routes-artist",123:"xpui-routes-search"};"#,
            r#"js={4123:"deadbeef",123:"a1b2c3d4",77:"ffffffff"};"#,
            r#"css={123:"0f0f0f0f",9123:"cafebabe"};again={123:"a1b2c3d4"};long={123:"a1b2c3d4e"};"#,
        );

        let urls = chunk_urls(js, script, "xpui-routes-search");

        assert_eq!(
            urls,
            [
                "https://cdn.example/build/web-player/xpui-routes-search.a1b2c3d4.js",
                "https://cdn.example/build/web-player/xpui-routes-search.0f0f0f0f.js",
            ]
        );
    }

    #[test]
    fn chunk_urls_are_empty_without_the_chunk_a_number_before_it_or_a_folder() {
        let js = r#"names={x:"xpui-routes-search"};js={123:"a1b2c3d4"};"#;
        let numbered = r#"names={123:"xpui-routes-search"};js={123:"a1b2c3d4"};"#;

        assert_eq!(chunk_urls(js, "https://cdn.example/web-player.js", "xpui-routes-search"), Vec::<String>::new());
        assert_eq!(chunk_urls(numbered, "https://cdn.example/web-player.js", "xpui-routes-album"), Vec::<String>::new());
        assert_eq!(chunk_urls(numbered, "web-player.js", "xpui-routes-search"), Vec::<String>::new());
    }

    #[test]
    fn parse_token_reads_the_session_token_and_its_expiry() {
        let with_expiry = token_page("BQ-token-1", Some(1_764_000_123_456));
        let without = token_page("BQ-token-2", None);

        assert_eq!(parse_token(&with_expiry), Ok(("BQ-token-1".to_string(), Some(1_764_000_123_456))));
        assert_eq!(parse_token(&without), Ok(("BQ-token-2".to_string(), None)));
    }

    #[test]
    fn parse_token_reports_a_page_without_a_usable_session() {
        let marker = "<script id=\"__NEXT_DATA__\" type=\"application/json\">";
        let page = |data: Value| format!("<html>{marker}{data}</script></html>");
        let cases = [
            ("no data script", "<html>Log in</html>".to_string(), "Spotify sent a page without a session"),
            ("cut off", format!("<html>{marker}{{\"props\":"), "Spotify sent a cut-off page"),
            ("no session", page(json!({ "props": { "pageProps": {} } })), "Spotify sent a page without a session"),
            ("blank token", page(json!({ "props": { "pageProps": { "state": { "settings": { "session": { "accessToken": " " } } } } } })), "Spotify sent a page without a session"),
        ];
        let mut bad = Vec::new();
        for (case, html, expected) in cases {
            let actual = parse_token(&html);
            expect!(bad, actual == Err(expected.to_string()), "{case}: {actual:?}, expected Err({expected:?})");
        }
        finish(bad);

        let unreadable = parse_token(&format!("{marker}{{not json}}</script>")).expect_err("not JSON");
        // serde_json's own wording follows inside the parentheses.
        assert!(unreadable.starts_with("Spotify sent an unreadable page (") && unreadable.ends_with(')'), "{unreadable}");
    }
}

fn token_page(token: &str, expires_ms: Option<u64>) -> String {
    let mut session = json!({ "accessToken": token, "isAnonymous": true });
    if let Some(ms) = expires_ms {
        session["accessTokenExpirationTimestampMs"] = json!(ms);
    }
    let data = json!({ "props": { "pageProps": { "state": { "settings": { "session": session } } } } });
    format!("<!DOCTYPE html><html><head></head><body><script id=\"__NEXT_DATA__\" type=\"application/json\">{data}</script></body></html>")
}

mod recent_channels {
    use super::*;

    fn numbered(n: usize) -> Channel {
        chan(Kind::Artist, &format!("{:0>22}", format!("Artist{n}")), &format!("Artist {n}"))
    }

    fn fresh_dir(test: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr-spotify-browse").join(test);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    #[test]
    fn record_puts_the_channel_first_once_and_keeps_the_newest_eight() {
        let mut list = Recent { channels: vec![numbered(1), numbered(2), numbered(3)] };
        list.record(&jre());
        let after_new = list.clone();
        let renamed = chan(Kind::Artist, &numbered(2).id, "Artist 2 renamed");
        list.record(&renamed);
        let after_again = list.clone();
        let mut full = Recent { channels: (1..=8).map(numbered).collect() };
        full.record(&numbered(9));

        assert_eq!(after_new.channels, vec![jre(), numbered(1), numbered(2), numbered(3)]);
        assert_eq!(after_again.channels, vec![renamed, jre(), numbered(1), numbered(3)]);
        assert_eq!(RECENT_LIMIT, 8);
        assert_eq!(full.channels, vec![numbered(9), numbered(1), numbered(2), numbered(3), numbered(4), numbered(5), numbered(6), numbered(7)]);
    }

    #[test]
    fn an_artist_and_a_podcast_with_the_same_id_are_two_channels() {
        let mut list = Recent::default();
        list.record(&chan(Kind::Artist, BOH, "As Artist"));
        list.record(&chan(Kind::Show, BOH, "As Show"));

        assert_eq!(list.channels, vec![chan(Kind::Show, BOH, "As Show"), chan(Kind::Artist, BOH, "As Artist")]);
    }

    #[test]
    fn a_channel_without_a_name_is_not_recorded() {
        let mut list = Recent { channels: vec![numbered(1)] };
        list.record(&chan(Kind::Artist, BOH, ""));
        list.record(&chan(Kind::Show, JRE, "  "));

        assert_eq!(list.channels, vec![numbered(1)]);
    }

    #[test]
    fn remove_drops_only_that_channel() {
        let mut list = Recent { channels: vec![numbered(1), jre(), numbered(3)] };
        list.remove(&chan(Kind::Show, JRE, "any name"));
        let after_remove = list.clone();
        list.remove(&chan(Kind::Show, &numbered(1).id, "same id, other kind"));

        assert_eq!(after_remove.channels, vec![numbered(1), numbered(3)]);
        assert_eq!(list.channels, vec![numbered(1), numbered(3)]);
    }

    #[test]
    fn to_json_and_parse_round_trip() {
        let list = Recent { channels: vec![chan(Kind::Artist, BOH, "Zażółć \"gęślą\" jaźń"), jre(), numbered(4)] };

        let text = list.to_json();

        assert_eq!(Recent::parse(&text), list);
        let stored: Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(stored["channels"][1], json!({ "name": "The Joe Rogan Experience", "url": format!("https://open.spotify.com/show/{JRE}") }));
        assert_eq!(Recent::parse(&Recent::default().to_json()), Recent::default());
    }

    #[test]
    fn parse_skips_entries_without_a_name_or_an_artist_or_podcast_link_and_repeats_and_keeps_eight() {
        let mut entries = vec![
            json!({ "name": "Kept First", "url": format!("https://open.spotify.com/intl-pl/artist/{BOH}") }),
            json!({ "url": "https://open.spotify.com/artist/1111111111111111111111" }),
            json!({ "name": "   ", "url": "https://open.spotify.com/artist/2222222222222222222222" }),
            json!({ "name": "No Link" }),
            json!({ "name": "A Song", "url": "https://open.spotify.com/track/5lRzWDEe7UuedU2QPsFg0K" }),
            json!({ "name": "A Playlist", "url": "spotify:playlist:2VTAlM3fjGky6WaDbPhO3K" }),
            json!({ "name": "Number Link", "url": 42 }),
            json!({ "name": "Repeat Of First", "url": format!("spotify:artist:{BOH}") }),
            json!({ "name": "The Joe Rogan Experience", "url": format!("spotify:show:{JRE}") }),
        ];
        entries.extend((1..=8).map(|n| json!({ "name": format!("Artist {n}"), "url": numbered(n).url() })));
        let text = json!({ "channels": entries }).to_string();

        let parsed = Recent::parse(&text);

        let mut expected = vec![chan(Kind::Artist, BOH, "Kept First"), jre()];
        expected.extend((1..=6).map(numbered));
        assert_eq!(parsed.channels, expected);
    }

    #[test]
    fn parse_of_damaged_json_is_an_empty_list() {
        let mut bad = Vec::new();
        for text in ["", "{\"channels\": [", "[]", "{\"channels\": {\"name\": \"x\"}}", "{\"other\": []}", "null"] {
            let actual = Recent::parse(text);
            expect!(bad, actual == Recent::default(), "{text:?}: {actual:?}");
        }
        finish(bad);
    }

    #[test]
    fn save_creates_the_folder_and_load_reads_the_list_back_leaving_no_partial_file() {
        let path = fresh_dir("save_load").join("nested").join("spotify_channels.json");
        let list = Recent { channels: vec![jre(), chan(Kind::Artist, BOH, "Zażółć")] };

        let saved = list.save(&path);
        let loaded = Recent::load(&path);

        assert_eq!(saved, Ok(()));
        assert_eq!(loaded, list);
        assert!(!path.with_extension("json.part").exists(), "the partial file was left behind");
    }

    #[test]
    fn save_writes_through_a_partial_file_and_leaves_the_old_list_when_that_fails() {
        let path = fresh_dir("save_partial").join("spotify_channels.json");
        let old = Recent { channels: vec![numbered(1)] };
        old.save(&path).unwrap();
        std::fs::create_dir_all(path.with_extension("json.part")).unwrap();

        let saved = Recent { channels: vec![numbered(2)] }.save(&path);

        // The operating system's reason follows the prefix.
        assert!(saved.as_ref().is_err_and(|e| e.starts_with("cannot save the channels: ")), "{saved:?}");
        assert_eq!(Recent::load(&path), old);
    }

    #[test]
    fn load_of_a_missing_file_is_an_empty_list() {
        assert_eq!(Recent::load(&fresh_dir("load_missing").join("spotify_channels.json")), Recent::default());
    }
}

/// A local HTTP server that records every request (method, path, headers and body) and answers
/// what `handler` returns for it, given how many earlier requests had the same path.
mod api_server {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::Value;

    #[derive(Clone, Debug)]
    pub struct Req {
        pub method: String,
        pub path: String,
        /// Names lower-cased.
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Req {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
        }

        pub fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or(Value::Null)
        }

        pub fn operation(&self) -> String {
            self.json()["operationName"].as_str().unwrap_or("").to_string()
        }
    }

    type Handler = dyn Fn(&Req, usize) -> (u16, String) + Send + Sync;

    pub struct ApiServer {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        requests: Arc<Mutex<Vec<Req>>>,
    }

    impl ApiServer {
        pub fn start(handler: impl Fn(&Req, usize) -> (u16, String) + Send + Sync + 'static) -> Self {
            let listener = {
                let _ports = super::common::http::PORTS.lock().unwrap_or_else(|p| p.into_inner());
                TcpListener::bind("127.0.0.1:0").expect("bind test server")
            };
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let handler: Arc<Handler> = Arc::new(handler);
            let (thread_stop, thread_requests) = (stop.clone(), requests.clone());
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(conn) = conn else { continue };
                    let (requests, handler) = (thread_requests.clone(), handler.clone());
                    std::thread::spawn(move || serve(conn, &requests, handler.as_ref()));
                }
            });
            Self { addr, stop, requests }
        }

        pub fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.addr)
        }

        pub fn requests(&self) -> Vec<Req> {
            self.requests.lock().unwrap().clone()
        }

        /// (method, path) of every request, in order.
        pub fn log(&self) -> Vec<(String, String)> {
            self.requests().into_iter().map(|r| (r.method, r.path)).collect()
        }

        pub fn requests_for(&self, path: &str) -> Vec<Req> {
            self.requests().into_iter().filter(|r| r.path == path).collect()
        }
    }

    impl Drop for ApiServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(self.addr);
        }
    }

    fn read_request(conn: &TcpStream) -> Option<Req> {
        conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut reader = BufReader::new(conn);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
        let mut headers = Vec::new();
        loop {
            line.clear();
            reader.read_line(&mut line).ok()?;
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            let (n, v) = l.split_once(':')?;
            headers.push((n.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
        let header = |name: &str| headers.iter().find(|(n, _)| n == name).map(|(_, v): &(String, String)| v.clone());
        let mut body = Vec::new();
        if let Some(len) = header("content-length").and_then(|l| l.parse::<usize>().ok()) {
            body.resize(len, 0);
            reader.read_exact(&mut body).ok()?;
        } else if header("transfer-encoding").is_some_and(|t| t.eq_ignore_ascii_case("chunked")) {
            loop {
                line.clear();
                reader.read_line(&mut line).ok()?;
                let size = usize::from_str_radix(line.trim().split(';').next()?, 16).ok()?;
                let mut chunk = vec![0; size + 2];
                reader.read_exact(&mut chunk).ok()?;
                if size == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..size]);
            }
        }
        Some(Req { method, path, headers, body: String::from_utf8_lossy(&body).into_owned() })
    }

    fn serve(mut conn: TcpStream, requests: &Mutex<Vec<Req>>, handler: &Handler) {
        let Some(req) = read_request(&conn) else { return };
        let earlier = {
            let mut log = requests.lock().unwrap();
            let n = log.iter().filter(|r| r.path == req.path).count();
            log.push(req.clone());
            n
        };
        let (status, body) = handler(&req, earlier);
        let head = format!("HTTP/1.1 {status} Test\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let _ = conn.write_all(head.as_bytes());
        let _ = conn.write_all(body.as_bytes());
        let _ = conn.flush();
    }
}

fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

/// Runs `test` alone in a copy of this binary with the Spotify addresses pointed at `server`
/// (plus `extra`), and fails if it fails there.
fn run_child(test: &str, server: &api_server::ApiServer, extra: Vec<(&str, String)>) {
    let out = Command::new(std::env::current_exe().expect("test binary"))
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env(playr::spotify::EMBED_ENV, server.url("/embed"))
        .env(sb::API_ENV, server.url("/pathfinder"))
        .env(sb::WEB_ENV, server.url("/web"))
        .env(playr::podcast::SEARCH_ENV, server.url("/podcast-search"))
        .envs(extra)
        .output()
        .expect("start the child test");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{test} failed in the child process:\n{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok. 1 passed"), "{test} did not run in the child process:\n{stdout}");
}

fn get(path: &str) -> (String, String) {
    ("GET".into(), path.into())
}

fn post() -> (String, String) {
    ("POST".into(), "/pathfinder".into())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

mod network {
    use super::api_server::{ApiServer, Req};
    use super::*;

    fn pathfinder_answers(req: &Req) -> (u16, String) {
        let file = match req.operation().as_str() {
            "searchDesktop" => "searchDesktop",
            "searchTracks" => "searchTracks",
            "searchEpisodes" => "searchEpisodes",
            "queryArtistOverview" => "queryArtistOverview",
            "queryPodcastEpisodes" => "queryPodcastEpisodes",
            _ => return (400, "unexpected operation".into()),
        };
        (200, answer(file))
    }

    fn bearer(req: &Req) -> Option<String> {
        req.header("authorization").map(str::to_string)
    }

    #[test]
    fn fetch_posts_the_persisted_query_with_the_embed_token_and_reuses_the_token() {
        let test = "network::fetch_posts_the_persisted_query_with_the_embed_token_and_reuses_the_token";
        if !is_child() {
            let server = ApiServer::start(|req, _| match req.path.as_str() {
                TOKEN_PATH => (200, token_page("BQ-first-token", Some(FAR_FUTURE_MS))),
                "/pathfinder" => pathfinder_answers(req),
                _ => (404, String::new()),
            });
            run_child(test, &server, vec![]);

            assert_eq!(server.log(), [get(TOKEN_PATH), post(), post()]);
            let token_get = &server.requests_for(TOKEN_PATH)[0];
            assert_eq!(token_get.header("user-agent"), Some(FULL_USER_AGENT));
            assert_eq!(token_get.header("cookie"), None);
            let posts = server.requests_for("/pathfinder");
            for p in &posts {
                assert_eq!(p.header("authorization"), Some("Bearer BQ-first-token"));
                assert_eq!(p.header("content-type"), Some("application/json;charset=UTF-8"));
                assert_eq!(p.header("accept"), Some("application/json"));
                assert_eq!(p.header("app-platform"), Some("WebPlayer"));
            }
            assert_eq!(
                posts[0].json(),
                json!({
                    "variables": search_vars("band of horses", 1, 10),
                    "operationName": "searchTracks",
                    "extensions": { "persistedQuery": { "version": 1, "sha256Hash": default_hash("searchTracks") } },
                })
            );
            assert_eq!(
                posts[1].json(),
                json!({
                    "variables": { "uri": format!("spotify:artist:{BOH}"), "locale": "", "includePrerelease": false },
                    "operationName": "queryArtistOverview",
                    "extensions": { "persistedQuery": { "version": 1, "sha256Hash": default_hash("queryArtistOverview") } },
                })
            );
            return;
        }

        let songs = fetch(&Query::Search { text: "band of horses".into(), filter: Filter::Tracks }, 1, None).expect("search");
        let artist = fetch(&Query::Channel { channel: chan(Kind::Artist, BOH, "") }, 0, None).expect("artist");

        assert_eq!(uris(&songs), spotify_uris("track", &["5lRzWDEe7UuedU2QPsFg0K", "60eA3QITW5G2D7Woc11uKc", "0dssTLrqY79Klk6jx2RXCj"]));
        assert!(songs.more, "1 + 3 < 5");
        assert_eq!(artist.channel, Some(boh()));
        assert_eq!(artist.items.len(), 20);
    }

    #[test]
    fn fetch_reads_podcast_pages_and_searches_in_a_channel_with_their_own_readers() {
        let test = "network::fetch_reads_podcast_pages_and_searches_in_a_channel_with_their_own_readers";
        if !is_child() {
            let server = ApiServer::start(|req, _| match req.path.as_str() {
                TOKEN_PATH => (200, token_page("BQ-token", Some(FAR_FUTURE_MS))),
                "/pathfinder" => pathfinder_answers(req),
                _ => (404, String::new()),
            });
            run_child(test, &server, vec![]);

            let sent: Vec<(String, Value)> = server.requests_for("/pathfinder").iter().map(|r| (r.operation(), r.json()["variables"].clone())).collect();
            assert_eq!(
                sent,
                [
                    ("queryPodcastEpisodes".to_string(), json!({ "uri": format!("spotify:show:{JRE}"), "offset": 6, "limit": 10 })),
                    ("searchEpisodes".to_string(), search_vars("The Joe Rogan Experience mike", 0, 50)),
                    ("searchTracks".to_string(), search_vars("Band of Horses funeral", 0, 50)),
                    ("searchDesktop".to_string(), {
                        let mut v = search_vars("horses", 0, 5);
                        v["numberOfTopResults"] = json!(5);
                        v["includeLocalConcertsField"] = json!(false);
                        v["includeArtistHasConcertsField"] = json!(false);
                        v
                    }),
                ]
            );
            return;
        }

        let episodes = fetch(&Query::Channel { channel: chan(Kind::Show, JRE, "") }, 6, None).expect("episodes");
        let in_show = fetch(&Query::InChannel { channel: jre(), text: "mike".into() }, 0, None).expect("in show");
        let in_artist = fetch(&Query::InChannel { channel: boh(), text: "funeral".into() }, 0, None).expect("in artist");
        let everything = fetch(&Query::Search { text: "horses".into(), filter: Filter::All }, 0, None).expect("everything");

        assert_eq!(episodes.channel, Some(jre()));
        assert_eq!(uris(&episodes), spotify_uris("episode", &["5occfu31yAPibi0GNjQBNT", "4IlvSDUr1sckRqj6o31gt6", "1qp98JhxYmyQCXDZPuiOOu"]));
        assert!(episodes.more, "6 + 3 < 2790 with a next offset");
        assert_eq!((in_show.items.len(), in_show.more), (32, false));
        assert_eq!(uris(&in_artist), ["spotify:track:5lRzWDEe7UuedU2QPsFg0K"]);
        assert_eq!((everything.items.len(), everything.more), (18, false));
    }

    #[test]
    fn a_refused_token_is_replaced_once_and_the_query_sent_again() {
        let test = "network::a_refused_token_is_replaced_once_and_the_query_sent_again";
        if !is_child() {
            let server = ApiServer::start(|req, n| match req.path.as_str() {
                TOKEN_PATH => (200, token_page(&format!("BQ-token-{n}"), Some(FAR_FUTURE_MS))),
                "/pathfinder" if n == 0 => (401, "{\"error\":\"expired\"}".into()),
                "/pathfinder" => pathfinder_answers(req),
                _ => (404, String::new()),
            });
            run_child(test, &server, vec![]);

            assert_eq!(server.log(), [get(TOKEN_PATH), post(), get(TOKEN_PATH), post()]);
            let posts = server.requests_for("/pathfinder");
            assert_eq!(posts.iter().map(bearer).collect::<Vec<_>>(), [Some("Bearer BQ-token-0".into()), Some("Bearer BQ-token-1".into())]);
            assert_eq!(posts[0].body, posts[1].body);
            return;
        }

        let listing = fetch(&Query::Search { text: "band of horses".into(), filter: Filter::All }, 0, None).expect("the second try answers");

        assert_eq!(listing.items.len(), 18);
    }

    #[test]
    fn a_token_refused_twice_is_an_error_without_a_third_try() {
        let test = "network::a_token_refused_twice_is_an_error_without_a_third_try";
        if !is_child() {
            let server = ApiServer::start(|req, n| match req.path.as_str() {
                TOKEN_PATH => (200, token_page(&format!("BQ-token-{n}"), Some(FAR_FUTURE_MS))),
                "/pathfinder" => (401, String::new()),
                _ => (404, String::new()),
            });
            run_child(test, &server, vec![]);

            assert_eq!(server.log(), [get(TOKEN_PATH), post(), get(TOKEN_PATH), post()]);
            return;
        }

        let result = call("searchTracks", &json!({ "searchTerm": "x" }), None);

        assert_eq!(result, Err("Spotify refused the request (sign in again in the browser and choose a fresh cookies file)".to_string()));
    }

    const STATUS_CASES: [(u16, &str); 5] = [
        (403, "Spotify refused the request (sign in again in the browser and choose a fresh cookies file)"),
        (429, "Spotify asks to wait before searching again"),
        (500, "Spotify answered with error 500"),
        (404, "Spotify answered with error 404"),
        (503, "Spotify answered with error 503"),
    ];

    #[test]
    fn other_refusals_are_errors_after_a_single_try() {
        let test = "network::other_refusals_are_errors_after_a_single_try";
        if !is_child() {
            for (status, _) in STATUS_CASES {
                let server = ApiServer::start(move |req, _| match req.path.as_str() {
                    TOKEN_PATH => (200, token_page("BQ-token", Some(FAR_FUTURE_MS))),
                    "/pathfinder" => (status, "{}".into()),
                    _ => (404, String::new()),
                });
                eprintln!("status {status}");
                run_child(test, &server, vec![(CASE, status.to_string())]);
                assert_eq!(server.log(), [get(TOKEN_PATH), post()], "status {status}");
            }
            return;
        }
        let status: u16 = std::env::var(CASE).unwrap().parse().unwrap();
        let expected = STATUS_CASES.iter().find(|(s, _)| *s == status).unwrap().1;

        let result = call("searchTracks", &json!({ "searchTerm": "x" }), None);

        assert_eq!(result, Err(expected.to_string()), "status {status}");
    }

    #[test]
    fn a_retired_query_hash_reads_the_web_player_once_per_run() {
        let test = "network::a_retired_query_hash_reads_the_web_player_once_per_run";
        if !is_child() {
            let server = ApiServer::start(|req, _| match req.path.as_str() {
                TOKEN_PATH => (200, token_page("BQ-token", Some(FAR_FUTURE_MS))),
                "/pathfinder" => (412, "{\"errors\":[{\"message\":\"Invalid query hash\"}]}".into()),
                "/web/search" => (200, "<html><body>no scripts here</body></html>".into()),
                _ => (404, String::new()),
            });
            run_child(test, &server, vec![]);

            assert_eq!(server.log(), [get(TOKEN_PATH), post(), get("/web/search"), post()]);
            assert_eq!(server.requests_for("/web/search")[0].header("user-agent"), Some(FULL_USER_AGENT));
            return;
        }

        let first = call("searchTracks", &json!({ "searchTerm": "x" }), None);
        let second = call("searchTracks", &json!({ "searchTerm": "y" }), None);

        assert_eq!(first, Err("cannot find Spotify's web player script".to_string()));
        assert_eq!(second, Err("Spotify changed its web player and playr cannot read its search any more".to_string()));
    }

    const SCRIPT_PATH: &str = "/cdn/build/web-player/web-player.4f1d2c3a.js";
    const CHUNK_PATH: &str = "/cdn/build/web-player/xpui-routes-search.a1b2c3d4.js";
    const NEW_TRACKS_HASH: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const NEW_DESKTOP_HASH: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn sent_hash(req: &Req) -> String {
        req.json()["extensions"]["persistedQuery"]["sha256Hash"].as_str().unwrap_or("").to_string()
    }

    #[test]
    fn a_retired_query_hash_is_replaced_by_the_ones_in_the_web_player_s_script_and_chunk() {
        let test = "network::a_retired_query_hash_is_replaced_by_the_ones_in_the_web_player_s_script_and_chunk";
        if !is_child() {
            let server = ApiServer::start(|req, _| match req.path.as_str() {
                TOKEN_PATH => (200, token_page("BQ-token", Some(FAR_FUTURE_MS))),
                "/pathfinder" => match (req.operation().as_str(), sent_hash(req).as_str()) {
                    ("searchTracks", NEW_TRACKS_HASH) => (200, answer("searchTracks")),
                    ("searchDesktop", NEW_DESKTOP_HASH) => (200, answer("searchDesktop")),
                    _ => (412, "{\"errors\":[{\"message\":\"Invalid query hash\"}]}".into()),
                },
                "/web/search" => (200, format!(r#"<html><script src="{SCRIPT_PATH}"></script></html>"#)),
                SCRIPT_PATH => (
                    200,
                    format!(
                        r#"a=new s.l("searchDesktop","query","{NEW_DESKTOP_HASH}",null);n={{77:"xpui-routes-artist",123:"xpui-routes-search"}};h={{77:"ffffffff",123:"a1b2c3d4"}};"#
                    ),
                ),
                CHUNK_PATH => (200, format!(r#"b=new s.l("searchTracks","query","{NEW_TRACKS_HASH}",null);"#)),
                _ => (404, String::new()),
            });
            run_child(test, &server, vec![]);

            assert_eq!(server.log(), [get(TOKEN_PATH), post(), get("/web/search"), get(SCRIPT_PATH), get(CHUNK_PATH), post(), post()]);
            let hashes: Vec<String> = server.requests_for("/pathfinder").iter().map(sent_hash).collect();
            assert_eq!(hashes, [default_hash("searchTracks"), NEW_TRACKS_HASH, NEW_DESKTOP_HASH]);
            return;
        }

        let songs = fetch(&Query::Search { text: "band of horses".into(), filter: Filter::Tracks }, 0, None);
        let everything = fetch(&Query::Search { text: "horses".into(), filter: Filter::All }, 0, None);

        assert_eq!(songs.map(|l| uris(&l)), Ok(spotify_uris("track", &["5lRzWDEe7UuedU2QPsFg0K", "60eA3QITW5G2D7Woc11uKc", "0dssTLrqY79Klk6jx2RXCj"])));
        assert_eq!(everything.map(|l| l.items.len()), Ok(18));
    }

    #[test]
    fn refresh_hashes_reports_a_web_player_without_any_of_the_search_queries() {
        let test = "network::refresh_hashes_reports_a_web_player_without_any_of_the_search_queries";
        if !is_child() {
            let server = ApiServer::start(|req, _| match req.path.as_str() {
                "/web/search" => (200, format!(r#"<script src="{SCRIPT_PATH}"></script>"#)),
                SCRIPT_PATH => (200, format!(r#"a=new s.l("addToLibrary","query","{NEW_TRACKS_HASH}",null);"#)),
                _ => (404, String::new()),
            });
            run_child(test, &server, vec![]);

            assert_eq!(server.log(), [get("/web/search"), get(SCRIPT_PATH)]);
            return;
        }

        assert_eq!(refresh_hashes(), Err("cannot find Spotify's search in its web player".to_string()));
    }

    #[test]
    fn cookies_go_to_the_token_page_and_coming_or_going_fetch_a_new_token() {
        let test = "network::cookies_go_to_the_token_page_and_coming_or_going_fetch_a_new_token";
        if !is_child() {
            let server = ApiServer::start(|req, n| match req.path.as_str() {
                TOKEN_PATH => (200, token_page(&format!("BQ-token-{n}"), Some(FAR_FUTURE_MS))),
                "/pathfinder" => pathfinder_answers(req),
                _ => (404, String::new()),
            });
            run_child(test, &server, vec![]);

            assert_eq!(server.log(), [get(TOKEN_PATH), post(), get(TOKEN_PATH), post(), post(), get(TOKEN_PATH), post()]);
            let cookies: Vec<Option<String>> = server.requests_for(TOKEN_PATH).iter().map(|r| r.header("cookie").map(str::to_string)).collect();
            assert_eq!(cookies, [None, Some("sp_dc=secret-dc; sp_key=key-2".to_string()), None]);
            let bearers: Vec<Option<String>> = server.requests_for("/pathfinder").iter().map(bearer).collect();
            let expected = ["Bearer BQ-token-0", "Bearer BQ-token-1", "Bearer BQ-token-1", "Bearer BQ-token-2"];
            assert_eq!(bearers, expected.map(|b| Some(b.to_string())));
            for p in server.requests_for("/pathfinder") {
                assert_eq!(p.header("cookie"), None, "cookies go to the embed page only");
            }
            return;
        }
        let jar = playr::cookies::parse(concat!(
            "127.0.0.1\tFALSE\t/\tFALSE\t0\tsp_dc\tsecret-dc\n",
            "127.0.0.1\tFALSE\t/\tFALSE\t0\tsp_key\tkey-2\n",
            ".youtube.com\tTRUE\t/\tFALSE\t0\tSID\tnot-for-spotify\n",
        ))
        .expect("cookies");
        let query = Query::Search { text: "horses".into(), filter: Filter::Tracks };

        let anonymous = fetch(&query, 0, None);
        let signed_in = fetch(&query, 0, Some(&jar));
        let signed_in_again = fetch(&query, 0, Some(&jar));
        let anonymous_again = fetch(&query, 0, None);

        for (case, result) in [("anonymous", anonymous), ("signed in", signed_in), ("signed in again", signed_in_again), ("anonymous again", anonymous_again)] {
            assert_eq!(result.map(|l| l.items.len()), Ok(3), "{case}");
        }
    }

    #[test]
    fn a_token_about_to_expire_is_fetched_again_for_the_next_call() {
        let test = "network::a_token_about_to_expire_is_fetched_again_for_the_next_call";
        if !is_child() {
            // (ms left on the token when served, token pages fetched by two calls); the token is
            // replaced when under a minute is left.
            for (left_ms, gets) in [(30_000u64, 2usize), (600_000, 1)] {
                let server = ApiServer::start(move |req, n| match req.path.as_str() {
                    TOKEN_PATH => (200, token_page(&format!("BQ-token-{n}"), Some(now_ms() + left_ms))),
                    "/pathfinder" => pathfinder_answers(req),
                    _ => (404, String::new()),
                });
                run_child(test, &server, vec![]);
                assert_eq!(server.requests_for(TOKEN_PATH).len(), gets, "{left_ms} ms left");
                assert_eq!(server.requests_for("/pathfinder").len(), 2, "{left_ms} ms left");
            }
            return;
        }
        let query = Query::Search { text: "horses".into(), filter: Filter::Tracks };

        let first = fetch(&query, 0, None).map(|l| l.items.len());
        let second = fetch(&query, 0, None).map(|l| l.items.len());

        assert_eq!((first, second), (Ok(3), Ok(3)));
    }

    #[test]
    fn an_embed_page_without_a_session_is_an_error_and_nothing_is_posted() {
        let test = "network::an_embed_page_without_a_session_is_an_error_and_nothing_is_posted";
        if !is_child() {
            let server = ApiServer::start(|req, _| match req.path.as_str() {
                TOKEN_PATH => (200, "<html><body>Something went wrong</body></html>".into()),
                _ => (404, String::new()),
            });
            run_child(test, &server, vec![]);

            assert_eq!(server.log(), [get(TOKEN_PATH)]);
            return;
        }

        let result = fetch(&Query::Search { text: "horses".into(), filter: Filter::All }, 0, None);

        assert_eq!(result, Err("Spotify sent a page without a session".to_string()));
    }

    #[test]
    fn an_artist_link_plays_the_top_tracks_of_its_embed_page() {
        let test = "network::an_artist_link_plays_the_top_tracks_of_its_embed_page";
        let artist_path = format!("/embed/artist/{BOH}");
        if !is_child() {
            let page_path = artist_path.clone();
            let server = ApiServer::start(move |req, _| {
                if req.path != page_path {
                    return (404, String::new());
                }
                let tracks = json!([
                    { "title": "The Funeral", "subtitle": "Band of Horses", "duration": 322_173 },
                    { "title": "No One's Gonna Love You", "subtitle": "Band of Horses", "duration": 217_333 },
                ]);
                let data = json!({ "props": { "pageProps": { "state": { "data": { "entity": { "name": "Band of Horses", "trackList": tracks } } } } } });
                (200, format!("<script id=\"__NEXT_DATA__\" type=\"application/json\">{data}</script>"))
            });
            run_child(test, &server, vec![]);

            assert_eq!(server.log(), [get(&artist_path)]);
            return;
        }

        let list = playr::spotify::fetch(&format!("https://open.spotify.com/artist/{BOH}"), None);

        let entry = |title: &str, secs: f64| playr::spotify::Entry { title: title.into(), subtitle: "Band of Horses".into(), duration: Some(secs), audio: None };
        let expected = playr::spotify::Playlist {
            name: "Band of Horses".into(),
            entries: vec![entry("The Funeral", 322.173), entry("No One's Gonna Love You", 217.333)],
            start: 0,
        };
        assert_eq!(list, Ok(expected));
    }

    #[test]
    fn recent_path_is_spotify_channels_json_in_playrs_data_folder() {
        let test = "network::recent_path_is_spotify_channels_json_in_playrs_data_folder";
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr-spotify-browse").join("data_folder");
        if !is_child() {
            let server = ApiServer::start(|_, _| (404, String::new()));
            let data = dir.join("appdata").into_os_string().into_string().unwrap();
            run_child(test, &server, vec![("LOCALAPPDATA", data.clone()), ("XDG_DATA_HOME", data), (DIR, dir.display().to_string())]);
            return;
        }

        assert_eq!(recent_path(), Some(PathBuf::from(std::env::var(DIR).unwrap()).join("appdata").join("playr").join("spotify_channels.json")));
    }
}

mod images {
    use super::*;
    use common::range_http::{Mode, RangeServer};

    #[test]
    fn fetch_image_downloads_and_decodes_a_jpeg() {
        let server = RangeServer::start(vec![("/image/ab67616d00001e02", Mode::IgnoresRange, common::fixture_bytes("solid_50x30.jpg"))]);

        let picture = fetch_image(&server.url("/image/ab67616d00001e02"));

        let (w, h, rgb) = picture.expect("the picture downloads and decodes");
        assert_eq!((w, h, rgb.len()), (50, 30, 50 * 30 * 3));
    }

    #[test]
    fn fetch_image_reports_a_missing_picture() {
        let server = RangeServer::start(vec![]);
        let missing = server.url("/image/missing");

        let picture = fetch_image(&missing);

        assert_eq!(picture.map(|(w, h, _)| (w, h)), Err(format!("cannot download {missing}: http status: 404")));
    }
}

#[test]
#[ignore = "needs the internet and Spotify"]
fn fetch_searches_the_real_spotify() {
    let songs = fetch(&Query::Search { text: "band of horses the funeral".into(), filter: Filter::Tracks }, 0, None).expect("search");
    let artist = fetch(&Query::Channel { channel: chan(Kind::Artist, BOH, "") }, 0, None).expect("artist");

    assert!(songs.items.iter().any(|i| i.uri == "spotify:track:5lRzWDEe7UuedU2QPsFg0K"), "{songs:?}");
    assert_eq!(artist.channel.map(|c| c.name), Some("Band of Horses".to_string()));
}
