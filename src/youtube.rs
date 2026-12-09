//! YouTube: recognising its addresses, asking yt-dlp for a video's streams and captions, and
//! opening the chosen streams for playback.
//!
//! YouTube changes how its pages hand out stream addresses every few weeks, so the extraction
//! is left to yt-dlp, which keeps up. A yt-dlp installed system-wide is often stale (and then
//! finds only storyboard images), so playr keeps its own copy, fetched from the official
//! release on first use, checked against the release's SHA-256 list, and updated when it fails.
//!
//! Only streams playr can decode are offered: H.264 video and AAC-LC audio, served as separate
//! fragmented MP4 files (see [`crate::dash`]). YouTube's HE-AAC streams are left out because
//! symphonia decodes them at half rate, and live broadcasts because they are HLS only.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::dash::{self, DashDemuxer, DashFile, MergedDemuxer};
use crate::demux::Demuxer;

/// Environment variable naming a yt-dlp executable to use instead of playr's own copy.
pub const YTDLP_ENV: &str = "PLAYR_YTDLP";
/// How long yt-dlp may take to answer before it is stopped.
const YTDLP_TIMEOUT: Duration = Duration::from_secs(120);
const RELEASES: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/";

/// Whether `url` is a YouTube video address (watch page, short link, Shorts, live, embed).
pub fn is_youtube_url(url: &str) -> bool {
    video_id(url).is_some()
}

/// The 11-character video id of a YouTube address.
pub fn video_id(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let path = path.split('#').next().unwrap_or(path);
    let query = query.split('#').next().unwrap_or(query);
    let candidate = match host {
        "youtu.be" => path.split('/').next(),
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
            let mut parts = path.split('/');
            match parts.next() {
                Some("watch") => query.split('&').find_map(|kv| kv.strip_prefix("v=")),
                Some("shorts" | "live" | "embed" | "v") => parts.next(),
                _ => None,
            }
        }
        _ => None,
    }?;
    let valid = candidate.len() == 11 && candidate.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then(|| candidate.to_string())
}

pub fn list_id(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let (path, query) = path.split_once('?')?;
    let page = match host {
        "youtube.com" | "m.youtube.com" | "music.youtube.com" => matches!(path, "watch" | "playlist"),
        "youtu.be" => video_id(url).is_some(),
        _ => false,
    };
    if !page {
        return None;
    }
    let query = query.split('#').next().unwrap_or(query);
    let id = query.split('&').find_map(|kv| kv.strip_prefix("list="))?;
    let valid = id.len() >= 2 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then(|| id.to_string())
}

pub fn page_info(url: &str, abort: &AtomicBool, progress: &dyn Fn(&str)) -> Result<String, String> {
    let exe = ytdlp_candidates(progress).into_iter().next().map(|(exe, _)| exe).ok_or("playing web videos needs yt-dlp, which could not be downloaded")?;
    progress("Asking yt-dlp about the page…");
    run_quiet(&exe, &["-J", "--no-playlist", "--no-warnings", "--no-progress", "--", url], YTDLP_TIMEOUT, abort)
}

pub fn plays_video_when_list_unread(url: &str, aborted: bool) -> bool {
    video_id(url).is_some() && !aborted
}

pub fn is_youtube_list_url(url: &str) -> bool {
    list_id(url).is_some()
}

