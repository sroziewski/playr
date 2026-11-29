//! `playr::netflix`: the parsers of Netflix's Falcor answers (on answers captured from the
//! website in `tests/fixtures/netflix/`), the sorting, language filter and search over titles,
//! the Cinemeta and Wikidata parsers, the redb store, and the requests to Netflix, Cinemeta and
//! Wikidata against a local HTTP server.
//!
//! The request tests run their body in a fresh copy of this test binary with
//! `PLAYR_NETFLIX_WEB` / `PLAYR_CINEMETA` / `PLAYR_WIKIDATA` pointed at the local server: the
//! `authURL` read from `/browse` is cached for the whole process, so each test needs its own.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::finish;
use playr::netflix::{
    self, Episode, Genre, Info, Kind, Lang, Season, Sort, Store, Title, arrange, english_names, matches, normalize,
    parse_auth_url, parse_cinemeta_meta, parse_cinemeta_results, parse_episodes, parse_list, parse_row_titles,
    parse_seasons, parse_subgenres, parse_top10_row, parse_wikidata, pick_cinemeta, search, wikidata_query,
};
use serde_json::json;

const CHILD: &str = "PLAYR_TEST_CHILD";
const UNREADABLE: &str = "Netflix sent an answer playr cannot read";

fn answer(name: &str) -> String {
    String::from_utf8(common::fixture_bytes(&format!("netflix/{name}"))).expect("utf-8 fixture")
}

fn fresh_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr-netflix").join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

#[allow(clippy::too_many_arguments)]
fn title(
    id: u64,
    name: &str,
    year: Option<u32>,
    kind: Kind,
    synopsis: &str,
    maturity: &str,
    seasons: Option<u32>,
    boxart: Option<&str>,
) -> Title {
    Title {
        id,
        title: name.to_string(),
        year,
        kind,
        synopsis: synopsis.to_string(),
        maturity: maturity.to_string(),
        seasons,
        boxart: boxart.map(str::to_string),
    }
}

/// A title whose only interesting fields are its id, name, year and kind.
fn bare(id: u64, name: &str, year: u32, kind: Kind) -> Title {
    title(id, name, Some(year), kind, "", "", None, None)
}

fn ids(titles: &[Title]) -> Vec<u64> {
    titles.iter().map(|t| t.id).collect()
}

fn info(country: &str, rating: Option<f32>, popularity: Option<f64>) -> Info {
    Info {
        found: true,
        english: String::new(),
        imdb: String::new(),
        rating,
        popularity,
        country: country.to_string(),
        at: 1_800_000_000,
    }
}

/// A Falcor answer with `videos` and `genres/<genre>/<sort>` as given.
fn list_answer(genre: u64, sort: &str, list: serde_json::Value, videos: serde_json::Value) -> String {
    json!({ "jsonGraph": { "genres": { genre.to_string(): { sort: list } }, "videos": videos } }).to_string()
}

fn video_ref(id: &str) -> serde_json::Value {
    json!({ "reference": { "$type": "ref", "value": ["videos", id] } })
}

fn atom(v: serde_json::Value) -> serde_json::Value {
    json!({ "$type": "atom", "value": v })
}

mod parse_falcor_lists {
    use super::*;

    #[test]
    fn newest_series_come_in_netflix_order_with_every_field_of_a_show() {
        let titles = parse_list(&answer("series_newest.json"), 83, "yr").expect("readable answer");

        assert_eq!(ids(&titles), [81707679, 81678020, 81769097, 81763933, 81611854]);
        assert_eq!(
            titles[0],
            title(
                81707679,
                "Ołowiane dzieci",
                Some(2026),
                Kind::Series,
                "Kiedy młoda lekarka odkrywa, że dzieci mieszkające w pobliżu huty chorują na ołowicę, ryzykuje swoją karierę i bezpieczeństwo, aby je ratować.",
                "16+",
                Some(1),
                Some("https://occ-0-1432-1433.1.nflxso.net/dnm/api/v6/0Eb3NfBIvubYFEExIfxGad4Rm2s/AAAABc5A7IIewtXGUWCT3A39tPUx_PtpNZsTM523V5P5dvDLTWD-VtM3Bwtbxi8TpNXGAo-nd7iCr3OUbDWAWAVho1-8gCRbU2F_VZQ.jpg?r=2d8"),
            )
        );
        assert_eq!(
            titles[2],
            title(
                81769097,
                "Prawo Bestii",
                Some(2026),
                Kind::Series,
                "Polskę ogarnia panika: morderca dzieci ma wyjść na wolność. Zbliżający się koniec jego wyroku zaognia moralny konflikt między prowadzącą sprawę policjantką a psychiatrą.",
                "16+",
                Some(1),
                Some("https://occ-0-1432-1433.1.nflxso.net/dnm/api/v6/0Eb3NfBIvubYFEExIfxGad4Rm2s/AAAABSxIfOPQGKSCagDLONrOJeBWDt8RNnoAkoPwkEhm3bNe_1RIt3wgeNHoFjuQw4HXTzYvGms7ipEABMh6-PhDipdxRuPWnQ4dKDGtiTDIWNROzy_NFpuhIZpeP3L_4tL6sIMjyF2cvSPW0UxCSUvYGNpDnvDMw_e19hC4RR9NaKNRD2b2rd-u7R9OLmT-emjMsB8WYKesDHQxRkK4MsZeYw.jpg?r=e6d"),
            )
        );
    }

    #[test]
    fn films_a_to_z_are_films_without_seasons_and_without_boxart_when_none_was_asked_for() {
        let titles = parse_list(&answer("films_az.json"), 34399, "az").expect("readable answer");

        assert_eq!(ids(&titles), [81467028, 81702546, 81644889, 81409030, 81093934]);
        assert_eq!(
            titles[3],
            title(
                81409030,
                "(Nie) jestem potworem",
                Some(2019),
                Kind::Films,
                "Reżyserka Nelly Ben Hayoun-Stépanian wyrusza w podróż po całym świecie, aby odkryć źródło, mechanikę i dynamikę wiedzy.",
                "13+",
                None,
                None,
            )
        );
        assert_eq!(titles[0].title, "¿Quién tiene miedo de Evo Morales?");
    }

    #[test]
    fn a_list_of_another_genre_or_order_than_the_answer_holds_is_empty() {
        let mut bad = Vec::new();
        for (case, genre, sort) in [("other genre", 34399, "yr"), ("other order", 83, "az")] {
            let got = parse_list(&answer("series_newest.json"), genre, sort);
            expect!(bad, got == Ok(vec![]), "{case}: {got:?}");
        }
        finish(bad);
    }

    #[test]
    fn the_kind_is_series_only_for_a_show() {
        let videos = json!({
            "11": { "title": atom(json!("Show")), "summary": atom(json!({ "type": "show" })) },
            "12": { "title": atom(json!("Movie")), "summary": atom(json!({ "type": "movie" })) },
            "13": { "title": atom(json!("Episode")), "summary": atom(json!({ "type": "episode" })) },
            "14": { "title": atom(json!("No summary")) },
        });
        let list = json!({ "0": video_ref("11"), "1": video_ref("12"), "2": video_ref("13"), "3": video_ref("14") });

        let titles = parse_list(&list_answer(83, "yr", list, videos), 83, "yr").expect("readable answer");

        let kinds: Vec<(u64, Kind)> = titles.iter().map(|t| (t.id, t.kind)).collect();
        assert_eq!(kinds, [(11, Kind::Series), (12, Kind::Films), (13, Kind::Films), (14, Kind::Films)]);
    }

    #[test]
    fn items_follow_their_numbers_not_the_text_order_and_unusable_items_are_left_out() {
        let videos = json!({
            "21": { "title": atom(json!("  Two  ")) },
            "22": { "title": atom(json!("Ten")) },
            "23": { "title": atom(json!("Zero")) },
            "24": { "releaseYear": atom(json!(2001)) },
        });
        let list = json!({
            "10": { "reference": { "$type": "ref", "value": ["videos", 22] } },
            "2": video_ref("21"),
            "0": video_ref("23"),
            "1": { "reference": { "$type": "ref", "value": ["seasons", "21"] } },
            "3": video_ref("99"),
            "4": video_ref("24"),
            "5": { "$type": "atom" },
            "length": 11,
        });

        let titles = parse_list(&list_answer(83, "yr", list, videos), 83, "yr").expect("readable answer");

        let got: Vec<(u64, &str)> = titles.iter().map(|t| (t.id, t.title.as_str())).collect();
        assert_eq!(got, [(23, "Zero"), (21, "Two"), (22, "Ten")]);
    }

    #[test]
    fn subgenres_come_in_order_without_the_empty_atoms_past_the_end() {
        let genres = parse_subgenres(&answer("films_subgenres.json"), 34399).expect("readable answer");

        let expected: Vec<Genre> = [
            (3063, "Anime"),
            (2243108, "Dokumentalne"),
            (5763, "Dramaty"),
            (89708, "Europejskie"),
            (783, "Familijne i\u{a0}dla dzieci"),
            (9744, "Fantasy"),
            (71590, "Filmy i\u{a0}seriale historyczne"),
            (8711, "Horrory"),
            (83242900, "K-popowe łowczynie demonów"),
            (1365, "Kino akcji"),
            (31574, "Klasyki"),
            (6548, "Komedie"),
            (3345391, "Krótkometrażowe"),
            (5824, "Kryminały"),
            (52852, "Muzyczne i\u{a0}musicale"),
            (89844, "Nagrodzone"),
            (7077, "Niezależne"),
            (6299, "Polskie"),
            (8883, "Romantyczne"),
            (3276033, "Science fiction"),
            (4370, "Sportowe"),
            (11559, "Stand-upy"),
            (83152173, "Święta"),
            (8933, "Thrillery"),
        ]
        .into_iter()
        .map(|(id, name)| Genre { id, name: name.to_string() })
        .collect();
        assert_eq!(genres, expected);
    }

    #[test]
    fn subgenres_of_another_genre_are_empty() {
        assert_eq!(parse_subgenres(&answer("films_subgenres.json"), 83), Ok(vec![]));
    }

    #[test]
    fn the_top10_row_is_the_one_whose_context_is_most_watched() {
        assert_eq!(parse_top10_row(&answer("films_rows.json"), 34399), Ok(Some(9)));
    }

    #[test]
    fn the_top10_row_of_a_genre_the_answer_does_not_hold_is_none() {
        assert_eq!(parse_top10_row(&answer("films_rows.json"), 83), Ok(None));
    }

