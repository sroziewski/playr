//! Video pages of other sites (any of the ones yt-dlp knows), played like a file.
//!
//! An address that answers with an HTML page is handed to yt-dlp, which reports the page's
//! streams. playr plays those that are one file holding both picture and sound, fetched over
//! HTTP ranges so they can be sought in, and HLS streams (a playlist of short pieces), whose
//! picture-only qualities are joined with the page's best HLS sound. Split progressive streams
//! (picture and sound as two files) are not played; a page offering nothing else is explained.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::Value;

use crate::dash::{HttpFetch, RangeSource};
use crate::demux::{self, Demuxer};
use crate::hls::{self, Location};

/// The tallest picture picked by default: decoding more is too slow in software.
pub const DEFAULT_MAX_HEIGHT: u32 = 1080;
/// The same over the user's server, which may be too slow for more.
pub const DEFAULT_MAX_HEIGHT_VIA: u32 = 720;

fn default_max_height() -> u32 {
    if crate::via::is_on() { DEFAULT_MAX_HEIGHT_VIA } else { DEFAULT_MAX_HEIGHT }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Format {
    pub id: String,
    pub url: String,
    pub ext: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Kilobits per second, when the site says.
    pub tbr: Option<f64>,
    /// An HLS playlist rather than one file.
    pub hls: bool,
    /// For an HLS format without sound: the HLS playlist of the sound played with it.
    pub audio: Option<String>,
}

impl Format {
    /// "720p", or the site's own name for it ("high") when the height is unknown.
    pub fn label(&self) -> String {
        match self.height {
            Some(h) => format!("{h}p"),
            None => self.id.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    pub site: String,
    pub title: String,
    pub duration: Option<f64>,
    /// Request headers the site wants with its streams (a Referer, a User-Agent).
    pub headers: Vec<(String, String)>,
    /// Playable formats, worst first, as yt-dlp orders them.
    pub formats: Vec<Format>,
    /// Some streams exist but none can be played here (split streams only).
    pub only_unplayable: bool,
}

impl Page {
    /// The best format no taller than [`DEFAULT_MAX_HEIGHT`] (a format of unknown height
    /// counts as fitting), or the smallest one if all are taller.
    pub fn default_format(&self) -> Option<&Format> {
        // Over the user's server the limit is DEFAULT_MAX_HEIGHT_VIA instead.
        let tallest = default_max_height();
        self.formats
            .iter()
            .rev()
            .find(|f| f.height.is_none_or(|h| h <= tallest))
            .or_else(|| self.formats.first())
    }

    pub fn pick(&self, id: Option<&str>) -> Option<&Format> {
        id.and_then(|id| self.formats.iter().find(|f| f.id == id)).or_else(|| self.default_format())
    }

    /// What to fetch for the sound alone: the page's HLS sound stream when it has one (no
    /// picture is downloaded), otherwise the smallest format (its picture is downloaded but
    /// not decoded). Of formats of equal height the lower bitrate wins; an unknown height
    /// counts as the tallest, an unknown bitrate as the highest.
    pub fn sound_format(&self) -> Option<Format> {
        if let Some(sound) = self.formats.iter().find_map(|f| f.audio.clone()) {
            return Some(Format {
                id: SOUND_ONLY_ID.into(),
                url: sound,
                ext: None,
                width: None,
                height: None,
                tbr: None,
                hls: true,
                audio: None,
            });
        }
        let size = |f: &Format| (f.height.unwrap_or(u32::MAX), f.tbr.unwrap_or(f64::INFINITY));
        self.formats
            .iter()
            .min_by(|a, b| {
                let ((ha, ta), (hb, tb)) = (size(a), size(b));
                ha.cmp(&hb).then(ta.total_cmp(&tb))
            })
            .cloned()
    }
}

/// The format id [`Page::sound_format`] gives the page's own HLS sound stream.
pub const SOUND_ONLY_ID: &str = "sound";

/// Pornhub video addresses, which go to yt-dlp without the page being fetched first (the
/// site answers a plain page request with a challenge or an age gate).
pub fn is_pornhub_url(url: &str) -> bool {
    if !crate::net::is_url(url) {
        return false;
    }
    let Some(host) = crate::privacy::host_of(url.trim()) else { return false };
    let host = host.to_ascii_lowercase();
    ["pornhub.com", "pornhub.org"].iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn has_track(codec: Option<&str>) -> bool {
    codec != Some("none")
}

/// Reads yt-dlp's `-J` answer for a page.
pub fn parse_page(json: &str) -> Result<Page, String> {
    let data: Value = serde_json::from_str(json).map_err(|e| format!("yt-dlp sent an unreadable answer ({e})"))?;
    let title = text(&data, "title").unwrap_or_else(|| "Video".into());
    let site = text(&data, "extractor_key").or_else(|| text(&data, "extractor")).unwrap_or_else(|| "Web".into());
    let duration = data.get("duration").and_then(Value::as_f64).filter(|d| *d > 0.0);
    let headers = data
        .get("http_headers")
        .and_then(Value::as_object)
        .map(|h| h.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
        .unwrap_or_default();
    let all: Vec<&Value> = match data.get("formats").and_then(Value::as_array) {
        Some(list) => list.iter().collect(),
        None => vec![&data],
    };
    let mut formats: Vec<Format> = Vec::new();
    let mut seen_any = false;
    let is_hls = |f: &Value| text(f, "protocol").is_some_and(|p| p.starts_with("m3u8"));
    let codec = |f: &Value, key: &str| f.get(key).and_then(Value::as_str).map(str::to_string);
    let number = |f: &Value, k: &str| f.get(k).and_then(Value::as_u64).map(|n| n as u32).filter(|n| *n > 0);
    // The sound joined to picture-only HLS formats: the HLS sound of the highest bitrate.
    let hls_audio = all
        .iter()
        .filter(|f| is_hls(f) && codec(f, "vcodec").as_deref() == Some("none") && has_track(codec(f, "acodec").as_deref()))
        .filter(|f| text(f, "url").is_some_and(|u| crate::net::is_url(&u)))
        .max_by(|a, b| {
            let rate = |f: &Value| f.get("abr").or(f.get("tbr")).and_then(Value::as_f64).unwrap_or(0.0);
            rate(a).total_cmp(&rate(b))
        })
        .and_then(|f| text(f, "url"));
    for f in all.iter().copied() {
        let Some(url) = text(f, "url") else { continue };
        let protocol = text(f, "protocol").unwrap_or_default();
        let progressive = matches!(protocol.as_str(), "https" | "http");
        let hls = is_hls(f);
        let vcodec = codec(f, "vcodec");
        let acodec = codec(f, "acodec");
        let media = (has_track(vcodec.as_deref()) || has_track(acodec.as_deref())) && !matches!(text(f, "ext").as_deref(), Some("mhtml"));
        seen_any |= media && text(f, "format_id").is_some();
        if !has_track(vcodec.as_deref()) || !crate::net::is_url(&url) {
            continue;
        }
        let audio = match (progressive, hls, has_track(acodec.as_deref())) {
            (true, _, true) | (_, true, true) => None,
            (_, true, false) if hls_audio.is_some() => hls_audio.clone(),
            _ => continue,
        };
        if hls && !crate::hls::codecs_supported(Some(&[vcodec.clone(), acodec.clone()].into_iter().flatten().filter(|c| c != "none").collect::<Vec<_>>().join(","))) {
            continue;
        }
        let Some(id) = text(f, "format_id") else { continue };
        let format = Format {
            id,
            url,
            ext: text(f, "ext"),
            width: number(f, "width"),
            height: number(f, "height"),
            tbr: f.get("tbr").and_then(Value::as_f64).filter(|t| *t > 0.0),
            hls,
            audio,
        };
        // One entry per height: a single file (quicker to seek in) over HLS.
        match formats.iter_mut().find(|g| g.height.is_some() && g.height == format.height) {
            Some(g) if g.hls && !format.hls => *g = format,
            Some(g) if g.hls == format.hls && format.tbr > g.tbr => *g = format,
            Some(_) => {}
            None => formats.push(format),
        }
    }
    let only_unplayable = formats.is_empty() && seen_any;
    Ok(Page { site, title, duration, headers, formats, only_unplayable })
}

/// Pages of xnxx and xvideos, which carry direct links to their files.
pub fn has_direct_links(url: &str) -> bool {
    let Some(host) = crate::privacy::host_of(url.trim()) else { return false };
    let host = host.to_ascii_lowercase();
    ["xnxx.com", "xvideos.com"].iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// The files a page at `url` links to (`…/video_360p.mp4?…`), for when yt-dlp, which looks for
/// them in the page's script, finds none.
pub fn parse_direct_links(html: &str, url: &str) -> Page {
    let meta = |name: &str| -> Option<String> {
        let at = html.find(&format!("property=\"{name}\""))?;
        let (between, rest) = html[at..].split_once("content=\"")?;
        if between.contains('>') {
            return None;
        }
        Some(rest.split('"').next()?.trim().to_string()).filter(|s| !s.is_empty())
    };
    let mut formats: Vec<Format> = Vec::new();
    for link in html.split(['"', '\'']).filter(|l| l.starts_with("https://")) {
        let Some((_, name)) = link.split_once("/video_") else { continue };
        let Some((height, after)) = name.split_once("p.mp4") else { continue };
        if !(after.is_empty() || after.starts_with(['?', '#'])) {
            continue;
        }
        let Ok(height) = height.parse::<u32>() else { continue };
        if height > 0 && formats.iter().all(|f| f.height != Some(height)) {
            formats.push(Format {
                id: format!("{height}p"),
                url: link.replace("&amp;", "&"),
                ext: Some("mp4".into()),
                width: None,
                height: Some(height),
                tbr: None,
                hls: false,
                audio: None,
            });
        }
    }
    formats.sort_by_key(|f| f.height);
    Page {
        site: crate::privacy::host_of(url).unwrap_or("Web").to_string(),
        title: meta("og:title").unwrap_or_else(|| "Video".into()).replace("&amp;", "&").replace("&quot;", "\"").replace("&#039;", "'"),
        duration: meta("og:duration").and_then(|d| d.parse().ok()).filter(|d: &f64| d.is_finite() && *d > 0.0),
        headers: vec![("Referer".into(), url.trim().to_string())],
        formats,
        only_unplayable: false,
    }
}

/// Where the player of the page at `url` asks for the video's addresses, the better qualities
/// (HLS) among them; the page itself only links to its small files.
pub fn player_address(html: &str, url: &str) -> Option<String> {
    let set = |name: &str| html.split_once(&format!("html5player.{name}('"))?.1.split('\'').next();
    let id = set("setEncodedIdVideo").filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))?;
    let number = |s: &&str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let cdn = set("setIdCdnHLS").filter(number).or_else(|| set("setIdCDN").filter(number))?;
    Some(format!("https://{}/html5player/getvideo/{id}/{cdn}", crate::privacy::host_of(url.trim())?))
}

/// The HLS playlist in the answer of [`player_address`].
pub fn player_hls(json: &str) -> Option<String> {
    let answer: Value = serde_json::from_str(json).ok()?;
    text(&answer, "hls").filter(|u| u.starts_with("https://"))
}

/// Adds the qualities of the HLS playlist found at `url`; a single file of the same height
/// stays, as in [`parse_page`].
pub fn add_hls(formats: &mut Vec<Format>, playlist: &str, url: &str) {
    let Ok(hls::Playlist::Master(master)) = hls::parse(playlist, &Location::Url(url.to_string())) else { return };
    let mut variants: Vec<_> = master.variants.iter().filter(|v| v.height.is_some_and(|h| h > 0) && hls::codecs_supported(v.codecs.as_deref())).collect();
    // Of two of one height the better one is taken.
    variants.sort_by_key(|v| std::cmp::Reverse(v.bandwidth));
    for v in variants {
        let Location::Url(address) = &v.uri else { continue };
        if !address.starts_with("https://") || formats.iter().any(|f| f.height == v.height) {
            continue;
        }
        let audio = match hls::audio_rendition(&master, v).and_then(|r| r.uri.as_ref()) {
            Some(Location::Url(sound)) if sound.starts_with("https://") => Some(sound.clone()),
            Some(_) => continue,
            None => None,
        };
        formats.push(Format {
            id: format!("{}p", v.height.unwrap_or_default()),
            url: address.clone(),
            ext: Some("mp4".into()),
            width: v.width,
            height: v.height,
            tbr: (v.bandwidth > 0).then_some(v.bandwidth as f64 / 1000.0),
            hls: true,
            audio,
        });
    }
    formats.sort_by_key(|f| f.height);
}

/// Fetches a text (at most 4 MiB) for [`page_by_links`] by `route`, the one the page was
/// opened on, even after the user switches: a switched open must ask nothing over the new one.
/// Once `abort` is set, it asks for nothing at all.
pub fn page_getter(route: String, abort: Arc<AtomicBool>) -> impl Fn(&str) -> Result<String, String> {
    move |address: &str| {
        if abort.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        crate::dash::get_text_on(&route, address, 4 << 20)
    }
}

/// The page at `url` by its direct links and those its player gets, given what asking for it
/// brought; without any, `failed`: why yt-dlp could not play it. `get` fetches a text.
pub fn page_by_links(
    failed: String,
    html: Result<String, String>,
    url: &str,
    get: &dyn Fn(&str) -> Result<String, String>,
) -> Result<Page, String> {
    let Ok(html) = html else { return Err(failed) };
    let mut page = parse_direct_links(&html, url);
    if let Some(list) = player_address(&html, url).and_then(|a| get(&a).ok()).and_then(|json| player_hls(&json))
        && let Ok(playlist) = get(&list)
    {
        add_hls(&mut page.formats, &playlist, &list);
    }
    if page.formats.is_empty() { Err(failed) } else { Ok(page) }
}

/// Why a page cannot be played, if it cannot.
pub fn unplayable_reason(page: &Page) -> Option<String> {
    if !page.formats.is_empty() {
        return None;
    }
    Some(if page.only_unplayable {
        format!(
            "{} offers this video only as separate picture and sound files or in formats playr cannot decode",
            page.site
        )
    } else {
        "the page has no video that yt-dlp can find".into()
    })
}

/// How long a page's stream addresses are reused before yt-dlp is asked again (sites sign
/// them for a limited time).
pub const CACHE_FOR: std::time::Duration = std::time::Duration::from_secs(30 * 60);

pub fn cache_fresh(age: std::time::Duration) -> bool {
    age < CACHE_FOR
}

/// The page address handed to yt-dlp: upgraded to https the way playr's own fetches are.
pub fn ytdlp_address(url: &str) -> String {
    crate::privacy::attempts(url).first().map_or_else(|| url.trim().to_string(), |a| a.url.clone())
}

/// Opens `format` of `page` for playing: a single file is read over HTTP ranges (with the
/// site's headers), so it can be sought in; HLS is fetched piece by piece. Also says whether
/// the stream came over an encrypted connection.
pub fn open(page: &Page, format: &Format, abort: Arc<AtomicBool>) -> Result<(Box<dyn Demuxer>, bool), String> {
    if format.hls {
        let video = Location::Url(format.url.clone());
        let opened = match &format.audio {
            Some(audio) => hls::open_pair(&video, &Location::Url(audio.clone()), &page.headers, abort)?,
            None => hls::open(&video, None, &page.headers, false, abort)?,
        };
        return Ok((opened.demuxer, opened.secure));
    }
    let (fetch, _) = HttpFetch::connect(&format.url, &page.headers, 1)
        .map_err(|e| {
            let no_ranges = e.contains("does not support ranged downloads") || e.contains("ignored the byte range");
            if no_ranges { format!("{} does not let this video be fetched in parts ({e})", page.site) } else { e }
        })?;
    let secure = fetch.is_encrypted();
    let source = RangeSource::new(Arc::new(fetch), abort);
    Ok((demux::open_stream(Box::new(source), format.ext.as_deref(), None)?, secure))
}

/// Opens the sound of `format` (from [`Page::sound_format`]) without its picture: HLS is
/// fetched without the picture where the playlist allows; a single file's picture bytes still
/// come in with the sound as it plays, but are not decoded.
pub fn open_sound(page: &Page, format: &Format, abort: Arc<AtomicBool>) -> Result<(Box<dyn Demuxer>, bool), String> {
    if format.hls {
        let opened = hls::open(&Location::Url(format.url.clone()), None, &page.headers, true, abort)?;
        return Ok((Box::new(demux::SoundOnly::new(opened.demuxer)), opened.secure));
    }
    let (demuxer, secure) = open(page, format, abort)?;
    Ok((Box::new(demux::SoundOnly::new(demuxer)), secure))
}

pub fn is_html(mime: Option<&str>) -> bool {
    matches!(mime, Some("text/html" | "application/xhtml+xml"))
}
