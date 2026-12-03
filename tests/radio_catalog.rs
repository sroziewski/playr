//! The station catalog of the Radio menu (`playr::radio`): its shape, search and lookup, and an
//! ignored network test that plays every station.

mod common;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use playr::demux::Demuxer;
use playr::media::{AudioTrack, Packet};
use playr::radio::{GENRES, POLISH, POLISH_NAME, RUSSIAN, Section, Station, find_by_url, is_plain, is_polish, search, sections};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;

fn all_stations() -> Vec<(&'static Section, &'static Station)> {
    sections().flat_map(|s| s.stations.iter().map(move |st| (s, st))).collect()
}

/// The genres that have 19 stations; the others have 20.
const OF_NINETEEN: [&str; 5] = ["Trance", "Chillout & Ambient", "Blues", "Punk", "K-Pop & J-Pop"];

/// 30 genres and the Russian section, and the Polish groups.
fn all_by_size() -> usize {
    30 * 20 - OF_NINETEEN.len() + 20 + POLISH.iter().map(|s| s.stations.len()).sum::<usize>()
}

fn names(found: Vec<(&'static Section, &'static Station)>) -> Vec<(&'static str, &'static str)> {
    found.into_iter().map(|(section, station)| (section.name, station.name)).collect()
}

const JAZZ: &str = "Jazz";
const SOUL: &str = "Soul, Funk & R&B";
const RUSSIAN_NAME: &str = "Russian / Русские";
const HUMOR_FM: &str = "Юмор FM (Humor FM, Jumor FM)";
const HUMOR_FM_BY: &str = "Юмор FM Беларусь (Humor FM Belarus)";

// ---- catalog shape (criterion 4) ----

#[test]
fn there_are_thirty_genres_of_twenty_stations_each_but_five_of_nineteen() {
    let sizes: Vec<(&str, usize)> = GENRES.iter().map(|g| (g.name, g.stations.len())).collect();

    assert_eq!(GENRES.len(), 30, "genres: {sizes:?}");
    let size = |name: &str| if OF_NINETEEN.contains(&name) { 19 } else { 20 };
    let wrong: Vec<&(&str, usize)> = sizes.iter().filter(|(name, n)| *n != size(name)).collect();
    assert_eq!(wrong, Vec::<&(&str, usize)>::new(), "genres of another size");
    for genre in ["Latin", "Disco", "Punk", "Hardstyle", "Synthwave & New Wave", "Lounge", "Gospel & Christian", "Soundtracks", "K-Pop & J-Pop", "World & Celtic"] {
        assert_eq!(sizes.iter().filter(|(name, _)| *name == genre).count(), 1, "{genre}");
    }
}

#[test]
fn the_russian_section_has_twenty_stations_including_humor_fm() {
    let station_names: Vec<&str> = RUSSIAN.stations.iter().map(|s| s.name).collect();

    assert_eq!(RUSSIAN.name, RUSSIAN_NAME);
    assert_eq!(RUSSIAN.stations.len(), 20, "{station_names:?}");
    assert!(station_names.iter().any(|n| n.starts_with("Юмор FM")), "no Юмор FM in {station_names:?}");
}

#[test]
fn the_polish_menu_holds_polskie_radio_its_regions_cities_and_networks() {
    let groups: Vec<&str> = POLISH.iter().map(|s| s.name).collect();
    assert_eq!(POLISH_NAME, "Polish / Polskie");
    assert_eq!(groups[..3], ["Polskie Radio", "Regiony Polskiego Radia", "Miasta"]);
    assert!(groups.len() >= 5, "{groups:?}");
    assert!(POLISH.iter().all(|s| !s.stations.is_empty()));
    let has = |group: usize, name: &str| POLISH[group].stations.iter().any(|s| s.name.contains(name));
    for name in ["(PR1)", "(PR2)", "(PR3)"] {
        assert!(has(0, name), "{name}");
    }
    assert!(has(1, "Radio Olsztyn"));
    for network in ["RMF FM", "Radio ZET", "Radio Plus", "VOX FM"] {
        assert!(POLISH.iter().any(|s| s.stations.iter().any(|st| st.name == network)), "{network}");
    }
}

