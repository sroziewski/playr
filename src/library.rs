//! Favourites and "watch later": two lists of anything playr can open (files, radio stations,
//! addresses, YouTube and Spotify links), kept in `library.redb` in playr's data folder.
//!
//! The lists are read once when the store opens and kept in memory, so the windows can ask
//! "is this a favourite?" for every row of every frame; each change is written through at
//! once. A store that cannot open (damaged, or held by another playr) keeps the lists for this
//! run only.

use std::path::{Path, PathBuf};

use redb::{Database, ReadableDatabase, ReadableTable};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum List {
    Favourites,
    Later,
}

impl List {
    pub const ALL: [List; 2] = [List::Favourites, List::Later];

    pub fn label(self) -> &'static str {
        match self {
            List::Favourites => "Favourites",
            List::Later => "Watch later",
        }
    }

    fn table(self) -> redb::TableDefinition<'static, &'static str, &'static str> {
        match self {
            List::Favourites => FAVOURITES_V1,
            List::Later => LATER_V1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    File,
    Radio,
    Url,
    YouTube,
    Spotify,
}

impl Category {
    pub const ALL: [Category; 5] = [Category::File, Category::Radio, Category::Url, Category::YouTube, Category::Spotify];

    pub fn label(self) -> &'static str {
        match self {
            Category::File => "Files",
            Category::Radio => "Radio",
            Category::Url => "URLs",
            Category::YouTube => "YouTube",
            Category::Spotify => "Spotify",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Category::File => "file",
            Category::Radio => "radio",
            Category::Url => "url",
            Category::YouTube => "youtube",
            Category::Spotify => "spotify",
        }
    }

    fn from_key(key: &str) -> Option<Category> {
        Category::ALL.into_iter().find(|c| c.key() == key)
    }

    /// The category of `target`: YouTube and Spotify links by their address, a station of the
    /// built-in radio list or any live stream (`live`) as radio, other addresses as URLs, and
    /// everything else as a file.
    pub fn of_target(target: &str, live: bool) -> Category {
        let target = target.trim();
        if crate::youtube::is_youtube_url(target) {
            Category::YouTube
        } else if is_spotify(target) {
            Category::Spotify
        } else if live || crate::radio::find_by_url(target).is_some() {
            Category::Radio
        } else if crate::net::is_url(target) {
            Category::Url
        } else {
            Category::File
        }
    }
}

fn is_spotify(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    lower.starts_with("spotify:")
        || lower.starts_with("https://open.spotify.com/")
        || lower.starts_with("http://open.spotify.com/")
        || lower.starts_with("open.spotify.com/")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// What [`crate::player::Player::open`] gets to play it.
    pub target: String,
    pub title: String,
    /// The channel, artists, podcast or folder, when known.
    pub subtitle: String,
    pub category: Category,
    /// A picture's address (YouTube and Spotify).
    pub thumb: Option<String>,
    /// Seconds since the Unix epoch when it was added.
    pub added: u64,
}

impl Entry {
    /// An entry for `target` with a title that is never empty (the file name, or the address).
    pub fn new(target: &str, title: &str, subtitle: &str, category: Category, thumb: Option<String>, added: u64) -> Entry {
        let target = canonical(target);
        let title = match title.trim() {
            "" => fallback_title(&target),
            t => t.to_string(),
        };
        Entry { target, title, subtitle: subtitle.trim().to_string(), category, thumb, added }
    }

    fn to_json(&self) -> String {
        json!({
            "title": self.title, "subtitle": self.subtitle, "category": self.category.key(),
            "thumb": self.thumb, "added": self.added,
        })
        .to_string()
    }