pub fn parse_playlist(json: &str) -> Result<Option<crate::spotify::Playlist>, String> {
    let data: Value = serde_json::from_str(json).map_err(|e| format!("yt-dlp sent an unreadable playlist ({e})"))?;
    if data.get("_type").and_then(Value::as_str) != Some("playlist") {
        return Ok(None);
    }
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let entries: Vec<crate::spotify::Entry> = data
        .get("entries")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|e| {
                    let id = text(e, "id").filter(|id| id.len() == 11)?;
                    Some(crate::spotify::Entry {
                        title: text(e, "title").unwrap_or_else(|| id.clone()),
                        subtitle: text(e, "channel").or_else(|| text(e, "uploader")).unwrap_or_default(),
                        duration: e.get("duration").and_then(Value::as_f64).filter(|d| *d > 0.0),
                        audio: Some(format!("https://www.youtube.com/watch?v={id}")),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if entries.is_empty() {
        return Ok(None);
    }
    let name = text(&data, "title").unwrap_or_else(|| "YouTube playlist".into());
    Ok(Some(crate::spotify::Playlist { name, entries, start: 0 }))
}

pub fn playlist(url: &str, abort: &AtomicBool, progress: &dyn Fn(&str)) -> Result<Option<crate::spotify::Playlist>, String> {
    let exe = ytdlp_candidates(progress).into_iter().next().map(|(exe, _)| exe).ok_or("playing YouTube needs yt-dlp, which could not be downloaded")?;
    progress("Reading the YouTube playlist…");
    let args = ["-J", "--flat-playlist", "--yes-playlist", "--playlist-end", "200", "--no-warnings", "--no-progress", "--", url];
    let Some(mut list) = parse_playlist(&run_quiet(&exe, &args, YTDLP_TIMEOUT, abort)?)? else { return Ok(None) };
    if let Some(id) = video_id(url) {
        let wanted = format!("https://www.youtube.com/watch?v={id}");
        list.start = list.entries.iter().position(|e| e.audio.as_deref() == Some(wanted.as_str())).unwrap_or(0);
    }
    Ok(Some(list))
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoFormat {
    pub id: String,
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Kilobits per second, 0 when unknown.
    pub bitrate: f64,
}

impl VideoFormat {
    /// "1080p", "720p60".
    pub fn label(&self) -> String {
        if self.fps > 31.0 { format!("{}p{}", self.height, self.fps.round() as u32) } else { format!("{}p", self.height) }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioFormat {
    pub id: String,
    pub url: String,
    pub language: Option<String>,
    /// "English (US) original (default)", "Polish".
    pub label: String,
    /// The track YouTube plays unless asked otherwise (the original language).
    pub default: bool,
    pub bitrate: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionKind {
    /// Written by the uploader.
    Manual,
    /// Speech recognition in the video's own language.
    Auto,
    /// Speech recognition machine-translated into another language.
    Translated,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Caption {
    /// Language code as YouTube gives it ("en", "pl-orig", "zh-Hans").
    pub code: String,
    pub label: String,
    pub kind: CaptionKind,
    pub url: String,
}

/// What yt-dlp reported about a video, cut down to what playr can play.
#[derive(Clone, Debug, PartialEq)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub channel: Option<String>,
    pub duration: Option<f64>,
    pub live: bool,
    /// Playable picture streams, highest first.
    pub video: Vec<VideoFormat>,
    /// One playable sound stream per audio language, the default one first.
    pub audio: Vec<AudioFormat>,
    /// Uploaded captions first, then automatic ones, then automatic translations.
    pub captions: Vec<Caption>,
    /// Request headers yt-dlp says the stream addresses expect.
    pub headers: Vec<(String, String)>,
}

/// The streams to play, by format id; `None` picks the default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choice {
    pub video: Option<String>,
    pub audio: Option<String>,
}

impl Video {
    /// The picture stream played unless another is chosen: the best one.
    pub fn default_video(&self) -> Option<&VideoFormat> {
        self.video.first()
    }

    pub fn default_audio(&self) -> Option<&AudioFormat> {
        self.audio.iter().find(|a| a.default).or(self.audio.first())
    }

    /// The streams `choice` selects, falling back to the defaults for anything it leaves open
    /// or names wrongly.
    pub fn pick(&self, choice: &Choice) -> (Option<&VideoFormat>, Option<&AudioFormat>) {
        let video = choice.video.as_ref().and_then(|id| self.video.iter().find(|f| &f.id == id));
        let audio = choice.audio.as_ref().and_then(|id| self.audio.iter().find(|f| &f.id == id));
        (video.or_else(|| self.default_video()), audio.or_else(|| self.default_audio()))
    }

    /// The caption track shown when captions are switched on without picking one: the
    /// uploaded track in the video's language, any uploaded track, then the automatic one.
    pub fn default_caption(&self, language: Option<&str>) -> Option<&Caption> {
        let manual = |c: &&Caption| c.kind == CaptionKind::Manual;
        let same_language = |c: &&Caption| language.is_some_and(|l| primary(&c.code) == primary(l));
        self.captions
            .iter()
            .filter(manual)
            .find(same_language)
            .or_else(|| self.captions.iter().find(manual))
            .or_else(|| self.captions.iter().find(|c| c.kind == CaptionKind::Auto))
    }
}

fn primary(code: &str) -> &str {
    code.split(['-', '_']).next().unwrap_or(code)
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn number(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

/// "English (US) original (default), medium, DRC" → "English (US) original (default)".
fn audio_label(note: &str) -> String {
    let mut label = note.trim();
    while let Some((head, tail)) = label.rsplit_once(", ") {
        if matches!(tail.trim().to_ascii_lowercase().as_str(), "low" | "medium" | "high" | "ultralow" | "drc") {
            label = head;
        } else {
            break;
        }
    }
    if matches!(label.to_ascii_lowercase().as_str(), "low" | "medium" | "high" | "ultralow" | "drc") {
        return String::new();
    }
    label.to_string()
}

/// The caption download of one language entry, preferring SRT (which YouTube serves without
/// the word-by-word markup of its WebVTT).
fn caption_url(entries: &Value) -> Option<String> {
    let entries = entries.as_array()?;
    ["srt", "vtt"].iter().find_map(|ext| {
        entries.iter().find(|e| e.get("ext").and_then(Value::as_str) == Some(ext)).and_then(|e| text(e, "url"))
    })
}

fn caption_name(entries: &Value, code: &str) -> String {
    entries
        .as_array()
        .and_then(|a| a.iter().find_map(|e| text(e, "name")))
        .unwrap_or_else(|| code.to_string())
}

/// Turns the output of `yt-dlp -J` into a [`Video`].
pub fn parse_info(json: &str) -> Result<Video, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("yt-dlp gave unreadable output ({e})"))?;
    let formats = v.get("formats").and_then(Value::as_array).cloned().unwrap_or_default();
    let is = |f: &Value, key: &str, want: &str| f.get(key).and_then(Value::as_str) == Some(want);

    let live = v.get("is_live").and_then(Value::as_bool).unwrap_or(false);
    let mut video: Vec<VideoFormat> = Vec::new();
    // A broadcast comes only as HLS, each quality with its picture and sound together.
    for f in formats.iter().filter(|_| live) {
        let hls = f.get("protocol").and_then(Value::as_str).is_some_and(|p| p.starts_with("m3u8"));
        let avc = f.get("vcodec").and_then(Value::as_str).is_some_and(|c| c.starts_with("avc1"));
        let aac = f.get("acodec").and_then(Value::as_str).is_some_and(|c| c.starts_with("mp4a"));
        let (Some(id), Some(url), Some(height)) = (text(f, "format_id"), text(f, "url"), number(f, "height")) else {
            continue;
        };
        if !(hls && avc && aac) || video.iter().any(|g| g.height == height as u32) {
            continue;
        }
        video.push(VideoFormat {
            id,
            url,
            width: number(f, "width").unwrap_or(0.0) as u32,
            height: height as u32,
            fps: number(f, "fps").unwrap_or(0.0),
            bitrate: number(f, "tbr").unwrap_or(0.0),
        });
    }
    for f in formats.iter().filter(|_| !live) {
        let avc = f.get("vcodec").and_then(Value::as_str).is_some_and(|c| c.starts_with("avc1"));
        if !(avc && is(f, "acodec", "none") && is(f, "protocol", "https") && is(f, "ext", "mp4")) {
            continue;
        }
        let (Some(id), Some(url), Some(height)) = (text(f, "format_id"), text(f, "url"), number(f, "height")) else {
            continue;
        };
        let format = VideoFormat {
            id,
            url,
            width: number(f, "width").unwrap_or(0.0) as u32,
            height: height as u32,
            fps: number(f, "fps").unwrap_or(0.0),
            bitrate: number(f, "tbr").unwrap_or(0.0),
        };
        match video.iter_mut().find(|g| g.height == format.height) {
            Some(g) if (format.fps, format.bitrate) > (g.fps, g.bitrate) => *g = format,
            Some(_) => {}
            None => video.push(format),
        }
    }
    video.sort_by(|a, b| b.height.cmp(&a.height).then(b.fps.total_cmp(&a.fps)));

    let mut audio: Vec<(AudioFormat, f64)> = Vec::new();
    for f in &formats {
        let id = text(f, "format_id").unwrap_or_default();
        if !(is(f, "acodec", "mp4a.40.2") && is(f, "vcodec", "none") && is(f, "protocol", "https")) || id.contains("drc") {
            continue;
        }
        let Some(url) = text(f, "url") else { continue };
        let language = text(f, "language");
        let note = text(f, "format_note").unwrap_or_default();
        let preference = number(f, "language_preference").unwrap_or(-1.0);
        let default = preference >= 10.0 || note.contains("default");
        let label = Some(audio_label(&note)).filter(|l| !l.is_empty()).or_else(|| language.clone()).unwrap_or_else(|| "Default".into());
        let format = AudioFormat { id, url, language, label, default, bitrate: number(f, "abr").or(number(f, "tbr")).unwrap_or(0.0) };
        match audio.iter_mut().find(|(g, _)| g.language == format.language) {
            Some((g, p)) if format.bitrate > g.bitrate => {
                *p = p.max(preference);
                *g = AudioFormat { default: g.default || format.default, ..format };
            }
            Some((g, p)) => {
                *p = p.max(preference);
                g.default |= format.default;
            }
            None => audio.push((format, preference)),
        }
    }
    if !audio.iter().any(|(a, _)| a.default) && audio.len() > 1 {
        // Without a marked default the most preferred language is the original.
        let best = audio.iter().enumerate().max_by(|x, y| x.1.1.total_cmp(&y.1.1)).map(|(i, _)| i);
        if let Some(i) = best.filter(|&i| audio[i].1 > -1.0) {
            audio[i].0.default = true;
        }
    }
    let mut audio: Vec<AudioFormat> = audio.into_iter().map(|(a, _)| a).collect();
    audio.sort_by(|a, b| b.default.cmp(&a.default).then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase())));

    let mut captions = Vec::new();
    if let Some(subs) = v.get("subtitles").and_then(Value::as_object) {
        for (code, entries) in subs {
            if code == "live_chat" {
                continue;
            }
            if let Some(url) = caption_url(entries) {
                captions.push(Caption { code: code.clone(), label: caption_name(entries, code), kind: CaptionKind::Manual, url });
            }
        }
    }
    let language = text(&v, "language");
    if let Some(auto) = v.get("automatic_captions").and_then(Value::as_object) {
        let has_orig = auto.keys().any(|k| k.ends_with("-orig"));
        let mut translated = Vec::new();
        for (code, entries) in auto {
            let Some(url) = caption_url(entries) else { continue };
            let original = if has_orig { code.ends_with("-orig") } else { language.as_deref() == Some(code.as_str()) };
            if original {
                let name = caption_name(entries, code);
                let name = name.trim_end_matches(" (Original)").to_string();
                captions.push(Caption { code: code.clone(), label: format!("{name} (auto-generated)"), kind: CaptionKind::Auto, url });
            } else {
                translated.push(Caption { code: code.clone(), label: caption_name(entries, code), kind: CaptionKind::Translated, url });
            }
        }
        translated.sort_by_key(|c| c.label.to_lowercase());
        captions.extend(translated);
    }
    captions.sort_by_key(|c| match c.kind {
        CaptionKind::Manual => 0,
        CaptionKind::Auto => 1,
        CaptionKind::Translated => 2,
    });

    let headers = v
        .get("http_headers")
        .or_else(|| formats.iter().find_map(|f| f.get("http_headers")))
        .and_then(Value::as_object)
        .map(|h| h.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect())
        .unwrap_or_default();
    Ok(Video {
        id: text(&v, "id").unwrap_or_default(),
        title: text(&v, "title").unwrap_or_else(|| "YouTube video".into()),
        channel: text(&v, "channel").or_else(|| text(&v, "uploader")),
        duration: number(&v, "duration").filter(|d| *d > 0.0),
        live,
        video,
        audio,
        captions,
        headers,
    })
}

/// Why a video that yt-dlp could read still has nothing playr can play, or `None` when it has.
pub fn unplayable_reason(video: &Video) -> Option<String> {
    if video.live && video.video.is_empty() {
        return Some("YouTube offers this live stream in no format playr can play".into());
    }
    if video.video.is_empty() && video.audio.is_empty() {
        return Some("YouTube offers no H.264 or AAC stream for this video".into());
    }
    None
}

/// The streams a [`Video`] was opened with.
pub struct Opened {
    pub demuxer: Box<dyn Demuxer>,
    pub choice: Choice,
}

/// Asks yt-dlp about the video again, for stream addresses YouTube still accepts.
pub type Refresh = Arc<dyn Fn() -> Result<Arc<Video>, String> + Send + Sync>;

/// How long a fresh answer from a [`Refresh`] serves every stream of the video that asks: the
/// picture and the sound are refused at about the same moment, and one yt-dlp run renews both.
pub const RENEWED_FOR: Duration = Duration::from_secs(60);

/// One [`Refresh`] shared by the streams of one opened video.
pub struct Renewer {
    refresh: Refresh,
    fresh_for: Duration,
    // A failed run is kept too: a stream retries its read several times, and running yt-dlp
    // again for each attempt only delays the error the user would see anyway.
    last: Mutex<Option<(Instant, Result<Arc<Video>, String>)>>,
}

impl Renewer {
    /// A renewer whose answer, good or bad, serves every stream that asks within `fresh_for`;
    /// [`open`] uses [`RENEWED_FOR`].
    pub fn new(refresh: Refresh, fresh_for: Duration) -> Self {
        Self { refresh, fresh_for, last: Mutex::new(None) }
    }

    /// The current address of the stream `format_id`. The lock is held while yt-dlp runs, so a
    /// stream that asks meanwhile waits for that answer instead of starting a second run.
    pub fn address(&self, format_id: &str) -> Result<String, String> {
        let mut last = self.last.lock().unwrap();
        let answer = match last.as_ref() {
            Some((at, answer)) if at.elapsed() < self.fresh_for => answer.clone(),
            _ => {
                let answer = (self.refresh)();
                *last = Some((Instant::now(), answer.clone()));
                answer
            }
        };
        let video = answer?;
        let video_url = video.video.iter().find(|f| f.id == format_id).map(|f| &f.url);
        let audio_url = video.audio.iter().find(|f| f.id == format_id).map(|f| &f.url);
        video_url.or(audio_url).cloned().ok_or_else(|| "YouTube no longer offers this stream".into())
    }
}

/// Connects to the chosen streams and returns them as one demuxer. With `audio_only` the
/// picture is not downloaded at all, so the video plays like a radio station; a video without
/// any sound stream is still opened with its picture.
pub fn open(video: &Video, choice: &Choice, audio_only: bool, refresh: Option<Refresh>, abort: Arc<AtomicBool>) -> Result<Opened, String> {
    if video.live {
        let (v, _) = video.pick(choice);
        // Sound only still needs one of the qualities; the smallest costs the least to fetch.
        let v = if audio_only { video.video.last() } else { v };
        let v = v.ok_or_else(|| unplayable_reason(video).unwrap_or_else(|| "no playable stream".into()))?;
        let opened = crate::hls::open(&crate::hls::Location::Url(v.url.clone()), None, &video.headers, audio_only, abort)?;
        let choice = Choice { video: (!audio_only).then(|| v.id.clone()), audio: None };
        return Ok(Opened { demuxer: opened.demuxer, choice });
    }
    let (v, a) = video.pick(choice);
    let v = v.filter(|_| !(audio_only && a.is_some()));
    // The two streams come from different servers; each costs a few round trips to open.
    let renewer = refresh.map(|refresh| Arc::new(Renewer::new(refresh, RENEWED_FOR)));
    let open_one = |url: &str, format_id: &str| -> Result<Box<dyn Demuxer + Send>, String> {
        let renew = renewer.clone().map(|r| {
            let id = format_id.to_string();
            Arc::new(move || r.address(&id)) as dash::Renew
        });
        Ok(Box::new(DashDemuxer::open(DashFile::connect_renewable(url, &video.headers, renew)?, abort.clone())?))
    };
    let (vd, ad) = std::thread::scope(|s| {
        let audio = a.map(|a| s.spawn(|| open_one(&a.url, &a.id)));
        let vd = v.map(|v| open_one(&v.url, &v.id));
        let ad = audio.map(|h| h.join().unwrap_or_else(|_| Err("internal error while opening the sound".into())));
        (vd, ad)
    });
    let (vd, ad) = (vd.transpose()?, ad.transpose()?);
    let demuxer: Box<dyn Demuxer> = match (vd, ad) {
        (Some(vd), Some(ad)) => Box::new(MergedDemuxer::new(vd, ad)),
        (Some(only), None) | (None, Some(only)) => only as Box<dyn Demuxer>,
        (None, None) => return Err(unplayable_reason(video).unwrap_or_else(|| "no playable stream".into())),
    };
    Ok(Opened { demuxer, choice: Choice { video: v.map(|f| f.id.clone()), audio: a.map(|f| f.id.clone()) } })
}

/// Downloads the caption track and parses it.
pub fn fetch_caption(caption: &Caption, headers: &[(String, String)]) -> Result<crate::subtitles::Subtitles, String> {
    let text = dash::get_text(&caption.url, headers, 16 << 20)?;
    crate::subtitles::parse(&text)
}

/// Where playr keeps its own yt-dlp.
pub fn managed_ytdlp_path() -> Option<PathBuf> {
    let name = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };
    data_dir().map(|d| d.join(name))
}

/// playr's own folder for downloaded tools and remembered settings.
pub fn data_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        env("LOCALAPPDATA").map(|d| d.join("playr"))
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support/playr"))
    } else {
        env("XDG_DATA_HOME").or_else(|| env("HOME").map(|h| h.join(".local/share"))).map(|d| d.join("playr"))
    }
}

/// The name of the standalone yt-dlp build for this platform on the release page.
pub fn release_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("yt-dlp.exe"),
        ("windows", "x86") => Some("yt-dlp_x86.exe"),
        ("windows", "aarch64") => Some("yt-dlp_arm64.exe"),
        ("linux", "x86_64") => Some("yt-dlp_linux"),
        ("linux", "aarch64") => Some("yt-dlp_linux_aarch64"),
        ("macos", _) => Some("yt-dlp_macos"),
        _ => None,
    }
}