#[test]
fn only_the_polish_groups_are_polish() {
    assert!(POLISH.iter().all(is_polish));
    let others: Vec<&str> = GENRES.iter().chain([&RUSSIAN]).filter(|s| is_polish(s)).map(|s| s.name).collect();
    assert_eq!(others, Vec::<&str>::new());
}

#[test]
fn sections_lists_the_genres_then_the_polish_groups_then_the_russian_section() {
    let listed: Vec<&str> = sections().map(|s| s.name).collect();
    let mut expected: Vec<&str> = GENRES.iter().chain(POLISH).map(|g| g.name).collect();
    expected.push(RUSSIAN_NAME);

    assert_eq!(listed, expected);
}

/// The same server and path with http and https, or with a slash more, is the same station.
#[test]
fn no_station_is_there_twice_under_two_spellings_of_its_address() {
    let key = |url: &str| url.split_once("://").unwrap().1.trim_end_matches(['/', ';']).to_lowercase();
    let mut seen = std::collections::HashMap::new();
    let mut twice = Vec::new();
    for (section, station) in all_stations() {
        if let Some(before) = seen.insert(key(station.url), station.url) {
            twice.push(format!("{} / {}: {} and {before}", section.name, station.name, station.url));
        }
    }
    assert!(seen.len() > 800);
    assert!(twice.is_empty(), "{}", twice.join("\n"));
}

#[test]
fn only_stations_with_an_http_address_are_marked_as_without_https() {
    for (_, station) in all_stations() {
        assert_eq!(is_plain(station.url), station.plain, "{}", station.url);
        if station.plain {
            assert!(station.url.starts_with("http://"), "{}", station.url);
            assert!(!is_plain(&station.url.replacen("http://", "https://", 1)), "{}", station.url);
        }
    }
}

/// All that may be played unencrypted under "Encrypted connections only". Marking a station is a
/// decision about that, made for each: it belongs in this list too.
const EXEMPT: [&str; 51] = [
    "http://streaming5.elitecomunicacion.es:8082/live.mp3",
    "http://live.radiokiss.gr/kissfm1006hq.mp3",
    "http://78.129.202.200:8040/;",
    "http://74.208.89.18:8000/SLCR_highdef.mp3;",
    "http://usa17.fastcast4u.com:5508/stream",
    "http://kathy.torontocast.com:2690/stream",
    "http://stream1.dancewave.online:8080/dance.mp3",
    "http://stream1.dancewave.online:8080/retrodance.mp3",
    "http://ibizaglobalradio.streaming-pro.com:8024/",
    "http://stream.cdm-chillout.com:8012/stream-mp3-Deep",
    "http://orion.shoutca.st:8750/",
    "http://shoutcast1.hardcoreradio.nl/",
    "http://fr2.1mix.co.uk:9000/320b",
    "http://live.trance.ie:8000/stream",
    "http://213.251.190.165/puls90HD.mp3",
    "http://au.bassdrive.co:8000/",
    "http://trace.dnbradio.com:8000/dnbradio_darkstep.mp3",
    "http://radio.dutchdelite.nl:8000/dnb",
    "http://79.111.14.76:8000/drumbass",
    "http://edge126.rdsnet.ro:84/profm/chillfm.mp3",
    "http://79.111.14.76:8004/texasblues",
    "http://18303.live.streamtheworld.com/SP_R2406394_SC",
    "http://cast3.my-control-panel.com:8170/stream",
    "http://26343.live.streamtheworld.com:3690/977_JAMZ_SC",
    "http://n09.radiojar.com/c1912tk5rtzuv",
    "http://185.32.188.17:8097/stream",
    "http://radio.rastapuls.com:8000/rastapuls",
    "http://51.255.235.165:5528/stream",
    "http://streams.greenhost.nl:8080/barok",
    "http://15113.live.streamtheworld.com:3690/977_COUNTRY_SC",
    "http://tuner.country108.com/;",
    "http://ice.stream101.com:9016/stream",
    "http://29318.live.streamtheworld.com:3690/977_OLDIES_SC",
    "http://162.244.81.98:8140/listen",
    "http://adas.poptarisznya.hu:8200/oldies.mp3",
    "http://nostalgie128.streaming.rs:9250/",
    "http://live.humorfm.by:8000/veseloeradio",
    "http://stream4.nadaje.com:9212/radiokatowice",
    "http://stream4.nadaje.com:11986/prs",
    "http://stream4.nadaje.com:8578/poznan",
    "http://stream3.nadaje.com:9116/radiokrakow",
    "http://stream4.nadaje.com:9776/RKKultura",
    "http://stream4.nadaje.com:13332/offradiokrakow",
    "http://stream6.nadaje.com:8502/",
    "http://stream.radiopik.pl:9004/",
    "http://stream4.nadaje.com:9240/prw",
    "http://stream4.nadaje.com:9230/rwkultura",
    "http://stream4.nadaje.com:10334/",
    "http://stream2.nadaje.com:11140/rdc",
    "http://stream3.nadaje.com:8200/szczecinfm",
    "http://213.184.18.156:8000/",
];