    fn from_json(target: &str, text: &str) -> Option<Entry> {
        let v: Value = serde_json::from_str(text).ok()?;
        let category = Category::from_key(v.get("category")?.as_str()?)?;
        Some(Entry {
            target: target.to_string(),
            title: v.get("title").and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map_or_else(|| fallback_title(target), str::to_string),
            subtitle: v.get("subtitle").and_then(Value::as_str).unwrap_or_default().to_string(),
            category,
            thumb: v.get("thumb").and_then(Value::as_str).map(str::to_string),
            added: v.get("added").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

/// The one address kept for `target`, so a video or a Spotify item is a single entry however
/// it was opened: a YouTube video (not one in a list, whose list must stay) as its watch
/// page, a Spotify link or URI as its open.spotify.com address, anything else trimmed.
pub fn canonical(target: &str) -> String {
    let target = target.trim();
    if crate::youtube::list_id(target).is_none()
        && let Some(id) = crate::youtube::video_id(target)
    {
        return format!("https://www.youtube.com/watch?v={id}");
    }
    if let Some((kind, id)) = crate::spotify::parse_url(target) {
        return format!("https://open.spotify.com/{}/{id}", kind.path());
    }
    target.to_string()
}

/// The entry for what the player shows in `status`: its target, title (a list's name for a
/// list), category and, for YouTube, its picture. `None` until it plays (while loading the
/// title is still a placeholder) and when nothing is open.
pub fn entry_for(status: &crate::player::Status, added: u64) -> Option<Entry> {
    use crate::player::State;
    if status.source.trim().is_empty() || !matches!(status.state, State::Playing | State::Ended) {
        return None;
    }
    let title = status.playlist.as_ref().map_or_else(|| status.title.clone(), |list| list.name.clone());
    let category = Category::of_target(&status.source, status.live);
    let thumb = (category == Category::YouTube)
        .then(|| crate::youtube::video_id(&status.source))
        .flatten()
        .map(|id| crate::browse::thumbnail_url(&id));
    let subtitle = match category {
        Category::File => Path::new(status.source.trim()).parent().map(|p| p.display().to_string()).unwrap_or_default(),
        _ => String::new(),
    };
    Some(Entry::new(&status.source, &title, &subtitle, category, thumb, added))
}

/// What leaves watch later now that the player shows `status`: its source, once it has played
/// to the end — for a list, the end of its last entry, not of each entry. `seen` remembers the
/// ending already handled, so adding the item back while it still shows "ended" sticks.
pub fn watched(status: &crate::player::Status, seen: &mut Option<String>) -> Option<String> {
    let at_end = status.state == crate::player::State::Ended && !status.source.trim().is_empty();
    let last_entry = status.playlist.as_ref().is_none_or(|list| status.entry + 1 >= list.entries.len());
    if !(at_end && last_entry) {
        *seen = None;
        return None;
    }
    if seen.as_deref() == Some(status.source.as_str()) {
        return None;
    }
    *seen = Some(status.source.clone());
    Some(status.source.clone())
}

/// Whether a Spotify result gets the favourite and watch-later icons: only what plays when
/// picked (artists and podcasts open a page instead; some items are not available).
pub fn spotify_item_markable(playable: bool, opens_page: bool) -> bool {
    playable && !opens_page
}

/// The last part of a path or address, for an entry without a title.
fn fallback_title(target: &str) -> String {
    let trimmed = target.trim_end_matches(['/', '\\']);
    let last = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    if last.is_empty() { target.to_string() } else { last.to_string() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Most recently added first.
    Newest,
    /// By title, ignoring case.
    Title,
}

impl Order {
    pub fn label(self) -> &'static str {
        match self {
            Order::Newest => "Recently added",
            Order::Title => "A–Z",
        }
    }
}

/// The entries of `category` (all when `None`) whose title, subtitle or target contains every
/// word of `query` (ignoring case and Polish diacritics), in `order`.
pub fn select<'a>(entries: &'a [Entry], category: Option<Category>, query: &str, order: Order) -> Vec<&'a Entry> {
    let words: Vec<String> = crate::text::normalize(query).split_whitespace().map(str::to_string).collect();
    let mut picked: Vec<&Entry> = entries
        .iter()
        .filter(|e| category.is_none_or(|c| e.category == c))
        .filter(|e| {
            let text = crate::text::normalize(&format!("{} {} {}", e.title, e.subtitle, e.target));
            words.iter().all(|w| text.contains(w.as_str()))
        })
        .collect();
    match order {
        Order::Newest => picked.sort_by(|a, b| b.added.cmp(&a.added)),
        Order::Title => picked.sort_by_key(|e| crate::text::normalize(&e.title)),
    }
    picked
}

/// How many entries each category has, in [`Category::ALL`] order.
pub fn counts(entries: &[Entry]) -> [usize; 5] {
    let mut out = [0; 5];
    for e in entries {
        if let Some(i) = Category::ALL.iter().position(|c| *c == e.category) {
            out[i] += 1;
        }
    }
    out
}

const FAVOURITES_V1: redb::TableDefinition<&str, &str> = redb::TableDefinition::new("FAVOURITES_V1");
const LATER_V1: redb::TableDefinition<&str, &str> = redb::TableDefinition::new("LATER_V1");

/// `library.redb` in playr's data folder.
pub fn default_path() -> Option<PathBuf> {
    crate::youtube::data_dir().map(|d| d.join("library.redb"))
}

/// The two lists, in memory and (when the store opened) on disk.
pub struct Library {
    db: Option<Database>,
    favourites: Vec<Entry>,
    later: Vec<Entry>,
}

impl Default for Library {
    fn default() -> Self {
        Library::in_memory()
    }
}

impl Library {
    /// Lists that last only as long as this value.
    pub fn in_memory() -> Library {
        Library { db: None, favourites: Vec::new(), later: Vec::new() }
    }

    /// Opens (creating, with its folders) the store at `path` and reads both lists. A store that
    /// cannot open gives in-memory lists. Unreadable entries are skipped.
    pub fn open(path: &Path) -> Library {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut library = Library::in_memory();
        let Ok(db) = Database::create(path) else { return library };
        for list in List::ALL {
            let entries = read_list(&db, list);
            *library.list_mut(list) = entries;
        }
        library.db = Some(db);
        library
    }

    pub fn is_persistent(&self) -> bool {
        self.db.is_some()
    }

    fn list_mut(&mut self, list: List) -> &mut Vec<Entry> {
        match list {
            List::Favourites => &mut self.favourites,
            List::Later => &mut self.later,
        }
    }

    pub fn entries(&self, list: List) -> &[Entry] {
        match list {
            List::Favourites => &self.favourites,
            List::Later => &self.later,
        }
    }

    pub fn contains(&self, list: List, target: &str) -> bool {
        let target = canonical(target);
        self.entries(list).iter().any(|e| e.target == target)
    }

    /// Adds `entry` to `list`, replacing an entry of the same target (which keeps its place in
    /// time: adding again does not move it to the top). An empty target is ignored.
    pub fn add(&mut self, list: List, entry: Entry) {
        if entry.target.is_empty() {
            return;
        }
        let entries = self.list_mut(list);
        let entry = match entries.iter().position(|e| e.target == entry.target) {
            Some(i) => {
                let added = entries[i].added;
                entries[i] = Entry { added, ..entry };
                entries[i].clone()
            }
            None => {
                entries.push(entry.clone());
                entry
            }
        };
        if let Some(db) = &self.db {
            let result = db.begin_write().map_err(redb::Error::from).and_then(|txn| {
                txn.open_table(list.table())?.insert(entry.target.as_str(), entry.to_json().as_str())?;
                txn.commit().map_err(redb::Error::from)
            });
            if let Err(e) = result {
                eprintln!("cannot save to {}: {e}", list.label());
            }
        }
    }

    /// Removes `target` from `list`; true when it was there.
    pub fn remove(&mut self, list: List, target: &str) -> bool {
        let target = canonical(target);
        let entries = self.list_mut(list);
        let before = entries.len();
        entries.retain(|e| e.target != target);
        let removed = entries.len() != before;
        if removed && let Some(db) = &self.db {
            let result = db.begin_write().map_err(redb::Error::from).and_then(|txn| {
                txn.open_table(list.table())?.remove(target.as_str())?;
                txn.commit().map_err(redb::Error::from)
            });
            if let Err(e) = result {
                eprintln!("cannot remove from {}: {e}", list.label());
            }
        }
        removed
    }

    /// Adds `entry` to `list` when it is not there, removes it when it is. Returns whether it is
    /// in the list now.
    pub fn toggle(&mut self, list: List, entry: Entry) -> bool {
        if self.remove(list, &entry.target) {
            return false;
        }
        let target = entry.target.clone();
        self.add(list, entry);
        self.contains(list, &target)
    }
}

fn read_list(db: &Database, list: List) -> Vec<Entry> {
    let Ok(txn) = db.begin_read() else { return Vec::new() };
    let Ok(table) = txn.open_table(list.table()) else { return Vec::new() };
    let Ok(iter) = table.iter() else { return Vec::new() };
    iter.flatten().filter_map(|(k, v)| Entry::from_json(k.value(), v.value())).collect()
}
