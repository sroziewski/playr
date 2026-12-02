//! Browsing Spotify without a browser: a search (of everything, or of one kind such as
//! songs or podcasts), an artist's top tracks and releases, a podcast's newest episodes, and a
//! search inside an artist or podcast; the artists and podcasts opened recently are remembered
//! across runs. Picking something plays its Spotify link the usual way (see
//! [`crate::spotify`]).
//!
//! The lists come from the GraphQL service ("pathfinder") Spotify's own web player asks. Its
//! public Web API refuses the token that Spotify's embed pages hand out to anyone
//! (`429 QUOTA_EXCEEDED`), and the web player's own token needs a one-time code computed from a
//! secret Spotify rotates. Pathfinder accepts the embed token, signed in when the cookies file
//! holds a spotify.com session, anonymous otherwise.
//!
//! Pathfinder runs only queries it knows, named by the SHA-256 of their text ("persisted
//! queries"). [`DEFAULT_HASHES`] were read from the web player of November 2026. When Spotify
//! retires one (`412 Invalid query hash`), the current ones are read again from the web
//! player's scripts, once per run.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::browse::{Keyed, ListingOf, NavOf, Searching};
use crate::cookies::CookieJar;

/// Results asked for at a time.
pub const PAGE: usize = 10;
pub const RECENT_LIMIT: usize = 8;
/// Results of each kind in a search of everything.
pub const ALL_PER_KIND: usize = 5;
/// Search results looked through for the ones of one artist or podcast.
pub const IN_CHANNEL_LIMIT: usize = 50;
const ANSWER_LIMIT: u64 = 8 << 20;
const SCRIPT_LIMIT: u64 = 32 << 20;

pub const API_URL: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
pub const API_ENV: &str = "PLAYR_SPOTIFY_API";
pub const WEB_URL: &str = "https://open.spotify.com/";
pub const WEB_ENV: &str = "PLAYR_SPOTIFY_WEB";
/// An embed page that has stayed up for over a decade; any public embed page carries a token.
pub const TOKEN_PAGE: &str = "track/4cOdK2wGLETKBW3PvgPWqT";
/// A desktop browser in full: a shorter one is served the mobile web player, whose scripts differ.
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub const DEFAULT_HASHES: &[(&str, &str)] = &[
    ("searchDesktop", "eef7cc54888d91bdd6802623477873caa3948ae173a0c34fd86827b267e94c03"),
    ("searchTracks", "b02683192a98dde7966b5e6655a79eeb62713eab703eda9902c932818dd52751"),
    ("searchArtists", "7bf95d754fdbe32c8b161fbbe54d1ae50974900df4dce4c8f1afcbcad153224d"),
    ("searchAlbums", "202cb3305e31e5a0767ba7925f28bd728cf8f8b0217e6da43909056071cd70e9"),
    ("searchPlaylists", "d520014e748f9ea44f7707d8df1819867ac1205e8b7f3e28f22fe5fc858921b1"),
    ("searchPodcasts", "0195d9f61b43606d490bca64c3456e3593528cea6cc05c7e822c7c42beed0f4e"),
    ("searchEpisodes", "dbc56e15e7c1254f11d499e8647343bbf28a5594e14a8f5c8b1e7eee67a55740"),
    ("queryArtistOverview", "eafb1620d783ece118e72fbfede2b0064483e029d3c1aafafa1c2de0e25a89e7"),
    ("queryPodcastEpisodes", "3539d746cf882f3909660de40b4ef472b3f5893a0761d617c282541de5d412c5"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Track,
    Artist,
    Album,
    Playlist,
    Show,
    Episode,
}

impl Kind {
    /// The word in its `open.spotify.com/<word>/<id>` link and its `spotify:<word>:<id>` URI.
    pub fn path(self) -> &'static str {
        match self {
            Kind::Track => "track",
            Kind::Artist => "artist",
            Kind::Album => "album",
            Kind::Playlist => "playlist",
            Kind::Show => "show",
            Kind::Episode => "episode",
        }
    }

    fn from_path(path: &str) -> Option<Kind> {
        Some(match path {
            "track" => Kind::Track,
            "artist" => Kind::Artist,
            "album" => Kind::Album,
            "playlist" => Kind::Playlist,
            "show" => Kind::Show,
            "episode" => Kind::Episode,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Track => "Song",
            Kind::Artist => "Artist",
            Kind::Album => "Album",
            Kind::Playlist => "Playlist",
            Kind::Show => "Podcast",
            Kind::Episode => "Episode",
        }
    }
}

/// What a search looks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Filter {
    /// A few of every kind, without more pages.
    #[default]
    All,
    Tracks,
    Artists,
    Albums,
    Playlists,
    Podcasts,
    Episodes,
}