#[test]
fn exactly_these_stations_may_be_played_unencrypted() {
    let marked: HashSet<&str> = all_stations().iter().filter(|(_, s)| s.plain).map(|(_, s)| s.url).collect();
    let exempt = HashSet::from(EXEMPT);
    let mut added: Vec<&&str> = marked.difference(&exempt).collect();
    let mut gone: Vec<&&str> = exempt.difference(&marked).collect();
    (added.sort(), gone.sort());
    assert!(added.is_empty() && gone.is_empty(), "newly marked: {added:?}\nno longer marked: {gone:?}");
}

#[test]
fn section_names_are_unique() {
    let mut seen = HashSet::new();
    let duplicates: Vec<&str> = sections().map(|s| s.name).filter(|n| !seen.insert(*n)).collect();

    // 30 genres, the Polish groups and the Russian section.
    assert_eq!(seen.len(), 30 + POLISH.len() + 1);
    assert!(!seen.contains(POLISH_NAME), "the Polish menu's own name");
    assert_eq!(duplicates, Vec::<&str>::new());
}

#[test]
fn no_url_appears_twice_in_the_catalog() {
    let stations = all_stations();
    let mut seen = HashSet::new();
    let duplicates: Vec<String> =
        stations.iter().filter(|(_, st)| !seen.insert(st.url)).map(|(s, st)| format!("{} / {}: {}", s.name, st.name, st.url)).collect();

    assert_eq!(stations.len(), all_by_size());
    assert_eq!(duplicates, Vec::<String>::new());
}