/// The SHA-256 the release's `SHA2-256SUMS` file lists for `asset`.
pub fn expected_sha256(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.trim().split_once(char::is_whitespace)?;
        let name = name.trim().trim_start_matches('*');
        (name == asset && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hash.to_ascii_lowercase())
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Fetches the current yt-dlp release into `dest`, verified against its published checksum.
pub fn download_ytdlp(dest: &Path) -> Result<(), String> {
    let asset = release_asset().ok_or("there is no yt-dlp build for this system; install yt-dlp and set PLAYR_YTDLP")?;
    download_ytdlp_from(RELEASES, asset, dest)
}

/// [`download_ytdlp`] from the release folder `base` (ending in `/`), for the build `asset`.
pub fn download_ytdlp_from(base: &str, asset: &str, dest: &Path) -> Result<(), String> {
    let sums = dash::get_text(&format!("{base}SHA2-256SUMS"), &[], 1 << 20)?;
    let expected = expected_sha256(&sums, asset).ok_or("the yt-dlp release lists no checksum for this system")?;
    let resp = crate::privacy::fetch(&format!("{base}{asset}"), |a| {
        dash::agent_with(a.https_only).get(&a.url).call().map_err(|e| format!("cannot download yt-dlp: {e}"))
    })?;
    let mut bytes = Vec::new();
    resp.into_body()
        .into_reader()
        .take(256 << 20)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot download yt-dlp: {e}"))?;
    if sha256_hex(&bytes) != expected {
        return Err("the downloaded yt-dlp does not match its published checksum".into());
    }
    let dir = dest.parent().ok_or("bad yt-dlp path")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let partial = dest.with_extension("part");
    std::fs::write(&partial, &bytes).map_err(|e| format!("cannot save yt-dlp: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&partial, dest).map_err(|e| format!("cannot save yt-dlp: {e}"))
}

fn on_path(name: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| {
        exts.iter().map(|ext| dir.join(format!("{name}{ext}"))).find(|p| p.is_file())
    })
}

/// What every yt-dlp run starts with: check certificates against the system's store rather
/// than yt-dlp's bundled list, which lacks the authority a company proxy that inspects HTTPS
/// signs with (seen as "CERTIFICATE_VERIFY_FAILED ... unable to get local issuer certificate").
pub const YTDLP_BASE_ARGS: [&str; 2] = ["--compat-options", "no-certifi"];

/// The full argument list yt-dlp is run with for `args`.
pub fn ytdlp_command_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    YTDLP_BASE_ARGS.iter().copied().chain(args.iter().copied()).collect()
}

/// `target` as yt-dlp is to read it from its standard input, where, unlike in its arguments,
/// other programs cannot see it. `None` when it would be read as something else there: yt-dlp
/// takes the input for the system's code page, whatever it is told, and ` #` for a comment.
pub fn private_target(target: &str) -> Option<String> {
    let mut out = String::new();
    // Only an address itself: in a search, the words would change.
    let scheme = |s: &str| target.get(..s.len()).is_some_and(|t| t.eq_ignore_ascii_case(s));
    let address = scheme("https://") || scheme("http://");
    let host_ends = target.find("://").filter(|_| address).map(|i| target[i + 3..].find(['/', '?', '#']).map_or(target.len(), |j| i + 3 + j));
    for (i, c) in target.char_indices() {
        if c.is_ascii() {
            out.push(c);
        } else if host_ends.is_some_and(|end| i >= end) {
            let mut buf = [0; 4];
            c.encode_utf8(&mut buf).bytes().for_each(|b| out.push_str(&format!("%{b:02X}")));
        } else {
            return None;
        }
    }
    let comment = out.starts_with(['#', ';', ']']) || out.contains(" #");
    (!out.is_empty() && out == out.trim() && !comment && !out.contains(|c: char| c.is_ascii_control())).then_some(out)
}

/// YouTube refuses the user's server, which asked without cookies.
pub const NO_COOKIES_VIA: &str = "YouTube refuses your server: it asks it to sign in, to prove it is not a bot. Set a cookies file in the Via server window, or untick Via server";

/// Runs yt-dlp without a console window, giving up after `timeout` or when `abort` is set.
/// Returns its standard output, or its last error line when it fails.
pub fn run_quiet(program: &Path, args: &[&str], timeout: Duration, abort: &AtomicBool) -> Result<String, String> {
    crate::via::ensure(abort)?;
    let via = crate::via::proxy_url();
    // The cookies were chosen before the route was looked at here, and it may have changed.
    let cookies = args.iter().position(|a| *a == "--cookies").and_then(|i| args.get(i + 1));
    let for_via = cookies.map(|c| crate::cookies::ytdlp_via_copy_path().is_some_and(|p| p == Path::new(c)));
    if for_via.is_some_and(|for_via| for_via != via.is_some()) {
        return Err(crate::via::SWITCHED.into());
    }
    // yt-dlp's own settings file could add other cookies or another proxy.
    let args: Vec<&str> = via.iter().flat_map(|url| ["--ignore-config", "--proxy", url.as_str()]).chain(args.iter().copied()).collect();
    let target = match args[..] {
        [.., "--", target] => private_target(target),
        _ => None,
    };
    let mut command_args = ytdlp_command_args(&args);
    if target.is_some() {
        command_args.truncate(command_args.len() - 2);
        command_args.extend(["--batch-file", "-"]);
    }
    let mut cmd = Command::new(program);
    let input = if target.is_some() { Stdio::piped() } else { Stdio::null() };
    cmd.args(command_args).stdin(input).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    if let (Some(target), Some(mut input)) = (target, child.stdin.take()) {
        // Off this thread: a program that does not read must not hold up cancelling.
        std::thread::spawn(move || {
            let _ = std::io::Write::write_all(&mut input, format!("{target}\n").as_bytes());
        });
    }
    // yt-dlp writes in the system's code page, which need not be UTF-8.
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stdout.read_to_end(&mut s);
        String::from_utf8_lossy(&s).into_owned()
    });
    let err = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s);
        String::from_utf8_lossy(&s).into_owned()
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if abort.load(Ordering::Relaxed) || started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if abort.load(Ordering::Relaxed) { "cancelled".into() } else { "yt-dlp took too long to answer".into() });
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if status.success() {
        Ok(stdout)
    } else {
        let line = stderr.lines().rev().find(|l| l.contains("ERROR")).or(stderr.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with("Reading URLs from")));
        if via.is_some() && stderr.contains("not a bot") {
            return Err(if args.contains(&"--cookies") {
                "YouTube refuses your server: the cookies file in the Via server window no longer works there. Export a fresh one from your browser, or untick Via server".into()
            } else {
                NO_COOKIES_VIA.into()
            });
        }
        Err(line.map_or_else(|| format!("yt-dlp failed ({status})"), |l| l.trim().trim_start_matches("ERROR: ").to_string()))
    }
}

