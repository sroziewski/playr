//! Netflix's catalogue, read with the user's own browser cookies: newest series and films,
//! genres, a title's seasons and episodes, and the "Top 10 today" rows. Netflix streams are
//! DRM-encrypted, so a pick is opened in the browser ([`watch_url`]); playr only browses.
//!
//! The website's Falcor endpoint (`memberapi/release/pathEvaluator`) still answers lists,
//! genres and titles, but its search came back empty since Netflix moved search to GraphQL
//! (persisted query ids that cannot be guessed). Search therefore runs over a local index of
//! the newest series and films kept in `netflix.redb`.
//!
//! Netflix has no global rating (only the profile's own thumbs) and no title data in other
//! languages, so the English title, the IMDb rating, a popularity figure and the production
//! country come from Cinemeta, the public IMDb-based catalogue of Stremio, matched by title,
//! kind and year. The original language is inferred from the first production country.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use redb::{Database, ReadableDatabase, ReadableTable};
use serde_json::{Value, json};

use crate::cookies::CookieJar;

pub const SERIES_GENRE: u64 = 83;
pub const FILMS_GENRE: u64 = 34399;
/// What one press of "Show more" adds.
pub const PAGE: usize = 20;
/// Titles fetched in one request: Netflix answers up to 200 references at once.
pub const POOL: usize = 200;
/// The search index holds at most this many of the newest titles of each kind: enough for
/// the whole catalogue of a country (a few thousand of each), with a bound on the requests.
pub const INDEX_LIMIT: usize = 8000;
/// The index is rebuilt when older than this.
pub const INDEX_MAX_AGE: u64 = 24 * 3600;
/// Cinemeta answers are kept this long; a title not found there is asked again sooner.
pub const INFO_MAX_AGE: u64 = 30 * 24 * 3600;
pub const NOT_FOUND_MAX_AGE: u64 = 7 * 24 * 3600;

pub const WEB_ENV: &str = "PLAYR_NETFLIX_WEB";
pub const WEB_URL: &str = "https://www.netflix.com";
pub const CINEMETA_ENV: &str = "PLAYR_CINEMETA";
pub const CINEMETA_URL: &str = "https://v3-cinemeta.strem.io";
pub const WIKIDATA_ENV: &str = "PLAYR_WIKIDATA";
pub const WIKIDATA_URL: &str = "https://query.wikidata.org/sparql";
/// Cinemeta results per kind that an English search looks up on Wikidata.
const ENGLISH_CANDIDATES: usize = 8;

const ANSWER_LIMIT: u64 = 8 << 20;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0 Safari/537.36";
const BOXART: &str = "_342x192";
const TITLE_FIELDS: [&str; 6] = ["title", "releaseYear", "summary", "synopsis", "seasonCount", "maturity"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Series,
    Films,
}

impl Kind {
    pub fn genre(self) -> u64 {
        match self {
            Kind::Series => SERIES_GENRE,
            Kind::Films => FILMS_GENRE,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Series => "Series",
            Kind::Films => "Films",
        }
    }

    fn cinemeta_type(self) -> &'static str {
        match self {
            Kind::Series => "series",
            Kind::Films => "movie",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Sort {
    Newest,
    AtoZ,
    ZtoA,
    Suggested,
    /// Netflix's "Top 10 today" first, then by Cinemeta popularity.
    Popular,
    /// By IMDb rating (from Cinemeta), unrated last.
    Rating,
}

impl Sort {
    pub const ALL: [Sort; 6] = [Sort::Newest, Sort::Popular, Sort::Rating, Sort::AtoZ, Sort::ZtoA, Sort::Suggested];

    pub fn label(self) -> &'static str {
        match self {
            Sort::Newest => "Newest",
            Sort::AtoZ => "A–Z",
            Sort::ZtoA => "Z–A",
            Sort::Suggested => "Suggested for you",
            Sort::Popular => "Popular",
            Sort::Rating => "Rating (IMDb)",
        }
    }

    /// The order Netflix lists the pool in; popularity and rating are sorted here, over the
    /// newest titles.
    pub fn server_key(self) -> &'static str {
        match self {
            Sort::Newest | Sort::Popular | Sort::Rating => "yr",
            Sort::AtoZ => "az",
            Sort::ZtoA => "za",
            Sort::Suggested => "su",
        }
    }

    /// Whether arranging needs every pooled title's Cinemeta data first.
    pub fn needs_info(self) -> bool {
        matches!(self, Sort::Popular | Sort::Rating)
    }
}

/// The original language a title is filtered by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    Any,
    English,
    Polish,
    Russian,
}

impl Lang {
    pub const ALL: [Lang; 4] = [Lang::Any, Lang::English, Lang::Polish, Lang::Russian];