impl Filter {
    pub const EVERY: [Filter; 7] =
        [Filter::All, Filter::Tracks, Filter::Artists, Filter::Albums, Filter::Playlists, Filter::Podcasts, Filter::Episodes];

    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Tracks => "Songs",
            Filter::Artists => "Artists",
            Filter::Albums => "Albums",
            Filter::Playlists => "Playlists",
            Filter::Podcasts => "Podcasts",
            Filter::Episodes => "Episodes",
        }
    }

    /// The pathfinder operation and the key of its results under `searchV2`.
    fn operation(self) -> (&'static str, &'static str) {
        match self {
            Filter::All => ("searchDesktop", ""),
            Filter::Tracks => ("searchTracks", "tracksV2"),
            Filter::Artists => ("searchArtists", "artists"),
            Filter::Albums => ("searchAlbums", "albumsV2"),
            Filter::Playlists => ("searchPlaylists", "playlists"),
            Filter::Podcasts => ("searchPodcasts", "podcasts"),
            Filter::Episodes => ("searchEpisodes", "episodes"),
        }
    }
}

/// An artist or a podcast: what a YouTube channel is to the YouTube window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Channel {
    /// [`Kind::Artist`] or [`Kind::Show`].
    pub kind: Kind,
    pub id: String,
    /// Empty for a channel opened from a link, until its page arrives.
    pub name: String,
}

impl Channel {
    pub fn url(&self) -> String {
        format!("https://open.spotify.com/{}/{}", self.kind.path(), self.id)
    }

    pub fn uri(&self) -> String {
        format!("spotify:{}:{}", self.kind.path(), self.id)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub kind: Kind,
    pub id: String,
    /// `spotify:<kind>:<id>`, which tells apart a song and an album that share an id.
    pub uri: String,
    pub title: String,
    /// The artists of a song, "Album · 2006", the owner of a playlist, the podcast of an
    /// episode, the publisher of a podcast.
    pub subtitle: String,
    pub duration: Option<f64>,
    /// When an episode came out, seconds since the Unix epoch.
    pub released: Option<i64>,
    pub image: Option<String>,
    /// The first artist of a song or album, the podcast of an episode.
    pub channel: Option<Channel>,
    pub playable: bool,
}

impl Item {
    pub fn url(&self) -> String {
        format!("https://open.spotify.com/{}/{}", self.kind.path(), self.id)
    }