fn ask(exe: &Path, url: &str, js_runtime: Option<&str>, cookies: Option<&Path>, abort: &AtomicBool) -> Result<Video, String> {
    let mut args = vec!["-J", "--no-playlist", "--no-warnings", "--no-progress"];
    // It would turn YouTube's refusal of the server into a video without formats.
    if !crate::via::is_on() {
        args.push("--ignore-no-formats-error");
    }
    if let Some(runtime) = js_runtime {
        args.extend(["--js-runtimes", runtime]);
    }
    let cookies = cookies.map(|c| c.to_string_lossy().into_owned());
    if let Some(c) = &cookies {
        args.extend(["--cookies", c.as_str()]);
    }
    args.extend(["--", url]);
    parse_info(&run_quiet(exe, &args, YTDLP_TIMEOUT, abort)?)
}

/// How far a search result's length may be from the length Spotify gives before it counts as a
/// different recording (a live version, a mix, a compilation).
pub fn duration_tolerance(expected: f64) -> f64 {
    (expected * 0.1).max(15.0)
}

/// Which search result to play: the first (YouTube ranks by relevance) whose length is within
/// [`duration_tolerance`] of `expected`, else the first one. `results` holds each result's
/// length, if known.
pub fn pick_search_result(results: &[Option<f64>], expected: Option<f64>) -> Option<usize> {
    if results.is_empty() {
        return None;
    }
    let Some(expected) = expected else { return Some(0) };
    let tolerance = duration_tolerance(expected);
    Some(results.iter().position(|d| d.is_some_and(|d| (d - expected).abs() <= tolerance)).unwrap_or(0))
}