#[test]
fn every_url_is_plain_http_or_https_without_whitespace_and_not_hls_but_polskie_radios() {
    let mut bad = Vec::new();
    for (section, station) in all_stations() {
        let url = station.url;
        let what = format!("{} / {}: {url:?}", section.name, station.name);
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bad.push(format!("{what} is not http:// or https://"));
        }
        if url.chars().any(char::is_whitespace) {
            bad.push(format!("{what} contains white space"));
        }
        let polskie_radio = section.name == "Polskie Radio"
            && url.strip_prefix("https://").and_then(|u| u.split_once('/')).is_some_and(|(host, path)| host.ends_with(".polskieradio.pl") && path.ends_with(".m3u8"));
        if url.to_ascii_lowercase().contains(".m3u8") && !polskie_radio {
            bad.push(format!("{what} is an HLS playlist"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn every_station_name_is_non_empty_and_trimmed() {
    let mut bad = Vec::new();
    for (section, station) in all_stations() {
        if station.name.is_empty() || station.name.trim() != station.name {
            bad.push(format!("{} / {:?} ({})", section.name, station.name, station.url));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

// ---- search (criteria 4 and 5) ----

#[test]
fn search_cases() {
    let humor_both = vec![(RUSSIAN_NAME, HUMOR_FM), (RUSSIAN_NAME, HUMOR_FM_BY)];
    let mut jazz: Vec<(&str, &str)> =
        GENRES.iter().find(|g| g.name == JAZZ).expect("a Jazz genre").stations.iter().map(|s| (JAZZ, s.name)).collect();
    // Those of other sections with "jazz" in their names.
    jazz.extend([
        ("Blues", "Radio Relax - Jazz & Blues"),
        (SOUL, "Jazz Radio Soul"),
        ("Latin", "Jazz Radio Latin Jazz"),
        ("Lounge", "Jazz Radio Lounge"),
        ("RMF", "RMF Smooth jazz"),
        ("Stacje internetowe i klubowe", "SmoothJazz.com.pl"),
        ("Stacje internetowe i klubowe", "Jazzkultura"),
        (RUSSIAN_NAME, "Радио JAZZ (Radio Jazz)"),
    ]);
    let polish: Vec<(&str, &str)> = POLISH.iter().flat_map(|s| s.stations.iter().map(move |st| (s.name, st.name))).collect();
    let olsztyn = vec![
        ("Regiony Polskiego Radia", "Radio Olsztyn"),
        ("Regiony Polskiego Radia", "Radio Warmii i Mazur (Olsztyn)"),
        ("Miasta", "Radio UWM FM (Olsztyn)"),
        ("Miasta", "Meloradio Olsztyn"),
    ];
    let pr3 = vec![("Polskie Radio", "Polskie Radio Trójka (PR3)")];

    let cases: Vec<(&str, &str, Vec<(&str, &str)>)> = vec![
        ("Cyrillic lower case", "юмор", humor_both.clone()),
        ("Cyrillic capitalised", "Юмор", humor_both.clone()),
        ("Cyrillic upper case", "ЮМОР", humor_both.clone()),
        ("Latin transcription", "humor", humor_both.clone()),
        ("other Latin transcription", "jumor", vec![(RUSSIAN_NAME, HUMOR_FM)]),
        ("Cyrillic word only in one station", "русское", vec![(RUSSIAN_NAME, "Русское Радио (Russkoe Radio)")]),
        ("Cyrillic upper case, one station", "РУССКОЕ", vec![(RUSSIAN_NAME, "Русское Радио (Russkoe Radio)")]),
        ("the Polish menu's English name", "polish", polish.clone()),
        ("the Polish menu's Polish name", "Polskie", polish.clone()),
        ("a city", "olsztyn", olsztyn.clone()),
        ("a city and the menu", "POLISH Olsztyn", olsztyn),
        ("a programme", "PR3", pr3.clone()),
        ("a Polish letter in capitals", "TRÓJKA", pr3),
        ("not Polish", "polish techno.fm", vec![]),
        ("section name, in menu order", "jazz", jazz.clone()),
        ("ASCII upper case", "JAZZ", jazz.clone()),
        ("both words required", "jazz soul", vec![(JAZZ, "JFSR - Jazz Funk Soul Radio"), (SOUL, "Jazz Radio Soul")]),
        ("both words required, other order", "techno sunshine", vec![("Techno", "Sunshine Live Techno")]),
        ("one word only in the section name", "slam house", vec![("House", "SLAM!")]),
        ("surrounding and repeated white space", "  sunshine \t  techno \n", vec![("Techno", "Sunshine Live Techno")]),
        ("one word matches nothing", "jazz qqzzxq", vec![]),
        ("empty query", "", vec![]),
        ("blank query", "   ", vec![]),
        ("white space only", " \t\n ", vec![]),
    ];
    let mut bad = Vec::new();
    for (case, query, expected) in cases {
        let actual = names(search(query));
        if actual != expected {
            bad.push(format!("{case}: search({query:?}) = {actual:?}\n    expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn search_results_follow_the_menu_order() {
    let order: Vec<(&str, &str)> = names(all_stations());
    let found = names(search("radio"));
    let positions: Vec<usize> = found.iter().map(|f| order.iter().position(|o| o == f).expect("a catalog entry")).collect();

    // "Радио" is Cyrillic and does not count.
    let by_name = order.iter().filter(|(section, name)| [section, name].iter().any(|n| n.to_ascii_lowercase().contains("radio"))).count();
    assert!(by_name > 300, "{by_name}");
    assert_eq!(found.len(), by_name, "{found:?}");
    let sections_hit: HashSet<&str> = found.iter().map(|(s, _)| *s).collect();
    assert!(sections_hit.len() >= 5, "\"radio\" should span several sections: {sections_hit:?}");
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "results out of menu order: {found:?}");
}

// ---- find_by_url (criterion 6) ----

#[test]
fn find_by_url_returns_the_section_and_station() {
    let cases = [
        ("http://stream.deep.radio/hd", ("Techno", "Deep Radio")),
        ("https://pub0101.101.ru/stream/air/aac/64/102", (RUSSIAN_NAME, HUMOR_FM)),
        ("http://icy.unitedradio.it/VirginRock80.mp3", ("Classic Rock", "Virgin Radio Rock '80")),
    ];
    let mut bad = Vec::new();
    for (url, expected) in cases {
        let actual = find_by_url(url).map(|(s, st)| (s.name, st.name, st.url));
        if actual != Some((expected.0, expected.1, url)) {
            bad.push(format!("find_by_url({url:?}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn find_by_url_finds_every_catalog_entry() {
    let stations = all_stations();
    let mut bad = Vec::new();
    for (section, station) in &stations {
        match find_by_url(station.url) {
            Some((s, st)) if s == *section && st == *station => {}
            other => bad.push(format!("{}: {:?}", station.url, other.map(|(s, st)| (s.name, st.name)))),
        }
    }
    assert_eq!(stations.len(), all_by_size());
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn find_by_url_returns_none_for_an_unknown_address() {
    let cases = ["http://example.invalid/stream", "", "http://stream.deep.radio/hd/", "HTTP://STREAM.DEEP.RADIO/hd"];
    for url in cases {
        assert_eq!(find_by_url(url).map(|(s, st)| (s.name, st.name)), None, "{url:?}");
    }
}

#[test]
fn section_contains_its_own_stations_only() {
    let techno = GENRES.iter().find(|g| g.name == "Techno").expect("a Techno genre");
    let deep_radio = "http://stream.deep.radio/hd";
    let humor_fm = "https://pub0101.101.ru/stream/air/aac/64/102";

    assert!(techno.contains(deep_radio));
    assert!(RUSSIAN.contains(humor_fm));
    assert!(!techno.contains(humor_fm), "another section's station");
    assert!(!RUSSIAN.contains(deep_radio), "another section's station");
    assert!(!techno.contains("http://example.invalid/stream"));
    assert!(!techno.contains(""));
    assert!(!techno.contains("http://stream.deep.radio/hd/"));
}

#[test]
fn every_section_contains_exactly_the_urls_listed_under_it() {
    let stations = all_stations();
    let mut bad = Vec::new();
    for section in sections() {
        for (owner, station) in &stations {
            let expected = owner.name == section.name;
            if section.contains(station.url) != expected {
                bad.push(format!("{}.contains({}) != {expected}", section.name, station.url));
            }
        }
    }
    assert_eq!(stations.len(), all_by_size());
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

// ---- every station plays (criterion 7) ----

const STALL_TIMEOUT: Duration = Duration::from_secs(8);
const AUDIO_NEEDED: f64 = 3.0;
const PROBE_DEADLINE: Duration = Duration::from_secs(45);
const THREADS: usize = 32;
const MIN_AAC_RATE: u32 = 32_000;

/// Opens `url`, demuxes it and decodes audio until [`AUDIO_NEEDED`] seconds are decoded.
/// Returns a short description of what played, or why it did not.
fn probe(url: &str) -> Result<String, String> {
    let abort = Arc::new(AtomicBool::new(false));
    let result = probe_with(url, &abort);
    // Lets the download thread behind the stream stop.
    abort.store(true, Ordering::Relaxed);
    result
}

fn probe_with(url: &str, abort: &Arc<AtomicBool>) -> Result<String, String> {
    let started = Instant::now();
    let stream = playr::net::open_url_with_timeout(url, abort.clone(), Box::new(|_| {}), STALL_TIMEOUT)?;
    let (ext, mime) = (stream.ext.clone(), stream.mime.clone());
    let mut demux: Box<dyn Demuxer> = match stream.hls {
        Some(text) => {
            let opened = playr::hls::open(&playr::hls::Location::Url(stream.url), Some(text), &[], true, abort.clone());
            opened.map_err(|e| format!("HLS: {e}"))?.demuxer
        }
        None => playr::demux::open_stream(stream.source, ext.as_deref(), mime.as_deref())
            .map_err(|e| format!("demux (ext {ext:?}, mime {mime:?}): {e}"))?,
    };
    let container = demux.info().container.clone();
    let track = demux.info().audio.clone().ok_or_else(|| format!("{container}: no audio track"))?;
    let mut decoder = match &track {
        AudioTrack::Symphonia(params) => Some(
            common::audio_codecs()
                .make_audio_decoder(params, &AudioDecoderOptions::default())
                .map_err(|e| format!("{container}: no decoder: {e}"))?,
        ),
        AudioTrack::Pcm { .. } => None,
    };
    let (mut seconds, mut packets, mut failed) = (0.0f64, 0usize, 0usize);
    let mut last_error = None;
    let mut rate = 0;
    while seconds < AUDIO_NEEDED {
        if started.elapsed() > PROBE_DEADLINE {
            return Err(format!("{container}: only {seconds:.2} s decoded after {PROBE_DEADLINE:?} ({packets} packets, {failed} failed)"));
        }
        let packet = match demux.next_packet() {
            Ok(Some(Packet::Audio { packet, .. })) => packet,
            Ok(Some(Packet::Video { .. })) => continue,
            Ok(None) => return Err(format!("{container}: stream ended after {seconds:.2} s of audio")),
            Err(e) => return Err(format!("{container}: demux error after {seconds:.2} s of audio: {e}")),
        };
        packets += 1;
        match (&mut decoder, &track) {
            (Some(dec), _) => match dec.decode(&packet) {
                Ok(buf) => {
                    rate = buf.spec().rate();
                    if rate > 0 {
                        seconds += buf.frames() as f64 / f64::from(rate);
                    }
                }
                Err(e) => {
                    failed += 1;
                    last_error = Some(e.to_string());
                }
            },
            (None, AudioTrack::Pcm { rate: r, channels, bits }) => {
                rate = *r;
                let frame_bytes = usize::from(*channels) * (*bits as usize / 8);
                seconds += (packet.data.len() / frame_bytes.max(1)) as f64 / f64::from((*r).max(1));
            }
            (None, AudioTrack::Symphonia(_)) => unreachable!("a decoder is made for every Symphonia track"),
        }
    }
    // HE-AAC is decoded without its SBR band, so it comes out at half its rate and muffled.
    if let AudioTrack::Symphonia(params) = &track
        && params.codec == CODEC_ID_AAC
        && rate < MIN_AAC_RATE
    {
        return Err(format!("{container}: AAC decodes at {rate} Hz, below {MIN_AAC_RATE} Hz (HE-AAC without SBR)"));
    }
    if failed * 2 > packets {
        return Err(format!("{container}: {failed} of {packets} packets failed to decode, last: {last_error:?}"));
    }
    Ok(format!("{container} {rate} Hz, {seconds:.1} s from {packets} packets ({failed} failed) in {:.1?}", started.elapsed()))
}

#[test]
#[ignore = "network: opens every station of the catalog (15-60 s with 32 threads)"]
fn every_station_plays() {
    let stations = all_stations();
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::new());
    let retried = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                loop {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    let Some((section, station)) = stations.get(n) else { break };
                    let what = format!("{} / {} <{}>", section.name, station.name, station.url);
                    match probe(station.url) {
                        Ok(_) => {}
                        Err(first) => match probe(station.url) {
                            Ok(_) => retried.lock().unwrap().push(format!("{what}: first try failed with {first}")),
                            Err(second) => failures.lock().unwrap().push(format!("{what}:\n    1st: {first}\n    2nd: {second}")),
                        },
                    }
                }
            });
        }
    });
    let retried = retried.into_inner().unwrap();
    if !retried.is_empty() {
        eprintln!("{} station(s) played only on the second try:\n{}", retried.len(), retried.join("\n"));
    }
    let mut failures = failures.into_inner().unwrap();
    failures.sort();
    assert!(failures.is_empty(), "{} of {} stations did not play:\n{}", failures.len(), stations.len(), failures.join("\n"));
}