    /// The artist or podcast this item is, which opens rather than plays.
    pub fn as_channel(&self) -> Option<Channel> {
        matches!(self.kind, Kind::Artist | Kind::Show).then(|| Channel { kind: self.kind, id: self.id.clone(), name: self.title.clone() })
    }
}

impl Keyed for Item {
    fn key(&self) -> &str {
        &self.uri
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Query {
    Search { text: String, filter: Filter },
    /// An artist's top tracks and releases, or a podcast's newest episodes.
    Channel { channel: Channel },
    InChannel { channel: Channel, text: String },
}

impl Searching for Query {
    fn is_search(&self) -> bool {
        matches!(self, Query::Search { .. })
    }
}

pub type Listing = ListingOf<Channel, Item>;
pub type Nav = NavOf<Query, Channel, Item>;

/// The artist or podcast of a Spotify link (`open.spotify.com/artist/<id>`,
/// `spotify:show:<id>`, …), its name not yet known.
pub fn channel_from(input: &str) -> Option<Channel> {
    let (kind, id) = crate::spotify::parse_url(input)?;
    let kind = match kind {
        crate::spotify::Kind::Artist => Kind::Artist,
        crate::spotify::Kind::Show => Kind::Show,
        _ => return None,
    };
    Some(Channel { kind, id, name: String::new() })
}

/// What `input` asks for: an artist or podcast link opens it, anything else is searched for
/// with `filter`. `None` for blank input.
pub fn query_for(input: &str, filter: Filter) -> Option<Query> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    Some(match channel_from(text) {
        Some(channel) => Query::Channel { channel },
        None => Query::Search { text: text.to_string(), filter },
    })
}

/// The artist of a link pasted into the player, which opens the Spotify window on it. A
/// podcast link is not one: it plays, the whole feed.
pub fn artist_link(input: &str) -> Option<Channel> {
    channel_from(input).filter(|c| c.kind == Kind::Artist)
}

/// The operation and variables of the page of `query` after the first `have` results.
pub fn operation(query: &Query, have: usize) -> (&'static str, Value) {
    let search = |text: &str, offset: usize, limit: usize| {
        json!({
            "searchTerm": text.trim(),
            "offset": offset,
            "limit": limit,
            "numberOfTopResults": 20,
            "includeAudiobooks": false,
            "includePreReleases": false,
            "includeAuthors": false,
        })
    };
    match query {
        Query::Search { text, filter: Filter::All } => {
            let mut vars = search(text, 0, ALL_PER_KIND);
            vars["numberOfTopResults"] = json!(ALL_PER_KIND);
            vars["includeLocalConcertsField"] = json!(false);
            vars["includeArtistHasConcertsField"] = json!(false);
            ("searchDesktop", vars)
        }
        Query::Search { text, filter } => (filter.operation().0, search(text, have, PAGE)),
        Query::Channel { channel } if channel.kind == Kind::Show => {
            ("queryPodcastEpisodes", json!({ "uri": channel.uri(), "offset": have, "limit": PAGE }))
        }
        Query::Channel { channel } => ("queryArtistOverview", json!({ "uri": channel.uri(), "locale": "", "includePrerelease": false })),
        Query::InChannel { channel, text } => {
            let op = if channel.kind == Kind::Show { "searchEpisodes" } else { "searchTracks" };
            (op, search(&format!("{} {}", channel.name, text.trim()), 0, IN_CHANNEL_LIMIT))
        }
    }
}

/// The JSON body pathfinder takes for a persisted query.
pub fn request_body(operation: &str, hash: &str, variables: &Value) -> String {
    json!({
        "variables": variables,
        "operationName": operation,
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } },
    })
    .to_string()
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn split_uri(uri: &str) -> Option<(Kind, String)> {
    let mut parts = uri.strip_prefix("spotify:")?.split(':');
    let kind = Kind::from_path(parts.next()?)?;
    let id = parts.next()?;
    (parts.next().is_none() && !id.is_empty()).then(|| (kind, id.to_string()))
}

/// The picture closest to 300 pixels wide among `sources`; the first when none give a width.
fn image(sources: Option<&Value>) -> Option<String> {
    let list = sources?.as_array()?;
    let width = |s: &Value| s.get("width").and_then(Value::as_u64);
    let best = list
        .iter()
        .filter(|s| text(s, "url").is_some())
        .min_by_key(|s| width(s).map_or(u64::MAX, |w| w.abs_diff(300)))?;
    text(best, "url")
}

fn names(v: Option<&Value>) -> (Vec<String>, Option<Channel>) {
    let items = v.and_then(|a| a.get("items")).and_then(Value::as_array).cloned().unwrap_or_default();
    let names = items.iter().filter_map(|a| a.pointer("/profile/name").and_then(Value::as_str)).map(|s| s.trim().to_string()).collect();
    let first = items.iter().find_map(|a| {
        let (kind, id) = split_uri(&text(a, "uri")?)?;
        let name = a.pointer("/profile/name").and_then(Value::as_str)?.trim().to_string();
        (kind == Kind::Artist).then_some(Channel { kind, id, name })
    });
    (names, first)
}

fn millis(v: &Value) -> Option<f64> {
    v.pointer("/duration/totalMilliseconds").and_then(Value::as_f64).filter(|ms| *ms > 0.0).map(|ms| ms / 1000.0)
}

/// Seconds since the Unix epoch at the start of the day an ISO 8601 date (`2026-11-27…`)
/// names.
pub fn iso_day(iso: &str) -> Option<i64> {
    let date = iso.get(..10)?;
    let mut parts = date.split('-');
    let (y, m, d): (i64, i64, i64) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days_in_month = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&d) {
        return None;
    }
    // Days from civil, after Howard Hinnant's algorithm.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400)
}

