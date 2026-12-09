//! Video pages of other sites: `playr::sites` and a `Player` opening a page, without the network.
//!
//! A page is served as `text/html` from 127.0.0.1, yt-dlp is a copy of this test binary (see
//! `act_as_fake_ytdlp`) answering `-J` from a canned script, and the formats it names are the
//! fixture files served with HTTP ranges. Tests that need the fake run in a fresh copy of this
//! binary, because `PLAYR_YTDLP` belongs to the whole process.

mod common;
mod own_ip;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::http::{RadioServer, STATION};
use common::range_http::{Mode, RangeServer};
use common::{finish, fixture_bytes};
use playr::player::{Player, State, Status};
use playr::demux::{Demuxer, SoundOnly};
use playr::media::{MediaInfo, Packet};
use playr::sites::{Format, Page, SOUND_ONLY_ID, has_direct_links, is_html, add_hls, is_pornhub_url, page_by_links, parse_direct_links, parse_page, player_address, player_hls, unplayable_reason};
use playr::youtube::Choice;
use serde_json::{Value, json};

const CHILD: &str = "PLAYR_TEST_CHILD";
const DIR: &str = "PLAYR_TEST_DIR";

fn format(id: &str, height: Option<u32>) -> Format {
    Format { id: id.into(), url: format!("https://cdn.example/{id}.mp4"), ext: Some("mp4".into()), width: None, height, tbr: None, hls: false, audio: None }
}

fn page(formats: Vec<Format>) -> Page {
    Page { site: "TestSite".into(), title: "T".into(), duration: None, headers: vec![], formats, only_unplayable: false }
}

#[test]
fn parse_page_keeps_single_file_and_muxed_hls_formats_with_picture_and_sound() {
    let answer = json!({
        "extractor_key": "TestSite", "extractor": "testsite", "title": "  A test video ", "duration": 1234.5,
        "http_headers": { "Referer": "https://site.example/watch/1", "User-Agent": "TestAgent/1.0", "X-Number": 5 },
        "formats": [
            { "format_id": "hls-720", "url": "https://cdn.example/720.m3u8", "protocol": "m3u8_native", "vcodec": "avc1", "acodec": "mp4a" },
            { "format_id": "v-only", "url": "https://cdn.example/v.mp4", "protocol": "https", "vcodec": "avc1", "acodec": "none" },
            { "format_id": "a-only", "url": "https://cdn.example/a.m4a", "protocol": "https", "vcodec": "none", "acodec": "mp4a" },
            { "url": "https://cdn.example/noid.mp4", "protocol": "https" },
            { "format_id": "relative", "url": "/files/r.mp4", "protocol": "https" },
            { "format_id": "no-protocol", "url": "https://cdn.example/np.mp4" },
            { "format_id": "low", "url": "http://cdn.example/low.mp4", "protocol": "http", "ext": "mp4", "width": 640, "height": 360, "tbr": 600.5 },
            { "format_id": "high", "url": "https://cdn.example/high.mp4", "protocol": "https", "ext": "mp4", "vcodec": "avc1.64001f", "acodec": "mp4a.40.2",
              "width": 0, "height": 720, "tbr": 0 },
        ],
    });

    let parsed = parse_page(&answer.to_string());

    let expected = Page {
        site: "TestSite".into(),
        title: "A test video".into(),
        duration: Some(1234.5),
        headers: vec![("Referer".into(), "https://site.example/watch/1".into()), ("User-Agent".into(), "TestAgent/1.0".into())],
        formats: vec![
            Format { id: "hls-720".into(), url: "https://cdn.example/720.m3u8".into(), ext: None, width: None, height: None, tbr: None, hls: true, audio: None },
            Format { id: "low".into(), url: "http://cdn.example/low.mp4".into(), ext: Some("mp4".into()), width: Some(640), height: Some(360), tbr: Some(600.5), hls: false, audio: None },
            Format { id: "high".into(), url: "https://cdn.example/high.mp4".into(), ext: Some("mp4".into()), width: None, height: Some(720), tbr: None, hls: false, audio: None },
        ],
        only_unplayable: false,
    };
    assert_eq!(parsed, Ok(expected));
}

#[test]
fn parse_page_keeps_hls_formats_one_per_height_preferring_a_single_file_then_the_higher_bitrate() {
    let hls = |id: &str, vcodec: &str, acodec: &str, height: u32, tbr: f64| {
        json!({ "format_id": id, "url": format!("https://cdn.example/{id}.m3u8"), "protocol": "m3u8_native", "ext": "mp4",
                "vcodec": vcodec, "acodec": acodec, "width": height * 16 / 9, "height": height, "tbr": tbr })
    };
    let file = |id: &str, height: u32, tbr: f64| {
        json!({ "format_id": id, "url": format!("https://cdn.example/{id}.mp4"), "protocol": "https", "ext": "mp4",
                "vcodec": "avc1.4d401e", "acodec": "mp4a.40.2", "height": height, "tbr": tbr })
    };
    let sound = |id: &str, abr: Option<f64>, tbr: Option<f64>, url: &str| {
        json!({ "format_id": id, "url": url, "protocol": "m3u8", "vcodec": "none", "acodec": "mp4a.40.2", "abr": abr, "tbr": tbr })
    };
    let answer = json!({ "extractor_key": "TestSite", "title": "Live show", "formats": [
        hls("hls-360", "avc1.4d401e", "mp4a.40.2", 360, 800.0),
        // A single file of the same height replaces the HLS one, even at a lower bitrate.
        file("http-360", 360, 500.0),
        // Picture only: joined with the richest HLS sound.
        hls("hls-720", "avc1.64001f", "none", 720, 2500.0),
        // Same height, both HLS, less bitrate: does not replace hls-720.
        hls("hls-720b", "avc1.64001f", "mp4a.40.2", 720, 1800.0),
        hls("hls-1080a", "avc1.640028", "mp4a.40.2", 1080, 4000.0),
        // Same height, both HLS, more bitrate: replaces hls-1080a.
        hls("hls-1080b", "avc1.640028", "mp4a.40.2", 1080, 5000.0),
        file("http-480", 480, 300.0),
        // An HLS format does not replace a single file of its height.
        hls("hls-480", "avc1.4d401e", "mp4a.40.2", 480, 1200.0),
        hls("hls-vp9", "vp09.00.40.08", "mp4a.40.2", 1440, 9000.0),
        hls("hls-ac3", "avc1.4d401e", "ac-3", 240, 400.0),
        sound("hls-audio-48", Some(48.0), Some(50.0), "https://cdn.example/a48.m3u8"),
        sound("hls-audio-128", Some(128.0), None, "https://cdn.example/a128.m3u8"),
        sound("hls-audio-tbr", None, Some(96.0), "https://cdn.example/a96.m3u8"),
        sound("hls-audio-relative", Some(999.0), None, "/a999.m3u8"),
    ]});

    let parsed = parse_page(&answer.to_string()).map(|p| (p.formats, p.only_unplayable));

    let f = |id: &str, ext: &str, width: Option<u32>, height: u32, tbr: f64, hls: bool, audio: Option<&str>| Format {
        id: id.into(),
        url: format!("https://cdn.example/{id}.{ext}"),
        ext: Some("mp4".into()),
        width,
        height: Some(height),
        tbr: Some(tbr),
        hls,
        audio: audio.map(str::to_string),
    };
    let expected = vec![
        f("http-360", "mp4", None, 360, 500.0, false, None),
        f("hls-720", "m3u8", Some(1280), 720, 2500.0, true, Some("https://cdn.example/a128.m3u8")),
        f("hls-1080b", "m3u8", Some(1920), 1080, 5000.0, true, None),
        f("http-480", "mp4", None, 480, 300.0, false, None),
    ];
    assert_eq!(parsed, Ok((expected, false)));
}

#[test]
fn a_picture_only_hls_format_takes_the_hls_sound_of_the_highest_rate_or_is_dropped_without_one() {
    let video = json!({ "format_id": "v", "url": "https://cdn.example/v.m3u8", "protocol": "m3u8_native", "vcodec": "avc1.64001f", "acodec": "none", "height": 720 });
    // A rate yt-dlp does not know is left out of its answer (it drops null fields from -J).
    let sound = |id: &str, abr: Option<f64>, tbr: Option<f64>, protocol: &str| {
        let mut f = json!({ "format_id": id, "url": format!("https://cdn.example/{id}.m3u8"), "protocol": protocol, "vcodec": "none", "acodec": "mp4a.40.2" });
        if let Some(abr) = abr {
            f["abr"] = json!(abr);
        }
        if let Some(tbr) = tbr {
            f["tbr"] = json!(tbr);
        }
        f
    };
    let cases = [
        ("abr decides", vec![sound("a64", Some(64.0), Some(300.0), "m3u8"), sound("a96", Some(96.0), None, "m3u8")], Some("https://cdn.example/a96.m3u8"), false),
        ("tbr when there is no abr", vec![sound("t200", None, Some(200.0), "m3u8_native"), sound("a150", Some(150.0), None, "m3u8")], Some("https://cdn.example/t200.m3u8"), false),
        ("single-file sound does not count", vec![sound("https-sound", Some(128.0), None, "https")], None, true),
        ("no sound at all", vec![], None, true),
    ];
    let mut bad = Vec::new();
    for (case, sounds, audio, only_unplayable) in cases {
        let formats: Vec<Value> = std::iter::once(video.clone()).chain(sounds).collect();
        let parsed = parse_page(&json!({ "extractor_key": "TestSite", "formats": formats }).to_string());
        let got = parsed.map(|p| (p.formats.iter().map(|f| (f.id.clone(), f.hls, f.audio.clone())).collect::<Vec<_>>(), p.only_unplayable));
        let expected_formats = audio.map(|a| vec![("v".to_string(), true, Some(a.to_string()))]).unwrap_or_default();
        expect!(bad, got == Ok((expected_formats.clone(), only_unplayable)), "{case}: {got:?}");
    }
    finish(bad);
}

