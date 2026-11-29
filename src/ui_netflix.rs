//! The Netflix window: the newest series or films (or a genre of them), sorted by Netflix
//! (newest, A–Z, suggested) or here (popular, IMDb rating), filtered by original language,
//! searched in Polish or English over a local index, and a series' seasons and episodes.
//! A pick opens in the browser: Netflix streams are DRM-encrypted (see [`crate::netflix`]).
//!
//! Every request runs on a thread of its own and answers over one channel; answers of a view
//! the user has left carry an older generation and are dropped. Cinemeta lookups run on a
//! few workers of their own, visible titles first, and are kept in `netflix.redb`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, CornerRadius, FontId, Key, RichText, Sense, Stroke, vec2};

use crate::cookies::CookieJar;
use crate::media::format_time;
use crate::netflix::{self, Episode, Genre, Info, Kind, Lang, Season, Sort, Store, Title};
use crate::ui_thumbs::{Thumb, Thumbs};

const THUMB: egui::Vec2 = egui::Vec2::new(128.0, 72.0);
const CLOSE_GUARD: Duration = Duration::from_millis(500);
const INFO_WORKERS: usize = 3;

enum Msg {
    Pool { generation: u64, titles: Vec<Title>, more: bool },
    Top10 { kind: Kind, titles: Vec<Title> },
    Genres { kind: Kind, genres: Vec<Genre> },
    IndexProgress(usize),
    Index { session: u64, titles: Vec<Title> },
    IndexFailed { session: u64, error: String },
    Seasons { generation: u64, seasons: Vec<Season> },
    Episodes { generation: u64, episodes: Vec<Episode> },
    Info { id: u64, info: Info },
    English { generation: u64, names: Vec<(u64, String)> },
    Failed { generation: u64, error: String },
}

/// The series whose seasons are shown instead of the list.
struct Series {
    title: Title,
    seasons: Vec<Season>,
    season: Option<usize>,
    episodes: Vec<Episode>,
}

/// The Cinemeta lookups waiting, visible ones at the front, and the workers on them.
#[derive(Default)]
struct InfoQueue {
    titles: VecDeque<Title>,
    queued: HashSet<u64>,
    workers: usize,
}

pub struct NetflixBrowser {
    pub open: bool,
    kind: Kind,
    sort: Sort,
    lang: Lang,
    genre: Option<Genre>,
    genres: HashMap<Kind, Vec<Genre>>,
    input: String,
    /// The query whose results are shown; `None` shows the catalogue.
    searching: Option<String>,
    pool: Vec<Title>,
    pool_more: bool,
    /// How many titles Netflix's list has given so far, so "Show more" asks for the next
    /// ones from the right place.
    fetched: usize,
    shown: usize,
    top10: HashMap<Kind, Vec<Title>>,
    index: Option<Arc<Vec<Title>>>,
    /// When the index in memory was built or read (seconds since the Unix epoch).
    index_at: u64,
    /// A build of the index is running: other searches wait for it instead of starting one.
    index_building: bool,
    /// Counts cookie changes: an index built with earlier cookies (maybe another account and
    /// country) is not used.
    session: u64,
    infos: HashMap<u64, Info>,
    /// English names an English search found (through Wikidata), by Netflix id.
    english: HashMap<u64, String>,
    series: Option<Series>,
    generation: u64,
    loading: Option<String>,
    error: Option<String>,
    store: Arc<Store>,
    queue: Arc<Mutex<InfoQueue>>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    abort: Arc<AtomicBool>,
    thumbs: Thumbs,
    cookies: Option<Arc<CookieJar>>,
    focus_input: bool,
    scroll_top: bool,
    closed_at: Option<Instant>,
    /// "Browse for cookies…" was clicked; the app opens the file dialog.
    wants_cookies: bool,
}