fn capitalized(word: &str) -> String {
    let lower = word.to_lowercase();
    let mut chars = lower.chars();
    chars.next().map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// One search result, top track, release or episode, whatever wraps it (`{"item":{"data":…}}`,
/// `{"data":…}`, `{"track":…}`, `{"entity":{"data":…}}`). `None` for what cannot be shown or
/// played: users, genres, removed or restricted entries.
pub fn item_of(wrapper: &Value) -> Option<Item> {
    let mut v = wrapper;
    for key in ["item", "entity", "track", "data"] {
        if let Some(inner) = v.get(key).filter(|x| x.is_object()) {
            v = inner;
        }
    }
    let uri = text(v, "uri").or_else(|| text(v, "_uri"))?;
    let (kind, id) = split_uri(&uri)?;
    let playable = v.pointer("/playability/playable").and_then(Value::as_bool).unwrap_or(true);
    let mut item = Item {
        kind,
        id,
        uri,
        title: String::new(),
        subtitle: String::new(),
        duration: None,
        released: None,
        image: None,
        channel: None,
        playable,
    };
    match kind {
        Kind::Track => {
            let (artists, first) = names(v.get("artists"));
            item.title = text(v, "name")?;
            item.subtitle = artists.join(", ");
            item.duration = millis(v);
            item.image = image(v.pointer("/albumOfTrack/coverArt/sources"));
            item.channel = first;
        }
        Kind::Artist => {
            item.title = v.pointer("/profile/name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
            item.subtitle = "Artist".into();
            item.image = image(v.pointer("/visuals/avatarImage/sources"));
        }
        Kind::Album => {
            let (artists, first) = names(v.get("artists"));
            item.title = text(v, "name")?;
            let year = v.pointer("/date/year").and_then(Value::as_i64).map(|y| y.to_string());
            let kind = text(v, "type").map_or_else(|| "Album".to_string(), |t| if t.eq_ignore_ascii_case("ep") { "EP".to_string() } else { capitalized(&t) });
            let artists = (!artists.is_empty()).then(|| artists.join(", "));
            item.subtitle = [Some(kind), artists, year].into_iter().flatten().collect::<Vec<_>>().join(" · ");
            item.image = image(v.pointer("/coverArt/sources"));
            item.channel = first;
        }
        Kind::Playlist => {
            item.title = text(v, "name")?;
            let owner = v.pointer("/ownerV2/data/name").or(v.pointer("/ownerV2/data/displayName")).and_then(Value::as_str);
            item.subtitle = match owner.map(str::trim).filter(|o| !o.is_empty()) {
                Some(owner) => format!("Playlist · {owner}"),
                None => "Playlist".into(),
            };
            item.image = image(v.pointer("/images/items/0/sources"));
        }
        Kind::Show => {
            item.title = text(v, "name")?;
            item.subtitle = v.pointer("/publisher/name").and_then(Value::as_str).map_or_else(|| "Podcast".to_string(), |p| p.trim().to_string());
            item.image = image(v.pointer("/coverArt/sources"));
        }
        Kind::Episode => {
            item.title = text(v, "name")?;
            let show = v.pointer("/podcastV2/data");
            item.subtitle = show.and_then(|s| text(s, "name")).unwrap_or_default();
            item.channel = show.and_then(|s| {
                let (kind, id) = split_uri(&text(s, "uri")?)?;
                (kind == Kind::Show).then(|| Channel { kind, id, name: item.subtitle.clone() })
            });
            item.duration = millis(v);
            item.released = v.pointer("/releaseDate/isoString").and_then(Value::as_str).and_then(iso_day);
            item.image = image(v.pointer("/coverArt/sources"));
        }
    }
    Some(item)
}

fn items_at(v: Option<&Value>) -> Vec<Value> {
    v.and_then(|x| x.get("items")).and_then(Value::as_array).cloned().unwrap_or_default()
}

fn data(json: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(json).map_err(|e| format!("Spotify sent an unreadable answer ({e})"))?;
    match value.get("data").filter(|d| d.is_object()) {
        Some(d) => Ok(d.clone()),
        None => {
            let why = value.pointer("/errors/0/message").and_then(Value::as_str).unwrap_or("no results in it");
            Err(format!("Spotify sent an answer with {why}"))
        }
    }
}

fn dedup(items: Vec<Item>) -> Vec<Item> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|i| seen.insert(i.uri.clone())).collect()
}