#[test]
fn parse_page_names_the_site_and_title_and_tells_an_empty_page_from_an_unplayable_one() {
    let progressive = json!({ "format_id": "f", "url": "https://cdn.example/f.mp4", "protocol": "https" });
    let hls = json!({ "format_id": "h", "url": "https://cdn.example/h.m3u8", "protocol": "m3u8" });
    let cases = [
        ("extractor_key wins", json!({ "extractor_key": "Key", "extractor": "name", "formats": [progressive] }), "Key", "Video", None, 1, false),
        ("blank extractor_key", json!({ "extractor_key": " ", "extractor": "name", "title": "", "formats": [progressive] }), "name", "Video", None, 1, false),
        ("no extractor", json!({ "title": "Clip", "duration": 0, "formats": [progressive] }), "Web", "Clip", None, 1, false),
        ("negative duration", json!({ "duration": -3, "formats": [progressive] }), "Web", "Video", None, 1, false),
        ("only HLS, which plays", json!({ "extractor_key": "Key", "duration": 7, "formats": [hls] }), "Key", "Video", Some(7.0), 1, false),
        ("no formats, the page itself is the stream", json!({ "format_id": "self", "url": "https://cdn.example/s.mp4", "protocol": "https" }), "Web", "Video", None, 1, false),
        ("no formats and no stream", json!({ "extractor": "generic", "title": "Nothing" }), "generic", "Nothing", None, 0, false),
        ("empty formats", json!({ "formats": [] }), "Web", "Video", None, 0, false),
        (
            "only storyboards (mhtml, no picture or sound track)",
            json!({ "extractor_key": "Key", "formats": [
                { "format_id": "sb0", "url": "https://cdn.example/sb0.mhtml", "protocol": "mhtml", "ext": "mhtml", "vcodec": "none", "acodec": "none" },
            ]}),
            "Key", "Video", None, 0, false,
        ),
        (
            "an mhtml stream that claims a picture",
            json!({ "formats": [{ "format_id": "m", "url": "https://cdn.example/m.mhtml", "protocol": "mhtml", "ext": "mhtml", "vcodec": "avc1" }] }),
            "Web", "Video", None, 0, false,
        ),
        (
            "a stream without picture or sound",
            json!({ "formats": [{ "format_id": "x", "url": "https://cdn.example/x.bin", "protocol": "https", "vcodec": "none", "acodec": "none" }] }),
            "Web", "Video", None, 0, false,
        ),
        (
            "a split stream without a format_id",
            json!({ "formats": [{ "url": "https://cdn.example/v.mp4", "protocol": "https", "vcodec": "avc1", "acodec": "none" }] }),
            "Web", "Video", None, 0, false,
        ),
        (
            "a split stream with a format_id",
            json!({ "formats": [{ "format_id": "v", "url": "https://cdn.example/v.mp4", "protocol": "https", "vcodec": "avc1", "acodec": "none" }] }),
            "Web", "Video", None, 0, true,
        ),
    ];
    let mut bad = Vec::new();
    for (case, answer, site, title, duration, count, only_unplayable) in cases {
        match parse_page(&answer.to_string()) {
            Ok(p) => {
                let got = (p.site.as_str(), p.title.as_str(), p.duration, p.formats.len(), p.only_unplayable);
                expect!(bad, got == (site, title, duration, count, only_unplayable), "{case}: {got:?}");
            }
            Err(e) => bad.push(format!("{case}: {e}")),
        }
    }
    finish(bad);
}

#[test]
fn an_unreadable_answer_is_an_error_naming_it() {
    let parsed = parse_page("{\"title\": ");

    let prefix = "yt-dlp sent an unreadable answer (";
    assert!(parsed.as_ref().is_err_and(|e| e.starts_with(prefix) && e.ends_with(')') && e.len() > prefix.len() + 1), "{parsed:?}");
}

#[test]
fn the_reason_a_page_cannot_be_played_depends_on_what_it_offers() {
    let unplayable = Page { only_unplayable: true, ..page(vec![]) };
    let cases = [
        ("playable", page(vec![format("f", None)]), None),
        ("only split streams or undecodable formats", unplayable, Some("TestSite offers this video only as separate picture and sound files or in formats playr cannot decode")),
        ("nothing at all", page(vec![]), Some("the page has no video that yt-dlp can find")),
    ];
    let mut bad = Vec::new();
    for (case, p, expected) in cases {
        let actual = unplayable_reason(&p);
        expect!(bad, actual.as_deref() == expected, "{case}: {actual:?}");
    }
    finish(bad);
}

#[test]
fn the_default_is_the_best_format_up_to_1080p_and_a_pick_falls_back_to_it() {
    let ladder = page(vec![format("240", Some(240)), format("720", Some(720)), format("1080", Some(1080)), format("2160", Some(2160))]);
    let unknown_on_top = page(vec![format("sd", None), format("2160", Some(2160))]);
    let all_tall = page(vec![format("1440", Some(1440)), format("2160", Some(2160))]);
    let cases = [
        ("ladder", &ladder, None, Some("1080")),
        ("unknown height counts as fitting", &unknown_on_top, None, Some("sd")),
        ("all taller than 1080p: the smallest", &all_tall, None, Some("1440")),
        ("no formats", &page(vec![]), None, None),
        ("a pick that exists", &ladder, Some("720"), Some("720")),
        ("a pick taller than the default", &ladder, Some("2160"), Some("2160")),
        ("a pick that does not exist", &ladder, Some("4320"), Some("1080")),
    ];
    let mut bad = Vec::new();
    for (case, p, pick, expected) in cases {
        let actual = match pick {
            None => p.default_format(),
            Some(id) => p.pick(Some(id)),
        };
        expect!(bad, actual.map(|f| f.id.as_str()) == expected, "{case}: {:?}", actual.map(|f| &f.id));
        if pick.is_none() {
            expect!(bad, p.pick(None).map(|f| f.id.as_str()) == expected, "{case}: pick(None) differs from the default");
        }
    }
    finish(bad);
}

#[test]
fn yt_dlp_is_given_the_page_address_upgraded_to_https() {
    let cases = [
        ("http with a query", "http://site.example/v?x=1", "https://site.example/v?x=1"),
        ("the plain-http port is dropped", "http://site.example:80/v", "https://site.example/v"),
        ("another port is kept", "http://site.example:8080/v", "https://site.example:8080/v"),
        ("https as it is", "https://site.example/v", "https://site.example/v"),
        ("loopback as it is", "http://127.0.0.1:8000/watch/1", "http://127.0.0.1:8000/watch/1"),
        ("spaces trimmed", "  http://site.example/v ", "https://site.example/v"),
    ];
    let mut bad = Vec::new();
    for (case, url, expected) in cases {
        let actual = playr::sites::ytdlp_address(url);
        expect!(bad, actual == expected, "{case}: {actual:?}, expected {expected:?}");
    }
    finish(bad);
}

#[test]
fn a_resolved_page_is_reused_for_thirty_minutes() {
    let cases = [
        (Duration::ZERO, true),
        (Duration::from_secs(29 * 60 + 59), true),
        (Duration::from_secs(30 * 60) - Duration::from_millis(1), true),
        (Duration::from_secs(30 * 60), false),
        (Duration::from_secs(3 * 3600), false),
    ];
    let actual: Vec<(Duration, bool)> = cases.iter().map(|&(age, _)| (age, playr::sites::cache_fresh(age))).collect();

    assert_eq!(playr::sites::CACHE_FOR, Duration::from_secs(1800));
    assert_eq!(actual, cases);
}

#[test]
fn a_format_is_labelled_by_its_height_or_else_its_name() {
    assert_eq!((format("hd", Some(720)).label(), format("high", None).label()), ("720p".to_string(), "high".to_string()));
}

#[test]
fn only_html_pages_are_pages() {
    let cases = [
        (Some("text/html"), true),
        (Some("application/xhtml+xml"), true),
        (Some("text/plain"), false),
        (Some("audio/mpeg"), false),
        (Some("video/mp4"), false),
        (None, false),
    ];
    let actual: Vec<(Option<&str>, bool)> = cases.iter().map(|&(m, _)| (m, is_html(m))).collect();

    assert_eq!(actual, cases);
}

#[test]
fn the_sound_of_a_page_is_its_hls_sound_stream_or_else_its_smallest_format() {
    let sized = |id: &str, height: Option<u32>, tbr: Option<f64>| Format { tbr, ..format(id, height) };
    let with_sound = Format { hls: true, audio: Some("https://cdn.example/a128.m3u8".into()), ..sized("hls-720", Some(720), Some(2500.0)) };
    let hls_sound = Format {
        id: "sound".into(),
        url: "https://cdn.example/a128.m3u8".into(),
        ext: None,
        width: None,
        height: None,
        tbr: None,
        hls: true,
        audio: None,
    };
    let cases: Vec<(&str, Vec<Format>, Option<Format>)> = vec![
        ("an HLS sound stream wins over a smaller file", vec![sized("http-240", Some(240), Some(300.0)), with_sound.clone()], Some(hls_sound)),
        (
            "the lowest height",
            vec![sized("720", Some(720), Some(100.0)), sized("240", Some(240), Some(900.0)), sized("480", Some(480), Some(50.0))],
            Some(sized("240", Some(240), Some(900.0))),
        ),
        (
            "of equal heights the lower bitrate",
            vec![sized("360-hi", Some(360), Some(900.0)), sized("360-lo", Some(360), Some(500.0)), sized("720", Some(720), Some(100.0))],
            Some(sized("360-lo", Some(360), Some(500.0))),
        ),
        (
            "an unknown height counts as the tallest",
            vec![sized("unknown", None, Some(100.0)), sized("2160", Some(2160), Some(20_000.0))],
            Some(sized("2160", Some(2160), Some(20_000.0))),
        ),
        (
            "an unknown bitrate counts as the highest",
            vec![sized("360-unknown", Some(360), None), sized("360-700", Some(360), Some(700.0))],
            Some(sized("360-700", Some(360), Some(700.0))),
        ),
        (
            "neither known: the one with a bitrate",
            vec![sized("bare", None, None), sized("rated", None, Some(50.0))],
            Some(sized("rated", None, Some(50.0))),
        ),
        ("a single format", vec![sized("only", Some(480), Some(800.0))], Some(sized("only", Some(480), Some(800.0)))),
        ("no formats", vec![], None),
    ];
    let mut bad = Vec::new();
    for (case, formats, expected) in cases {
        let actual = page(formats).sound_format();
        expect!(bad, actual == expected, "{case}: {actual:?}, expected {expected:?}");
    }
    finish(bad);
    assert_eq!(SOUND_ONLY_ID, "sound");
}