impl Default for NetflixBrowser {
    fn default() -> Self {
        let store = netflix::store_path().map_or_else(Store::absent, |p| Store::open(&p));
        let infos = store.infos();
        let (tx, rx) = channel();
        Self {
            open: false,
            kind: Kind::Series,
            sort: Sort::Newest,
            lang: Lang::Any,
            genre: None,
            genres: HashMap::new(),
            input: String::new(),
            searching: None,
            pool: Vec::new(),
            pool_more: false,
            fetched: 0,
            shown: netflix::PAGE,
            top10: HashMap::new(),
            index: None,
            index_at: 0,
            index_building: false,
            session: 0,
            infos,
            english: HashMap::new(),
            series: None,
            generation: 0,
            loading: None,
            error: None,
            store: Arc::new(store),
            queue: Arc::new(Mutex::new(InfoQueue::default())),
            tx,
            rx,
            abort: Arc::new(AtomicBool::new(false)),
            thumbs: Thumbs::new("nf-thumb", netflix::fetch_boxart),
            cookies: None,
            focus_input: false,
            scroll_top: false,
            closed_at: None,
            wants_cookies: false,
        }
    }
}

impl NetflixBrowser {
    pub fn show_window(&mut self) {
        self.open = true;
        self.focus_input = true;
    }

    /// True just after the window closed, so the click that closed it does not reach the
    /// stage underneath.
    pub fn just_closed(&self) -> bool {
        self.closed_at.is_some_and(|t| t.elapsed() < CLOSE_GUARD)
    }

    fn close(&mut self) {
        self.open = false;
        self.closed_at = Some(Instant::now());
    }

    /// Whether "Browse for cookies…" was clicked since the last call.
    pub fn take_wants_cookies(&mut self) -> bool {
        std::mem::take(&mut self.wants_cookies)
    }

    fn cookies_current(&self) -> bool {
        self.cookies.as_deref().is_some_and(|jar| netflix::has_current_cookies(jar, crate::cookies::now_unix()))
    }

    fn browse_button(&mut self, ui: &mut egui::Ui) {
        if ui.button("Browse for cookies…").on_hover_text("Choose a newer cookies.txt exported from the browser where you are signed in to netflix.com").clicked() {
            self.wants_cookies = true;
        }
    }

    /// Draws the window; a pick opens in the browser from here.
    pub fn show(&mut self, ctx: &egui::Context, cookies: Option<Arc<CookieJar>>) {
        if !self.open {
            return;
        }
        let cookies_changed = match (&self.cookies, &cookies) {
            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        self.cookies = cookies;
        if cookies_changed {
            netflix::forget_session();
            self.store.forget_index();
            self.session += 1;
            self.index_building = false;
            self.generation += 1;
            self.pool.clear();
            self.top10.clear();
            self.genres.clear();
            self.index = None;
            self.english.clear();
            self.series = None;
            self.error = None;
            self.loading = None;
            if self.searching.is_some() && self.cookies_current() {
                self.reload(ctx);
            }
        }
        self.poll(ctx);
        self.thumbs.poll(ctx);
        if self.pool.is_empty() && self.loading.is_none() && self.error.is_none() && self.cookies_current() && self.series.is_none() && self.searching.is_none() {
            self.reload(ctx);
        }
        let mut open = true;
        let size = ctx.content_rect().size();
        egui::Window::new("Netflix")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .pivot(Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .default_size(vec2(820.0f32.min(size.x - 40.0), 660.0f32.min(size.y - 60.0)))
            .max_width(size.x - 16.0)
            .max_height(size.y - 16.0)
            .show(ctx, |ui| self.contents(ui));
        if !open || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.close();
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Pool { generation, titles, more } if generation == self.generation => {
                    self.loading = None;
                    self.fetched += titles.len();
                    for t in titles {
                        if !self.pool.iter().any(|p| p.id == t.id) {
                            self.pool.push(t);
                        }
                    }
                    self.pool_more = more;
                    self.want_infos(ctx);
                }
                Msg::Top10 { kind, titles } => {
                    self.top10.insert(kind, titles);
                    if self.kind == kind && self.sort == Sort::Popular {
                        self.want_infos(ctx);
                    }
                }
                Msg::Genres { kind, genres } => {
                    self.genres.insert(kind, genres);
                }
                Msg::IndexProgress(n) => {
                    if self.searching.is_some() {
                        self.loading = Some(format!("Building the search index: {n} titles…"));
                    }
                }
                Msg::Index { session, .. } | Msg::IndexFailed { session, .. } if session != self.session => {}
                Msg::Index { titles, .. } => {
                    self.store.replace_index(&titles, crate::cookies::now_unix());
                    self.index_building = false;
                    self.index = Some(Arc::new(titles));
                    self.index_at = crate::cookies::now_unix();
                    if self.searching.is_some() && self.series.is_none() {
                        self.loading = None;
                        self.run_search(ctx);
                    }
                }
                Msg::IndexFailed { error, .. } => {
                    self.index_building = false;
                    if self.searching.is_some() && self.series.is_none() {
                        self.loading = None;
                        self.error = Some(error);
                    }
                }
                Msg::Seasons { generation, seasons } if generation == self.generation => {
                    self.loading = None;
                    if let Some(series) = &mut self.series {
                        series.seasons = seasons;
                        if !series.seasons.is_empty() {
                            self.pick_season(ctx, 0);
                        }
                    }
                }
                Msg::Episodes { generation, episodes } if generation == self.generation => {
                    self.loading = None;
                    if let Some(series) = &mut self.series {
                        series.episodes = episodes;
                    }
                }
                Msg::Info { id, info } => {
                    self.infos.insert(id, info);
                }
                Msg::English { generation, names } => {
                    self.english.extend(names);
                    if generation == self.generation {
                        self.run_search(ctx);
                    }
                }
                Msg::Failed { generation, error } if generation == self.generation => {
                    self.loading = None;
                    self.error = Some(error);
                }
                _ => {}
            }
        }
    }