/// Reads a search answer. A search of everything lists artists, podcasts, songs, albums,
/// playlists and episodes, in that order, with no further page; a search of one kind may have
/// more after the `have` results already shown.
pub fn parse_search(json: &str, filter: Filter, have: usize) -> Result<Listing, String> {
    let data = data(json)?;
    let search = data.get("searchV2").ok_or("Spotify sent an answer without search results")?;
    if filter == Filter::All {
        let order = ["artists", "podcasts", "tracksV2", "albumsV2", "playlists", "episodes"];
        let items = order.iter().flat_map(|k| items_at(search.get(*k))).filter_map(|v| item_of(&v)).collect();
        return Ok(Listing { channel: None, items: dedup(items), more: false });
    }
    let section = search.get(filter.operation().1);
    let raw = items_at(section);
    let total = section.and_then(|s| s.get("totalCount")).and_then(Value::as_u64).unwrap_or(0) as usize;
    let items = dedup(raw.iter().filter_map(item_of).collect());
    // The next page starts after the items kept, so a page with none kept would be asked for
    // again and again.
    let more = !items.is_empty() && have + raw.len() < total;
    Ok(Listing { channel: None, items, more })
}

/// Reads an artist's page: the top tracks, then the popular releases.
pub fn parse_artist(json: &str) -> Result<Listing, String> {
    let data = data(json)?;
    let artist = data.get("artistUnion").filter(|a| text(a, "__typename").as_deref() != Some("NotFound"));
    let artist = artist.ok_or("Spotify has no such artist")?;
    let (kind, id) = text(artist, "uri").and_then(|u| split_uri(&u)).ok_or("Spotify sent an artist without an address")?;
    let name = artist.pointer("/profile/name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let discography = artist.get("discography");
    let mut raw = items_at(discography.and_then(|d| d.get("topTracks")));
    raw.extend(items_at(discography.and_then(|d| d.get("popularReleasesAlbums"))));
    let items = dedup(raw.iter().filter_map(item_of).collect());
    Ok(Listing { channel: Some(Channel { kind, id, name }), items, more: false })
}

/// Reads a page of a podcast's episodes, newest first, after the `have` already shown.
pub fn parse_episodes(json: &str, have: usize) -> Result<Listing, String> {
    let data = data(json)?;
    let show = data.get("podcastUnionV2").filter(|a| text(a, "__typename").as_deref() != Some("NotFound"));
    let show = show.ok_or("Spotify has no such podcast")?;
    let (kind, id) = text(show, "uri").and_then(|u| split_uri(&u)).ok_or("Spotify sent a podcast without an address")?;
    let name = text(show, "name").unwrap_or_default();
    let page = show.get("episodesV2");
    let raw = items_at(page);
    let total = page.and_then(|p| p.get("totalCount")).and_then(Value::as_u64).unwrap_or(0) as usize;
    let next = page.and_then(|p| p.pointer("/pagingInfo/nextOffset")).is_some_and(|n| !n.is_null());
    let channel = Channel { kind, id, name };
    let items: Vec<Item> = raw
        .iter()
        .filter_map(item_of)
        .map(|mut i| {
            i.channel.get_or_insert_with(|| channel.clone());
            if i.subtitle.is_empty() {
                i.subtitle = channel.name.clone();
            }
            i
        })
        .collect();
    let items = dedup(items);
    let more = next && !items.is_empty() && have + raw.len() < total;
    Ok(Listing { channel: Some(channel.clone()), items, more })
}

/// Reads a search inside `channel`: the songs on which the artist plays, or the episodes of
/// the podcast, among the search results.
pub fn parse_in_channel(json: &str, channel: &Channel) -> Result<Listing, String> {
    let data = data(json)?;
    let search = data.get("searchV2").ok_or("Spotify sent an answer without search results")?;
    let uri = channel.uri();
    let (key, owners): (&str, fn(&Value) -> Vec<String>) = if channel.kind == Kind::Show {
        ("episodes", |v| v.pointer("/data/podcastV2/data/uri").and_then(Value::as_str).map(str::to_string).into_iter().collect())
    } else {
        ("tracksV2", |v| {
            items_at(v.pointer("/item/data/artists")).iter().filter_map(|a| text(a, "uri")).collect()
        })
    };
    let items = items_at(search.get(key)).iter().filter(|v| owners(v).contains(&uri)).filter_map(item_of).collect();
    Ok(Listing { channel: Some(channel.clone()), items: dedup(items), more: false })
}

/// The token in an embed page and when it expires (milliseconds since the Unix epoch).
pub fn parse_token(html: &str) -> Result<(String, Option<u64>), String> {
    let marker = "<script id=\"__NEXT_DATA__\" type=\"application/json\">";
    let start = html.find(marker).ok_or("Spotify sent a page without a session")? + marker.len();
    let end = html[start..].find("</script>").ok_or("Spotify sent a cut-off page")? + start;
    let page: Value = serde_json::from_str(&html[start..end]).map_err(|e| format!("Spotify sent an unreadable page ({e})"))?;
    let session = page.pointer("/props/pageProps/state/settings/session").ok_or("Spotify sent a page without a session")?;
    let token = text(session, "accessToken").ok_or("Spotify sent a page without a session")?;
    Ok((token, session.get("accessTokenExpirationTimestampMs").and_then(Value::as_u64)))
}

/// Every `"<name>","query","<sha256>"` a web player script defines.
pub fn scan_hashes(js: &str) -> HashMap<String, String> {
    let marker = "\",\"query\",\"";
    let mut found = HashMap::new();
    let mut from = 0;
    while let Some(at) = js[from..].find(marker).map(|i| i + from) {
        from = at + marker.len();
        let hash = js.get(from..from + 64).unwrap_or("");
        let name_start = js[..at].rfind('"').map_or(at, |i| i + 1);
        let name = &js[name_start..at];
        let hash_ok = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && js[from + 64..].starts_with('"');
        if hash_ok && !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric()) {
            found.insert(name.to_string(), hash.to_string());
        }
    }
    found
}