/// Ids and lengths of the videos in a `yt-dlp -J --flat-playlist ytsearchN:` answer.
pub fn parse_search(json: &str) -> Result<Vec<(String, Option<f64>)>, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("yt-dlp gave unreadable output ({e})"))?;
    Ok(v.get("entries")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| Some((text(e, "id").filter(|id| id.len() == 11)?, number(e, "duration"))))
                .collect()
        })
        .unwrap_or_default())
}

/// Finds `query` on YouTube and returns the watch address of the best match for a recording
/// `expected` seconds long.
pub fn search(queries: &[String], expected: Option<f64>, abort: &AtomicBool, progress: &dyn Fn(&str)) -> Result<String, String> {
    let exe = ytdlp_candidates(progress).into_iter().next().map(|(exe, _)| exe).ok_or("searching YouTube needs yt-dlp, which could not be downloaded")?;
    let mut fallback = None;
    for query in queries {
        let search = format!("ytsearch5:{query}");
        let args = ["-J", "--flat-playlist", "--no-warnings", "--no-progress", "--", search.as_str()];
        let results = match run_quiet(&exe, &args, YTDLP_TIMEOUT, abort).and_then(|json| parse_search(&json)) {
            Ok(results) => results,
            Err(_) if fallback.is_some() && !abort.load(Ordering::Relaxed) => break,
            Err(e) => return Err(e),
        };
        let lengths: Vec<Option<f64>> = results.iter().map(|r| r.1).collect();
        let Some(best) = pick_search_result(&lengths, expected) else { continue };
        let url = format!("https://www.youtube.com/watch?v={}", results[best].0);
        let fits = match (expected, lengths[best]) {
            (Some(want), Some(got)) => (got - want).abs() <= duration_tolerance(want),
            _ => true,
        };
        if fits {
            return Ok(url);
        }
        fallback.get_or_insert(url);
    }
    let first = queries.first().map_or("", String::as_str);
    fallback.ok_or_else(|| format!("nothing found on YouTube for \u{201c}{first}\u{201d}"))
}