    fn spawn(&self, ctx: &egui::Context, generation: u64, job: impl FnOnce(&CookieJar) -> Msg + Send + 'static) {
        let Some(cookies) = self.cookies.clone() else { return };
        let (tx, repaint) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let msg = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&cookies)))
                .unwrap_or_else(|_| Msg::Failed { generation, error: "internal error while reading Netflix's answer".into() });
            let _ = tx.send(msg);
            repaint.request_repaint();
        });
    }

    /// Starts over with the current kind, genre and sort (or the search).
    fn reload(&mut self, ctx: &egui::Context) {
        self.generation += 1;
        self.pool.clear();
        self.pool_more = false;
        self.fetched = 0;
        self.shown = netflix::PAGE;
        self.error = None;
        self.loading = None;
        self.scroll_top = true;
        if !self.cookies_current() {
            return;
        }
        if self.searching.is_some() {
            self.start_search(ctx);
            return;
        }
        let kind = self.kind;
        if !self.genres.contains_key(&kind) {
            self.spawn(ctx, self.generation, move |c| Msg::Genres { kind, genres: netflix::fetch_subgenres(kind.genre(), c).unwrap_or_default() });
        }
        self.fetch_pool(ctx, 0);
    }

    fn ask_top10(&self, ctx: &egui::Context) {
        if self.sort == Sort::Popular && self.genre.is_none() && self.searching.is_none() && !self.top10.contains_key(&self.kind) {
            let kind = self.kind;
            self.spawn(ctx, self.generation, move |c| Msg::Top10 { kind, titles: netflix::fetch_top10(kind, c).unwrap_or_default() });
        }
    }

    fn fetch_pool(&mut self, ctx: &egui::Context, from: usize) {
        self.ask_top10(ctx);
        let genre = self.genre.as_ref().map_or(self.kind.genre(), |g| g.id);
        let sort = self.sort.server_key();
        let generation = self.generation;
        self.loading = Some(if from == 0 { "Loading…".into() } else { "Loading more…".into() });
        self.spawn(ctx, generation, move |c| match netflix::fetch_list(genre, sort, from, netflix::POOL, c) {
            Ok(titles) => {
                let more = titles.len() >= netflix::POOL;
                Msg::Pool { generation, titles, more }
            }
            Err(error) => Msg::Failed { generation, error },
        });
    }

    fn start_search(&mut self, ctx: &egui::Context) {
        let now = crate::cookies::now_unix();
        if self.index.is_some() && now.saturating_sub(self.index_at) >= netflix::INDEX_MAX_AGE {
            self.index = None;
        }
        if self.index.is_none()
            && let Some(at) = self.store.indexed_at().filter(|_| self.store.index_is_fresh(now))
        {
            self.index = Some(Arc::new(self.store.index()));
            self.index_at = at;
        }
        self.ask_english(ctx);
        if self.index.as_ref().is_some_and(|i| !i.is_empty()) {
            self.run_search(ctx);
            return;
        }
        self.loading = Some("Building the search index…".into());
        if self.index_building {
            return;
        }
        self.index_building = true;
        let (generation, session) = (self.generation, self.session);
        let (abort, progress_tx, repaint) = (self.abort.clone(), self.tx.clone(), ctx.clone());
        self.spawn(ctx, generation, move |c| {
            let progress = |n: usize| {
                let _ = progress_tx.send(Msg::IndexProgress(n));
                repaint.request_repaint();
            };
            match netflix::build_index(c, &abort, &progress) {
                // Kept by the window, which knows whether the cookies changed meanwhile.
                Ok(titles) => Msg::Index { session, titles },
                Err(error) => Msg::IndexFailed { session, error },
            }
        });
    }

    /// Looks the query up as an English title (Cinemeta, then Wikidata's Netflix ids) next to
    /// the local search; its answer runs the search again with those English names.
    fn ask_english(&self, ctx: &egui::Context) {
        let Some(query) = self.searching.clone() else { return };
        let generation = self.generation;
        let (tx, repaint) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let names = std::panic::catch_unwind(|| netflix::fetch_english(&query)).ok().and_then(Result::ok).unwrap_or_default();
            if !names.is_empty() {
                let _ = tx.send(Msg::English { generation, names });
                repaint.request_repaint();
            }
        });
    }

    fn run_search(&mut self, ctx: &egui::Context) {
        let (Some(query), Some(index)) = (self.searching.clone(), self.index.clone()) else { return };
        let mut english = netflix::english_names(&self.infos);
        english.extend(self.english.iter().map(|(k, v)| (*k, v.clone())));
        self.pool = netflix::search(&index, &english, &query, None);
        self.pool_more = false;
        self.want_infos(ctx);
    }

    fn top10_ids(&self) -> Vec<u64> {
        self.top10.get(&self.kind).map(|t| t.iter().map(|t| t.id).collect()).unwrap_or_default()
    }

    /// The Top 10 shown first: only for "Popular" over a whole kind, not a genre or search.
    fn shown_top10(&self) -> &[Title] {
        let applies = self.sort == Sort::Popular && self.genre.is_none() && self.searching.is_none();
        self.top10.get(&self.kind).filter(|_| applies).map_or(&[], Vec::as_slice)
    }

    /// The whole pool, arranged and filtered.
    fn arranged(&self) -> Vec<Title> {
        let pool = netflix::with_top10(&self.pool, self.shown_top10());
        netflix::arrange(&pool, &self.infos, self.sort, self.lang, &self.top10_ids())
    }

    /// Queues Cinemeta lookups: every pooled title when the sort or the language filter
    /// needs them (or a search, whose English titles they are), else the ones on screen;
    /// visible ones first.
    fn want_infos(&mut self, ctx: &egui::Context) {
        let now = crate::cookies::now_unix();
        let all = self.sort.needs_info() || self.lang != Lang::Any || self.searching.is_some();
        let mut wanted = self.arranged();
        wanted.truncate(self.shown);
        if all {
            // A short search can match thousands of titles: look up a bounded number ahead.
            let ahead = netflix::with_top10(&self.pool, self.shown_top10());
            for t in ahead.iter().take(netflix::POOL.max(self.shown)) {
                if !wanted.iter().any(|w| w.id == t.id) {
                    wanted.push(t.clone());
                }
            }
        }
        let stale: Vec<Title> = wanted.into_iter().filter(|t| !self.infos.get(&t.id).is_some_and(|i| i.is_fresh(now))).collect();
        if stale.is_empty() {
            return;
        }
        let spawn = {
            let mut q = self.queue.lock().unwrap();
            for t in stale.into_iter().rev() {
                if q.queued.insert(t.id) {
                    q.titles.push_front(t);
                }
            }
            let spawn = INFO_WORKERS.saturating_sub(q.workers);
            q.workers += spawn;
            spawn
        };
        for _ in 0..spawn {
            let (queue, store, tx, repaint) = (self.queue.clone(), self.store.clone(), self.tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                loop {
                    let next = {
                        let mut q = queue.lock().unwrap();
                        let next = q.titles.pop_front();
                        if next.is_none() {
                            q.workers -= 1;
                        }
                        next
                    };
                    let Some(title) = next else { return };
                    let now = crate::cookies::now_unix();
                    let result = std::panic::catch_unwind(|| netflix::fetch_info(&title, now)).unwrap_or_else(|_| Err("internal error".into()));
                    queue.lock().unwrap().queued.remove(&title.id);
                    // An unreachable Cinemeta caches nothing, so it is asked again next time.
                    if let Ok(info) = result {
                        store.put_info(title.id, &info);
                        let _ = tx.send(Msg::Info { id: title.id, info });
                        repaint.request_repaint();
                    }
                }
            });
        }
    }

    /// (looked up, all) while the lookups a sort or filter needs are still running.
    fn info_progress(&self) -> Option<(usize, usize)> {
        if !(self.sort.needs_info() || self.lang != Lang::Any) {
            return None;
        }
        let now = crate::cookies::now_unix();
        let ahead = netflix::with_top10(&self.pool, self.shown_top10());
        let considered: Vec<&Title> = ahead.iter().take(netflix::POOL.max(self.shown)).collect();
        let done = considered.iter().filter(|t| self.infos.get(&t.id).is_some_and(|i| i.is_fresh(now))).count();
        (done < considered.len()).then_some((done, considered.len()))
    }

    fn open_series(&mut self, ctx: &egui::Context, title: Title) {
        self.generation += 1;
        let (generation, id) = (self.generation, title.id);
        self.series = Some(Series { title, seasons: Vec::new(), season: None, episodes: Vec::new() });
        self.loading = Some("Loading the seasons…".into());
        self.error = None;
        self.scroll_top = true;
        self.spawn(ctx, generation, move |c| match netflix::fetch_seasons(id, c) {
            Ok(seasons) => Msg::Seasons { generation, seasons },
            Err(error) => Msg::Failed { generation, error },
        });
    }

    fn pick_season(&mut self, ctx: &egui::Context, index: usize) {
        let Some(series) = &mut self.series else { return };
        let Some(season) = series.seasons.get(index) else { return };
        series.season = Some(index);
        series.episodes.clear();
        let id = season.id;
        // A newer season pick makes the episodes of an earlier one stale.
        self.generation += 1;
        let generation = self.generation;
        self.loading = Some("Loading the episodes…".into());
        self.scroll_top = true;
        self.spawn(ctx, generation, move |c| match netflix::fetch_episodes(id, c) {
            Ok(episodes) => Msg::Episodes { generation, episodes },
            Err(error) => Msg::Failed { generation, error },
        });
    }

    fn back_from_series(&mut self, ctx: &egui::Context) {
        self.series = None;
        self.loading = None;
        self.error = None;
        // The list behind the series is kept; only the series' pending answers are dropped.
        self.generation += 1;
        if self.pool.is_empty() {
            self.reload(ctx);
        }
    }

    fn play(&mut self, id: u64) {
        match netflix::open_in_browser(&netflix::watch_url(id)) {
            Ok(()) => self.close(),
            Err(e) => self.error = Some(e),
        }
    }

    fn contents(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if self.cookies.is_none() {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label("Netflix needs your browser's cookies: sign in to netflix.com in the browser, export the cookies (Netscape cookies.txt) and choose the file with 🍪.");
                self.browse_button(ui);
            });
            return;
        }
        if !self.cookies_current() {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label("The cookies file has no current Netflix cookies (they expired): sign in to netflix.com in the browser, export the cookies again and choose the new file.");
                self.browse_button(ui);
            });
            return;
        }
        self.search_row(ui, &ctx);
        if self.series.is_some() {
            self.series_view(ui, &ctx);
        } else {
            self.filters_row(ui, &ctx);
            ui.separator();
            self.status_rows(ui, &ctx);
            self.list_view(ui, &ctx);
        }
    }

    fn search_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.searching.is_some() && ui.button("✕ Clear").on_hover_text("Back to browsing").clicked() {
                    self.searching = None;
                    self.input.clear();
                    self.series = None;
                    self.reload(ctx);
                }
                let search = ui.add_enabled(!self.input.trim().is_empty(), egui::Button::new("Search"));
                let edit = egui::TextEdit::singleline(&mut self.input)
                    .hint_text("Search Netflix titles in Polish or English")
                    .desired_width(ui.available_width());
                let response = ui.add(edit);
                if std::mem::take(&mut self.focus_input) {
                    response.request_focus();
                }
                let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if (search.clicked() || enter) && !self.input.trim().is_empty() {
                    self.searching = Some(self.input.trim().to_string());
                    self.series = None;
                    self.reload(ctx);
                }
            });
        });
    }

    fn filters_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut refetch = false;
        let mut rearranged = false;
        ui.horizontal_wrapped(|ui| {
            if self.searching.is_none() {
                for kind in [Kind::Series, Kind::Films] {
                    if ui.selectable_label(self.kind == kind, kind.label()).clicked() && self.kind != kind {
                        self.kind = kind;
                        self.genre = None;
                        refetch = true;
                    }
                }
                ui.separator();
                let genre_label = self.genre.as_ref().map_or("All genres".to_string(), |g| g.name.clone());
                let genres = self.genres.get(&self.kind).cloned().unwrap_or_default();
                egui::ComboBox::from_id_salt("nf-genre").selected_text(genre_label).height(400.0).show_ui(ui, |ui| {
                    if ui.selectable_label(self.genre.is_none(), "All genres").clicked() && self.genre.is_some() {
                        self.genre = None;
                        refetch = true;
                    }
                    for g in genres {
                        let selected = self.genre.as_ref().is_some_and(|s| s.id == g.id);
                        if ui.selectable_label(selected, &g.name).clicked() && !selected {
                            self.genre = Some(g);
                            refetch = true;
                        }
                    }
                });
            }
            egui::ComboBox::from_id_salt("nf-sort")
                .selected_text(self.sort.label())
                .show_ui(ui, |ui| {
                    for sort in Sort::ALL {
                        if ui.selectable_label(self.sort == sort, sort.label()).clicked() && self.sort != sort {
                            // Netflix's own orders need the list fetched again in that order;
                            // the ones sorted here rearrange the pool (the newest titles).
                            if self.searching.is_none() && sort.server_key() != self.sort.server_key() {
                                refetch = true;
                            } else {
                                rearranged = true;
                            }
                            self.sort = sort;
                        }
                    }
                })
                .response
                .on_hover_text("Popular: Netflix's Top 10 today first, then by IMDb popularity.\nRating: IMDb rating.\nBoth sort the newest titles Netflix lists (more after \u{201c}Show more\u{201d}).");
            egui::ComboBox::from_id_salt("nf-lang")
                .selected_text(self.lang.label())
                .show_ui(ui, |ui| {
                    for lang in Lang::ALL {
                        if ui.selectable_label(self.lang == lang, lang.label()).clicked() && self.lang != lang {
                            self.lang = lang;
                            rearranged = true;
                        }
                    }
                })
                .response
                .on_hover_text("Original language, judged by the country of production (from IMDb)");
        });
        if refetch {
            self.reload(ctx);
        } else if rearranged {
            self.shown = netflix::PAGE;
            self.scroll_top = true;
            self.ask_top10(ctx);
            self.want_infos(ctx);
        }
    }

    fn status_rows(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if let Some(text) = &self.loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(text);
            });
        }
        if self.series.is_none()
            && let Some((done, all)) = self.info_progress()
        {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.weak(format!("Looking up ratings and languages on IMDb: {done} of {all}"));
            });
        }
        if let Some(error) = self.error.clone() {
            ui.horizontal(|ui| {
                ui.colored_label(ui.visuals().error_fg_color, &error);
                if netflix::needs_new_cookies(&error) {
                    self.browse_button(ui);
                } else if ui.button("Try again").clicked() {
                    self.error = None;
                    if let Some(series) = self.series.take() {
                        self.open_series(ctx, series.title);
                    } else {
                        self.reload(ctx);
                    }
                }
            });
        }
    }

    fn list_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let arranged = self.arranged();
        let visible: Vec<Title> = arranged.iter().take(self.shown).cloned().collect();
        if visible.is_empty() && self.loading.is_none() && self.error.is_none() && self.info_progress().is_none() {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| ui.weak("Nothing found"));
            return;
        }
        let keep: HashSet<String> = visible.iter().map(|t| t.id.to_string()).collect();
        self.thumbs.retain(&keep);
        let mut clicked = None;
        let mut more = false;
        let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if std::mem::take(&mut self.scroll_top) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show(ui, |ui| {
            for t in &visible {
                if self.title_row(ui, ctx, t) {
                    clicked = Some(t.clone());
                }
            }
            let can_more = visible.len() < arranged.len() || self.pool_more;
            if can_more && self.loading.is_none() {
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    if ui.button(format!("Show {} more", netflix::PAGE)).clicked() {
                        more = true;
                    }
                });
            }
        });
        if more {
            self.shown += netflix::PAGE;
            if self.shown > arranged.len() && self.pool_more {
                self.fetch_pool(ctx, self.fetched);
            }
            self.want_infos(ctx);
        }
        if let Some(t) = clicked {
            match t.kind {
                Kind::Series => self.open_series(ctx, t),
                Kind::Films => self.play(t.id),
            }
        }
    }

    /// One title; true when clicked.
    fn title_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, t: &Title) -> bool {
        let key = t.id.to_string();
        if let Some(url) = &t.boxart {
            self.thumbs.want(ctx, &key, url);
        }
        let info = self.infos.get(&t.id);
        let rank = self.top10.get(&t.kind).and_then(|top| top.iter().position(|x| x.id == t.id));
        let response = ui
            .horizontal(|ui| {
                self.thumbnail(ui, &key);
                ui.vertical(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        if let Some(r) = rank.filter(|_| self.sort == Sort::Popular && self.searching.is_none()) {
                            ui.label(RichText::new(format!("#{}", r + 1)).strong().color(egui::Color32::from_rgb(229, 9, 20)));
                        }
                        ui.label(RichText::new(&t.title).strong());
                        if let Some(i) = info.filter(|i| i.found && !i.english.is_empty() && netflix::normalize(&i.english) != netflix::normalize(&t.title)) {
                            ui.weak(format!("({})", i.english));
                        }
                    });
                    ui.weak(title_facts(t, info, self.searching.is_some()));
                    if !t.synopsis.is_empty() {
                        ui.add(egui::Label::new(RichText::new(&t.synopsis).small()).truncate());
                    }
                });
            })
            .response;
        let response = ui.interact(response.rect, ui.scope_id().with(("nf-row", t.id)), Sense::click());
        if response.hovered() {
            ui.painter().rect_filled(response.rect, CornerRadius::same(6), ui.visuals().widgets.hovered.weak_bg_fill.gamma_multiply(0.3));
        }
        let tip = match t.kind {
            Kind::Series => format!("Open \u{201c}{}\u{201d}: seasons and episodes", t.title),
            Kind::Films => format!("Watch \u{201c}{}\u{201d} on netflix.com (in the browser)", t.title),
        };
        response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip).clicked()
    }

    fn thumbnail(&self, ui: &mut egui::Ui, key: &str) {
        let (rect, _) = ui.allocate_exact_size(THUMB, Sense::hover());
        let radius = CornerRadius::same(6);
        match self.thumbs.get(key) {
            Some(Thumb::Ready(texture)) => {
                egui::Image::new((texture.id(), THUMB)).corner_radius(radius).paint_at(ui, rect);
            }
            _ => {
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, radius, ui.visuals().faint_bg_color);
                painter.rect_stroke(rect, radius, Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color), egui::StrokeKind::Inside);
                painter.text(rect.center(), Align2::CENTER_CENTER, "N", FontId::proportional(20.0), ui.visuals().weak_text_color());
            }
        }
    }

    fn series_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(series) = &self.series else { return };
        let title = series.title.clone();
        let seasons = series.seasons.clone();
        let current = series.season;
        let episodes = series.episodes.clone();
        let mut back = false;
        let mut pick = None;
        let mut play = None;
        ui.horizontal(|ui| {
            if ui.button("⬅ Back").clicked() {
                back = true;
            }
            ui.label(RichText::new(&title.title).heading());
            if ui.button("▶ Watch").on_hover_text("Play on netflix.com, from where Netflix left off").clicked() {
                play = Some(title.id);
            }
        });
        ui.horizontal_wrapped(|ui| {
            for (i, s) in seasons.iter().enumerate() {
                let label = if s.short.is_empty() { s.name.clone() } else { s.short.clone() };
                if ui.selectable_label(current == Some(i), label).on_hover_text(&s.name).clicked() && current != Some(i) {
                    pick = Some(i);
                }
            }
        });
        ui.separator();
        self.status_rows(ui, ctx);
        let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if std::mem::take(&mut self.scroll_top) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show(ui, |ui| {
            for e in &episodes {
                let response = ui
                    .vertical(|ui| {
                        let runtime = e.runtime.map(|r| format!("   {}", format_time(r as f64))).unwrap_or_default();
                        ui.label(RichText::new(format!("{}. {}{runtime}", e.number, e.title)).strong());
                        if !e.synopsis.is_empty() {
                            ui.add(egui::Label::new(RichText::new(&e.synopsis).small()).wrap());
                        }
                        ui.add_space(4.0);
                    })
                    .response;
                let response = ui.interact(response.rect, ui.scope_id().with(("nf-ep", e.id)), Sense::click());
                if response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Watch on netflix.com (in the browser)").clicked() {
                    play = Some(e.id);
                }
            }
        });
        if back {
            self.back_from_series(ctx);
        } else if let Some(i) = pick {
            self.pick_season(ctx, i);
        } else if let Some(id) = play {
            self.play(id);
        }
    }
}

/// The line under a title: kind (in search results), year, seasons, maturity, IMDb rating
/// and original language.
fn title_facts(t: &Title, info: Option<&Info>, with_kind: bool) -> String {
    let mut facts = Vec::new();
    if with_kind {
        facts.push(if t.kind == Kind::Series { "Series".to_string() } else { "Film".to_string() });
    }
    if let Some(y) = t.year {
        facts.push(y.to_string());
    }
    if let Some(s) = t.seasons.filter(|_| t.kind == Kind::Series) {
        facts.push(if s == 1 { "1 season".into() } else { format!("{s} seasons") });
    }
    if !t.maturity.is_empty() {
        facts.push(t.maturity.clone());
    }
    if let Some(i) = info.filter(|i| i.found) {
        if let Some(r) = i.rating {
            facts.push(format!("★ {r:.1} IMDb"));
        }
        if let Some(lang) = i.lang() {
            facts.push(lang.label().to_string());
        }
    }
    facts.join("  ·  ")
}

impl Drop for NetflixBrowser {
    fn drop(&mut self) {
        self.abort.store(true, Ordering::Relaxed);
    }
}