/// The web player's main script among the scripts of `page`, an absolute address; a path is
/// read against the page's address.
pub fn main_script(html: &str, page: &str) -> Option<String> {
    let src = html.split('"').find(|s| s.contains("/web-player/web-player.") && s.ends_with(".js") && !s.contains(char::is_whitespace))?;
    if src.starts_with("https://") || src.starts_with("http://") {
        return Some(src.to_string());
    }
    let scheme_end = page.find("://")? + 3;
    let origin = &page[..page[scheme_end..].find('/').map_or(page.len(), |i| i + scheme_end)];
    if let Some(rest) = src.strip_prefix("//") {
        return Some(format!("{}{rest}", &page[..scheme_end]));
    }
    if src.starts_with('/') {
        return Some(format!("{origin}{src}"));
    }
    let dir = page.rfind('/').filter(|&i| i >= scheme_end).map_or_else(|| format!("{origin}/"), |i| page[..=i].to_string());
    Some(format!("{dir}{src}"))
}

/// The addresses a lazily loaded chunk (`xpui-routes-search`) may have next to `script`: the
/// script maps the chunk's number to its name, and the number to the content hash of the
/// chunk's `.js` and `.css` alike, so each hash is tried.
pub fn chunk_urls(js: &str, script: &str, chunk: &str) -> Vec<String> {
    let Some(dir) = script.rfind('/').map(|i| &script[..=i]) else { return Vec::new() };
    let named = format!(":\"{chunk}\"");
    let mut urls = Vec::new();
    let mut from = 0;
    while let Some(at) = js[from..].find(&named).map(|i| i + from) {
        from = at + named.len();
        let digits = js[..at].bytes().rev().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            continue;
        }
        let number = &js[at - digits..at];
        let key = format!("{number}:\"");
        let mut search = 0;
        while let Some(found) = js[search..].find(&key).map(|i| i + search) {
            search = found + key.len();
            let before_ok = found == 0 || !js.as_bytes()[found - 1].is_ascii_digit();
            let hash = js.get(search..search + 8).unwrap_or("");
            if before_ok && hash.bytes().all(|b| b.is_ascii_hexdigit()) && hash.len() == 8 && js[search + 8..].starts_with('"') {
                let url = format!("{dir}{chunk}.{hash}.js");
                if !urls.contains(&url) {
                    urls.push(url);
                }
            }
        }
    }
    urls
}