    pub fn label(self) -> &'static str {
        match self {
            Lang::Any => "Any language",
            Lang::English => "English",
            Lang::Polish => "Polish",
            Lang::Russian => "Russian",
        }
    }

    /// The original language of a production from `countries` (Cinemeta's comma-separated
    /// list), judged by the first country; `None` for other or unknown countries.
    pub fn of_countries(countries: &str) -> Option<Lang> {
        let first = countries.split(',').next()?.trim().to_lowercase();
        match first.as_str() {
            "united states" | "usa" | "united kingdom" | "uk" | "canada" | "australia" | "ireland" | "new zealand" => {
                Some(Lang::English)
            }
            "poland" => Some(Lang::Polish),
            "russia" | "soviet union" | "russian federation" => Some(Lang::Russian),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Title {
    pub id: u64,
    pub title: String,
    pub year: Option<u32>,
    pub kind: Kind,
    pub synopsis: String,
    pub maturity: String,
    pub seasons: Option<u32>,
    pub boxart: Option<String>,
}

impl Title {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id, "title": self.title, "year": self.year, "series": self.kind == Kind::Series,
            "synopsis": self.synopsis, "maturity": self.maturity, "seasons": self.seasons, "boxart": self.boxart,
        })
    }

    fn from_json(v: &Value) -> Option<Title> {
        Some(Title {
            id: v.get("id")?.as_u64()?,
            title: v.get("title")?.as_str()?.to_string(),
            year: v.get("year").and_then(Value::as_u64).map(|y| y as u32),
            kind: if v.get("series").and_then(Value::as_bool)? { Kind::Series } else { Kind::Films },
            synopsis: v.get("synopsis").and_then(Value::as_str).unwrap_or_default().to_string(),
            maturity: v.get("maturity").and_then(Value::as_str).unwrap_or_default().to_string(),
            seasons: v.get("seasons").and_then(Value::as_u64).map(|s| s as u32),
            boxart: v.get("boxart").and_then(Value::as_str).map(str::to_string),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Genre {
    pub id: u64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Season {
    pub id: u64,
    pub name: String,
    pub short: String,
    pub episodes: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Episode {
    pub id: u64,
    pub title: String,
    pub season: u32,
    pub number: u32,
    pub synopsis: String,
    pub runtime: Option<u32>,
}

/// What Cinemeta knows of a title. `found == false` records a title Cinemeta did not have,
/// so it is not asked again on every view.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    pub found: bool,
    pub english: String,
    pub imdb: String,
    pub rating: Option<f32>,
    pub popularity: Option<f64>,
    pub country: String,
    pub at: u64,
}

impl Info {
    pub fn not_found(at: u64) -> Info {
        Info { found: false, english: String::new(), imdb: String::new(), rating: None, popularity: None, country: String::new(), at }
    }

    pub fn lang(&self) -> Option<Lang> {
        Lang::of_countries(&self.country)
    }

    pub fn is_fresh(&self, now: u64) -> bool {
        let max = if self.found { INFO_MAX_AGE } else { NOT_FOUND_MAX_AGE };
        now.saturating_sub(self.at) < max
    }

    fn to_json(&self) -> Value {
        json!({
            "found": self.found, "english": self.english, "imdb": self.imdb, "rating": self.rating,
            "popularity": self.popularity, "country": self.country, "at": self.at,
        })
    }

    fn from_json(v: &Value) -> Option<Info> {
        Some(Info {
            found: v.get("found")?.as_bool()?,
            english: v.get("english").and_then(Value::as_str).unwrap_or_default().to_string(),
            imdb: v.get("imdb").and_then(Value::as_str).unwrap_or_default().to_string(),
            rating: v.get("rating").and_then(Value::as_f64).map(|r| r as f32),
            popularity: v.get("popularity").and_then(Value::as_f64),
            country: v.get("country").and_then(Value::as_str).unwrap_or_default().to_string(),
            at: v.get("at").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

pub fn watch_url(id: u64) -> String {
    format!("https://www.netflix.com/watch/{id}")
}

pub fn title_url(id: u64) -> String {
    format!("https://www.netflix.com/title/{id}")
}

/// Opens `url` in the default browser.
pub fn open_in_browser(url: &str) -> Result<(), String> {
    let mut command = if cfg!(windows) {
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    command.spawn().map(|_| ()).map_err(|e| format!("cannot open the browser: {e}"))
}

// ---------------------------------------------------------------------------------------------
// Parsing Netflix's answers (Falcor JSON graphs).

/// `authURL` from the `/browse` page's `reactContext`; `None` when the page is not that of a
/// signed-in member (the cookies expired and Netflix showed its sign-in page instead).
pub fn parse_auth_url(html: &str) -> Option<String> {
    let at = html.find("\"authURL\":\"")? + "\"authURL\":\"".len();
    let end = html[at..].find('"')? + at;
    let raw = &html[at..end];
    let decoded = unescape_js(raw);
    (!decoded.is_empty()).then_some(decoded)
}

/// Undoes the `\xNN` and `\uNNNN` escapes of a JavaScript string literal.
fn unescape_js(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn graph(answer: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(answer).map_err(|_| "Netflix sent an answer playr cannot read".to_string())?;
    v.get("jsonGraph").cloned().ok_or_else(|| "Netflix sent an answer playr cannot read".to_string())
}

fn atom(v: Option<&Value>) -> Option<&Value> {
    v.and_then(|v| v.get("value"))
}

/// The id a `{"$type":"ref","value":["videos","123"]}` points at.
fn ref_id(v: &Value, branch: &str) -> Option<u64> {
    let path = v.get("value")?.as_array()?;
    if path.first()?.as_str()? != branch {
        return None;
    }
    let id = path.get(1)?;
    id.as_u64().or_else(|| id.as_str()?.parse().ok())
}

/// Items of a numbered Falcor range, in order, skipping the empty atoms past its end.
fn numbered(v: Option<&Value>) -> Vec<&Value> {
    let Some(map) = v.and_then(Value::as_object) else { return Vec::new() };
    let mut items: Vec<(usize, &Value)> = map.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect();
    items.sort_by_key(|(i, _)| *i);
    items.into_iter().map(|(_, v)| v).collect()
}

fn video(graph: &Value, id: u64) -> Option<Title> {
    let v = graph.get("videos")?.get(id.to_string())?;
    let title = atom(v.get("title"))?.as_str()?.trim().to_string();
    let summary = atom(v.get("summary"));
    let kind = match summary.and_then(|s| s.get("type")).and_then(Value::as_str) {
        Some("show") => Kind::Series,
        _ => Kind::Films,
    };
    Some(Title {
        id,
        title,
        year: atom(v.get("releaseYear")).and_then(Value::as_u64).map(|y| y as u32),
        kind,
        synopsis: atom(v.get("synopsis")).and_then(Value::as_str).unwrap_or_default().to_string(),
        maturity: atom(v.get("maturity"))
            .and_then(|m| m.pointer("/rating/value"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        seasons: atom(v.get("seasonCount")).and_then(Value::as_u64).map(|s| s as u32),
        boxart: v
            .get("boxarts")
            .and_then(|b| b.get(BOXART))
            .and_then(|b| atom(b.get("jpg")))
            .and_then(|j| j.get("url"))
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// The titles of `genres/<genre>/<sort>` in Netflix's order.
pub fn parse_list(answer: &str, genre: u64, sort: &str) -> Result<Vec<Title>, String> {
    let g = graph(answer)?;
    let list = g.get("genres").and_then(|x| x.get(genre.to_string())).and_then(|x| x.get(sort));
    Ok(numbered(list)
        .into_iter()
        .filter_map(|item| ref_id(item.get("reference")?, "videos"))
        .filter_map(|id| video(&g, id))
        .collect())
}

pub fn parse_subgenres(answer: &str, genre: u64) -> Result<Vec<Genre>, String> {
    let g = graph(answer)?;
    let list = g.get("genres").and_then(|x| x.get(genre.to_string())).and_then(|x| x.get("subgenres"));
    Ok(numbered(list)
        .into_iter()
        .filter_map(|s| {
            Some(Genre { id: atom(s.get("id"))?.as_u64()?, name: atom(s.get("name"))?.as_str()?.trim().to_string() })
        })
        .collect())
}

/// The position of the genre page's "Top 10 … today" row (context `mostWatched`).
pub fn parse_top10_row(answer: &str, genre: u64) -> Result<Option<usize>, String> {
    let g = graph(answer)?;
    let Some(lolomo) = g.pointer(&format!("/genres/{genre}/rw")).and_then(|r| r.get("value")).and_then(Value::as_array)
    else {
        return Ok(None);
    };
    let Some(loco_id) = lolomo.get(1).and_then(Value::as_str) else { return Ok(None) };
    let Some(rows) = g.get("locos").and_then(|l| l.get(loco_id)).and_then(Value::as_object) else { return Ok(None) };
    let mut indexed: Vec<(usize, &Value)> = rows.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect();
    indexed.sort_by_key(|(i, _)| *i);
    for (index, row) in indexed {
        let Some(list_id) = row.get("value").and_then(Value::as_array).and_then(|p| p.get(1)).and_then(Value::as_str) else {
            continue;
        };
        let context = g.get("lists").and_then(|l| l.get(list_id)).and_then(|l| atom(l.get("componentSummary"))).and_then(|c| c.get("context"));
        if context.and_then(Value::as_str) == Some("mostWatched") {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// The titles of row `row` of the genre page, in rank order.
pub fn parse_row_titles(answer: &str) -> Result<Vec<Title>, String> {
    let g = graph(answer)?;
    let Some(lists) = g.get("lists").and_then(Value::as_object) else { return Ok(Vec::new()) };
    let Some(list) = lists.values().next() else { return Ok(Vec::new()) };
    Ok(numbered(Some(list))
        .into_iter()
        .filter_map(|item| ref_id(item.get("reference")?, "videos"))
        .filter_map(|id| video(&g, id))
        .collect())
}

pub fn parse_seasons(answer: &str, show: u64) -> Result<Vec<Season>, String> {
    let g = graph(answer)?;
    let list = g.get("videos").and_then(|v| v.get(show.to_string())).and_then(|v| v.get("seasonList"));
    Ok(numbered(list)
        .into_iter()
        .filter_map(|r| ref_id(r, "seasons"))
        .filter_map(|id| {
            let s = atom(g.get("seasons")?.get(id.to_string())?.get("summary"))?;
            Some(Season {
                id,
                name: s.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                short: s.get("shortName").and_then(Value::as_str).unwrap_or_default().to_string(),
                episodes: s.get("length").and_then(Value::as_u64).unwrap_or(0) as u32,
            })
        })
        .collect())
}

pub fn parse_episodes(answer: &str, season: u64) -> Result<Vec<Episode>, String> {
    let g = graph(answer)?;
    let list = g.get("seasons").and_then(|s| s.get(season.to_string())).and_then(|s| s.get("episodes"));
    Ok(numbered(list)
        .into_iter()
        .filter_map(|r| ref_id(r, "videos"))
        .filter_map(|id| {
            let v = g.get("videos")?.get(id.to_string())?;
            let summary = atom(v.get("summary"));
            Some(Episode {
                id,
                title: atom(v.get("title"))?.as_str()?.trim().to_string(),
                season: summary.and_then(|s| s.get("season")).and_then(Value::as_u64).unwrap_or(0) as u32,
                number: summary.and_then(|s| s.get("episode")).and_then(Value::as_u64).unwrap_or(0) as u32,
                synopsis: atom(v.get("synopsis")).and_then(Value::as_str).unwrap_or_default().to_string(),
                runtime: atom(v.get("runtime")).and_then(Value::as_u64).map(|r| r as u32),
            })
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// Cinemeta.

/// The IMDb id of the Cinemeta search result that is `title` (as Netflix names it, often in
/// Polish). A result counts when its year is within one of `year` (release dates differ by
/// country; any year when unknown) and either its name matches the title (equal, or one
/// begins with the other, ignoring case and diacritics) or it is Cinemeta's top result with
/// exactly that year: Cinemeta also finds titles by their translated names, but a lower
/// result of the same year with another name is too often a different film. `None` when
/// nothing fits.
pub fn pick_cinemeta(answer: &str, title: &str, year: Option<u32>) -> Option<String> {
    let v: Value = serde_json::from_str(answer).ok()?;
    let metas = v.get("metas")?.as_array()?;
    let wanted = normalize(title).split_whitespace().collect::<Vec<_>>().join(" ");
    let year_of = |m: &Value| m.get("releaseInfo").and_then(Value::as_str).and_then(|r| r.get(..4)).and_then(|y| y.parse::<u32>().ok());
    let id_of = |m: &Value| m.get("imdb_id").or_else(|| m.get("id")).and_then(Value::as_str).filter(|id| id.starts_with("tt")).map(str::to_string);
    let named = |m: &Value| {
        let name = normalize(m.get("name").and_then(Value::as_str).unwrap_or_default()).split_whitespace().collect::<Vec<_>>().join(" ");
        // Whole words only: "Dark" fits "Dark Matter" but not "Darkness".
        let begins = |long: &str, short: &str| long.strip_prefix(short).is_some_and(|rest| rest.starts_with(' '));
        !name.is_empty() && !wanted.is_empty() && (name == wanted || begins(&name, &wanted) || begins(&wanted, &name))
    };
    let near = |m: &Value| year.is_none_or(|want| year_of(m).is_some_and(|got| got.abs_diff(want) <= 1));
    if let Some(m) = metas.iter().find(|m| near(m) && named(m) && id_of(m).is_some()) {
        return id_of(m);
    }
    let top = metas.first()?;
    let exact_year = year.is_some_and(|want| year_of(top) == Some(want));
    if exact_year { id_of(top) } else { None }
}

/// The (IMDb id, English name) of every result of a Cinemeta search, best first.
pub fn parse_cinemeta_results(answer: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<Value>(answer) else { return Vec::new() };
    let Some(metas) = v.get("metas").and_then(Value::as_array) else { return Vec::new() };
    metas
        .iter()
        .filter_map(|m| {
            let id = m.get("imdb_id").or_else(|| m.get("id"))?.as_str()?;
            let name = m.get("name")?.as_str()?.trim();
            (id.starts_with("tt") && !name.is_empty()).then(|| (id.to_string(), name.to_string()))
        })
        .collect()
}

/// The (IMDb id, Netflix id) pairs of a Wikidata SPARQL answer binding `?imdb` and `?nf`.
pub fn parse_wikidata(answer: &str) -> Vec<(String, u64)> {
    let Ok(v) = serde_json::from_str::<Value>(answer) else { return Vec::new() };
    let Some(rows) = v.pointer("/results/bindings").and_then(Value::as_array) else { return Vec::new() };
    rows.iter()
        .filter_map(|r| {
            let imdb = r.pointer("/imdb/value")?.as_str()?.to_string();
            let nf = r.pointer("/nf/value")?.as_str()?.trim().parse().ok()?;
            Some((imdb, nf))
        })
        .collect()
}

/// The SPARQL query mapping `imdb_ids` to Netflix ids (Wikidata's IMDb id P345 and Netflix
/// id P1874). Ids that are not plain letters and digits are left out, so nothing a search
/// returned can change the query.
pub fn wikidata_query(imdb_ids: &[String]) -> String {
    let values: Vec<String> =
        imdb_ids.iter().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())).map(|id| format!("\"{id}\"")).collect();
    format!("SELECT ?imdb ?nf WHERE {{ VALUES ?imdb {{ {} }} ?item wdt:P345 ?imdb ; wdt:P1874 ?nf . }}", values.join(" "))
}

pub fn parse_cinemeta_meta(answer: &str, at: u64) -> Option<Info> {
    let v: Value = serde_json::from_str(answer).ok()?;
    let m = v.get("meta")?;
    let rating = match m.get("imdbRating") {
        Some(Value::String(s)) => s.trim().parse::<f32>().ok(),
        Some(Value::Number(n)) => n.as_f64().map(|f| f as f32),
        _ => None,
    }
    .filter(|r| r.is_finite() && *r > 0.0);
    let popularity = m
        .pointer("/popularities/moviedb")
        .and_then(Value::as_f64)
        .or_else(|| m.get("popularity").and_then(Value::as_f64))
        .filter(|p| p.is_finite());
    Some(Info {
        found: true,
        english: m.get("name").and_then(Value::as_str).unwrap_or_default().trim().to_string(),
        imdb: m.get("imdb_id").or_else(|| m.get("id")).and_then(Value::as_str).unwrap_or_default().to_string(),
        rating,
        popularity,
        country: m.get("country").and_then(Value::as_str).unwrap_or_default().to_string(),
        at,
    })
}

// ---------------------------------------------------------------------------------------------
// Searching and arranging.

pub use crate::text::normalize;

/// Whether every word of `query` begins a word of the Polish title or of the English one.
pub fn matches(query: &str, title: &str, english: Option<&str>) -> bool {
    let words: Vec<String> = normalize(query).split_whitespace().map(str::to_string).collect();
    if words.is_empty() {
        return false;
    }
    let fits = |name: &str| {
        let have: Vec<String> = normalize(name).split_whitespace().map(str::to_string).collect();
        words.iter().all(|w| have.iter().any(|h| h.starts_with(w.as_str())))
    };
    fits(title) || english.is_some_and(fits)
}

/// The titles in the order and selection asked for: only those of `lang` (by Cinemeta's
/// production country; a title Cinemeta has not been asked about yet is left out until it
/// has), sorted by `sort`. Netflix's own orders (newest, A–Z, suggested) keep the order the
/// titles came in; popular puts the `top10` ids first in rank order, then the rest by
/// popularity; rating sorts by IMDb rating. Titles without the figure keep their relative
/// order after those that have it.
pub fn arrange(titles: &[Title], infos: &HashMap<u64, Info>, sort: Sort, lang: Lang, top10: &[u64]) -> Vec<Title> {
    let mut picked: Vec<Title> = titles
        .iter()
        .filter(|t| lang == Lang::Any || infos.get(&t.id).and_then(Info::lang) == Some(lang))
        .cloned()
        .collect();
    match sort {
        Sort::Popular => {
            let rank = |t: &Title| top10.iter().position(|id| *id == t.id);
            let popularity = |t: &Title| infos.get(&t.id).and_then(|i| i.popularity);
            picked.sort_by(|a, b| match (rank(a), rank(b)) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => descending(popularity(a), popularity(b)),
            });
        }
        Sort::Rating => {
            picked.sort_by(|a, b| {
                descending(infos.get(&a.id).and_then(|i| i.rating).map(f64::from), infos.get(&b.id).and_then(|i| i.rating).map(f64::from))
            });
        }
        Sort::Newest | Sort::AtoZ | Sort::ZtoA | Sort::Suggested => {}
    }
    picked
}

/// The pool to arrange for "Popular" over a whole kind: Netflix's Top 10 first (they may be
/// older than the newest titles the pool holds), then the pool without them.
pub fn with_top10(pool: &[Title], top10: &[Title]) -> Vec<Title> {
    let mut out: Vec<Title> = top10.to_vec();
    out.extend(pool.iter().filter(|t| !top10.iter().any(|x| x.id == t.id)).cloned());
    out
}

/// Higher first; missing values after all present ones (and equal among themselves, so the
/// stable sort keeps their order).
fn descending(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => y.partial_cmp(&x).unwrap_or(std::cmp::Ordering::Equal),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// English titles of the index known so far from Cinemeta, by Netflix id.
pub fn english_names(infos: &HashMap<u64, Info>) -> HashMap<u64, String> {
    infos.iter().filter(|(_, i)| i.found && !i.english.is_empty()).map(|(id, i)| (*id, i.english.clone())).collect()
}

/// The titles of `index` (of `kind`, or both when `None`) that match `query` in Polish or
/// English: titles that are the query come first, then titles that begin with it, then the
/// rest; newest first within each.
pub fn search(index: &[Title], english: &HashMap<u64, String>, query: &str, kind: Option<Kind>) -> Vec<Title> {
    let mut found: Vec<Title> = index
        .iter()
        .filter(|t| kind.is_none_or(|k| t.kind == k))
        .filter(|t| matches(query, &t.title, english.get(&t.id).map(String::as_str)))
        .cloned()
        .collect();
    let wanted = normalize(query).split_whitespace().collect::<Vec<_>>().join(" ");
    let closeness = |t: &Title| {
        let english = english.get(&t.id).map(String::as_str).unwrap_or_default();
        [t.title.as_str(), english]
            .iter()
            .map(|name| {
                let name = normalize(name).split_whitespace().collect::<Vec<_>>().join(" ");
                if name == wanted {
                    0
                } else if name.starts_with(&wanted) {
                    1
                } else {
                    2
                }
            })
            .min()
            .unwrap_or(2)
    };
    found.sort_by_key(|t| (closeness(t), std::cmp::Reverse(t.year)));
    found
}

// ---------------------------------------------------------------------------------------------
// Talking to Netflix and Cinemeta.

fn env_or(var: &str, default: &str) -> String {
    std::env::var(var).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn headers(url: &str, cookies: &CookieJar) -> Vec<(String, String)> {
    let mut h = vec![("User-Agent".to_string(), USER_AGENT.to_string())];
    if let Some(c) = cookies.header_for(url, crate::cookies::now_unix()) {
        h.push(("Cookie".to_string(), c));
    }
    h
}

/// The `authURL` of the signed-in session, read once from `/browse` and again when Netflix
/// refuses it.
static AUTH: Mutex<Option<String>> = Mutex::new(None);

/// Whether an error means Netflix turned the cookies down (they expired, or the account
/// signed out), so only another cookies file can help, not trying again.
pub fn needs_new_cookies(error: &str) -> bool {
    error.contains("fresh cookies file")
}

/// Whether `jar` still has a netflix.com cookie that has not expired at `now`: without one,
/// Netflix answers every request with its sign-in page.
pub fn has_current_cookies(jar: &CookieJar, now: u64) -> bool {
    jar.header_for(&format!("{WEB_URL}/browse"), now).is_some()
}

/// Forgets the signed-in session, for when another cookies file (maybe another account) is
/// chosen.
pub fn forget_session() {
    *AUTH.lock().unwrap() = None;
}

fn auth_url(cookies: &CookieJar, fresh: bool) -> Result<String, String> {
    if !fresh && let Some(a) = AUTH.lock().unwrap().clone() {
        return Ok(a);
    }
    let web = env_or(WEB_ENV, WEB_URL);
    let url = format!("{}/browse", web.trim_end_matches('/'));
    let html = crate::dash::get_text_direct(&url, &headers(&url, cookies), ANSWER_LIMIT)?;
    let auth = parse_auth_url(&html)
        .ok_or("Netflix did not accept the cookies (sign in to netflix.com in the browser and choose a fresh cookies file)")?;
    *AUTH.lock().unwrap() = Some(auth.clone());
    Ok(auth)
}

fn post_paths(url: &str, cookies: &CookieJar, body: &str) -> Result<(u16, String), String> {
    let headers = headers(url, cookies);
    let resp = crate::privacy::fetch(url, |a| {
        let mut req = crate::dash::agent_direct(a.https_only)
            .post(&a.url)
            .config()
            .http_status_as_error(false)
            .build()
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("x-netflix.nq.stack", "prod");
        for (name, value) in &headers {
            req = req.header(name.as_str(), value.as_str());
        }
        req.send(body).map_err(|e| format!("cannot reach Netflix: {e}"))
    })?;
    let status = resp.status().as_u16();
    let mut raw = Vec::new();
    resp.into_body().into_reader().take(ANSWER_LIMIT).read_to_end(&mut raw).map_err(|e| format!("cannot read Netflix's answer: {e}"))?;
    Ok((status, String::from_utf8_lossy(&raw).into_owned()))
}

fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Asks Netflix for the Falcor `paths` and returns the answer's text. A refused `authURL` is
/// read again once.
pub fn path_evaluator(paths: &[Value], cookies: &CookieJar) -> Result<String, String> {
    let web = env_or(WEB_ENV, WEB_URL);
    let url = format!(
        "{}/nq/website/memberapi/release/pathEvaluator?drmSystem=widevine&falcor_server=0.1.0&withSize=false&materialize=false&isTop10Supported=true&original_path=%2Fshakti%2Fmre%2FpathEvaluator",
        web.trim_end_matches('/')
    );
    let mut fresh = false;
    loop {
        let auth = auth_url(cookies, fresh)?;
        let mut body: Vec<String> = paths.iter().map(|p| format!("path={}", form_encode(&p.to_string()))).collect();
        body.push(format!("authURL={}", form_encode(&auth)));
        let (status, text) = post_paths(&url, cookies, &body.join("&"))?;
        match status {
            200..=299 => return Ok(text),
            401 | 403 if !fresh => fresh = true,
            401 | 403 => return Err("Netflix refused the request (sign in again in the browser and choose a fresh cookies file)".into()),
            429 => return Err("Netflix asks to wait before browsing again".into()),
            404 => return Err("Netflix changed its website and playr cannot read its catalogue any more".into()),
            _ => return Err(format!("Netflix answered with error {status}")),
        }
    }
}

fn range(from: usize, to: usize) -> Value {
    json!({ "from": from, "to": to })
}

/// Titles `from..from + count` of `genre` in Netflix's order `sort` (`yr`, `az`, `za`, `su`).
pub fn fetch_list(genre: u64, sort: &str, from: usize, count: usize, cookies: &CookieJar) -> Result<Vec<Title>, String> {
    let r = range(from, from + count.max(1) - 1);
    let paths = [
        json!(["genres", genre, sort, r, "reference", TITLE_FIELDS]),
        json!(["genres", genre, sort, r, "reference", "boxarts", BOXART, "jpg"]),
    ];
    parse_list(&path_evaluator(&paths, cookies)?, genre, sort)
}

pub fn fetch_subgenres(genre: u64, cookies: &CookieJar) -> Result<Vec<Genre>, String> {
    let paths = [json!(["genres", genre, "subgenres", range(0, 60), ["id", "name"]])];
    parse_subgenres(&path_evaluator(&paths, cookies)?, genre)
}

/// Netflix's "Top 10 … today" of `kind`, in rank order; empty when the page has no such row.
pub fn fetch_top10(kind: Kind, cookies: &CookieJar) -> Result<Vec<Title>, String> {
    let genre = kind.genre();
    let rows = path_evaluator(&[json!(["genres", genre, "rw", range(0, 30), "componentSummary"])], cookies)?;
    let Some(row) = parse_top10_row(&rows, genre)? else { return Ok(Vec::new()) };
    let paths = [
        json!(["genres", genre, "rw", row, range(0, 9), "reference", TITLE_FIELDS]),
        json!(["genres", genre, "rw", row, range(0, 9), "reference", "boxarts", BOXART, "jpg"]),
    ];
    parse_row_titles(&path_evaluator(&paths, cookies)?)
}

pub fn fetch_seasons(show: u64, cookies: &CookieJar) -> Result<Vec<Season>, String> {
    parse_seasons(&path_evaluator(&[json!(["videos", show, "seasonList", range(0, 40), "summary"])], cookies)?, show)
}

pub fn fetch_episodes(season: u64, cookies: &CookieJar) -> Result<Vec<Episode>, String> {
    let paths = [json!(["seasons", season, "episodes", range(0, 99), ["title", "summary", "synopsis", "runtime"]])];
    parse_episodes(&path_evaluator(&paths, cookies)?, season)
}

fn url_path_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Looks `title` up on Cinemeta. `Ok(Info::not_found)` when Cinemeta has no such title; an
/// error only when Cinemeta could not be reached (then nothing is cached).
pub fn fetch_info(title: &Title, now: u64) -> Result<Info, String> {
    let base = env_or(CINEMETA_ENV, CINEMETA_URL);
    let base = base.trim_end_matches('/');
    let kind = title.kind.cinemeta_type();
    let ua = vec![("User-Agent".to_string(), "playr".to_string())];
    let search = format!("{base}/catalog/{kind}/top/search={}.json", url_path_encode(&title.title));
    let Some(imdb) = pick_cinemeta(&crate::dash::get_text_direct(&search, &ua, ANSWER_LIMIT)?, &title.title, title.year) else {
        return Ok(Info::not_found(now));
    };
    let meta = format!("{base}/meta/{kind}/{imdb}.json");
    Ok(parse_cinemeta_meta(&crate::dash::get_text_direct(&meta, &ua, ANSWER_LIMIT)?, now).unwrap_or_else(|| Info::not_found(now)))
}

/// Netflix titles for an English `query`: Cinemeta's best matches for it (series and films),
/// mapped to Netflix ids through Wikidata. Returns (Netflix id, English name) pairs; a title
/// Wikidata does not link to Netflix is not found this way.
pub fn fetch_english(query: &str) -> Result<Vec<(u64, String)>, String> {
    let base = env_or(CINEMETA_ENV, CINEMETA_URL);
    let base = base.trim_end_matches('/');
    let ua = vec![("User-Agent".to_string(), "playr".to_string())];
    let mut candidates: Vec<(String, String)> = Vec::new();
    for kind in [Kind::Series, Kind::Films] {
        let url = format!("{base}/catalog/{}/top/search={}.json", kind.cinemeta_type(), url_path_encode(query.trim()));
        for c in parse_cinemeta_results(&crate::dash::get_text_direct(&url, &ua, ANSWER_LIMIT)?).into_iter().take(ENGLISH_CANDIDATES) {
            if !candidates.iter().any(|have| have.0 == c.0) {
                candidates.push(c);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<String> = candidates.iter().map(|c| c.0.clone()).collect();
    let url = format!("{}?format=json&query={}", env_or(WIKIDATA_ENV, WIKIDATA_URL), url_path_encode(&wikidata_query(&ids)));
    let headers = vec![
        ("User-Agent".to_string(), "playr/0.1 (desktop media player)".to_string()),
        ("Accept".to_string(), "application/sparql-results+json".to_string()),
    ];
    let pairs = parse_wikidata(&crate::dash::get_text_direct(&url, &headers, ANSWER_LIMIT)?);
    Ok(candidates
        .iter()
        .flat_map(|(imdb, name)| pairs.iter().filter(move |(i, _)| i == imdb).map(move |(_, nf)| (*nf, name.clone())))
        .collect())
}

pub fn fetch_boxart(url: &str) -> Result<crate::browse::Rgb, String> {
    crate::browse::decode_jpeg(&crate::dash::get_bytes_direct(url, &[], 1 << 20)?)
}

// ---------------------------------------------------------------------------------------------
// The local store: the search index and the Cinemeta answers.

const TITLES_V1: redb::TableDefinition<u64, &str> = redb::TableDefinition::new("NETFLIX_TITLES_V1");
const INFO_V1: redb::TableDefinition<u64, &str> = redb::TableDefinition::new("NETFLIX_INFO_V1");
const META_V1: redb::TableDefinition<&str, u64> = redb::TableDefinition::new("NETFLIX_META_V1");
const INDEXED_AT: &str = "indexed_at";

/// `netflix.redb` in playr's data folder.
pub fn store_path() -> Option<PathBuf> {
    crate::youtube::data_dir().map(|d| d.join("netflix.redb"))
}

/// The search index and the Cinemeta cache. Every method tolerates a store that did not open
/// (another playr has it, or the file is damaged): reads find nothing and writes are dropped.
pub struct Store {
    db: Option<Database>,
}

impl Store {
    pub fn absent() -> Store {
        Store { db: None }
    }

    pub fn open(path: &Path) -> Store {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        Store { db: Database::create(path).ok() }
    }

    pub fn is_open(&self) -> bool {
        self.db.is_some()
    }

    fn write(&self, f: impl FnOnce(&redb::WriteTransaction) -> Result<(), redb::Error>) {
        let Some(db) = &self.db else { return };
        let result = db.begin_write().map_err(redb::Error::from).and_then(|txn| {
            f(&txn)?;
            txn.commit().map_err(redb::Error::from)
        });
        if let Err(e) = result {
            eprintln!("cannot save to the Netflix store: {e}");
        }
    }

    /// When the index was last built, in seconds since the Unix epoch.
    pub fn indexed_at(&self) -> Option<u64> {
        let txn = self.db.as_ref()?.begin_read().ok()?;
        let table = txn.open_table(META_V1).ok()?;
        let at = table.get(INDEXED_AT).ok().flatten()?.value();
        Some(at)
    }

    /// Drops the index, for when another account's cookies are chosen: its catalogue (a
    /// country's) may not be this one's. The Cinemeta answers stay; they are about titles.
    pub fn forget_index(&self) {
        self.write(|txn| {
            txn.delete_table(TITLES_V1)?;
            txn.open_table(META_V1)?.remove(INDEXED_AT)?;
            Ok(())
        });
    }

    pub fn index_is_fresh(&self, now: u64) -> bool {
        self.indexed_at().is_some_and(|at| now.saturating_sub(at) < INDEX_MAX_AGE)
    }

    /// Replaces the index with `titles`, stamped `at`.
    pub fn replace_index(&self, titles: &[Title], at: u64) {
        self.write(|txn| {
            txn.delete_table(TITLES_V1)?;
            {
                let mut t = txn.open_table(TITLES_V1)?;
                for title in titles {
                    t.insert(title.id, title.to_json().to_string().as_str())?;
                }
            }
            txn.open_table(META_V1)?.insert(INDEXED_AT, at)?;
            Ok(())
        });
    }

    pub fn index(&self) -> Vec<Title> {
        let Some(db) = &self.db else { return Vec::new() };
        let Ok(txn) = db.begin_read() else { return Vec::new() };
        let Ok(table) = txn.open_table(TITLES_V1) else { return Vec::new() };
        let Ok(iter) = table.iter() else { return Vec::new() };
        iter.filter_map(|e| {
            let (_, v) = e.ok()?;
            Title::from_json(&serde_json::from_str(v.value()).ok()?)
        })
        .collect()
    }

    pub fn info(&self, id: u64) -> Option<Info> {
        let txn = self.db.as_ref()?.begin_read().ok()?;
        let table = txn.open_table(INFO_V1).ok()?;
        let text = table.get(id).ok().flatten()?.value().to_string();
        Info::from_json(&serde_json::from_str(&text).ok()?)
    }

    pub fn infos(&self) -> HashMap<u64, Info> {
        let mut out = HashMap::new();
        let Some(db) = &self.db else { return out };
        let Ok(txn) = db.begin_read() else { return out };
        let Ok(table) = txn.open_table(INFO_V1) else { return out };
        let Ok(iter) = table.iter() else { return out };
        for (id, v) in iter.flatten().map(|(k, v)| (k.value(), v.value().to_string())) {
            if let Some(info) = serde_json::from_str(&v).ok().and_then(|v: Value| Info::from_json(&v)) {
                out.insert(id, info);
            }
        }
        out
    }

    pub fn put_info(&self, id: u64, info: &Info) {
        self.write(|txn| {
            txn.open_table(INFO_V1)?.insert(id, info.to_json().to_string().as_str())?;
            Ok(())
        });
    }
}

/// Builds the search index: the newest [`INDEX_LIMIT`] series and films, [`POOL`] per request.
/// `progress` is told how many titles are in so far; `abort` stops between requests.
pub fn build_index(
    cookies: &CookieJar,
    abort: &std::sync::atomic::AtomicBool,
    progress: &dyn Fn(usize),
) -> Result<Vec<Title>, String> {
    let mut all: Vec<Title> = Vec::new();
    for kind in [Kind::Series, Kind::Films] {
        let mut from = 0;
        while from < INDEX_LIMIT {
            if abort.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("stopped".into());
            }
            let page = fetch_list(kind.genre(), "yr", from, POOL, cookies)?;
            let got = page.len();
            for t in page {
                if !all.iter().any(|a| a.id == t.id) {
                    all.push(t);
                }
            }
            progress(all.len());
            if got < POOL {
                break;
            }
            from += POOL;
        }
    }
    Ok(all)
}