#[test]
fn only_the_two_sites_own_hosts_have_direct_links() {
    let cases = [
        ("https://www.xnxx.com/video-abc/a_title", true),
        ("https://xnxx.com/video-abc", true),
        ("http://www.xvideos.com/video1/a", true),
        ("https://pl.xvideos.com", true),
        ("HTTPS://WWW.XNXX.COM/video-abc", true),
        ("  https://www.xnxx.com/video-abc \n", true),
        ("https://www.xnxx.com:443/video-abc", true),
        ("https://viewer:pw@www.xnxx.com/video-abc", true),
        ("https://www.xnxx.com?x=1", true),
        ("https://notxnxx.com/video-abc", false),
        ("https://not-xvideos.com/video1", false),
        ("https://xnxx.com.evil.org/video-abc", false),
        ("https://xnxx.com@evil.org/video-abc", false),
        ("https://xnxx.community/video-abc", false),
        ("https://www.xnxx.org/video-abc", false),
        ("https://evil.org/https://www.xnxx.com/", false),
        ("https://evil.org?u=www.xnxx.com", false),
        ("https://evil.org#@xnxx.com", false),
        ("https://evil.org/@xnxx.com", false),
        ("https://.com/xnxx.com", false),
        ("www.xnxx.com/video-abc", false),
        ("xnxx.com", false),
        ("https://", false),
        ("", false),
    ];
    let mut bad = Vec::new();
    for (url, expected) in cases {
        expect!(bad, has_direct_links(url) == expected, "has_direct_links({url:?}) = {}", !expected);
    }
    finish(bad);
}

const PAGE: &str = "https://www.xnxx.com/video-abc/a_title";

fn links(html: &str) -> Vec<(Option<u32>, String)> {
    parse_direct_links(html, PAGE).formats.into_iter().map(|f| (f.height, f.url)).collect()
}

#[test]
fn a_pages_direct_links_become_its_formats_worst_first() {
    let html = r#"<html><head><meta property="og:title" content=" A &amp; B &quot;C&quot; it&#039;s ">
        <meta property="og:duration" content="151"></head><body>
        <a href="https://cdn.example/x/video_720p.mp4?e=1&amp;h=abc">high</a>
        <script>setLow('https://cdn.example/y/video_240p.mp4?e=2'); setHigh("https://cdn2.example/video_360p.mp4")</script>"#;
    let expected = |height: u32, url: &str| Format {
        id: format!("{height}p"),
        url: url.into(),
        ext: Some("mp4".into()),
        width: None,
        height: Some(height),
        tbr: None,
        hls: false,
        audio: None,
    };
    assert_eq!(
        parse_direct_links(html, &format!(" {PAGE}\n")),
        Page {
            site: "www.xnxx.com".into(),
            title: "A & B \"C\" it's".into(),
            duration: Some(151.0),
            headers: vec![("Referer".into(), PAGE.into())],
            formats: vec![
                expected(240, "https://cdn.example/y/video_240p.mp4?e=2"),
                expected(360, "https://cdn2.example/video_360p.mp4"),
                expected(720, "https://cdn.example/x/video_720p.mp4?e=1&h=abc"),
            ],
            only_unplayable: false,
        }
    );
}