struct Session {
    token: String,
    expires_ms: Option<u64>,
    signed_in: bool,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static HASHES: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static HASHES_REFRESHED: Mutex<bool> = Mutex::new(false);

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn env_or(var: &str, default: &str) -> String {
    std::env::var(var).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn browser_headers(url: &str, cookies: Option<&CookieJar>) -> Vec<(String, String)> {
    let mut headers = vec![("User-Agent".to_string(), USER_AGENT.to_string())];
    if let Some(header) = cookies.and_then(|jar| jar.header_for(url, crate::cookies::now_unix())) {
        headers.push(("Cookie".to_string(), header));
    }
    headers
}

/// A token, from the last embed page unless `fresh`, it is about to expire, or the cookies
/// came or went since.
fn token(cookies: Option<&CookieJar>, fresh: bool) -> Result<String, String> {
    let base = env_or(crate::spotify::EMBED_ENV, crate::spotify::EMBED_BASE);
    let url = format!("{}/{TOKEN_PAGE}", base.trim_end_matches('/'));
    let headers = browser_headers(&url, cookies);
    let signed_in = headers.len() > 1;
    if !fresh
        && let Some(s) = SESSION.lock().unwrap().as_ref().filter(|s| s.signed_in == signed_in && s.expires_ms.is_none_or(|e| e > now_ms() + 60_000))
    {
        return Ok(s.token.clone());
    }
    let (token, expires_ms) = parse_token(&crate::dash::get_text_direct(&url, &headers, ANSWER_LIMIT)?)?;
    *SESSION.lock().unwrap() = Some(Session { token: token.clone(), expires_ms, signed_in });
    Ok(token)
}

fn hash(operation: &str) -> Option<String> {
    let known = HASHES.lock().unwrap();
    known
        .as_ref()
        .and_then(|h| h.get(operation).cloned())
        .or_else(|| DEFAULT_HASHES.iter().find(|(name, _)| *name == operation).map(|(_, h)| h.to_string()))
}

/// Reads the current query hashes from the web player's scripts.
pub fn refresh_hashes() -> Result<(), String> {
    let web = env_or(WEB_ENV, WEB_URL);
    let page = format!("{}/search", web.trim_end_matches('/'));
    let html = crate::dash::get_text_direct(&page, &browser_headers(&page, None), ANSWER_LIMIT)?;
    let script = main_script(&html, &page).ok_or("cannot find Spotify's web player script")?;
    let js = crate::dash::get_text_direct(&script, &browser_headers(&script, None), SCRIPT_LIMIT)?;
    let mut found = scan_hashes(&js);
    for chunk in chunk_urls(&js, &script, "xpui-routes-search") {
        if let Ok(text) = crate::dash::get_text_direct(&chunk, &browser_headers(&chunk, None), SCRIPT_LIMIT) {
            found.extend(scan_hashes(&text));
        }
    }
    if !DEFAULT_HASHES.iter().any(|(name, _)| found.contains_key(*name)) {
        return Err("cannot find Spotify's search in its web player".into());
    }
    *HASHES.lock().unwrap() = Some(found);
    Ok(())
}

/// Posts a query; the status comes back with the answer instead of as an error.
fn post(url: &str, token: &str, body: &str) -> Result<(u16, String), String> {
    use std::io::Read;
    let resp = crate::privacy::fetch(url, |a| {
        crate::dash::agent_direct(a.https_only)
            .post(&a.url)
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json;charset=UTF-8")
            .header("Accept", "application/json")
            .header("App-Platform", "WebPlayer")
            .send(body)
            .map_err(|e| format!("cannot reach Spotify: {e}"))
    })?;
    let status = resp.status().as_u16();
    let mut raw = Vec::new();
    resp.into_body()
        .into_reader()
        .take(ANSWER_LIMIT)
        .read_to_end(&mut raw)
        .map_err(|e| format!("cannot read Spotify's answer: {e}"))?;
    Ok((status, String::from_utf8_lossy(&raw).into_owned()))
}

/// Runs `operation` and returns the answer's text. A refused token is replaced once; a
/// retired query hash makes the hashes be read again from the web player, once per run.
pub fn call(operation: &str, variables: &Value, cookies: Option<&CookieJar>) -> Result<String, String> {
    let api = env_or(API_ENV, API_URL);
    let mut token = token(cookies, false)?;
    let mut new_token = false;
    let mut new_hashes = false;
    loop {
        let hash = hash(operation).ok_or_else(|| format!("no query hash for {operation}"))?;
        let (status, body) = post(&api, &token, &request_body(operation, &hash, variables))?;
        match status {
            200..=299 => return Ok(body),
            401 if !new_token => {
                token = self::token(cookies, true)?;
                new_token = true;
            }
            412 if !new_hashes && !std::mem::replace(&mut *HASHES_REFRESHED.lock().unwrap(), true) => {
                refresh_hashes()?;
                new_hashes = true;
            }
            412 => return Err("Spotify changed its web player and playr cannot read its search any more".into()),
            429 => return Err("Spotify asks to wait before searching again".into()),
            401 | 403 => return Err("Spotify refused the request (sign in again in the browser and choose a fresh cookies file)".into()),
            _ => return Err(format!("Spotify answered with error {status}")),
        }
    }
}

/// Fetches the page of `query` after the first `have` results.
pub fn fetch(query: &Query, have: usize, cookies: Option<&CookieJar>) -> Result<Listing, String> {
    let (op, variables) = operation(query, have);
    let answer = call(op, &variables, cookies)?;
    match query {
        Query::Search { filter, .. } => parse_search(&answer, *filter, have),
        Query::Channel { channel } if channel.kind == Kind::Show => parse_episodes(&answer, have),
        Query::Channel { .. } => parse_artist(&answer),
        Query::InChannel { channel, .. } => parse_in_channel(&answer, channel),
    }
}

/// The artists and podcasts opened lately, newest first, kept in `spotify_channels.json` in
/// playr's data folder.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recent {
    pub channels: Vec<Channel>,
}

impl Recent {
    /// Puts `channel` on top; one entry per artist or podcast, the newest [`RECENT_LIMIT`]
    /// kept. A channel without a name is not recorded.
    pub fn record(&mut self, channel: &Channel) {
        if channel.name.trim().is_empty() {
            return;
        }
        self.channels.retain(|c| c.uri() != channel.uri());
        self.channels.insert(0, channel.clone());
        self.channels.truncate(RECENT_LIMIT);
    }