/// Runs playr's yt-dlp (downloading it first if needed) with `args`.
pub fn run_ytdlp(args: &[&str], abort: &AtomicBool, progress: &dyn Fn(&str)) -> Result<String, String> {
    let exe = ytdlp_candidates(progress).into_iter().next().map(|(exe, _)| exe).ok_or("browsing YouTube needs yt-dlp, which could not be downloaded")?;
    run_quiet(&exe, args, YTDLP_TIMEOUT, abort)
}

/// The yt-dlp executables to try, best first, each flagged when it is playr's own copy (which
/// may be updated). Downloads playr's copy if there is none yet.
fn ytdlp_candidates(progress: &dyn Fn(&str)) -> Vec<(PathBuf, bool)> {
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(p) = std::env::var_os(YTDLP_ENV).filter(|p| !p.is_empty()) {
        candidates.push((PathBuf::from(p), false));
        return candidates;
    }
    if let Some(managed) = managed_ytdlp_path() {
        if !managed.is_file() {
            progress("Downloading yt-dlp, which playr uses to read YouTube (one time)…");
            if let Err(e) = download_ytdlp(&managed) {
                progress(&format!("Could not download yt-dlp: {e}"));
            }
        }
        if managed.is_file() {
            candidates.push((managed, true));
        }
    }
    if let Some(system) = on_path("yt-dlp") {
        candidates.push((system, false));
    }
    candidates
}