#[test]
fn only_whole_https_links_to_the_files_count_and_each_height_once() {
    let cases: Vec<(&str, &str, Vec<(Option<u32>, &str)>)> = vec![
        ("nothing", "", vec![]),
        ("no links", "<html><body><video></video></body></html>", vec![]),
        ("http", r#"<a href="http://cdn.example/video_360p.mp4">"#, vec![]),
        ("relative", r#"<a href="/video_360p.mp4">"#, vec![]),
        ("another scheme", r#"<a href="file:///video_360p.mp4">"#, vec![]),
        ("not at the start of the text", r#""see https://cdn.example/video_360p.mp4""#, vec![]),
        ("unquoted", "<a href=https://cdn.example/video_360p.mp4>", vec![]),
        ("no height", r#""https://cdn.example/video_p.mp4""#, vec![]),
        ("height zero", r#""https://cdn.example/video_0p.mp4""#, vec![]),
        ("height below zero", r#""https://cdn.example/video_-360p.mp4""#, vec![]),
        ("height too big", r#""https://cdn.example/video_4294967296p.mp4""#, vec![]),
        ("height in words", r#""https://cdn.example/video_highp.mp4""#, vec![]),
        ("another kind of file", r#""https://cdn.example/video_360p.webm""#, vec![]),
        ("an open quote", r#"x="https://cdn.example/video_360p.mp4"#, vec![(Some(360), "https://cdn.example/video_360p.mp4")]),
        (
            "the same height twice",
            r#""https://one.example/video_360p.mp4" 'https://two.example/video_360p.mp4'"#,
            vec![(Some(360), "https://one.example/video_360p.mp4")],
        ),
        (
            "a letter of more than one byte beside it",
            "ż\"https://cdn.example/ż/video_480p.mp4\"ż",
            vec![(Some(480), "https://cdn.example/ż/video_480p.mp4")],
        ),
    ];
    let mut bad = Vec::new();
    for (case, html, expected) in cases {
        let expected: Vec<(Option<u32>, String)> = expected.into_iter().map(|(h, u)| (h, u.to_string())).collect();
        expect!(bad, links(html) == expected, "{case}: {:?}", links(html));
    }
    finish(bad);
}

/// The thumbnail of a video is named after it.
#[test]
fn a_link_to_something_else_named_after_the_video_is_no_video() {
    assert_eq!(links(r#""https://cdn.example/video_360p.mp4.jpg""#), vec![]);
}

#[test]
fn a_page_without_a_title_or_a_length_still_has_its_links() {
    // (the page's head, the title, the length)
    let cases = [
        ("", "Video", None),
        (r#"<meta property="og:title" content="  ">"#, "Video", None),
        (r#"<meta property="og:title""#, "Video", None),
        (r#"<meta property="og:title" content="Only a title">"#, "Only a title", None),
        (r#"<meta property="og:title" itemprop="name" content="A part between">"#, "A part between", None),
        // Without a content of its own, or with it first, another tag's is not taken for it.
        (r#"<meta property="og:title"><meta property="og:duration" content="77">"#, "Video", Some(77.0)),
        (r#"<meta content="First" property="og:title"><meta name="x" content="88">"#, "Video", None),
        (r#"<meta property="og:duration"><meta name="x" content="99">"#, "Video", None),
        (r#"<meta property="og:title" content="Zażółć ">"#, "Zażółć", None),
        (r#"<meta property="og:duration" content="12.5">"#, "Video", Some(12.5)),
        (r#"<meta property="og:duration" content="0">"#, "Video", None),
        (r#"<meta property="og:duration" content="-3">"#, "Video", None),
        (r#"<meta property="og:duration" content="2 min">"#, "Video", None),
        (r#"<meta property="og:duration" content="NaN">"#, "Video", None),
    ];
    let mut bad = Vec::new();
    for (head, title, duration) in cases {
        let page = parse_direct_links(&format!(r#""https://cdn.example/video_360p.mp4"{head}"#), PAGE);
        expect!(bad, (page.title.as_str(), page.duration, page.formats.len()) == (title, duration, 1), "{head}: {page:?}");
    }
    finish(bad);
}

#[test]
fn a_page_with_links_is_played_by_them_and_the_failure_of_yt_dlp_is_forgotten() {
    let html = r#"<meta property="og:title" content="A test clip"><meta property="og:duration" content="61">
        <a href="https://cdn.invalid/video_360p.mp4?e=1&amp;h=2"><a href="https://cdn.invalid/video_240p.mp4">"#;

    let page = page_by_links("yt-dlp failed".into(), Ok(html.into()), PAGE, &never_asked).expect("the page has links");

    assert_eq!((page.site.as_str(), page.title.as_str(), page.duration), ("www.xnxx.com", "A test clip", Some(61.0)));
    assert_eq!(page.headers, [("Referer".to_string(), PAGE.to_string())]);
    let formats: Vec<(&str, &str)> = page.formats.iter().map(|f| (f.id.as_str(), f.url.as_str())).collect();
    assert_eq!(formats, [("240p", "https://cdn.invalid/video_240p.mp4"), ("360p", "https://cdn.invalid/video_360p.mp4?e=1&h=2")]);
    assert_eq!(unplayable_reason(&page), None);
}

#[test]
fn a_page_without_links_or_not_fetched_fails_as_yt_dlp_did() {
    let cases = [
        ("nothing in it", Ok("")),
        ("a title and no links", Ok(r#"<meta property="og:title" content="A test clip"><video></video>"#)),
        ("only links that do not count", Ok(r#""http://cdn.invalid/video_360p.mp4" "https://cdn.invalid/video_360p.mp4.jpg""#)),
        ("not fetched", Err("cannot download the page")),
        // Were it read as a page, this would have a link.
        ("not fetched, with a link in the error", Err(r#""https://cdn.invalid/video_360p.mp4""#)),
        ("not fetched, with a player in the error", Err(PLAYER)),
    ];
    let mut bad = Vec::new();
    for (case, html) in cases {
        let html = html.map(str::to_string).map_err(str::to_string);
        let actual = page_by_links("[generic] refused by the test".into(), html, PAGE, &never_asked);
        expect!(bad, actual == Err("[generic] refused by the test".to_string()), "{case}: {actual:?}");
    }
    finish(bad);
}

/// For [`page_by_links`] of a page whose player has no address.
fn never_asked(address: &str) -> Result<String, String> {
    panic!("asked for {address}")
}

/// What of a page's script sets up its player.
const PLAYER: &str = "html5player.setEncodedIdVideo('ab12CD'); html5player.setIdCDN('7'); html5player.setIdCdnHLS('31');";
const PLAYER_ADDRESS: &str = "https://www.xnxx.com/html5player/getvideo/ab12CD/31";
const LIST: &str = "https://hls.invalid/a/b/list.m3u8?sig=x&t=1";

fn player_answer() -> String {
    json!({ "hls": LIST, "mp4_low": "https://cdn.invalid/other.mp4" }).to_string()
}

#[test]
fn the_players_address_is_made_of_the_videos_id_and_its_cdn() {
    let id = "html5player.setEncodedIdVideo('ab12CD');";
    let with = |rest: &str| format!("<script>{id} {rest}</script>");
    let at = |cdn: &str| Some(format!("https://www.xnxx.com/html5player/getvideo/ab12CD/{cdn}"));
    let mut cases: Vec<(String, Option<String>)> = vec![
        (PLAYER.into(), at("31")),
        (with("html5player.setIdCdnHLS('31');"), at("31")),
        (with("html5player.setIdCDN('7');"), at("7")),
        (with("html5player.setIdCdnHLS(''); html5player.setIdCDN('7');"), at("7")),
        (with("html5player.setIdCdnHLS('../8'); html5player.setIdCDN('7');"), at("7")),
        (with(""), None),
        (with("html5player.setIdCDN(7);"), None),
        (with("otherplayer.setIdCDN('7');"), None),
        ("html5player.setIdCDN('7');".into(), None),
        (String::new(), None),
        ("html5player.setEncodedIdVideo('".into(), None),
    ];
    for cdn in ["", " 7", "-7", "7/8", "7.8", "../7", "7?x", "7#x", "7%2f", "x", "\"7\"", "٧", "7\n"] {
        cases.push((with(&format!("html5player.setIdCDN('{cdn}');")), None));
    }
    for id in ["", " ab", "a/b", "../ab", "..", "a.b", "a\"b", "a?b", "a#b", "a%2fb", "a_b", "a\\b", "ąb", "a b", "a\nb"] {
        cases.push((format!("html5player.setEncodedIdVideo('{id}'); html5player.setIdCDN('7');"), None));
    }
    let mut bad = Vec::new();
    for (html, expected) in cases {
        let actual = player_address(&html, PAGE);
        expect!(bad, actual == expected, "{html:?}: {actual:?}, expected {expected:?}");
    }
    finish(bad);
}

#[test]
fn the_players_address_is_on_the_pages_own_host_and_https() {
    let mut bad = Vec::new();
    for (url, host) in [
        ("https://www.xnxx.com/video-abc/a", Some("www.xnxx.com")),
        ("http://www.xvideos.com/video1/a", Some("www.xvideos.com")),
        ("HTTPS://WWW.XNXX.COM/video-abc", Some("www.xnxx.com")),
        ("  https://xnxx.com/v \n", Some("xnxx.com")),
        ("https://viewer:pw@www.xnxx.com/v", Some("www.xnxx.com")),
        ("https://www.xnxx.com:443/v", Some("www.xnxx.com")),
        ("https://www.xnxx.com?x=/evil.invalid/", Some("www.xnxx.com")),
        ("www.xnxx.com/v", None),
    ] {
        let expected = host.map(|h| format!("https://{h}/html5player/getvideo/ab12CD/31"));
        // Names are the same in capitals.
        let actual = player_address(PLAYER, url).map(|a| a.replace("WWW.XNXX.COM", "www.xnxx.com"));
        expect!(bad, actual == expected, "{url:?}: {actual:?}, expected {expected:?}");
    }
    finish(bad);
}

#[test]
fn the_players_answer_names_an_https_playlist_or_none() {
    let list = Some("https://hls.invalid/list.m3u8?a=1&b=2".to_string());
    let cases = [
        (r#"{"hls":"https:\/\/hls.invalid\/list.m3u8?a=1&b=2"}"#, list.clone()),
        (r#"{"mp4":"https://x.invalid/a.mp4","hls":" https://hls.invalid/list.m3u8?a=1&b=2 "}"#, list),
        (r#"{"hls":"http://hls.invalid/list.m3u8"}"#, None),
        (r#"{"hls":"file:///list.m3u8"}"#, None),
        (r#"{"hls":"/list.m3u8"}"#, None),
        (r#"{"hls":"//hls.invalid/list.m3u8"}"#, None),
        (r#"{"hls":""}"#, None),
        (r#"{"hls":"  "}"#, None),
        (r#"{"hls":null}"#, None),
        (r#"{"hls":7}"#, None),
        (r#"{"hls":["https://hls.invalid/list.m3u8"]}"#, None),
        (r#"{"HLS":"https://hls.invalid/list.m3u8"}"#, None),
        ("{}", None),
        ("[]", None),
        ("null", None),
        ("", None),
        (r#"{"hls":"https://hls.invalid/list.m3u8""#, None),
        ("<html>https://hls.invalid/list.m3u8</html>", None),
    ];
    let mut bad = Vec::new();
    for (json, expected) in cases {
        let actual = player_hls(json);
        expect!(bad, actual == expected, "{json}: {actual:?}");
    }
    finish(bad);
}

fn direct(height: u32) -> Format {
    format(&format!("{height}p"), Some(height))
}

/// A master playlist of `(attributes, address)`, after `media` lines.
fn master(media: &str, variants: &[(&str, &str)]) -> String {
    let lines: String = variants.iter().map(|(a, uri)| format!("#EXT-X-STREAM-INF:{a}\n{uri}\n")).collect();
    format!("#EXTM3U\n{media}{lines}")
}

/// (height, address, kilobits a second, HLS, its sound) of the formats with the playlist added.
fn with_hls(mut formats: Vec<Format>, playlist: &str) -> Vec<(Option<u32>, String, Option<f64>, bool, Option<String>)> {
    add_hls(&mut formats, playlist, LIST);
    formats.into_iter().map(|f| (f.height, f.url, f.tbr, f.hls, f.audio)).collect()
}

fn hls_at(height: u32, url: &str, kbps: f64) -> (Option<u32>, String, Option<f64>, bool, Option<String>) {
    (Some(height), url.to_string(), Some(kbps), true, None)
}

fn file_at(height: u32) -> (Option<u32>, String, Option<f64>, bool, Option<String>) {
    (Some(height), format!("https://cdn.example/{height}p.mp4"), None, false, None)
}

#[test]
fn the_playlists_qualities_join_the_files_and_the_best_up_to_1080_is_the_default() {
    let playlist = master("", &[
        ("BANDWIDTH=1400000,RESOLUTION=854x480", "hls-480p.m3u8"),
        ("BANDWIDTH=2600000,RESOLUTION=1280x720", "/top/hls-720p.m3u8?q=1"),
        ("BANDWIDTH=5200000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\"", "https://other.invalid/1080.m3u8"),
        ("BANDWIDTH=800000,RESOLUTION=640x360", "hls-360p.m3u8"),
        ("BANDWIDTH=500000,RESOLUTION=444x250", "hls-250p.m3u8"),
        ("BANDWIDTH=9900000,RESOLUTION=2560x1440", "hls-1440p.m3u8"),
    ]);
    let mut formats = vec![direct(240), direct(360)];

    add_hls(&mut formats, &playlist, LIST);

    let expected = |id: &str, url: &str, width: u32, height: u32, kbps: f64| Format {
        id: id.into(),
        url: url.into(),
        ext: Some("mp4".into()),
        width: Some(width),
        height: Some(height),
        tbr: Some(kbps),
        hls: true,
        audio: None,
    };
    assert_eq!(
        formats,
        [
            direct(240),
            expected("250p", "https://hls.invalid/a/b/hls-250p.m3u8", 444, 250, 500.0),
            direct(360),
            expected("480p", "https://hls.invalid/a/b/hls-480p.m3u8", 854, 480, 1400.0),
            expected("720p", "https://hls.invalid/top/hls-720p.m3u8?q=1", 1280, 720, 2600.0),
            expected("1080p", "https://other.invalid/1080.m3u8", 1920, 1080, 5200.0),
            expected("1440p", "https://hls.invalid/a/b/hls-1440p.m3u8", 2560, 1440, 9900.0),
        ]
    );
    assert_eq!(page(formats).default_format().map(|f| f.id.as_str()), Some("1080p"));
}

#[test]
fn of_the_playlists_entries_only_playable_https_ones_of_a_height_count_the_best_of_each() {
    let at = |name: &str| format!("https://hls.invalid/a/b/{name}");
    let sound = "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"s\",NAME=\"x\",DEFAULT=YES,URI=\"sound.m3u8\"\n";
    let plain_sound = "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"s\",NAME=\"x\",DEFAULT=YES,URI=\"http://hls.invalid/sound.m3u8\"\n";
    let sound_inside = "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"s\",NAME=\"x\",DEFAULT=YES\n";
    let v480 = "BANDWIDTH=1400000,RESOLUTION=854x480";
    let v480_sound = "BANDWIDTH=1400000,RESOLUTION=854x480,AUDIO=\"s\"";
    let better = "BANDWIDTH=1500000,RESOLUTION=854x480";
    let cases = [
        ("two of one height, the better last", master("", &[(v480, "a.m3u8"), (better, "b.m3u8")]), vec![hls_at(480, &at("b.m3u8"), 1500.0)]),
        ("two of one height, the better first", master("", &[(better, "b.m3u8"), (v480, "a.m3u8")]), vec![hls_at(480, &at("b.m3u8"), 1500.0)]),
        ("no resolution", master("", &[("BANDWIDTH=1400000", "a.m3u8")]), vec![]),
        ("a broken resolution", master("", &[("BANDWIDTH=1400000,RESOLUTION=854", "a.m3u8")]), vec![]),
        ("a codec playr cannot decode", master("", &[("BANDWIDTH=1400000,RESOLUTION=854x480,CODECS=\"av01.0.04M.08\"", "a.m3u8")]), vec![]),
        (
            "the better of one height cannot be decoded",
            master("", &[("BANDWIDTH=1500000,RESOLUTION=854x480,CODECS=\"vp09.00.30.08\"", "b.m3u8"), (v480, "a.m3u8")]),
            vec![hls_at(480, &at("a.m3u8"), 1400.0)],
        ),
        ("http", master("", &[(v480, "http://hls.invalid/a.m3u8")]), vec![]),
        ("the better of one height is http", master("", &[(better, "http://hls.invalid/b.m3u8"), (v480, "a.m3u8")]), vec![hls_at(480, &at("a.m3u8"), 1400.0)]),
        (
            "sound apart",
            master(sound, &[(v480_sound, "a.m3u8")]),
            vec![(Some(480), at("a.m3u8"), Some(1400.0), true, Some(at("sound.m3u8")))],
        ),
        ("sound apart over http", master(plain_sound, &[(v480_sound, "a.m3u8")]), vec![]),
        ("sound apart that is inside after all", master(sound_inside, &[(v480_sound, "a.m3u8")]), vec![hls_at(480, &at("a.m3u8"), 1400.0)]),
        ("no bandwidth", master("", &[("RESOLUTION=854x480", "a.m3u8")]), vec![(Some(480), at("a.m3u8"), None, true, None)]),
    ];
    let mut bad = Vec::new();
    for (case, playlist, expected) in cases {
        let mut all = vec![file_at(240)];
        all.extend(expected);
        let actual = with_hls(vec![direct(240)], &playlist);
        expect!(bad, actual == all, "{case}: {actual:?}\n    expected {all:?}");
    }
    finish(bad);
}

#[test]
fn a_height_of_nothing_is_no_quality() {
    assert_eq!(with_hls(vec![], &master("", &[("BANDWIDTH=1400000,RESOLUTION=0x0", "a.m3u8")])), []);
}

#[test]
fn what_is_no_list_of_qualities_changes_nothing() {
    let media = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg0.ts\n#EXT-X-ENDLIST\n";
    let mut bad = Vec::new();
    for text in [media, "", "#EXTM3U\n", "<html></html>", "{\"hls\":\"x\"}", "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=854x480\n"] {
        let actual = with_hls(vec![direct(240), direct(360)], text);
        expect!(bad, actual == [file_at(240), file_at(360)], "{text:?}: {actual:?}");
    }
    finish(bad);
}

/// Runs [`page_by_links`] with `answers` for the addresses asked: the heights found with whether
/// they are HLS, and the addresses in order.
fn by_links(html: &str, answers: &[(&str, Result<String, &str>)]) -> (Result<Vec<(Option<u32>, bool)>, String>, Vec<String>) {
    let asked = std::cell::RefCell::new(Vec::new());
    let get = |address: &str| {
        asked.borrow_mut().push(address.to_string());
        answers.iter().find(|(a, _)| *a == address).map_or(Err("no such address".to_string()), |(_, r)| r.clone().map_err(str::to_string))
    };
    let page = page_by_links("yt-dlp failed".into(), Ok(html.into()), PAGE, &get);
    (page.map(|p| p.formats.iter().map(|f| (f.height, f.hls)).collect()), asked.into_inner())
}

#[test]
fn the_player_and_then_its_playlist_are_asked_and_any_failure_keeps_the_links() {
    let links = r#"<a href="https://cdn.invalid/video_360p.mp4"><a href="https://cdn.invalid/video_240p.mp4">"#;
    let playlist = master("", &[("BANDWIDTH=2,RESOLUTION=1280x720", "720.m3u8"), ("BANDWIDTH=1,RESOLUTION=640x360", "360.m3u8")]);
    let (both, player_only) = (vec![PLAYER_ADDRESS, LIST], vec![PLAYER_ADDRESS]);
    type Found = Vec<(Option<u32>, bool)>;
    let (small, hls): (Found, Found) = (vec![(Some(240), false), (Some(360), false)], vec![(Some(360), true), (Some(720), true)]);
    let all: Found = vec![(Some(240), false), (Some(360), false), (Some(720), true)];
    // (what, the answers, the addresses asked, what is found beside the links, what without them)
    let cases = [
        ("all well", vec![(PLAYER_ADDRESS, Ok(player_answer())), (LIST, Ok(playlist.clone()))], &both, &all, Some(&hls)),
        ("the player is not reached", vec![(PLAYER_ADDRESS, Err("refused")), (LIST, Ok(playlist.clone()))], &player_only, &small, None),
        ("the player answers nonsense", vec![(PLAYER_ADDRESS, Ok("<html>".into())), (LIST, Ok(playlist.clone()))], &player_only, &small, None),
        ("the player names an http playlist", vec![(PLAYER_ADDRESS, Ok(r#"{"hls":"http://hls.invalid/l.m3u8"}"#.into()))], &player_only, &small, None),
        ("the playlist is not reached", vec![(PLAYER_ADDRESS, Ok(player_answer())), (LIST, Err("refused"))], &both, &small, None),
        ("the playlist is nonsense", vec![(PLAYER_ADDRESS, Ok(player_answer())), (LIST, Ok("<html>".into()))], &both, &small, None),
        ("the playlist has nothing playable", vec![(PLAYER_ADDRESS, Ok(player_answer())), (LIST, Ok(master("", &[("BANDWIDTH=1", "a.m3u8")])))], &both, &small, None),
    ];
    let mut bad = Vec::new();
    for (case, answers, addresses, beside_links, without) in cases {
        let found = by_links(&format!("{links}{PLAYER}"), &answers);
        expect!(bad, found.0.as_ref() == Ok(beside_links) && found.1 == *addresses, "{case}, with links: {found:?}");
        let found = by_links(PLAYER, &answers);
        let expected = without.cloned().ok_or("yt-dlp failed".to_string());
        expect!(bad, found.0 == expected && found.1 == *addresses, "{case}, without links: {found:?}");
    }
    let found = by_links(links, &[]);
    expect!(bad, found.0 == Ok(small) && found.1.is_empty(), "no player: {found:?}");
    finish(bad);
}

#[test]
fn an_endless_length_is_no_length() {
    let mut bad = Vec::new();
    for length in ["inf", "infinity", "1e999"] {
        let duration = parse_direct_links(&format!(r#"<meta property="og:duration" content="{length}">"#), PAGE).duration;
        expect!(bad, duration.is_none(), "{length}: {duration:?}");
    }
    finish(bad);
}

#[test]
fn pornhub_addresses_are_told_apart_from_look_alikes() {
    let cases = [
        ("https://www.pornhub.com/view_video.php?viewkey=ph5f3a", true),
        ("http://pornhub.com/view_video.php?viewkey=1", true),
        ("https://pl.pornhub.com/view_video.php?viewkey=2", true),
        ("https://de.pornhub.org/view_video.php?viewkey=3", true),
        ("https://pornhub.org/v", true),
        ("HTTPS://WWW.PORNHUB.COM/view_video.php?viewkey=4", true),
        ("https://www.PornHub.Com/v", true),
        ("https://www.pornhub.com:443/v", true),
        ("https://viewer@www.pornhub.com/v", true),
        ("  https://www.pornhub.com/v  ", true),
        ("https://notpornhub.com/v", false),
        ("https://pornhub.com.evil.example/v", false),
        ("https://pornhub.community/v", false),
        ("https://www.pornhub.net/v", false),
        ("https://pornhub.com@evil.example/v", false),
        ("https://evil.example/?u=https://www.pornhub.com/v", false),
        ("ftp://www.pornhub.com/v", false),
        ("pornhub.com/view_video.php?viewkey=5", false),
        ("www.pornhub.com", false),
        ("C:\\Videos\\pornhub.com\\clip.mp4", false),
        ("/home/user/pornhub.com.mp4", false),
        ("https://www.xnxx.com/video-abc/clip", false),
        ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", false),
        ("", false),
        ("   ", false),
    ];
    let actual: Vec<(&str, bool)> = cases.iter().map(|&(url, _)| (url, is_pornhub_url(url))).collect();

    assert_eq!(actual, cases);
}

fn h264_aac_info() -> MediaInfo {
    common::demux_file("h264_aac.mp4").info
}

/// Without its picture: (pts, bytes, skip, limit) of each audio packet, and how many video packets came out.
fn sound_packets(demux: &mut dyn Demuxer) -> (Vec<(f64, Vec<u8>, u32, Option<u32>)>, usize) {
    let d = common::drain(demux).0;
    let audio = d.audio.iter().zip(&d.audio_trim).map(|((pts, p), (skip, limit))| (*pts, p.data.to_vec(), *skip, *limit)).collect();
    (audio, d.video.len())
}

/// `Ok` when both lists hold the same packets in the same order, else where they part (the
/// packets themselves are too long to print whole).
fn same_packets(actual: &[(f64, Vec<u8>, u32, Option<u32>)], expected: &[(f64, Vec<u8>, u32, Option<u32>)]) -> Result<(), String> {
    match actual.iter().zip(expected).position(|(a, e)| a != e) {
        Some(n) => Err(format!("packet {n} differs: pts {} vs {}, {} vs {} bytes", actual[n].0, expected[n].0, actual[n].1.len(), expected[n].1.len())),
        None if actual.len() != expected.len() => Err(format!("{} packets, expected {}", actual.len(), expected.len())),
        None => Ok(()),
    }
}

#[test]
fn sound_only_hides_the_picture_track_and_hands_out_every_audio_packet_and_no_video_packet() {
    let path = common::fixture("h264_aac.mp4");
    let reference = common::demux_file("h264_aac.mp4");
    let mut sound = SoundOnly::new(playr::demux::open_path(&path).unwrap());

    let info = format!("{:?}", sound.info());
    let (audio, video_packets) = sound_packets(&mut sound);

    let expected_audio: Vec<_> =
        reference.audio.iter().zip(&reference.audio_trim).map(|((pts, p), (skip, limit))| (*pts, p.data.to_vec(), *skip, *limit)).collect();
    assert!(!reference.video.is_empty() && !expected_audio.is_empty(), "the fixture must hold both: nothing would be dropped");
    assert_eq!(info, format!("{:?}", MediaInfo { video: None, ..reference.info }));
    assert_eq!((video_packets, same_packets(&audio, &expected_audio)), (0, Ok(())));
}

#[test]
fn sound_only_seeks_where_the_inner_demuxer_seeks_and_plays_on_from_there() {
    let path = common::fixture("h264_aac.mp4");
    let mut inner = playr::demux::open_path(&path).unwrap();
    let mut sound = SoundOnly::new(playr::demux::open_path(&path).unwrap());

    let inner_landed = inner.seek(1.3);
    let sound_landed = sound.seek(1.3);
    let after_inner = sound_packets(inner.as_mut()).0;
    let (after_sound, video_packets) = sound_packets(&mut sound);

    assert_eq!(sound_landed, inner_landed);
    assert!(after_inner.first().is_some_and(|p| p.0 > 1.0), "the seek moved nothing: {:?}", after_inner.first().map(|p| p.0));
    assert_eq!((video_packets, same_packets(&after_sound, &after_inner)), (0, Ok(())));
}

/// Hands out its script of packets; logs where it was asked to seek.
struct Scripted {
    info: MediaInfo,
    script: std::collections::VecDeque<Result<Option<Packet>, String>>,
    seeks: Arc<Mutex<Vec<f64>>>,
    seek_answer: Result<f64, String>,
    unencrypted: bool,
}

impl Demuxer for Scripted {
    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn next_packet(&mut self) -> Result<Option<Packet>, String> {
        self.script.pop_front().unwrap_or(Ok(None))
    }

    fn seek(&mut self, secs: f64) -> Result<f64, String> {
        self.seeks.lock().unwrap().push(secs);
        self.seek_answer.clone()
    }

    fn unencrypted(&self) -> bool {
        self.unencrypted
    }
}

fn scripted(script: Vec<Result<Option<Packet>, String>>, seek_answer: Result<f64, String>, unencrypted: bool) -> (SoundOnly, Arc<Mutex<Vec<f64>>>) {
    let seeks = Arc::new(Mutex::new(Vec::new()));
    let inner = Scripted { info: h264_aac_info(), script: script.into(), seeks: seeks.clone(), seek_answer, unencrypted };
    (SoundOnly::new(Box::new(inner)), seeks)
}

fn picture(pts: f64) -> Result<Option<Packet>, String> {
    Ok(Some(Packet::Video { pts, data: vec![0x65, 0x88].into_boxed_slice() }))
}

#[test]
fn sound_only_passes_on_read_errors_the_end_seek_answers_and_the_unencrypted_flag() {
    let (mut failing, _) = scripted(vec![picture(0.0), picture(0.04), Err("segment 3 could not be fetched".into())], Ok(0.0), false);
    let (mut ending, _) = scripted(vec![picture(0.0), picture(0.04)], Ok(0.0), false);
    let (mut seeking, seeks) = scripted(vec![], Ok(7.25), true);
    let (mut refusing, _) = scripted(vec![], Err("cannot seek in a live stream".into()), false);

    let read_error = failing.next_packet().map(|p| p.is_some());
    let end = ending.next_packet().map(|p| p.is_some());
    let landed = seeking.seek(7.5);
    let refused = refusing.seek(2.5);

    assert_eq!(read_error, Err("segment 3 could not be fetched".to_string()));
    assert_eq!(end, Ok(false));
    assert_eq!((landed, seeks.lock().unwrap().clone()), (Ok(7.25), vec![7.5]));
    assert_eq!(refused, Err("cannot seek in a live stream".to_string()));
    assert_eq!((seeking.unencrypted(), refusing.unencrypted()), (true, false));
}

fn fresh_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("playr-sites").join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

fn run_child(test: &str, env: Vec<(&str, OsString)>) {
    let out = Command::new(std::env::current_exe().expect("test binary"))
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env_remove("PLAYR_YTDLP")
        .envs(env)
        .output()
        .expect("start the child test");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{test} failed in the child process:\n{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok. 1 passed"), "{test} did not run in the child process:\n{stdout}");
}

fn test_dir() -> PathBuf {
    PathBuf::from(std::env::var_os(DIR).expect("PLAYR_TEST_DIR"))
}

/// A private data folder, a `PATH` without JavaScript runtimes, and a fake yt-dlp answering
/// `-J` for each page in `pages` (`{url: answer}`) and failing for any other.
#[cfg(any(windows, target_os = "linux"))]
fn fake_env(dir: &Path, pages: &Value) -> Vec<(&'static str, OsString)> {
    let fake = dir.join("fake");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&fake).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let exe = fake.join(if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" });
    std::fs::copy(std::env::current_exe().unwrap(), &exe).expect("copy the test binary");
    std::fs::write(fake.join("fake.json"), json!({ "pages": pages }).to_string()).unwrap();
    let data = dir.join("appdata");
    vec![
        (DIR, dir.as_os_str().to_owned()),
        ("LOCALAPPDATA", data.as_os_str().to_owned()),
        ("XDG_DATA_HOME", data.into_os_string()),
        ("PATH", bin.into_os_string()),
        ("PLAYR_YTDLP", exe.into_os_string()),
    ]
}

#[cfg(windows)]
#[used]
#[unsafe(link_section = ".CRT$XCU")]
static FAKE_YTDLP_HOOK: extern "C" fn() = act_as_fake_ytdlp;

#[cfg(target_os = "linux")]
#[used]
#[unsafe(link_section = ".init_array")]
static FAKE_YTDLP_HOOK: extern "C" fn() = act_as_fake_ytdlp;

/// Runs before the test harness: a copy named yt-dlp with a `fake.json` beside it logs its
/// arguments to `calls.log`, answers as yt-dlp and exits.
#[cfg(any(windows, target_os = "linux"))]
extern "C" fn act_as_fake_ytdlp() {
    let Ok(exe) = std::env::current_exe() else { return };
    if exe.file_stem().and_then(|s| s.to_str()) != Some("yt-dlp") {
        return;
    }
    let dir = exe.parent().expect("folder").to_path_buf();
    let Ok(script) = std::fs::read_to_string(dir.join("fake.json")) else { return };
    let script: Value = serde_json::from_str(&script).expect("fake.json");
    let args = common::ytdlp_request();
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("calls.log")).unwrap();
    writeln!(log, "{}", args.join(" ")).unwrap();
    let last = args.last().cloned().unwrap_or_default();
    match script["pages"].get(&last) {
        Some(answer) => {
            println!("{answer}");
            std::process::exit(0);
        }
        None => {
            eprintln!("ERROR: [generic] Unsupported URL: {last}");
            std::process::exit(1);
        }
    }
}

fn calls() -> Vec<String> {
    std::fs::read_to_string(test_dir().join("fake").join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn page_call(url: &str) -> String {
    // Every yt-dlp call first switches to the system's certificate store.
    format!("--compat-options no-certifi -J --no-playlist --no-warnings --no-progress -- {url}")
}

/// Serves an HTML page for any path, as a video site does.
struct HtmlServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

impl HtmlServer {
    fn start() -> Self {
        let listener = {
            let _ports = common::http::PORTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            TcpListener::bind("127.0.0.1:0").expect("bind the page server")
        };
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { continue };
                let seen = seen.clone();
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                        head.push(byte[0]);
                    }
                    let path = String::from_utf8_lossy(&head).split(' ').nth(1).unwrap_or("").to_string();
                    seen.lock().unwrap().push(path);
                    let body = b"<!doctype html><html><head><title>A test video</title></head><body><video></video></body></html>";
                    let head = format!("HTTP/1.0 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = conn.write_all(head.as_bytes());
                    let _ = conn.write_all(body);
                });
            }
        });
        Self { addr, requests }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

fn wait_for(player: &Player, what: &str, mut done: impl FnMut(&Status) -> bool) -> Status {
    let started = Instant::now();
    loop {
        let status = player.shared.status();
        if done(&status) {
            return status;
        }
        assert!(started.elapsed() < Duration::from_secs(40), "timed out waiting for {what}: {status:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn reopen(player: &Player, open: impl FnOnce()) -> Status {
    player.stop();
    wait_for(player, "idle", |s| s.state == State::Idle);
    open();
    wait_for(player, "loading to finish", |s| !matches!(s.state, State::Idle | State::Loading))
}

/// (state, title, info, chosen picture format, notes)
fn seen(s: &Status) -> (State, String, String, Option<String>, Vec<String>) {
    (s.state, s.title.clone(), s.info.clone(), s.choice.video.clone(), s.notes.clone())
}

#[test]
#[cfg(any(windows, target_os = "linux"))]
fn a_video_page_plays_its_best_single_file_format_with_the_sites_headers_and_reopens_at_another_quality() {
    let test = "a_video_page_plays_its_best_single_file_format_with_the_sites_headers_and_reopens_at_another_quality";
    if !is_child() {
        let dir = fresh_dir("page_plays");
        let media = RangeServer::start(vec![
            ("/low.mp4", Mode::Ranged, fixture_bytes("h264_longgop_aac.mp4")),
            ("/mid.mp4", Mode::Ranged, fixture_bytes("h264_aac.mp4")),
        ]);
        let pages = HtmlServer::start();
        let page_url = pages.url("/watch/123");
        let answer = json!({
            "extractor_key": "TestSite", "title": "A test video", "duration": 2.0,
            "http_headers": { "Referer": "https://site.example/watch/123", "User-Agent": "TestAgent/1.0" },
            "formats": [
                { "format_id": "low", "url": media.url("/low.mp4"), "protocol": "http", "ext": "mp4", "height": 120 },
                { "format_id": "mid", "url": media.url("/mid.mp4"), "protocol": "http", "ext": "mp4", "height": 240 },
                { "format_id": "huge", "url": media.url("/huge.mp4"), "protocol": "http", "ext": "mp4", "height": 2160 },
            ],
        });
        let mut env = fake_env(&dir, &json!({ page_url.clone(): answer }));
        env.push(("PLAYR_TEST_PAGE", OsString::from(&page_url)));
        run_child(test, env);
        let mid: Vec<_> = media.requests().into_iter().filter(|r| r.path == "/mid.mp4").collect();
        assert!(!mid.is_empty(), "the default format was never fetched");
        let headers: Vec<(Option<&str>, Option<&str>)> = mid.iter().map(|r| (r.header("referer"), r.header("user-agent"))).collect();
        assert!(
            headers.iter().all(|h| *h == (Some("https://site.example/watch/123"), Some("TestAgent/1.0"))),
            "the site's headers were not sent with every range request: {headers:?}"
        );
        assert!(mid.iter().all(|r| r.header("range").is_some()), "a request for the video was not a range request");
        assert!(!media.requests().iter().any(|r| r.path == "/huge.mp4"), "the 2160p format was fetched");
        let page_requests = pages.requests.lock().unwrap().clone();
        assert!(!page_requests.is_empty() && page_requests.iter().all(|p| p == "/watch/123"), "{page_requests:?}");
        return;
    }
    let page_url = std::env::var("PLAYR_TEST_PAGE").unwrap();
    let station = RadioServer::start(fixture_bytes("radio.mp3"));
    let player = Player::new(Box::new(|| {}));
    player.shared.audio.set_volume(0.0);

    let radio = reopen(&player, || player.open(station.url("/stream")));
    let calls_after_radio = calls();
    let first = reopen(&player, || player.open(page_url.clone()));
    let low = reopen(&player, || player.open_youtube_at(page_url.clone(), None, Choice { video: Some("low".into()), audio: None }));
    let again = reopen(&player, || player.open(page_url.clone()));
    player.stop();

    assert_eq!((radio.state, radio.title.as_str(), radio.page.is_none()), (State::Playing, STATION, true));
    assert_eq!(calls_after_radio, Vec::<String>::new(), "a radio stream was taken for a page");
    let expected = |info: &str, id: &str| (State::Playing, "A test video".to_string(), info.to_string(), Some(id.to_string()), vec![]);
    let mid = format!("TestSite · H.264 320×240{}", common::gpu_mark_of("h264_aac.mp4"));
    let low_info = format!("TestSite · H.264 160×120{}", common::gpu_mark_of("h264_longgop_aac.mp4"));
    assert_eq!(
        [seen(&first), seen(&low), seen(&again)],
        [expected(&mid, "mid"), expected(&low_info, "low"), expected(&mid, "mid")]
    );
    assert_eq!((first.seekable, first.live), (true, false));
    assert_eq!(first.page.as_ref().map(|p| (p.site.as_str(), p.formats.len())), Some(("TestSite", 3)));
    assert_eq!(calls(), [page_call(&page_url)], "the page was asked about more than once within the half hour");
}

#[test]
#[cfg(any(windows, target_os = "linux"))]
fn a_page_without_a_playable_format_says_why() {
    let test = "a_page_without_a_playable_format_says_why";
    if !is_child() {
        let dir = fresh_dir("page_unplayable");
        let pages = HtmlServer::start();
        let hls = pages.url("/hls");
        let empty = pages.url("/empty");
        let plain = pages.url("/plain-http");
        let whole = pages.url("/no-ranges");
        let no_content_range = pages.url("/no-content-range");
        let media = RangeServer::start(vec![
            ("/whole.mp4", Mode::IgnoresRange, fixture_bytes("h264_aac.mp4")),
            ("/partial.mp4", Mode::NoContentRange, fixture_bytes("h264_aac.mp4")),
        ]);
        let script = json!({
            no_content_range.clone(): { "extractor_key": "TestSite", "formats": [
                { "format_id": "sd", "url": media.url("/partial.mp4"), "protocol": "http", "ext": "mp4" },
            ]},
            whole.clone(): { "extractor_key": "TestSite", "formats": [
                { "format_id": "sd", "url": media.url("/whole.mp4"), "protocol": "http", "ext": "mp4" },
            ]},
            hls.clone(): { "extractor_key": "TestSite", "formats": [
                { "format_id": "hls-720", "url": "https://cdn.example/720.m3u8", "protocol": "m3u8_native", "vcodec": "vp09.00.40.08", "acodec": "mp4a.40.2" },
                { "format_id": "hls-v", "url": "https://cdn.example/v.m3u8", "protocol": "m3u8_native", "vcodec": "avc1.4d401f", "acodec": "none" },
                { "format_id": "v", "url": "https://cdn.example/v.mp4", "protocol": "https", "vcodec": "avc1", "acodec": "none" },
            ]},
            empty.clone(): { "extractor": "generic", "title": "Nothing here" },
            plain.clone(): { "extractor_key": "TestSite", "formats": [
                { "format_id": "sd", "url": "http://0.0.0.0:9/v.mp4", "protocol": "http", "ext": "mp4" },
            ]},
        });
        let mut env = fake_env(&dir, &script);
        env.push(("PLAYR_TEST_PAGES", OsString::from(format!("{hls} {empty} {plain} {} {whole} {no_content_range}", pages.url("/unknown")))));
        env.push(("PLAYR_TEST_WHOLE", OsString::from(media.url("/whole.mp4"))));
        env.push(("PLAYR_TEST_PARTIAL", OsString::from(media.url("/partial.mp4"))));
        run_child(test, env);
        return;
    }
    let whole_file = std::env::var("PLAYR_TEST_WHOLE").unwrap();
    let partial_file = std::env::var("PLAYR_TEST_PARTIAL").unwrap();
    let urls: Vec<String> = std::env::var("PLAYR_TEST_PAGES").unwrap().split(' ').map(str::to_string).collect();
    let player = Player::new(Box::new(|| {}));
    player.shared.audio.set_volume(0.0);

    let results: Vec<(State, Option<String>)> = urls
        .iter()
        .map(|u| reopen(&player, || player.open(u.clone())))
        .map(|s| (s.state, s.error))
        .collect();

    let refusal = "0.0.0.0 could not be opened over an encrypted connection (https), and playr is set to encrypted connections only, \
                   so it was not opened unencrypted. Untick \u{1f512} Encrypted connections only to play it anyway. (cannot download https://0.0.0.0:9/v.mp4: ";
    let mut bad = Vec::new();
    let failed = |e: &str| (State::Failed, Some(e.to_string()));
    expect!(
        bad,
        results[0] == failed("TestSite offers this video only as separate picture and sound files or in formats playr cannot decode"),
        "VP9 HLS, picture-only HLS without HLS sound and a split stream: {:?}",
        results[0]
    );
    expect!(bad, results[1] == failed("the page has no video that yt-dlp can find"), "nothing: {:?}", results[1]);
    expect!(
        bad,
        results[2].0 == State::Failed && results[2].1.as_deref().is_some_and(|e| e.starts_with(refusal) && e.ends_with(')') && e.len() > refusal.len() + 1),
        "plain-http format with encrypted only: {:?}",
        results[2]
    );
    expect!(bad, results[3] == failed(&format!("[generic] Unsupported URL: {}", urls[3])), "unknown page: {:?}", results[3]);
    expect!(
        bad,
        results[4] == failed(&format!("TestSite does not let this video be fetched in parts ({whole_file} ignored the byte range (HTTP 200))")),
        "server that ignores Range: {:?}",
        results[4]
    );
    expect!(
        bad,
        results[5] == failed(&format!("TestSite does not let this video be fetched in parts ({partial_file} does not support ranged downloads)")),
        "server that answers 206 without Content-Range: {:?}",
        results[5]
    );
    expect!(bad, calls() == urls.iter().map(|u| page_call(u)).collect::<Vec<_>>(), "yt-dlp calls: {:?}", calls());
    finish(bad);
}

const UNENCRYPTED_NOTE: &str = "\u{1f513} unencrypted connection (http): the network can see what is playing";

#[test]
#[cfg(any(windows, target_os = "linux"))]
fn with_the_setting_off_a_page_or_a_video_fetched_over_plain_http_says_it_is_unencrypted() {
    let test = "with_the_setting_off_a_page_or_a_video_fetched_over_plain_http_says_it_is_unencrypted";
    if !is_child() {
        let media_route = own_ip::route("/v.mp4", "video/mp4", fixture_bytes("h264_aac.mp4"), true, true);
        let page_route = own_ip::route("/watch/9", "text/html; charset=utf-8", b"<html><body><video></video></body></html>".to_vec(), false, true);
        let Some(remote) = own_ip::OwnServer::start(vec![media_route, page_route]) else {
            eprintln!("skipped: this computer has no network address other than loopback");
            return;
        };
        let dir = fresh_dir("page_unencrypted");
        let local_media = RangeServer::start(vec![("/v.mp4", Mode::Ranged, fixture_bytes("h264_aac.mp4"))]);
        let pages = HtmlServer::start();
        let remote_page = remote.url("/watch/9");
        let local_page = pages.url("/watch/8");
        let answer = |url: String| json!({ "extractor_key": "TestSite", "title": "Plain", "formats": [{ "format_id": "sd", "url": url, "protocol": "http", "ext": "mp4" }] });
        // yt-dlp is handed the page address upgraded to https, so that is what the fake knows.
        let script = json!({
            remote_page.replacen("http://", "https://", 1): answer(local_media.url("/v.mp4")),
            local_page.clone(): answer(remote.url("/v.mp4")),
        });
        let mut env = fake_env(&dir, &script);
        env.push(("PLAYR_TEST_PAGES", OsString::from(format!("{remote_page} {local_page}"))));
        run_child(test, env);
        let seen = remote.seen();
        let watch = seen.iter().position(|s| *s == own_ip::Seen::Get("/watch/9".into()));
        let video = seen.iter().position(|s| *s == own_ip::Seen::Get("/v.mp4".into()));
        assert!(watch.is_some_and(|i| i > 0 && seen[i - 1] == own_ip::Seen::Tls), "the page was not tried over https first: {seen:?}");
        assert!(video.is_some_and(|i| i > 0 && seen[i - 1] == own_ip::Seen::Tls), "the video was not tried over https first: {seen:?}");
        return;
    }
    playr::privacy::set_https_only(false);
    let urls: Vec<String> = std::env::var("PLAYR_TEST_PAGES").unwrap().split(' ').map(str::to_string).collect();
    let player = Player::new(Box::new(|| {}));
    player.shared.audio.set_volume(0.0);

    let remote_page = reopen(&player, || player.open(urls[0].clone()));
    let remote_video = reopen(&player, || player.open(urls[1].clone()));
    player.stop();

    let info = format!("TestSite · H.264 320×240{}", common::gpu_mark_of("h264_aac.mp4"));
    let expected = (State::Playing, "Plain".to_string(), info, Some("sd".to_string()), vec![UNENCRYPTED_NOTE.to_string()]);
    assert_eq!(seen(&remote_page), expected, "page over plain http");
    assert_eq!(seen(&remote_video), expected, "video over plain http");
    assert_eq!(calls(), [page_call(&urls[0].replacen("http://", "https://", 1)), page_call(&urls[1])]);
}

/// Gives the fake yt-dlp its answers from inside the child, whose servers' ports the parent
/// cannot know.
fn answer_pages(pages: &Value) {
    std::fs::write(test_dir().join("fake").join("fake.json"), json!({ "pages": pages }).to_string()).unwrap();
}

/// (video size, has sound)
fn tracks(s: &Status) -> (Option<(u32, u32)>, bool) {
    (s.video, s.has_audio)
}

#[test]
#[cfg(any(windows, target_os = "linux"))]
fn with_audio_only_a_page_plays_the_sound_of_its_smallest_file_and_once_it_is_off_the_picture_again() {
    let test = "with_audio_only_a_page_plays_the_sound_of_its_smallest_file_and_once_it_is_off_the_picture_again";
    if !is_child() {
        run_child(test, fake_env(&fresh_dir("page_audio_only"), &json!({})));
        return;
    }
    let media = RangeServer::start(vec![
        ("/big.mp4", Mode::Ranged, fixture_bytes("h264_aac.mp4")),
        ("/small.mp4", Mode::Ranged, fixture_bytes("h264_longgop_aac.mp4")),
    ]);
    let pages = HtmlServer::start();
    let page_url = pages.url("/watch/31");
    answer_pages(&json!({ page_url.clone(): {
        "extractor_key": "TestSite", "title": "A test video",
        "formats": [
            { "format_id": "small", "url": media.url("/small.mp4"), "protocol": "http", "ext": "mp4", "height": 120, "tbr": 300 },
            { "format_id": "big", "url": media.url("/big.mp4"), "protocol": "http", "ext": "mp4", "height": 240, "tbr": 900 },
            { "format_id": "huge", "url": media.url("/huge.mp4"), "protocol": "http", "ext": "mp4", "height": 2160, "tbr": 20000 },
        ],
    }}));
    let fetched = |path: &str| media.requests().iter().filter(|r| r.path == path).count();
    let player = Player::new(Box::new(|| {}));
    player.shared.audio.set_volume(0.0);

    player.set_audio_only(true);
    let sound = reopen(&player, || player.open(page_url.clone()));
    let chosen_but_sound = reopen(&player, || player.open_youtube_at(page_url.clone(), None, Choice { video: Some("big".into()), audio: None }));
    let big_while_sound_only = fetched("/big.mp4");
    let small_while_sound_only = fetched("/small.mp4");
    player.set_audio_only(false);
    let picture = reopen(&player, || player.open(page_url.clone()));
    player.stop();

    let sound_only = (State::Playing, "A test video".to_string(), "TestSite · sound only".to_string(), None, vec![]);
    assert_eq!((seen(&sound), tracks(&sound)), (sound_only.clone(), (None, true)), "audio only");
    assert_eq!((seen(&chosen_but_sound), tracks(&chosen_but_sound)), (sound_only, (None, true)), "audio only with a quality chosen");
    assert_eq!((big_while_sound_only, small_while_sound_only > 0), (0, true), "the picture formats fetched while sound only");
    let info = format!("TestSite · H.264 320×240{}", common::gpu_mark_of("h264_aac.mp4"));
    let both = (State::Playing, "A test video".to_string(), info, Some("big".to_string()), vec![]);
    assert_eq!((seen(&picture), tracks(&picture)), (both, (Some((320, 240)), true)), "audio only off");
    assert_eq!(fetched("/huge.mp4"), 0);
}

const MASTER_WITH_SOUND: &str = "#EXTM3U\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Main\",DEFAULT=YES,URI=\"audio_only/index.m3u8\"\n\
    #EXT-X-STREAM-INF:BANDWIDTH=600000,RESOLUTION=160x120,CODECS=\"avc1.64000c,mp4a.40.2\",AUDIO=\"aud\"\n\
    video_only/index.m3u8\n\
    #EXT-X-STREAM-INF:BANDWIDTH=200000,RESOLUTION=80x60,CODECS=\"avc1.64000c,mp4a.40.2\",AUDIO=\"aud\"\n\
    low/index.m3u8\n";

#[test]
#[cfg(any(windows, target_os = "linux"))]
fn with_audio_only_an_hls_page_downloads_its_sound_and_no_picture() {
    use common::hls_server::{HlsServer, PLAYLIST, bytes, fixture_dir};

    let test = "with_audio_only_an_hls_page_downloads_its_sound_and_no_picture";
    if !is_child() {
        run_child(test, fake_env(&fresh_dir("page_audio_only_hls"), &json!({})));
        return;
    }
    let mut routes = vec![bytes("/m/master.m3u8", PLAYLIST, MASTER_WITH_SOUND.as_bytes().to_vec())];
    routes.extend(fixture_dir("video_only", "m/video_only"));
    routes.extend(fixture_dir("audio_only", "m/audio_only"));
    routes.extend(fixture_dir("video_only", "m/low"));
    routes.extend(fixture_dir("video_only", "p/video_only"));
    routes.extend(fixture_dir("audio_only", "p/audio_only"));
    let server = HlsServer::start(routes);
    let pages = HtmlServer::start();
    let (split_page, master_page) = (pages.url("/watch/split"), pages.url("/watch/master"));
    answer_pages(&json!({
        split_page.clone(): { "extractor_key": "TestSite", "title": "Split", "formats": [
            { "format_id": "hls-120", "url": server.url("/p/video_only/index.m3u8"), "protocol": "m3u8_native",
              "vcodec": "avc1.64000c", "acodec": "none", "height": 120, "tbr": 600 },
            { "format_id": "hls-audio", "url": server.url("/p/audio_only/index.m3u8"), "protocol": "m3u8",
              "vcodec": "none", "acodec": "mp4a.40.2", "abr": 128 },
        ]},
        master_page.clone(): { "extractor_key": "TestSite", "title": "Master", "formats": [
            { "format_id": "hls-master", "url": server.url("/m/master.m3u8"), "protocol": "m3u8_native",
              "vcodec": "avc1.64000c", "acodec": "mp4a.40.2", "height": 120, "tbr": 800 },
        ]},
    }));
    let under = |folder: &str| server.paths().into_iter().filter(|p| p.starts_with(&format!("/{folder}/"))).collect::<Vec<_>>();
    let player = Player::new(Box::new(|| {}));
    player.shared.audio.set_volume(0.0);
    player.set_audio_only(true);

    let split = reopen(&player, || player.open(split_page.clone()));
    wait_for(&player, "the second sound segment", |_| under("p/audio_only").len() >= 3);
    let master = reopen(&player, || player.open(master_page.clone()));
    wait_for(&player, "the second sound segment", |_| under("m/audio_only").len() >= 3);
    player.stop();

    let sound_only = |title: &str| (State::Playing, title.to_string(), "TestSite · sound only".to_string(), None, vec![]);
    assert_eq!((seen(&split), tracks(&split)), (sound_only("Split"), (None, true)), "picture and sound in separate playlists");
    assert_eq!((seen(&master), tracks(&master)), (sound_only("Master"), (None, true)), "a master playlist with an audio rendition");
    assert_eq!(under("p/video_only"), Vec::<String>::new(), "the split page's picture was downloaded");
    assert_eq!(&under("p/audio_only")[..3], ["/p/audio_only/index.m3u8", "/p/audio_only/seg0.ts", "/p/audio_only/seg1.ts"]);
    assert_eq!(under("m/video_only"), Vec::<String>::new(), "the master's best variant was read");
    assert_eq!(under("m/low"), ["/m/low/index.m3u8"], "the cheapest variant's playlist only, no picture");
    assert_eq!(&under("m/audio_only")[..3], ["/m/audio_only/index.m3u8", "/m/audio_only/seg0.ts", "/m/audio_only/seg1.ts"]);
}

#[test]
#[cfg(any(windows, target_os = "linux"))]
fn a_pornhub_link_goes_to_yt_dlp_without_its_page_being_fetched() {
    let test = "a_pornhub_link_goes_to_yt_dlp_without_its_page_being_fetched";
    if !is_child() {
        // Every request the child makes to anything but this computer goes to this stand-in
        // proxy, which logs it: nothing reaches the real site, whatever the player does.
        let proxy = HtmlServer::start();
        let mut env = fake_env(&fresh_dir("pornhub"), &json!({}));
        let address = proxy.url("");
        for name in ["ALL_PROXY", "HTTPS_PROXY", "HTTP_PROXY"] {
            env.push((name, OsString::from(&address)));
        }
        env.push(("NO_PROXY", OsString::from("127.0.0.1,localhost")));
        run_child(test, env);
        let proxied = proxy.requests.lock().unwrap().clone();
        assert_eq!(proxied, ["video.invalid:443"], "the requests that left this computer");
        return;
    }
    let link = "https://www.pornhub.com/view_video.php?viewkey=ph5f3a";
    let elsewhere = "https://video.invalid/watch/7";
    let media = RangeServer::start(vec![("/ph.mp4", Mode::Ranged, fixture_bytes("h264_aac.mp4"))]);
    answer_pages(&json!({ link: {
        "extractor_key": "PornHub", "title": "A test clip",
        "formats": [{ "format_id": "240p", "url": media.url("/ph.mp4"), "protocol": "http", "ext": "mp4", "height": 240 }],
    }}));
    let player = Player::new(Box::new(|| {}));
    player.shared.audio.set_volume(0.0);

    let played = reopen(&player, || player.open(link.to_string()));
    player.set_audio_only(true);
    let sound = reopen(&player, || player.open(link.to_string()));
    player.set_audio_only(false);
    let other = reopen(&player, || player.open(elsewhere.to_string()));
    player.stop();

    let expected = |info: &str, choice: Option<&str>| (State::Playing, "A test clip".to_string(), info.to_string(), choice.map(str::to_string), vec![]);
    let info = format!("PornHub · H.264 320×240{}", common::gpu_mark_of("h264_aac.mp4"));
    assert_eq!((seen(&played), tracks(&played)), (expected(&info, Some("240p")), (Some((320, 240)), true)));
    assert_eq!((seen(&sound), tracks(&sound)), (expected("PornHub · sound only", None), (None, true)));
    assert_eq!(other.state, State::Failed, "the stand-in proxy cannot have served a video: {other:?}");
    assert_eq!(calls(), [page_call(link)], "yt-dlp was asked about the link once, and about nothing else");
}