    pub fn remove(&mut self, channel: &Channel) {
        self.channels.retain(|c| c.uri() != channel.uri());
    }

    pub fn to_json(&self) -> String {
        let list: Vec<Value> = self.channels.iter().map(|c| json!({ "name": c.name, "url": c.url() })).collect();
        serde_json::to_string_pretty(&json!({ "channels": list })).unwrap_or_default()
    }

    /// Reads [`to_json`](Self::to_json)'s output; unreadable entries are skipped.
    pub fn parse(json: &str) -> Recent {
        let mut recent = Recent::default();
        let Ok(data) = serde_json::from_str::<Value>(json) else { return recent };
        for v in data.get("channels").and_then(Value::as_array).into_iter().flatten() {
            let (Some(name), Some(mut channel)) = (text(v, "name"), text(v, "url").and_then(|u| channel_from(&u))) else {
                continue;
            };
            channel.name = name;
            if recent.channels.len() < RECENT_LIMIT && !recent.channels.iter().any(|c| c.uri() == channel.uri()) {
                recent.channels.push(channel);
            }
        }
        recent
    }

    pub fn load(path: &Path) -> Recent {
        std::fs::read_to_string(path).map(|t| Recent::parse(&t)).unwrap_or_default()
    }

    /// Writes through a temporary file, so a crash mid-write never leaves half a list.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let partial = path.with_extension("json.part");
        std::fs::write(&partial, self.to_json()).map_err(|e| format!("cannot save the channels: {e}"))?;
        std::fs::rename(&partial, path).map_err(|e| format!("cannot save the channels: {e}"))
    }
}

pub fn recent_path() -> Option<PathBuf> {
    crate::youtube::data_dir().map(|d| d.join("spotify_channels.json"))
}

/// Pictures from Spotify's image servers, which are JPEG.
pub fn fetch_image(url: &str) -> Result<crate::browse::Rgb, String> {
    crate::browse::decode_jpeg(&crate::dash::get_bytes_direct(url, &[], 1 << 20)?)
}