    fn rows_answer(contexts: &[(&str, &str)]) -> String {
        let mut locos = serde_json::Map::new();
        let mut lists = serde_json::Map::new();
        for (index, context) in contexts {
            let list_id = format!("L{index}");
            locos.insert(index.to_string(), json!({ "$type": "ref", "value": ["lists", list_id] }));
            lists.insert(list_id, json!({ "componentSummary": atom(json!({ "context": context })) }));
        }
        json!({ "jsonGraph": {
            "genres": { "83": { "rw": { "$type": "ref", "value": ["locos", "LOCO"] } } },
            "locos": { "LOCO": locos },
            "lists": lists,
        } })
        .to_string()
    }

    #[test]
    fn the_top10_row_is_found_by_its_number_whatever_the_text_order_and_none_without_it() {
        let cases: [(&str, Vec<(&str, &str)>, Option<usize>); 3] = [
            ("row 11 after rows 2 and 3", vec![("3", "genre"), ("11", "mostWatched"), ("2", "billboard")], Some(11)),
            ("the first of two", vec![("7", "mostWatched"), ("4", "mostWatched"), ("1", "genre")], Some(4)),
            ("no such row", vec![("0", "billboard"), ("1", "genre")], None),
        ];
        let mut bad = Vec::new();
        for (case, contexts, expected) in cases {
            let got = parse_top10_row(&rows_answer(&contexts), 83);
            expect!(bad, got == Ok(expected), "{case}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn top10_titles_come_in_rank_order() {
        let titles = parse_row_titles(&answer("films_top10.json")).expect("readable answer");

        assert_eq!(
            ids(&titles),
            [81661161, 82013434, 81749470, 81212809, 80996790, 80240371, 81625025, 81486332, 81948252, 81780038]
        );
        assert_eq!(
            titles[1],
            title(
                82013434,
                "Quasimodo, duch Paryża",
                Some(2026),
                Kind::Films,
                "Paryż, rok 1830. Miastu grozi epidemia cholery, a nieszczęśliwe zakochany Quasimodo, poszukiwany do eksperymentów medycznych, trafia w sam środek politycznego chaosu.",
                "16+",
                None,
                None,
            )
        );
    }

    #[test]
    fn seasons_come_in_order_with_short_names_and_episode_counts() {
        let seasons = parse_seasons(&answer("seasons.json"), 80057281).expect("readable answer");

        let season = |id, name: &str, short: &str, episodes| Season { id, name: name.to_string(), short: short.to_string(), episodes };
        assert_eq!(
            seasons,
            [
                season(80077209, "Stranger Things", "S1", 8),
                season(80117715, "Stranger Things 2", "S2", 9),
                season(80186799, "Stranger Things 3", "S3", 8),
                season(80229865, "Stranger Things 4", "S4", 9),
                season(81297917, "Stranger Things 5", "S5", 8),
            ]
        );
    }

    #[test]
    fn seasons_of_another_show_are_empty() {
        assert_eq!(parse_seasons(&answer("seasons.json"), 80057282), Ok(vec![]));
    }

    #[test]
    fn episodes_come_in_order_with_season_and_episode_numbers_and_runtime() {
        let episodes = parse_episodes(&answer("episodes.json"), 80077209).expect("readable answer");

        let episode = |id, title: &str, number, synopsis: &str, runtime| Episode {
            id,
            title: title.to_string(),
            season: 1,
            number,
            synopsis: synopsis.to_string(),
            runtime: Some(runtime),
        };
        assert_eq!(
            episodes,
            [
                episode(80077368, "Rozdział pierwszy: Zniknięcie Willa Byersa", 1, "Wracając od kolegi, Will zauważa coś przerażającego. Pobliskie laboratorium rządowe skrywa złowrogą tajemnicę.", 2976),
                episode(80077369, "Rozdział drugi: Dziwadło na\u{a0}Maple Street", 2, "Lucas, Mike i Dustin próbują skłonić napotkaną w lesie dziewczynę do mówienia. Hopper pyta zmartwioną Joyce o niepokojącą rozmowę telefoniczną.", 3384),
                episode(80077370, "Rozdział trzeci: Wśród nocnej ciszy", 3, "Zaniepokojona Nancy szuka Barb i poznaje zamiary Jonathana. Joyce jest przekonana, że Will próbuje z nią porozmawiać.", 3171),
            ]
        );
    }

    #[test]
    fn episode_numbers_are_read_per_episode_not_by_position() {
        let answer = json!({ "jsonGraph": {
            "seasons": { "5": { "episodes": { "0": { "$type": "ref", "value": ["videos", "51"] }, "1": { "$type": "ref", "value": ["videos", "52"] } } } },
            "videos": {
                "51": { "title": atom(json!("Later")), "summary": atom(json!({ "season": 3, "episode": 7 })), "runtime": atom(json!(1500)) },
                "52": { "title": atom(json!("Unnumbered")) },
            },
        } })
        .to_string();

        let episodes = parse_episodes(&answer, 5).expect("readable answer");

        let got: Vec<(u64, u32, u32, Option<u32>)> = episodes.iter().map(|e| (e.id, e.season, e.number, e.runtime)).collect();
        assert_eq!(got, [(51, 3, 7, Some(1500)), (52, 0, 0, None)]);
    }

    #[test]
    fn every_parser_rejects_an_answer_that_is_not_a_falcor_graph() {
        let parsers: [(&str, fn(&str) -> Result<usize, String>); 6] = [
            ("parse_list", |a| parse_list(a, 83, "yr").map(|v| v.len())),
            ("parse_subgenres", |a| parse_subgenres(a, 34399).map(|v| v.len())),
            ("parse_top10_row", |a| parse_top10_row(a, 34399).map(|v| v.unwrap_or(0))),
            ("parse_row_titles", |a| parse_row_titles(a).map(|v| v.len())),
            ("parse_seasons", |a| parse_seasons(a, 80057281).map(|v| v.len())),
            ("parse_episodes", |a| parse_episodes(a, 80077209).map(|v| v.len())),
        ];
        let inputs = [
            ("empty", ""),
            ("HTML", "<html><body>Sign in</body></html>"),
            ("truncated JSON", "{\"jsonGraph\":{\"videos\":"),
            ("JSON without a graph", "{\"paths\":[],\"value\":{}}"),
        ];
        let mut bad = Vec::new();
        for (name, parse) in parsers {
            for (case, input) in inputs {
                let got = parse(input);
                expect!(bad, got == Err(UNREADABLE.to_string()), "{name} on {case}: {got:?}");
            }
        }
        finish(bad);
    }

    #[test]
    fn every_parser_finds_nothing_in_an_empty_graph() {
        let empty = "{\"jsonGraph\":{}}";
        assert_eq!(parse_list(empty, 83, "yr"), Ok(vec![]));
        assert_eq!(parse_subgenres(empty, 34399), Ok(vec![]));
        assert_eq!(parse_top10_row(empty, 34399), Ok(None));
        assert_eq!(parse_row_titles(empty), Ok(vec![]));
        assert_eq!(parse_seasons(empty, 80057281), Ok(vec![]));
        assert_eq!(parse_episodes(empty, 80077209), Ok(vec![]));
    }
}

mod auth_url {
    use super::*;

    #[test]
    fn the_auth_url_is_read_from_the_react_context_with_its_escapes_undone() {
        let cases = [
            (
                "\\x escapes",
                r#"<script>netflix.reactContext = {"models":{"memberContext":{"data":{"userInfo":{"authURL":"1764\x2F0a1b\x3D\x3D","guid":"X"}}}}};</script>"#,
                "1764/0a1b==",
            ),
            ("\\u escapes", r#"{"authURL":"c3/4=5"}"#, "c3/4=5"),
            ("plain", r#"{"authURL":"plainvalue123","other":"x"}"#, "plainvalue123"),
            ("the first of two", r#"{"authURL":"first\x2F1"} {"authURL":"second"}"#, "first/1"),
        ];
        let mut bad = Vec::new();
        for (case, html, expected) in cases {
            let got = parse_auth_url(html);
            expect!(bad, got.as_deref() == Some(expected), "{case}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_page_without_an_auth_url_gives_none() {
        let cases = [
            ("signed-out page", "<html><form action=\"/login\">Sign In</form></html>"),
            ("empty page", ""),
            ("empty auth url", r#"{"authURL":""}"#),
            ("unterminated", r#"{"authURL":"abc"#),
            ("other key", r#"{"authUrl":"abc"}"#),
        ];
        let mut bad = Vec::new();
        for (case, html) in cases {
            let got = parse_auth_url(html);
            expect!(bad, got.is_none(), "{case}: {got:?}");
        }
        finish(bad);
    }
}

mod sorts_and_languages {
    use super::*;

    #[test]
    fn each_sort_asks_netflix_for_its_server_order_and_only_popular_and_rating_need_info() {
        let expected = [
            (Sort::Newest, "yr", false),
            (Sort::Popular, "yr", true),
            (Sort::Rating, "yr", true),
            (Sort::AtoZ, "az", false),
            (Sort::ZtoA, "za", false),
            (Sort::Suggested, "su", false),
        ];
        let got: Vec<(Sort, &str, bool)> = Sort::ALL.iter().map(|s| (*s, s.server_key(), s.needs_info())).collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn the_language_comes_from_the_first_production_country() {
        let cases = [
            ("United States", Some(Lang::English)),
            ("USA", Some(Lang::English)),
            ("United Kingdom", Some(Lang::English)),
            ("UK", Some(Lang::English)),
            ("Canada", Some(Lang::English)),
            ("Australia", Some(Lang::English)),
            ("Ireland", Some(Lang::English)),
            ("New Zealand", Some(Lang::English)),
            ("Poland", Some(Lang::Polish)),
            ("Russia", Some(Lang::Russian)),
            ("Soviet Union", Some(Lang::Russian)),
            ("Germany", None),
            ("", None),
            ("United Kingdom, Poland", Some(Lang::English)),
            ("Poland, United States", Some(Lang::Polish)),
            ("France, United States", None),
            ("  poland ", Some(Lang::Polish)),
            ("UNITED STATES", Some(Lang::English)),
        ];
        let mut bad = Vec::new();
        for (countries, expected) in cases {
            let got = Lang::of_countries(countries);
            expect!(bad, got == expected, "{countries:?}: {got:?}, expected {expected:?}");
            let via_info = info(countries, None, None).lang();
            expect!(bad, via_info == expected, "Info::lang of {countries:?}: {via_info:?}, expected {expected:?}");
        }
        finish(bad);
    }
}

mod arranging {
    use super::*;

    /// Seven titles in an order that is neither by id, name, year, popularity nor rating.
    fn pool() -> Vec<Title> {
        vec![
            bare(305, "Echo", 2020, Kind::Films),
            bare(101, "Alfa", 2024, Kind::Series),
            bare(707, "Golf", 2019, Kind::Films),
            bare(202, "Bravo", 2021, Kind::Series),
            bare(606, "Foxtrot", 2018, Kind::Films),
            bare(404, "Delta", 2022, Kind::Films),
            bare(503, "Charlie", 2023, Kind::Series),
        ]
    }

    fn infos() -> HashMap<u64, Info> {
        HashMap::from([
            (305, info("United States", Some(6.1), Some(12.5))),
            (101, info("Poland", Some(8.4), None)),
            (707, info("France, United States", None, Some(40.0))),
            (202, info("United Kingdom, Poland", Some(7.2), Some(3.25))),
            (606, Info::not_found(1_800_000_000)),
            (503, info("Soviet Union", Some(8.4), Some(25.75))),
        ])
    }

    #[test]
    fn netflix_orders_keep_the_order_the_titles_came_in() {
        let mut bad = Vec::new();
        for sort in [Sort::Newest, Sort::AtoZ, Sort::ZtoA, Sort::Suggested] {
            let got = ids(&arrange(&pool(), &infos(), sort, Lang::Any, &[707, 101]));
            expect!(bad, got == [305, 101, 707, 202, 606, 404, 503], "{sort:?}: {got:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_language_keeps_only_titles_whose_first_country_speaks_it() {
        let cases = [
            ("English: US and UK-first, not France-first", Lang::English, vec![305, 202]),
            ("Polish: Poland-first only", Lang::Polish, vec![101]),
            ("Russian: Soviet Union", Lang::Russian, vec![503]),
        ];
        let mut bad = Vec::new();
        for (case, lang, expected) in cases {
            let got = ids(&arrange(&pool(), &infos(), Sort::Newest, lang, &[]));
            expect!(bad, got == expected, "{case}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_title_without_info_is_left_out_under_a_language_and_kept_under_any() {
        let titles = vec![bare(404, "Delta", 2022, Kind::Films), bare(305, "Echo", 2020, Kind::Films)];
        let only_echo = HashMap::from([(305, info("United States", None, None))]);

        assert_eq!(ids(&arrange(&titles, &only_echo, Sort::Newest, Lang::English, &[])), [305]);
        assert_eq!(ids(&arrange(&titles, &only_echo, Sort::Newest, Lang::Any, &[])), [404, 305]);
    }

    #[test]
    fn popular_puts_the_top10_first_in_rank_order_then_by_popularity_with_the_unknown_last_in_their_order() {
        // Top 10 ranks 202 before 101 (and names 999, which is not in the pool). The rest by
        // popularity: 707 (40.0), 503 (25.75), 305 (12.5); then 606 and 404, which have none,
        // in the order they came in.
        let got = ids(&arrange(&pool(), &infos(), Sort::Popular, Lang::Any, &[202, 999, 101]));

        assert_eq!(got, [202, 101, 707, 503, 305, 606, 404]);
    }

    #[test]
    fn popular_without_a_top10_is_by_popularity_alone() {
        let got = ids(&arrange(&pool(), &infos(), Sort::Popular, Lang::Any, &[]));

        assert_eq!(got, [707, 503, 305, 202, 101, 606, 404]);
    }

    #[test]
    fn popular_under_a_language_leaves_a_top10_title_of_another_language_out() {
        // 101 (Poland) is in the Top 10 but not English; 305 and 202 are English.
        let got = ids(&arrange(&pool(), &infos(), Sort::Popular, Lang::English, &[101, 202]));

        assert_eq!(got, [202, 305]);
    }

    #[test]
    fn rating_sorts_by_imdb_rating_with_ties_and_the_unrated_in_the_order_they_came_in() {
        // 101 and 503 share 8.4 (101 came first), then 202 (7.2), 305 (6.1); unrated 707, 606
        // and 404 keep their order.
        let got = ids(&arrange(&pool(), &infos(), Sort::Rating, Lang::Any, &[503]));

        assert_eq!(got, [101, 503, 202, 305, 707, 606, 404]);
    }

    #[test]
    fn with_top10_puts_the_top10_first_in_its_order_and_the_rest_of_the_pool_after_without_repeats() {
        let pool = pool();
        let top10 = vec![bare(503, "Charlie", 2023, Kind::Series), bare(999, "Not pooled", 2026, Kind::Films), bare(707, "Golf", 2019, Kind::Films)];

        let got = netflix::with_top10(&pool, &top10);

        assert_eq!(ids(&got), [503, 999, 707, 305, 101, 202, 606, 404]);
        assert_eq!(got[1], top10[1], "a Top 10 title outside the pool comes in whole");
    }

    #[test]
    fn with_top10_of_an_empty_side_is_the_other_side() {
        let top10 = vec![bare(888, "Solo", 2026, Kind::Films)];

        assert_eq!(netflix::with_top10(&pool(), &[]), pool());
        assert_eq!(netflix::with_top10(&[], &top10), top10);
    }

    #[test]
    fn arranging_nothing_gives_nothing() {
        assert_eq!(arrange(&[], &infos(), Sort::Popular, Lang::English, &[202]), Vec::<Title>::new());
    }
}

mod searching {
    use super::*;

    #[test]
    fn normalize_lowercases_strips_polish_diacritics_and_turns_other_characters_into_spaces() {
        let cases = [
            ("Łódź", "lodz"),
            ("Żółw", "zolw"),
            ("Źdźbło", "zdzblo"),
            ("ąęćńśóźżł", "aecnsozzl"),
            ("ĄĘĆŃŚÓŹŻŁ", "aecnsozzl"),
            ("Dr. House: M.D.", "dr  house  m d "),
            ("Top 10 – 2024", "top 10   2024"),
            ("", ""),
        ];
        let mut bad = Vec::new();
        for (input, expected) in cases {
            let got = normalize(input);
            expect!(bad, got == expected, "{input:?}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn matches_wants_every_query_word_to_begin_a_word_of_one_of_the_titles() {
        let cases = [
            ("diacritics in the title", "lodz", "Łódź nocą", None, true),
            ("diacritics in the query", "Łódź", "Lodz Story", None, true),
            ("a word prefix", "zol", "Żółw i zając", None, true),
            ("two words in another order", "zajac zolw", "Żółw i zając", None, true),
            ("upper case query", "ZOLW", "Żółw", None, true),
            ("the middle of a word is not a match", "olw", "Żółw", None, false),
            ("one word missing", "zolw kot", "Żółw i zając", None, false),
            ("by the English title", "dark matter", "Mroczna materia", Some("Dark Matter"), true),
            ("English prefix", "dar", "Mroczna materia", Some("Dark Matter"), true),
            ("words split between the two titles", "dark materia", "Mroczna materia", Some("Dark Matter"), false),
            ("English text without an English title", "dark", "Mroczna materia", None, false),
            ("neither title", "ogien", "Mroczna materia", Some("Dark Matter"), false),
            ("empty query", "", "Żółw", Some("Turtle"), false),
            ("blank query", "   ", "Żółw", Some("Turtle"), false),
            ("punctuation only", "!?.", "Żółw", Some("Turtle"), false),
        ];
        let mut bad = Vec::new();
        for (case, query, polish, english, expected) in cases {
            let got = matches(query, polish, english);
            expect!(bad, got == expected, "{case}: matches({query:?}, {polish:?}, {english:?}) = {got}");
        }
        finish(bad);
    }

    fn index() -> Vec<Title> {
        vec![
            bare(11, "Wielki dom", 2025, Kind::Series),
            bare(12, "Dom z papieru", 2017, Kind::Series),
            bare(13, "Dom", 2019, Kind::Films),
            bare(14, "Mój dom", 2010, Kind::Films),
            bare(15, "Domek", 2024, Kind::Films),
            bare(16, "Kot", 2023, Kind::Films),
            bare(17, "Mroczna materia", 2024, Kind::Series),
            bare(18, "Materia", 2018, Kind::Films),
        ]
    }

    fn english() -> HashMap<u64, String> {
        HashMap::from([(17, "Dark Matter".to_string()), (16, "The Cat".to_string())])
    }

    #[test]
    fn the_exact_title_comes_first_then_titles_beginning_with_the_query_then_the_rest_newest_first_in_each() {
        let got = ids(&search(&index(), &english(), "dom", None));

        // exact: 13; beginning: 15 (2024), 12 (2017); others: 11 (2025), 14 (2010).
        assert_eq!(got, [13, 15, 12, 11, 14]);
    }

    #[test]
    fn a_kind_keeps_only_titles_of_that_kind() {
        let mut bad = Vec::new();
        for (kind, expected) in [(Some(Kind::Films), vec![13, 15, 14]), (Some(Kind::Series), vec![12, 11])] {
            let got = ids(&search(&index(), &english(), "dom", kind));
            expect!(bad, got == expected, "{kind:?}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn an_english_name_that_is_the_query_ranks_as_exact() {
        // 17 is "Dark Matter" in English; 18 begins "Materia" but is no exact match of "matter".
        let got = ids(&search(&index(), &english(), "Dark Matter", None));

        assert_eq!(got, [17]);
        assert_eq!(ids(&search(&index(), &english(), "the cat", Some(Kind::Films))), [16]);
    }

    #[test]
    fn exact_beats_newer_and_polish_and_english_matches_mix_in_one_ranking() {
        let index = vec![
            bare(31, "Materia", 2010, Kind::Films),
            bare(32, "Ciemna strona", 2026, Kind::Series),
            bare(33, "Materiały", 2022, Kind::Films),
        ];
        let english = HashMap::from([(32, "Materia Oscura".to_string())]);

        // 31 is exact; 33 (2022, Polish) and 32 (2026, English) begin with the query.
        assert_eq!(ids(&search(&index, &english, "materia", None)), [31, 32, 33]);
    }

    #[test]
    fn nothing_matches_an_empty_query_or_an_unknown_word() {
        assert_eq!(search(&index(), &english(), "", None), Vec::<Title>::new());
        assert_eq!(search(&index(), &english(), "zebra", None), Vec::<Title>::new());
    }

    #[test]
    fn english_names_keep_found_titles_with_a_name_only() {
        let mut named = info("United States", None, None);
        named.english = "The Night Agent".to_string();
        let mut unnamed = info("Poland", None, None);
        unnamed.english = String::new();
        let mut not_found = Info::not_found(5);
        not_found.english = "Stale Name".to_string();
        let infos = HashMap::from([(41, named), (42, unnamed), (43, not_found)]);

        assert_eq!(english_names(&infos), HashMap::from([(41, "The Night Agent".to_string())]));
    }
}

mod cinemeta_and_wikidata {
    use super::*;

    #[test]
    fn pick_cinemeta_on_the_captured_search_takes_the_top_result_only_for_its_exact_year_unless_the_name_fits() {
        // The fixture's only result is "Lead Children", 2026: the Polish title does not fit its
        // name, so only the exact-year fallback for the top result can accept it.
        let search = answer("cinemeta_search.json");
        let cases = [
            ("Polish title, same year: top result by exact year", "Ołowiane dzieci", Some(2026), Some("tt33322230")),
            ("Polish title, a year earlier: no fallback", "Ołowiane dzieci", Some(2025), None),
            ("Polish title, a year later: no fallback", "Ołowiane dzieci", Some(2027), None),
            ("Polish title, unknown year: no fallback", "Ołowiane dzieci", None, None),
            ("English title, a year earlier: the name fits", "Lead Children", Some(2025), Some("tt33322230")),
            ("English title, unknown year: the name fits", "lead children", None, Some("tt33322230")),
            ("English title, two years off", "Lead Children", Some(2024), None),
        ];
        let mut bad = Vec::new();
        for (case, title, year, expected) in cases {
            let got = pick_cinemeta(&search, title, year);
            expect!(bad, got.as_deref() == expected, "{case}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn pick_cinemeta_takes_the_first_result_whose_name_and_year_fit_else_the_top_one_of_the_exact_year() {
        let metas = |items: serde_json::Value| json!({ "metas": items }).to_string();
        let cases = [
            (
                "the same name a year off, not the top result",
                metas(json!([{ "id": "tt0000011", "name": "Other", "releaseInfo": "2020" }, { "id": "tt0000012", "name": "Dark Matter", "releaseInfo": "2021" }])),
                "Dark Matter",
                Some(2020),
                Some("tt0000012"),
            ),
            (
                "the Cinemeta name begins with the title",
                metas(json!([{ "id": "tt0000021", "name": "Other", "releaseInfo": "2020" }, { "id": "tt0000022", "name": "Dark Matter: Origins", "releaseInfo": "2020" }])),
                "Dark Matter",
                Some(2020),
                Some("tt0000022"),
            ),
            (
                "the title begins with the Cinemeta name",
                metas(json!([{ "id": "tt0000031", "name": "Other", "releaseInfo": "2020" }, { "id": "tt0000032", "name": "Dark", "releaseInfo": "2019" }])),
                "Dark: Season One",
                Some(2020),
                Some("tt0000032"),
            ),
            (
                "names compared without diacritics and case, any year when unknown",
                metas(json!([{ "id": "tt0000041", "name": "Other", "releaseInfo": "2001" }, { "id": "tt0000042", "name": "ZOLW", "releaseInfo": "1990" }])),
                "Żółw",
                None,
                Some("tt0000042"),
            ),
            (
                "the first of two fitting results",
                metas(json!([{ "id": "tt0000051", "name": "Dark Matter", "releaseInfo": "2019" }, { "id": "tt0000052", "name": "Dark Matter", "releaseInfo": "2020" }])),
                "Dark Matter",
                Some(2020),
                Some("tt0000051"),
            ),
            (
                "the name fits two years off: the top result of the exact year instead",
                metas(json!([{ "id": "tt0000061", "name": "Other", "releaseInfo": "2020" }, { "id": "tt0000062", "name": "Dark Matter", "releaseInfo": "2018" }])),
                "Dark Matter",
                Some(2020),
                Some("tt0000061"),
            ),
            (
                "nothing fits and the top result is a year off",
                metas(json!([{ "id": "tt0000071", "name": "Other", "releaseInfo": "2021" }, { "id": "tt0000072", "name": "Dark Matter", "releaseInfo": "2018" }])),
                "Dark Matter",
                Some(2020),
                None,
            ),
            (
                "nothing fits a title of unknown year: no fallback",
                metas(json!([{ "id": "tt0000081", "name": "Other", "releaseInfo": "2020" }])),
                "Dark Matter",
                None,
                None,
            ),
            (
                "a fitting result without an IMDb id is passed over",
                metas(json!([{ "id": "kitsu:91", "name": "Dark Matter", "releaseInfo": "2020" }, { "id": "tt0000092", "name": "Dark Matter", "releaseInfo": "2020" }])),
                "Dark Matter",
                Some(2020),
                Some("tt0000092"),
            ),
            (
                "the top result of the exact year without an IMDb id",
                metas(json!([{ "id": "kitsu:101", "name": "Other", "releaseInfo": "2020" }])),
                "Dark Matter",
                Some(2020),
                None,
            ),
            (
                "imdb_id over id, year read from the start of a range",
                metas(json!([{ "id": "tt0000111", "imdb_id": "tt0000112", "name": "Dark Matter", "releaseInfo": "2019–2021" }])),
                "Dark Matter",
                Some(2020),
                Some("tt0000112"),
            ),
            (
                "a blank title fits no name: the top result of the exact year",
                metas(json!([{ "id": "tt0000121", "name": "Anything", "releaseInfo": "2020" }])),
                "  ",
                Some(2020),
                Some("tt0000121"),
            ),
            (
                "whole words: the title is the first word of the Cinemeta name",
                metas(json!([{ "id": "tt0000131", "name": "Other", "releaseInfo": "2021" }, { "id": "tt0000132", "name": "Dark Matter", "releaseInfo": "2020" }])),
                "Dark",
                Some(2020),
                Some("tt0000132"),
            ),
            (
                "whole words: the Cinemeta name is the first words of the title",
                metas(json!([{ "id": "tt0000141", "name": "Other", "releaseInfo": "2021" }, { "id": "tt0000142", "name": "Dark Matter", "releaseInfo": "2020" }])),
                "Dark Matter Rising",
                Some(2020),
                Some("tt0000142"),
            ),
            (
                "not whole words: the title only begins a word of the Cinemeta name",
                metas(json!([{ "id": "tt0000151", "name": "Other", "releaseInfo": "2021" }, { "id": "tt0000152", "name": "Darkness", "releaseInfo": "2020" }])),
                "Dark",
                Some(2020),
                None,
            ),
            (
                "not whole words: the Cinemeta name only begins a word of the title",
                metas(json!([{ "id": "tt0000161", "name": "Other", "releaseInfo": "2021" }, { "id": "tt0000162", "name": "Dark", "releaseInfo": "2020" }])),
                "Darkness",
                Some(2020),
                None,
            ),
            (
                "not whole words: the title's last word is cut short",
                metas(json!([{ "id": "tt0000171", "name": "Other", "releaseInfo": "2021" }, { "id": "tt0000172", "name": "Dark Matter", "releaseInfo": "2020" }])),
                "Dark Mat",
                Some(2020),
                None,
            ),
            ("no results", "{\"metas\":[]}".to_string(), "Dark Matter", Some(2020), None),
            ("not JSON", "<html>".to_string(), "Dark Matter", Some(2020), None),
        ];
        let mut bad = Vec::new();
        for (case, search, title, year, expected) in cases {
            let got = pick_cinemeta(&search, title, year);
            expect!(bad, got.as_deref() == expected, "{case}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_cinemeta_meta_gives_the_english_name_rating_popularity_and_country() {
        let got = parse_cinemeta_meta(&answer("cinemeta_meta.json"), 1_800_000_123);

        assert_eq!(
            got,
            Some(Info {
                found: true,
                english: "Lead Children".to_string(),
                imdb: "tt33322230".to_string(),
                rating: Some(7.5),
                popularity: Some(3.586),
                country: "Poland".to_string(),
                at: 1_800_000_123,
            })
        );
    }

    #[test]
    fn the_imdb_rating_is_read_from_a_string_or_a_number_and_zero_or_nonsense_is_none() {
        let cases = [
            ("string", json!("8.1"), Some(8.1f32)),
            ("string with spaces", json!(" 6.4 "), Some(6.4)),
            ("number", json!(7.3), Some(7.3)),
            ("zero string", json!("0"), None),
            ("zero number", json!(0), None),
            ("negative", json!(-2.0), None),
            ("not a number", json!("N/A"), None),
            ("empty", json!(""), None),
            ("null", json!(null), None),
        ];
        let mut bad = Vec::new();
        for (case, rating, expected) in cases {
            let meta = json!({ "meta": { "imdb_id": "tt0000505", "name": "X", "imdbRating": rating } }).to_string();
            let got = parse_cinemeta_meta(&meta, 1).map(|i| i.rating);
            expect!(bad, got == Some(expected), "{case}: {got:?}, expected {expected:?}");
        }
        let missing = parse_cinemeta_meta(&json!({ "meta": { "name": "X" } }).to_string(), 1).map(|i| i.rating);
        expect!(bad, missing == Some(None), "missing rating: {missing:?}");
        finish(bad);
    }

    #[test]
    fn popularity_is_the_moviedb_figure_else_the_plain_popularity_else_none() {
        let cases = [
            ("both", json!({ "popularities": { "moviedb": 41.5, "stremio": 0.2 }, "popularity": 0.9 }), Some(41.5)),
            ("only popularity", json!({ "popularity": 0.9 }), Some(0.9)),
            ("popularities without moviedb", json!({ "popularities": { "stremio": 0.2 }, "popularity": 1.75 }), Some(1.75)),
            ("neither", json!({}), None),
        ];
        let mut bad = Vec::new();
        for (case, fields, expected) in cases {
            let mut meta = fields.as_object().unwrap().clone();
            meta.insert("name".into(), json!("X"));
            let got = parse_cinemeta_meta(&json!({ "meta": meta }).to_string(), 1).map(|i| i.popularity);
            expect!(bad, got == Some(expected), "{case}: {got:?}, expected {expected:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_meta_answer_without_a_meta_is_none() {
        assert_eq!(parse_cinemeta_meta("{\"metas\":[]}", 1), None);
        assert_eq!(parse_cinemeta_meta("not json", 1), None);
    }

    #[test]
    fn cinemeta_results_give_imdb_id_and_trimmed_name_and_skip_the_unusable() {
        let answer = json!({ "metas": [
            { "imdb_id": "tt0000601", "id": "tt9", "name": "First" },
            { "id": "tt0000602", "name": "  Second  " },
            { "id": "kitsu:603", "name": "Not IMDb" },
            { "id": "tt0000604", "name": "   " },
            { "id": "tt0000605" },
            { "id": "tt0000606", "name": "Sixth" },
        ] })
        .to_string();

        assert_eq!(
            parse_cinemeta_results(&answer),
            [("tt0000601".to_string(), "First".to_string()), ("tt0000602".to_string(), "Second".to_string()), ("tt0000606".to_string(), "Sixth".to_string())]
        );
        assert_eq!(parse_cinemeta_results(&super::answer("cinemeta_search.json")), [("tt33322230".to_string(), "Lead Children".to_string())]);
        assert_eq!(parse_cinemeta_results("<html>"), Vec::<(String, String)>::new());
    }

    #[test]
    fn wikidata_bindings_give_imdb_and_netflix_ids_and_skip_the_unusable() {
        let answer = json!({ "head": { "vars": ["imdb", "nf"] }, "results": { "bindings": [
            { "imdb": { "type": "literal", "value": "tt0000701" }, "nf": { "type": "literal", "value": "80057281" } },
            { "imdb": { "type": "literal", "value": "tt0000702" }, "nf": { "type": "literal", "value": " 81231974 " } },
            { "imdb": { "type": "literal", "value": "tt0000703" }, "nf": { "type": "literal", "value": "not-a-number" } },
            { "nf": { "type": "literal", "value": "70000004" } },
            { "imdb": { "type": "literal", "value": "tt0000701" }, "nf": { "type": "literal", "value": "80000005" } },
        ] } })
        .to_string();

        assert_eq!(
            parse_wikidata(&answer),
            [("tt0000701".to_string(), 80057281), ("tt0000702".to_string(), 81231974), ("tt0000701".to_string(), 80000005)]
        );
        assert_eq!(parse_wikidata("{\"results\":{}}"), Vec::<(String, u64)>::new());
        assert_eq!(parse_wikidata("<html>"), Vec::<(String, u64)>::new());
    }

    #[test]
    fn the_wikidata_query_lists_the_imdb_ids_and_leaves_out_anything_but_letters_and_digits() {
        let ids: Vec<String> =
            ["tt0000801", "tt2\" } ?x ?y {", "tt 3", "", "tt0000804", "tt5;DROP", "ttü6"].iter().map(|s| s.to_string()).collect();

        assert_eq!(
            wikidata_query(&ids),
            "SELECT ?imdb ?nf WHERE { VALUES ?imdb { \"tt0000801\" \"tt0000804\" } ?item wdt:P345 ?imdb ; wdt:P1874 ?nf . }"
        );
    }

    #[test]
    fn info_found_is_fresh_for_30_days_and_not_found_for_7() {
        const DAY: u64 = 24 * 3600;
        let at = 1_800_000_000;
        let found = info("Poland", Some(7.0), None);
        let missing = Info::not_found(at);
        let cases = [
            ("found, just stored", &found, at, true),
            ("found, 7 days old", &found, at + 7 * DAY, true),
            ("found, a second short of 30 days", &found, at + 30 * DAY - 1, true),
            ("found, 30 days old", &found, at + 30 * DAY, false),
            ("not found, a second short of 7 days", &missing, at + 7 * DAY - 1, true),
            ("not found, 7 days old", &missing, at + 7 * DAY, false),
            ("found, clock set back", &found, at - 100, true),
        ];
        let mut bad = Vec::new();
        for (case, info, now, expected) in cases {
            let got = info.is_fresh(now);
            expect!(bad, got == expected, "{case}: {got}");
        }
        finish(bad);
    }

    #[test]
    fn not_found_info_is_empty_but_for_its_time() {
        assert_eq!(
            Info::not_found(1_234),
            Info { found: false, english: String::new(), imdb: String::new(), rating: None, popularity: None, country: String::new(), at: 1_234 }
        );
    }
}

mod store {
    use super::*;

    fn series() -> Title {
        title(81707679, "Ołowiane dzieci", Some(2026), Kind::Series, "Lekarka i huta.", "16+", Some(3), Some("https://img.example/a.jpg"))
    }

    fn film() -> Title {
        title(70000002, "Bez roku", None, Kind::Films, "", "", None, None)
    }

    fn third() -> Title {
        title(80000003, "Trzeci", Some(1999), Kind::Films, "Opis", "7+", None, Some("https://img.example/c.jpg"))
    }

    fn by_id(mut titles: Vec<Title>) -> Vec<Title> {
        titles.sort_by_key(|t| t.id);
        titles
    }

    fn full_info() -> Info {
        Info {
            found: true,
            english: "Lead Children".to_string(),
            imdb: "tt33322230".to_string(),
            rating: Some(7.5),
            popularity: Some(3.586),
            country: "Poland".to_string(),
            at: 1_800_000_321,
        }
    }

    #[test]
    fn the_index_and_its_time_are_read_back_after_reopening() {
        let path = fresh_dir("index_roundtrip").join("netflix.redb");
        {
            let store = Store::open(&path);
            assert!(store.is_open());
            assert_eq!(store.indexed_at(), None, "a fresh store has no index time");
            store.replace_index(&[series(), film()], 1_800_000_000);
        }

        let store = Store::open(&path);

        assert_eq!(by_id(store.index()), [film(), series()]);
        assert_eq!(store.indexed_at(), Some(1_800_000_000));
    }

    #[test]
    fn replacing_the_index_drops_the_old_titles_and_restamps_it() {
        let store = Store::open(&fresh_dir("index_replace").join("netflix.redb"));
        store.replace_index(&[series(), film()], 1_000);

        store.replace_index(&[third()], 2_000);

        assert_eq!(store.index(), [third()]);
        assert_eq!(store.indexed_at(), Some(2_000));
    }

    #[test]
    fn the_index_is_fresh_for_24_hours() {
        let store = Store::open(&fresh_dir("index_fresh").join("netflix.redb"));
        assert!(!store.index_is_fresh(5_000), "a store without an index is not fresh");
        store.replace_index(&[film()], 5_000);

        let cases = [("just built", 5_000, true), ("a second short of a day", 5_000 + 86_399, true), ("a day old", 5_000 + 86_400, false)];
        let mut bad = Vec::new();
        for (case, now, expected) in cases {
            let got = store.index_is_fresh(now);
            expect!(bad, got == expected, "{case}: {got}");
        }
        finish(bad);
    }

    #[test]
    fn infos_are_stored_per_title_and_a_later_one_replaces_the_earlier() {
        let path = fresh_dir("info_roundtrip").join("netflix.redb");
        {
            let store = Store::open(&path);
            store.put_info(81707679, &Info::not_found(1_700_000_000));
            store.put_info(81707679, &full_info());
            store.put_info(70000002, &Info::not_found(1_700_000_999));
        }

        let store = Store::open(&path);

        assert_eq!(store.info(81707679), Some(full_info()));
        assert_eq!(store.info(70000002), Some(Info::not_found(1_700_000_999)));
        assert_eq!(store.info(12345), None);
        assert_eq!(
            store.infos(),
            HashMap::from([(81707679, full_info()), (70000002, Info::not_found(1_700_000_999))])
        );
    }

    #[test]
    fn forget_index_drops_the_titles_and_their_time_and_keeps_the_cinemeta_infos() {
        let path = fresh_dir("forget_index").join("netflix.redb");
        {
            let store = Store::open(&path);
            store.replace_index(&[series(), film()], 9_000);
            store.put_info(81707679, &full_info());
            store.put_info(70000002, &Info::not_found(1_700_000_999));

            store.forget_index();

            assert_eq!((store.index(), store.indexed_at(), store.index_is_fresh(9_001)), (vec![], None, false));
        }

        let store = Store::open(&path);
        assert_eq!((store.index(), store.indexed_at()), (vec![], None), "after reopening");
        assert_eq!(store.infos(), HashMap::from([(81707679, full_info()), (70000002, Info::not_found(1_700_000_999))]));
        store.replace_index(&[third()], 9_500);
        assert_eq!((store.index(), store.indexed_at()), (vec![third()], Some(9_500)), "a new index can be built after forgetting");
    }

    #[test]
    fn forget_index_on_a_store_without_an_index_changes_nothing() {
        let store = Store::open(&fresh_dir("forget_index_empty").join("netflix.redb"));
        store.put_info(81707679, &full_info());

        store.forget_index();
        Store::absent().forget_index();

        assert_eq!((store.index(), store.indexed_at()), (vec![], None));
        assert_eq!(store.infos(), HashMap::from([(81707679, full_info())]));
    }

    #[test]
    fn an_absent_store_reads_nothing_and_ignores_writes() {
        let store = Store::absent();

        store.replace_index(&[series()], 1_000);
        store.put_info(81707679, &full_info());

        assert!(!store.is_open());
        assert_eq!((store.index(), store.indexed_at(), store.index_is_fresh(1_000)), (vec![], None, false));
        assert_eq!((store.info(81707679), store.infos()), (None, HashMap::new()));
    }

    #[test]
    fn a_corrupt_file_reads_nothing_ignores_writes_and_is_left_as_it_was() {
        let path = fresh_dir("corrupt").join("netflix.redb");
        let garbage = b"this is not a redb database, just some bytes".repeat(20);
        std::fs::write(&path, &garbage).unwrap();

        let store = Store::open(&path);
        store.replace_index(&[series()], 1_000);
        store.put_info(81707679, &full_info());

        assert!(!store.is_open());
        assert_eq!((store.index(), store.indexed_at()), (vec![], None));
        assert_eq!((store.info(81707679), store.infos()), (None, HashMap::new()));
        assert_eq!(std::fs::read(&path).unwrap(), garbage);
    }
}

#[test]
fn watch_and_title_urls_name_the_netflix_id() {
    assert_eq!(netflix::watch_url(81707679), "https://www.netflix.com/watch/81707679");
    assert_eq!(netflix::title_url(80057281), "https://www.netflix.com/title/80057281");
}

// ---------------------------------------------------------------------------------------------
// Requests, against a local server.

/// A local HTTP server that records every request (method, path with query, headers, body) and
/// answers what `handler` returns for it, given how many earlier requests had the same path.
mod local_server {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Clone, Debug)]
    pub struct Req {
        pub method: String,
        pub path: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Req {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
        }

        /// The path without its query.
        pub fn route(&self) -> &str {
            self.path.split('?').next().unwrap_or("")
        }
    }

    type Handler = dyn Fn(&Req, usize) -> (u16, String) + Send + Sync;

    pub struct Server {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        requests: Arc<Mutex<Vec<Req>>>,
    }

    impl Server {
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

        pub fn base(&self) -> String {
            format!("http://{}", self.addr)
        }

        pub fn requests(&self) -> Vec<Req> {
            self.requests.lock().unwrap().clone()
        }

        /// (method, route) of every request, in order.
        pub fn log(&self) -> Vec<(String, String)> {
            self.requests().into_iter().map(|r| (r.method.clone(), r.route().to_string())).collect()
        }
    }

    impl Drop for Server {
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
            let n = log.iter().filter(|r| r.route() == req.route()).count();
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

mod requests {
    use super::local_server::{Req, Server};
    use super::*;

    const BROWSE: &str = "/browse";
    const EVALUATOR: &str = "/nq/website/memberapi/release/pathEvaluator";
    const SIGNED_OUT: &str = "<html><body><form action=\"/login\">Zaloguj się</form></body></html>";
    const COOKIE: &str = "TestNetflixId=test-session-0001";

    fn is_child() -> bool {
        std::env::var_os(CHILD).is_some()
    }

    /// Runs `test` alone in a copy of this binary with Netflix, Cinemeta and Wikidata pointed
    /// at `server`, and fails if it fails there.
    fn run_child(test: &str, server: &Server) {
        let base = server.base();
        let out = Command::new(std::env::current_exe().expect("test binary"))
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env(netflix::WEB_ENV, &base)
            .env(netflix::CINEMETA_ENV, format!("{base}/cinemeta/"))
            .env(netflix::WIKIDATA_ENV, format!("{base}/sparql"))
            .output()
            .expect("start the child test");
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{test} failed in the child process:\n{stdout}\n{stderr}");
        assert!(stdout.contains("test result: ok. 1 passed"), "{test} did not run in the child process:\n{stdout}");
    }

    /// A made-up cookie for 127.0.0.1, so the requests carry a `Cookie` header to check.
    fn jar() -> playr::cookies::CookieJar {
        playr::cookies::parse("127.0.0.1\tFALSE\t/\tFALSE\t0\tTestNetflixId\ttest-session-0001\n").expect("cookie line")
    }

    fn browse_page(auth_js: &str) -> String {
        format!("<html><script>netflix.reactContext = {{\"models\":{{\"userInfo\":{{\"data\":{{\"authURL\":\"{auth_js}\",\"name\":\"Test\"}}}}}}}};</script></html>")
    }

    fn percent_decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).expect("hex escape"));
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).expect("utf-8 form value")
    }

    /// The (name, decoded value) pairs of a form body, in order.
    fn form(body: &str) -> Vec<(String, String)> {
        body.split('&')
            .map(|pair| {
                let (n, v) = pair.split_once('=').unwrap_or((pair, ""));
                (n.to_string(), percent_decode(v))
            })
            .collect()
    }

    fn pair(n: &str, v: &str) -> (String, String) {
        (n.to_string(), v.to_string())
    }

    fn get(route: &str) -> (String, String) {
        ("GET".to_string(), route.to_string())
    }

    fn post(route: &str) -> (String, String) {
        ("POST".to_string(), route.to_string())
    }

    fn posts(server: &Server) -> Vec<Req> {
        server.requests().into_iter().filter(|r| r.route() == EVALUATOR).collect()
    }

    const LIST_FIELDS: &str = r#"["title","releaseYear","summary","synopsis","seasonCount","maturity"]"#;

    #[test]
    fn fetch_list_reads_the_auth_url_from_browse_once_and_posts_the_paths_with_it() {
        let test = "requests::fetch_list_reads_the_auth_url_from_browse_once_and_posts_the_paths_with_it";
        if !is_child() {
            let server = Server::start(|req, _| match req.route() {
                BROWSE => (200, browse_page(r"17640\x2Fab\x3D\x3D")),
                EVALUATOR => (200, answer("series_newest.json")),
                _ => (404, String::new()),
            });
            run_child(test, &server);
            let posts = posts(&server);
            assert_eq!(server.log(), [get(BROWSE), post(EVALUATOR), post(EVALUATOR)], "authURL is read once and reused");
            assert_eq!(
                form(&posts[0].body),
                [
                    pair("path", &format!(r#"["genres",83,"yr",{{"from":0,"to":4}},"reference",{LIST_FIELDS}]"#)),
                    pair("path", r#"["genres",83,"yr",{"from":0,"to":4},"reference","boxarts","_342x192","jpg"]"#),
                    pair("authURL", "17640/ab=="),
                ]
            );
            assert_eq!(
                form(&posts[1].body),
                [
                    pair("path", &format!(r#"["genres",34399,"az",{{"from":40,"to":59}},"reference",{LIST_FIELDS}]"#)),
                    pair("path", r#"["genres",34399,"az",{"from":40,"to":59},"reference","boxarts","_342x192","jpg"]"#),
                    pair("authURL", "17640/ab=="),
                ]
            );
            assert_eq!(posts[0].header("content-type"), Some("application/x-www-form-urlencoded"));
            let browse = &server.requests()[0];
            assert_eq!((browse.header("cookie"), posts[0].header("cookie")), (Some(COOKIE), Some(COOKIE)));
            return;
        }

        let first = netflix::fetch_list(83, "yr", 0, 5, &jar()).expect("the list");
        let second = netflix::fetch_list(34399, "az", 40, 20, &jar());

        assert_eq!(ids(&first), [81707679, 81678020, 81769097, 81763933, 81611854]);
        assert_eq!(first[1].title, "Psi domek Dusi");
        // The server answered the series list again; its graph has no genres/34399/az.
        assert_eq!(second, Ok(vec![]));
    }

    #[test]
    fn a_refused_auth_url_is_read_again_from_browse_and_the_request_retried_once() {
        let test = "requests::a_refused_auth_url_is_read_again_from_browse_and_the_request_retried_once";
        if !is_child() {
            // POSTs: 401 then 200 for the first fetch, 403 then 200 for the second.
            let server = Server::start(|req, earlier| match req.route() {
                BROWSE => (200, browse_page(&format!(r"auth{earlier}\x2Fx"))),
                EVALUATOR => match earlier {
                    0 => (401, String::new()),
                    2 => (403, String::new()),
                    _ => (200, answer("seasons.json")),
                },
                _ => (404, String::new()),
            });
            run_child(test, &server);
            assert_eq!(
                server.log(),
                [get(BROWSE), post(EVALUATOR), get(BROWSE), post(EVALUATOR), post(EVALUATOR), get(BROWSE), post(EVALUATOR)]
            );
            let auths: Vec<String> =
                posts(&server).iter().map(|p| form(&p.body).into_iter().find(|(n, _)| n == "authURL").map(|(_, v)| v).unwrap_or_default()).collect();
            assert_eq!(auths, ["auth0/x", "auth1/x", "auth1/x", "auth2/x"]);
            return;
        }

        let after_401 = netflix::fetch_seasons(80057281, &jar()).map(|s| s.len());
        let after_403 = netflix::fetch_seasons(80057281, &jar()).map(|s| s.len());

        assert_eq!((after_401, after_403), (Ok(5), Ok(5)));
    }

    #[test]
    fn a_second_refusal_after_a_fresh_auth_url_is_an_error() {
        let test = "requests::a_second_refusal_after_a_fresh_auth_url_is_an_error";
        if !is_child() {
            let server = Server::start(|req, earlier| match req.route() {
                BROWSE => (200, browse_page(&format!("auth{earlier}"))),
                EVALUATOR => (401, String::new()),
                _ => (404, String::new()),
            });
            run_child(test, &server);
            assert_eq!(server.log(), [get(BROWSE), post(EVALUATOR), get(BROWSE), post(EVALUATOR)]);
            return;
        }

        let got = netflix::fetch_subgenres(34399, &jar());

        assert_eq!(got, Err("Netflix refused the request (sign in again in the browser and choose a fresh cookies file)".to_string()));
    }

    #[test]
    fn other_refusals_are_errors_that_say_what_happened() {
        let test = "requests::other_refusals_are_errors_that_say_what_happened";
        const STATUSES: [u16; 4] = [404, 429, 500, 418];
        if !is_child() {
            let server = Server::start(|req, earlier| match req.route() {
                BROWSE => (200, browse_page("auth")),
                EVALUATOR => (STATUSES[earlier.min(STATUSES.len() - 1)], "{}".to_string()),
                _ => (404, String::new()),
            });
            run_child(test, &server);
            assert_eq!(server.log(), [get(BROWSE), post(EVALUATOR), post(EVALUATOR), post(EVALUATOR), post(EVALUATOR)]);
            return;
        }

        let expected = [
            (404, "Netflix changed its website and playr cannot read its catalogue any more".to_string()),
            (429, "Netflix asks to wait before browsing again".to_string()),
            (500, "Netflix answered with error 500".to_string()),
            (418, "Netflix answered with error 418".to_string()),
        ];
        let mut bad = Vec::new();
        for (status, message) in expected {
            let got = netflix::fetch_episodes(80077209, &jar());
            expect!(bad, got == Err(message.clone()), "status {status}: {got:?}, expected {message:?}");
        }
        finish(bad);
    }

    #[test]
    fn a_signed_out_browse_page_is_an_error_and_nothing_is_posted() {
        let test = "requests::a_signed_out_browse_page_is_an_error_and_nothing_is_posted";
        if !is_child() {
            let server = Server::start(|req, _| match req.route() {
                BROWSE => (200, SIGNED_OUT.to_string()),
                _ => (200, answer("series_newest.json")),
            });
            run_child(test, &server);
            assert_eq!(server.log(), [get(BROWSE)]);
            return;
        }

        let got = netflix::fetch_list(83, "yr", 0, 5, &jar());

        assert_eq!(
            got,
            Err("Netflix did not accept the cookies (sign in to netflix.com in the browser and choose a fresh cookies file)".to_string())
        );
    }

    #[test]
    fn fetch_top10_finds_the_most_watched_row_then_asks_for_its_titles() {
        let test = "requests::fetch_top10_finds_the_most_watched_row_then_asks_for_its_titles";
        if !is_child() {
            let server = Server::start(|req, earlier| match (req.route(), earlier) {
                (BROWSE, _) => (200, browse_page("auth")),
                (EVALUATOR, 0) => (200, answer("films_rows.json")),
                (EVALUATOR, _) => (200, answer("films_top10.json")),
                _ => (404, String::new()),
            });
            run_child(test, &server);
            let posts = posts(&server);
            assert_eq!(posts.len(), 2);
            assert_eq!(
                form(&posts[0].body),
                [pair("path", r#"["genres",34399,"rw",{"from":0,"to":30},"componentSummary"]"#), pair("authURL", "auth")]
            );
            assert_eq!(
                form(&posts[1].body),
                [
                    pair("path", &format!(r#"["genres",34399,"rw",9,{{"from":0,"to":9}},"reference",{LIST_FIELDS}]"#)),
                    pair("path", r#"["genres",34399,"rw",9,{"from":0,"to":9},"reference","boxarts","_342x192","jpg"]"#),
                    pair("authURL", "auth"),
                ]
            );
            return;
        }

        let top = netflix::fetch_top10(Kind::Films, &jar()).expect("top 10");

        assert_eq!(ids(&top), [81661161, 82013434, 81749470, 81212809, 80996790, 80240371, 81625025, 81486332, 81948252, 81780038]);
    }

    #[test]
    fn fetch_info_looks_the_title_up_on_cinemeta_by_kind_name_and_year() {
        let test = "requests::fetch_info_looks_the_title_up_on_cinemeta_by_kind_name_and_year";
        if !is_child() {
            let server = Server::start(|req, _| match req.path.as_str() {
                "/cinemeta/catalog/series/top/search=O%C5%82owiane%20dzieci.json" => (200, answer("cinemeta_search.json")),
                "/cinemeta/meta/series/tt33322230.json" => (200, answer("cinemeta_meta.json")),
                "/cinemeta/catalog/movie/top/search=Nieznany.json" => (200, "{\"metas\":[]}".to_string()),
                _ => (404, String::new()),
            });
            run_child(test, &server);
            assert_eq!(
                server.log(),
                [
                    get("/cinemeta/catalog/series/top/search=O%C5%82owiane%20dzieci.json"),
                    get("/cinemeta/meta/series/tt33322230.json"),
                    get("/cinemeta/catalog/movie/top/search=Nieznany.json"),
                ]
            );
            return;
        }

        let found = netflix::fetch_info(&bare(81707679, "Ołowiane dzieci", 2026, Kind::Series), 1_800_000_777);
        let missing = netflix::fetch_info(&bare(70000009, "Nieznany", 2001, Kind::Films), 1_800_000_888);

        assert_eq!(
            found,
            Ok(Info {
                found: true,
                english: "Lead Children".to_string(),
                imdb: "tt33322230".to_string(),
                rating: Some(7.5),
                popularity: Some(3.586),
                country: "Poland".to_string(),
                at: 1_800_000_777,
            })
        );
        assert_eq!(missing, Ok(Info::not_found(1_800_000_888)));
    }

    #[test]
    fn fetch_english_maps_cinemeta_matches_to_netflix_ids_through_wikidata() {
        let test = "requests::fetch_english_maps_cinemeta_matches_to_netflix_ids_through_wikidata";
        if !is_child() {
            let server = Server::start(|req, _| match req.route() {
                "/cinemeta/catalog/series/top/search=dark%20matter.json" => {
                    (200, json!({ "metas": [{ "id": "tt0000901", "name": "Dark Matter" }, { "id": "tt0000902", "name": "Dark Matter Rising" }] }).to_string())
                }
                "/cinemeta/catalog/movie/top/search=dark%20matter.json" => {
                    (200, json!({ "metas": [{ "id": "tt0000901", "name": "Dark Matter" }, { "id": "tt0000903", "name": "Dark Matters" }] }).to_string())
                }
                "/sparql" => (
                    200,
                    json!({ "results": { "bindings": [
                        { "imdb": { "value": "tt0000903" }, "nf": { "value": "81000003" } },
                        { "imdb": { "value": "tt0000901" }, "nf": { "value": "81000001" } },
                    ] } })
                    .to_string(),
                ),
                _ => (404, String::new()),
            });
            run_child(test, &server);
            let sparql = server.requests().into_iter().find(|r| r.route() == "/sparql").expect("a Wikidata request");
            let query = sparql.path.split_once("query=").map(|(_, q)| percent_decode(q)).unwrap_or_default();
            assert_eq!(
                query,
                "SELECT ?imdb ?nf WHERE { VALUES ?imdb { \"tt0000901\" \"tt0000902\" \"tt0000903\" } ?item wdt:P345 ?imdb ; wdt:P1874 ?nf . }"
            );
            assert!(sparql.path.starts_with("/sparql?format=json&query="), "{}", sparql.path);
            return;
        }

        let got = netflix::fetch_english("  dark matter ");

        // Candidates in Cinemeta order (series first, duplicates once): 901, 902, 903; 902 has
        // no Netflix id on Wikidata.
        assert_eq!(got, Ok(vec![(81000001, "Dark Matter".to_string()), (81000003, "Dark Matters".to_string())]));
    }

    #[test]
    fn forget_session_makes_the_next_request_read_the_auth_url_from_browse_again() {
        let test = "requests::forget_session_makes_the_next_request_read_the_auth_url_from_browse_again";
        if !is_child() {
            let server = Server::start(|req, earlier| match req.route() {
                BROWSE => (200, browse_page(&format!("session{earlier}"))),
                EVALUATOR => (200, answer("series_newest.json")),
                _ => (404, String::new()),
            });
            run_child(test, &server);
            assert_eq!(server.log(), [get(BROWSE), post(EVALUATOR), post(EVALUATOR), get(BROWSE), post(EVALUATOR)]);
            let auths: Vec<String> =
                posts(&server).iter().map(|p| form(&p.body).into_iter().find(|(n, _)| n == "authURL").map(|(_, v)| v).unwrap_or_default()).collect();
            assert_eq!(auths, ["session0", "session0", "session1"]);
            return;
        }

        let before = netflix::fetch_list(83, "yr", 0, 5, &jar()).map(|t| t.len());
        let cached = netflix::fetch_list(83, "yr", 0, 5, &jar()).map(|t| t.len());
        netflix::forget_session();
        let after = netflix::fetch_list(83, "yr", 0, 5, &jar()).map(|t| t.len());

        assert_eq!((before, cached, after), (Ok(5), Ok(5), Ok(5)));
    }

    /// (genre, from, to) of the list a `fetch_list` POST asks for, read from its first path.
    fn requested_range(req: &Req) -> (u64, usize, usize) {
        let path = form(&req.body).into_iter().find(|(n, _)| n == "path").map(|(_, v)| v).unwrap_or_default();
        let path: serde_json::Value = serde_json::from_str(&path).unwrap_or_default();
        let at = |i: usize, key: &str| path[i][key].as_u64().unwrap_or(u64::MAX) as usize;
        (path[1].as_u64().unwrap_or(0), at(3, "from"), at(3, "to"))
    }

    /// A Falcor answer listing `ids` at positions `from..` of `genres/<genre>/yr`, each titled
    /// "T<id>" and a show when the genre is the series genre.
    fn page_answer(genre: u64, from: usize, ids: &[u64]) -> String {
        let mut list = serde_json::Map::new();
        let mut videos = serde_json::Map::new();
        let kind = if genre == netflix::SERIES_GENRE { "show" } else { "movie" };
        for (i, id) in ids.iter().enumerate() {
            list.insert((from + i).to_string(), video_ref(&id.to_string()));
            videos.insert(id.to_string(), json!({ "title": atom(json!(format!("T{id}"))), "summary": atom(json!({ "type": kind })) }));
        }
        list_answer(genre, "yr", serde_json::Value::Object(list), serde_json::Value::Object(videos))
    }

    fn ranges(server: &Server) -> Vec<(u64, usize, usize)> {
        posts(server).iter().map(requested_range).collect()
    }

    #[test]
    fn build_index_reads_each_kind_until_a_short_page_and_keeps_a_title_of_both_kinds_once() {
        let test = "requests::build_index_reads_each_kind_until_a_short_page_and_keeps_a_title_of_both_kinds_once";
        if !is_child() {
            let server = Server::start(|req, _| match req.route() {
                BROWSE => (200, browse_page("auth")),
                EVALUATOR => {
                    let (genre, from, _) = requested_range(req);
                    let ids: Vec<u64> = match (genre, from) {
                        (83, 0) => (1..=200).collect(),
                        (83, 200) => (201..=250).collect(),
                        (34399, 0) => (241..=270).collect(),
                        _ => vec![],
                    };
                    (200, page_answer(genre, from, &ids))
                }
                _ => (404, String::new()),
            });
            run_child(test, &server);
            assert_eq!(ranges(&server), [(83, 0, 199), (83, 200, 399), (34399, 0, 199)]);
            return;
        }
        let progress = std::cell::RefCell::new(Vec::new());
        let abort = std::sync::atomic::AtomicBool::new(false);

        let index = netflix::build_index(&jar(), &abort, &|n| progress.borrow_mut().push(n)).expect("the index");

        assert_eq!(netflix::POOL, 200);
        assert_eq!(ids(&index), (1..=270).collect::<Vec<u64>>());
        let series: Vec<u64> = index.iter().filter(|t| t.kind == Kind::Series).map(|t| t.id).collect();
        assert_eq!(series, (1..=250).collect::<Vec<u64>>(), "241..=250 came first as series and are kept once");
        assert_eq!(index[244].title, "T245");
        assert_eq!(progress.into_inner(), [200, 250, 270]);
    }

    #[test]
    fn build_index_stops_each_kind_at_the_index_limit_when_every_page_is_full() {
        let test = "requests::build_index_stops_each_kind_at_the_index_limit_when_every_page_is_full";
        if !is_child() {
            let server = Server::start(|req, _| match req.route() {
                BROWSE => (200, browse_page("auth")),
                EVALUATOR => {
                    let (genre, from, to) = requested_range(req);
                    let ids: Vec<u64> = (from..=to).map(|i| genre * 1_000_000 + i as u64).collect();
                    (200, page_answer(genre, from, &ids))
                }
                _ => (404, String::new()),
            });
            run_child(test, &server);
            let expected: Vec<(u64, usize, usize)> =
                [83, 34399].into_iter().flat_map(|g| (0..40).map(move |p| (g, p * 200, p * 200 + 199))).collect();
            assert_eq!(ranges(&server), expected);
            return;
        }
        let progress = std::cell::RefCell::new(Vec::new());
        let abort = std::sync::atomic::AtomicBool::new(false);

        let index = netflix::build_index(&jar(), &abort, &|n| progress.borrow_mut().push(n)).expect("the index");

        assert_eq!(netflix::INDEX_LIMIT, 8000);
        assert_eq!(index.len(), 16_000);
        assert_eq!((index[0].id, index[7_999].id, index[8_000].id, index[15_999].id), (83_000_000, 83_007_999, 34_399_000_000, 34_399_007_999));
        let progress = progress.into_inner();
        assert_eq!(progress.len(), 80);
        assert_eq!((progress[0], progress[39], progress[40], progress[79]), (200, 8_000, 8_200, 16_000));
    }

    #[test]
    fn build_index_stops_when_aborted_and_passes_a_failed_page_on() {
        let test = "requests::build_index_stops_when_aborted_and_passes_a_failed_page_on";
        if !is_child() {
            // POSTs: one full series page for the abort case, then a full page and a 404 for
            // the failure case.
            let server = Server::start(|req, earlier| match req.route() {
                BROWSE => (200, browse_page("auth")),
                EVALUATOR if earlier == 2 => (404, String::new()),
                EVALUATOR => {
                    let (genre, from, to) = requested_range(req);
                    let ids: Vec<u64> = (from..=to).map(|i| 7_000_000 + i as u64).collect();
                    (200, page_answer(genre, from, &ids))
                }
                _ => (404, String::new()),
            });
            run_child(test, &server);
            assert_eq!(ranges(&server), [(83, 0, 199), (83, 0, 199), (83, 200, 399)]);
            return;
        }
        use std::sync::atomic::{AtomicBool, Ordering};

        let already = AtomicBool::new(true);
        let before_any = std::cell::RefCell::new(Vec::new());
        let stopped_at_once = netflix::build_index(&jar(), &already, &|n| before_any.borrow_mut().push(n)).map(|i| i.len());

        let during = AtomicBool::new(false);
        let after_first = std::cell::RefCell::new(Vec::new());
        let stopped_later = netflix::build_index(&jar(), &during, &|n| {
            after_first.borrow_mut().push(n);
            during.store(true, Ordering::Relaxed);
        })
        .map(|i| i.len());

        let never = AtomicBool::new(false);
        let failed = netflix::build_index(&jar(), &never, &|_| {}).map(|i| i.len());

        assert_eq!((stopped_at_once, before_any.into_inner()), (Err("stopped".to_string()), vec![]));
        assert_eq!((stopped_later, after_first.into_inner()), (Err("stopped".to_string()), vec![200]));
        assert_eq!(failed, Err("Netflix changed its website and playr cannot read its catalogue any more".to_string()));
    }

    #[test]
    fn fetch_english_takes_at_most_8_candidates_of_each_kind() {
        let test = "requests::fetch_english_takes_at_most_8_candidates_of_each_kind";
        if !is_child() {
            let server = Server::start(|req, _| match req.route() {
                "/cinemeta/catalog/series/top/search=night.json" => {
                    let metas: Vec<serde_json::Value> = (1..=10).map(|n| json!({ "id": format!("tt00010{n:02}"), "name": format!("Night {n}") })).collect();
                    (200, json!({ "metas": metas }).to_string())
                }
                "/cinemeta/catalog/movie/top/search=night.json" => {
                    (200, json!({ "metas": [{ "id": "tt0001009", "name": "Night 9" }, { "id": "tt0001011", "name": "Night 11" }] }).to_string())
                }
                "/sparql" => (200, json!({ "results": { "bindings": [{ "imdb": { "value": "tt0001011" }, "nf": { "value": "81000011" } }] } }).to_string()),
                _ => (404, String::new()),
            });
            run_child(test, &server);
            let sparql = server.requests().into_iter().find(|r| r.route() == "/sparql").expect("a Wikidata request");
            let query = sparql.path.split_once("query=").map(|(_, q)| percent_decode(q)).unwrap_or_default();
            // Series 1001..=1008 (9 and 10 are past the limit), then the films 1009 and 1011.
            let values = (1..=9).map(|n| format!("\"tt00010{n:02}\"")).chain(["\"tt0001011\"".to_string()]).collect::<Vec<_>>().join(" ");
            assert_eq!(query, format!("SELECT ?imdb ?nf WHERE {{ VALUES ?imdb {{ {values} }} ?item wdt:P345 ?imdb ; wdt:P1874 ?nf . }}"));
            return;
        }

        assert_eq!(netflix::fetch_english("night"), Ok(vec![(81000011, "Night 11".to_string())]));
    }

    #[test]
    fn fetch_english_fails_when_cinemeta_does_and_asks_nothing_more() {
        let test = "requests::fetch_english_fails_when_cinemeta_does_and_asks_nothing_more";
        if !is_child() {
            let server = Server::start(|_, _| (500, "down".to_string()));
            run_child(test, &server);
            assert_eq!(server.log(), [get("/cinemeta/catalog/series/top/search=dark%20matter.json")]);
            return;
        }
        let url = format!("{}catalog/series/top/search=dark%20matter.json", std::env::var(netflix::CINEMETA_ENV).unwrap());

        let got = netflix::fetch_english("dark matter");

        // The rest of the message is the HTTP library's wording for the 500.
        let prefix = format!("cannot download {url}: ");
        assert!(got.as_ref().is_err_and(|e| e.starts_with(&prefix) && e.len() > prefix.len()), "{got:?}");
    }

    #[test]
    fn fetch_info_fails_when_the_meta_request_fails_and_finds_nothing_in_an_unreadable_meta() {
        let test = "requests::fetch_info_fails_when_the_meta_request_fails_and_finds_nothing_in_an_unreadable_meta";
        if !is_child() {
            let server = Server::start(|req, _| match req.path.as_str() {
                "/cinemeta/catalog/series/top/search=O%C5%82owiane%20dzieci.json" => (200, answer("cinemeta_search.json")),
                "/cinemeta/catalog/movie/top/search=Lead%20Children.json" => (200, answer("cinemeta_search.json")),
                "/cinemeta/meta/series/tt33322230.json" => (500, "down".to_string()),
                "/cinemeta/meta/movie/tt33322230.json" => (200, "<html>not json</html>".to_string()),
                _ => (404, String::new()),
            });
            run_child(test, &server);
            assert_eq!(
                server.log(),
                [
                    get("/cinemeta/catalog/series/top/search=O%C5%82owiane%20dzieci.json"),
                    get("/cinemeta/meta/series/tt33322230.json"),
                    get("/cinemeta/catalog/movie/top/search=Lead%20Children.json"),
                    get("/cinemeta/meta/movie/tt33322230.json"),
                ]
            );
            return;
        }
        let meta_url = format!("{}meta/series/tt33322230.json", std::env::var(netflix::CINEMETA_ENV).unwrap());

        let failed = netflix::fetch_info(&bare(81707679, "Ołowiane dzieci", 2026, Kind::Series), 1_800_000_111);
        let unreadable = netflix::fetch_info(&bare(70000010, "Lead Children", 2026, Kind::Films), 1_800_000_222);

        let prefix = format!("cannot download {meta_url}: ");
        assert!(failed.as_ref().is_err_and(|e| e.starts_with(&prefix) && e.len() > prefix.len()), "{failed:?}");
        assert_eq!(unreadable, Ok(Info::not_found(1_800_000_222)));
    }
}

mod stale_cookies {
    use super::*;
    use playr::cookies::{self, CookieJar};

    const AT: u64 = 1_800_000_000;

    /// One Netscape cookies.txt line.
    fn line(domain: &str, subdomains: bool, path: &str, secure: bool, expires: u64, name: &str) -> String {
        let flag = |b: bool| if b { "TRUE" } else { "FALSE" };
        format!("{domain}\t{}\t{path}\t{}\t{expires}\t{name}\tv-{name}\n", flag(subdomains), flag(secure))
    }

    fn jar(lines: &[String]) -> CookieJar {
        cookies::parse(&lines.concat()).expect("cookie lines")
    }

    #[test]
    fn only_the_errors_that_ask_for_a_fresh_cookies_file_need_new_cookies() {
        // The first two are the texts auth_url and path_evaluator give when Netflix turns the
        // cookies down; the rest are path_evaluator's and the transport's other errors.
        let cases = [
            ("no authURL on /browse", "Netflix did not accept the cookies (sign in to netflix.com in the browser and choose a fresh cookies file)", true),
            ("401/403 twice", "Netflix refused the request (sign in again in the browser and choose a fresh cookies file)", true),
            ("429", "Netflix asks to wait before browsing again", false),
            ("404", "Netflix changed its website and playr cannot read its catalogue any more", false),
            ("another status", "Netflix answered with error 500", false),
            ("unreachable", "cannot reach Netflix: connection refused", false),
            ("unreadable", UNREADABLE, false),
            ("empty", "", false),
        ];
        let mut bad = Vec::new();
        for (case, error, expected) in cases {
            let actual = netflix::needs_new_cookies(error);
            expect!(bad, actual == expected, "{case}: needs_new_cookies({error:?}) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    #[test]
    fn a_jar_is_current_while_a_netflix_cookie_sent_to_www_netflix_com_has_not_expired() {
        let cases: [(&str, Vec<String>, bool); 15] = [
            ("expires a second after now", vec![line(".netflix.com", true, "/", true, AT + 1, "NetflixId")], true),
            ("expires a year after now", vec![line(".netflix.com", true, "/", false, AT + 365 * 86_400, "SecureNetflixId")], true),
            ("expires right now", vec![line(".netflix.com", true, "/", true, AT, "NetflixId")], false),
            ("expired a second ago", vec![line(".netflix.com", true, "/", true, AT - 1, "NetflixId")], false),
            ("a session cookie", vec![line(".netflix.com", true, "/", true, 0, "nfvdid")], true),
            ("set for www.netflix.com itself", vec![line("www.netflix.com", false, "/", true, AT + 60, "memclid")], true),
            ("for the path /browse", vec![line(".netflix.com", true, "/browse", true, AT + 60, "pathy")], true),
            ("for another path", vec![line(".netflix.com", true, "/account", true, AT + 60, "pathy")], false),
            ("set for another netflix subdomain", vec![line("assets.netflix.com", false, "/", true, AT + 60, "asset")], false),
            ("set for netflix.com without its subdomains", vec![line("netflix.com", false, "/", true, AT + 60, "hostonly")], false),
            ("another site", vec![line(".example.com", true, "/", true, AT + 60, "other")], false),
            ("a look-alike site", vec![line(".notnetflix.com", true, "/", true, AT + 60, "fake")], false),
            (
                "an expired netflix cookie and a current one after it",
                vec![line(".netflix.com", true, "/", true, AT - 10, "NetflixId"), line(".netflix.com", true, "/", true, AT + 10, "SecureNetflixId")],
                true,
            ),
            (
                "an expired netflix cookie and a current one of another site",
                vec![line(".netflix.com", true, "/", true, AT - 10, "NetflixId"), line(".example.com", true, "/", true, AT + 10, "other")],
                false,
            ),
            (
                "only expired netflix cookies",
                vec![line(".netflix.com", true, "/", true, AT - 10, "NetflixId"), line("www.netflix.com", false, "/", true, 1, "memclid")],
                false,
            ),
        ];
        let mut bad = Vec::new();
        for (case, lines, expected) in cases {
            let actual = netflix::has_current_cookies(&jar(&lines), AT);
            expect!(bad, actual == expected, "{case}: has_current_cookies(…, {AT}) = {actual}, expected {expected}");
        }
        finish(bad);
    }

    #[test]
    fn an_empty_jar_is_not_current() {
        assert!(!netflix::has_current_cookies(&CookieJar::default(), AT), "an empty jar counted as current");
    }
}