/// Set once playr's yt-dlp has been updated in this run; one update is enough.
static UPDATED: AtomicBool = AtomicBool::new(false);

/// A JavaScript runtime yt-dlp can use for YouTube's signature puzzles, if one is installed.
fn js_runtime() -> Option<&'static str> {
    ["deno", "node", "bun"].into_iter().find(|name| on_path(name).is_some())
}

/// The (JavaScript runtime, cookie file) pairs to try yt-dlp with, in order: plain first, then
/// with the runtime, then with the cookies (and the runtime, which signed-in requests need).
pub fn attempts<'a>(runtime: Option<&'a str>, cookies: Option<&'a Path>) -> Vec<(Option<&'a str>, Option<&'a Path>)> {
    let mut list = vec![(None, None)];
    if runtime.is_some() {
        list.push((runtime, None));
    }
    if cookies.is_some() {
        list.push((runtime, cookies));
    }
    list
}

/// Asks yt-dlp about `url`, sending the cookies in the Netscape file `cookies` if given.
/// `progress` is told what is going on while it takes long.
pub fn resolve(url: &str, cookies: Option<&Path>, abort: &AtomicBool, progress: &dyn Fn(&str)) -> Result<Video, String> {
    let candidates = ytdlp_candidates(progress);
    if candidates.is_empty() {
        return Err("playing YouTube needs yt-dlp, which could not be downloaded; install it or set PLAYR_YTDLP".into());
    }
    // Signed-in requests make YouTube demand a JavaScript puzzle be solved before it hands out
    // stream addresses, so cookies are only a fallback for videos that refuse anonymous
    // viewers (age limits, "confirm you are not a bot"), and go together with a runtime.
    let mut attempts = attempts(js_runtime(), cookies);
    // YouTube asks a server to sign in, so the cookies set up for via are used at once.
    if crate::via::is_on() && cookies.is_some() {
        attempts.reverse();
    }
    let mut first_error = None;
    for (exe, managed) in candidates {
        loop {
            for &(runtime, cookies) in &attempts {
                progress(if cookies.is_some() {
                    "Asking YouTube for the video's streams (with your cookies)…"
                } else {
                    "Asking YouTube for the video's streams…"
                });
                let attempt = ask(&exe, url, runtime, cookies, abort);
                if abort.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let failure = match attempt {
                    Ok(video) => match unplayable_reason(&video) {
                        None => return Ok(video),
                        Some(why) if video.live => return Err(why),
                        Some(why) => why,
                    },
                    Err(e) => e,
                };
                first_error.get_or_insert(failure);
            }
            // YouTube may have changed under this yt-dlp: update it (once per run) and retry.
            if !managed || UPDATED.swap(true, Ordering::Relaxed) {
                break;
            }
            progress("Updating yt-dlp…");
            if run_quiet(&exe, &["-U"], YTDLP_TIMEOUT, abort).is_err() && download_ytdlp(&exe).is_err() {
                break;
            }
        }
    }
    Err(first_error.unwrap_or_else(|| "yt-dlp failed".into()))
}
