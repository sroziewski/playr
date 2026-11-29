//! The Spotify window: search Spotify (everything, or one kind), or open an artist or podcast
//! (from a result or a pasted link) and pick one of its songs, releases or episodes. A pick
//! plays its Spotify link; songs are found on YouTube, podcasts come from their feed (see
//! [`crate::spotify`]).
//!
//! Works like the YouTube window ([`crate::ui_browse`]): each request runs on its own thread,
//! a newer one supersedes it, and [`spotify_browse::Nav`] keeps what is shown and waited for.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Key, RichText, Sense, Stroke, vec2};

use crate::browse::{self, Arrival, Back, RequestOf};
use crate::cookies::CookieJar;
use crate::media::format_time;
use crate::spotify_app::{self, Control, Link};
use crate::spotify_audio::{self, SignIn};
use crate::spotify_browse::{self, Channel, Filter, Item, Kind, Listing, Nav, Query, Recent};
use crate::ui_thumbs::{Thumb, Thumbs};
use crate::controls::{self, MARKS_WIDTH};
use crate::library::{Category, Entry, Library, List};

const THUMB: egui::Vec2 = egui::Vec2::new(72.0, 72.0);
/// See the YouTube window's guard: the second click of a double click must not pause the
/// pick that just started.
const CLOSE_GUARD: Duration = Duration::from_millis(500);

/// What happened with "Native" since the last frame, for the app to act on.
#[derive(Debug, Default)]
pub struct NativeOutcome {
    /// Native playing could not start: play this here instead.
    pub play_here: Option<String>,
    /// The Spotify app plays now: stop playr's own playback.
    pub stop_here: bool,
    pub note: Option<String>,
    /// The tick changed: remember it.
    pub native_set: Option<bool>,
}

/// Said when playr starts playing something itself while a pick plays in the Spotify app.
pub const PAUSED: &str = "Paused the Spotify app";

/// How often the Spotify app is asked what it plays while the window shows it.
const NOW_PLAYING_EVERY: Duration = Duration::from_secs(5);

type NowPlaying = Result<Option<(String, bool)>, String>;

/// What a finished native job means for the app: the Spotify app plays (stop playr), or it
/// could not (play `url` here, saying why).
pub fn native_outcome(result: Result<(), String>, url: &str) -> NativeOutcome {
    match result {
        Ok(()) => NativeOutcome { stop_here: true, note: Some("Playing in the Spotify app".into()), ..NativeOutcome::default() },
        Err(e) => NativeOutcome { play_here: Some(url.to_string()), note: Some(format!("Spotify app: {e}; playing here instead")), ..NativeOutcome::default() },
    }
}

struct NativeJob {
    rx: Receiver<Result<(), String>>,
    url: String,
    /// What playr played when the pick was made; once that changes, the user moved on and
    /// the job's outcome no longer applies.
    playing: String,
}

struct Job {
    id: u64,
    abort: Arc<AtomicBool>,
    rx: Receiver<Result<Listing, String>>,
}

pub struct SpotifyBrowser {
    pub open: bool,
    input: String,
    filter: Filter,
    in_channel: String,
    nav: Nav,
    job: Option<Job>,
    recent: Recent,
    thumbs: Thumbs,
    cookies: Option<Arc<CookieJar>>,
    focus_input: bool,
    scroll_top: bool,
    closed_at: Option<Instant>,
    /// "Native": picks play in the Spotify app (see [`crate::spotify_app`]).
    pub native: bool,
    native_set: Option<bool>,
    native_job: Option<NativeJob>,
    /// A pick plays in the Spotify app: the next thing playr itself plays pauses it. Holds
    /// what playr played when the app started (still shown until playr's stop lands).
    native_playing: Option<String>,
    pending_note: Option<String>,
    native_note: Option<String>,
    native_abort: Arc<AtomicBool>,
    now_playing: Option<(String, bool)>,
    now_playing_rx: Option<Receiver<NowPlaying>>,
    now_playing_at: Option<Instant>,
}

impl Default for SpotifyBrowser {
    fn default() -> Self {
        Self {
            open: false,
            input: String::new(),
            filter: Filter::All,
            in_channel: String::new(),
            nav: Nav::default(),
            job: None,
            recent: spotify_browse::recent_path().map(|p| Recent::load(&p)).unwrap_or_default(),
            thumbs: Thumbs::new("sp-thumb", spotify_browse::fetch_image),
            cookies: None,
            focus_input: false,
            scroll_top: false,
            closed_at: None,
            native: false,
            native_set: None,
            native_job: None,
            native_playing: None,
            pending_note: None,
            native_note: None,
            native_abort: Arc::new(AtomicBool::new(false)),
            now_playing: None,
            now_playing_rx: None,
            now_playing_at: None,
        }
    }
}

impl SpotifyBrowser {
    pub fn show_window(&mut self) {
        self.open = true;
        self.focus_input = true;
    }

    /// Opens the window on an artist or podcast.
    pub fn open_channel(&mut self, ctx: &egui::Context, channel: Channel, cookies: Option<Arc<CookieJar>>) {
        self.open = true;
        self.cookies = cookies;
        self.input = channel.url();
        self.run(ctx, Query::Channel { channel }, Back::Clear);
    }

    pub fn just_closed(&self) -> bool {
        self.closed_at.is_some_and(|t| t.elapsed() < CLOSE_GUARD)
    }

    fn close(&mut self) {
        self.open = false;
        self.closed_at = Some(Instant::now());
        self.cancel();
    }

    fn run(&mut self, ctx: &egui::Context, query: Query, back: Back) {
        if !matches!(query, Query::InChannel { .. }) {
            self.in_channel.clear();
        }
        let request = self.nav.ask(query, false, back);
        self.start(ctx, request);
    }

    fn start(&mut self, ctx: &egui::Context, request: RequestOf<Query>) {
        self.stop_job();
        let abort = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let (a, repaint, cookies) = (abort.clone(), ctx.clone(), self.cookies.clone());
        let (query, have) = (request.query.clone(), request.have);
        std::thread::spawn(move || {
            let result = spotify_browse::fetch(&query, have, cookies.as_deref());
            if !a.load(Ordering::Relaxed) {
                let _ = tx.send(result);
                repaint.request_repaint();
            }
        });
        self.job = Some(Job { id: request.id, abort, rx });
    }

    fn progress_text(&self) -> String {
        match self.nav.pending() {
            Some(r) if r.append => "Loading more…".to_string(),
            Some(r) => match &r.query {
                Query::Search { text, .. } => format!("Searching Spotify for \u{201c}{text}\u{201d}…"),
                Query::Channel { channel } if channel.kind == Kind::Show => "Opening the podcast…".to_string(),
                Query::Channel { .. } => "Opening the artist…".to_string(),
                Query::InChannel { text, .. } => format!("Searching for \u{201c}{text}\u{201d}…"),
            },
            None => String::new(),
        }
    }

    fn stop_job(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort.store(true, Ordering::Relaxed);
        }
    }

    fn cancel(&mut self) {
        self.stop_job();
        self.nav.cancel();
    }

    fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        let result = match job.rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("the search stopped unexpectedly".into()),
        };
        let id = job.id;
        self.job = None;
        let channel = result.as_ref().ok().and_then(|l| l.channel.clone());
        if self.nav.arrived(id, result) == Arrival::New {
            if let Some(channel) = channel {
                self.remember(&channel);
            }
            self.scroll_top = true;
            self.thumbs.retain(&self.nav.shown_ids());
        }
    }

    fn remember(&mut self, channel: &Channel) {
        self.recent.record(channel);
        if let Some(path) = spotify_browse::recent_path() {
            let _ = self.recent.save(&path);
        }
    }

    fn forget(&mut self, channel: &Channel) {
        self.recent.remove(channel);
        if let Some(path) = spotify_browse::recent_path() {
            let _ = self.recent.save(&path);
        }
    }

    /// Draws the window. Returns the Spotify link picked to play. `playing` is the address
    /// playing now; `cookies` go along with the requests.
    pub fn show(&mut self, ctx: &egui::Context, playing: &str, cookies: Option<Arc<CookieJar>>, library: &mut Library) -> Option<String> {
        if !self.open {
            return None;
        }
        self.cookies = cookies;
        self.poll();
        self.thumbs.poll(ctx);
        let mut picked = None;
        let mut open = true;
        let size = ctx.content_rect().size();
        egui::Window::new("Spotify")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .pivot(Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .default_size(vec2(760.0f32.min(size.x - 40.0), 620.0f32.min(size.y - 60.0)))
            .max_width(size.x - 16.0)
            .max_height(size.y - 16.0)
            .show(ctx, |ui| picked = self.contents(ui, playing, library));
        if !open || picked.is_some() || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.close();
        }
        match picked {
            Some(url) if self.native && spotify_app::signed_in() => {
                self.play_native(ctx, url, playing);
                None
            }
            other => other,
        }
    }

    /// Asks the Spotify app to play `url` (what a pick does with Native ticked), on a thread;
    /// [`Self::poll_native`] reports back. `playing` is what playr plays at that moment.
    pub fn play_native(&mut self, ctx: &egui::Context, url: String, playing: &str) {
        self.native_abort.store(true, Ordering::Relaxed);
        let abort = Arc::new(AtomicBool::new(false));
        self.native_abort = abort.clone();
        let (tx, rx) = channel();
        let (target, repaint) = (url.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = spotify_app::play(&target, &abort);
            if !abort.load(Ordering::Relaxed) {
                let _ = tx.send(result);
                repaint.request_repaint();
            }
        });
        self.native_job = Some(NativeJob { rx, url, playing: playing.to_string() });
        self.native_note = Some("Starting it in the Spotify app…".into());
        self.pending_note = self.native_note.clone();
    }

    fn drop_native_job(&mut self) {
        self.native_abort.store(true, Ordering::Relaxed);
        if self.native_job.take().is_some() {
            self.native_note = None;
            self.pending_note = None;
        }
    }

    /// Ticks or unticks Native (what the checkbox does); unticking drops a pick still
    /// starting in the Spotify app.
    pub fn set_native(&mut self, on: bool) {
        self.native = on;
        self.native_set = Some(on);
        if !on {
            self.drop_native_job();
        }
    }

    /// Call every frame (also while the window is closed). `playing` is what playr plays now.
    pub fn poll_native(&mut self, playing: &str) -> NativeOutcome {
        let mut out = NativeOutcome { native_set: self.native_set.take(), note: self.pending_note.take(), ..NativeOutcome::default() };
        // playr's Stop empties `playing`: that is making room for the app, not moving on.
        if self.native_job.as_ref().is_some_and(|j| !playing.is_empty() && j.playing != playing) {
            self.drop_native_job();
            out.note = Some("Not started in the Spotify app: something else plays here now".into());
        }
        if let Some(job) = &self.native_job {
            match job.rx.try_recv() {
                Ok(result) => {
                    let done = native_outcome(result, &job.url);
                    if done.stop_here {
                        self.native_playing = Some(playing.to_string());
                    }
                    self.native_note = done.note.clone();
                    self.now_playing_at = None;
                    self.native_job = None;
                    out = NativeOutcome { native_set: out.native_set, ..done };
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.native_job = None,
            }
        }
        if let Some(left) = &mut self.native_playing {
            if playing.is_empty() {
                left.clear();
            } else if playing != left {
                self.native_playing = None;
                std::thread::spawn(|| spotify_app::control(Control::Pause));
                self.now_playing = None;
                out.note = Some(PAUSED.into());
            }
        }
        if let Some(rx) = &self.now_playing_rx
            && let Ok(answer) = rx.try_recv()
        {
            self.now_playing_rx = None;
            match answer {
                Ok(now) => self.now_playing = now,
                Err(e) => self.native_note = Some(e),
            }
        }
        out
    }

    fn ask_now_playing(&mut self, ctx: &egui::Context) {
        if self.now_playing_rx.is_some() || self.now_playing_at.is_some_and(|t| t.elapsed() < NOW_PLAYING_EVERY) {
            return;
        }
        self.now_playing_at = Some(Instant::now());
        let (tx, rx) = channel();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(spotify_app::now_playing());
            repaint.request_repaint();
        });
        self.now_playing_rx = Some(rx);
        ctx.request_repaint_after(NOW_PLAYING_EVERY);
    }

    fn send_control(&mut self, ctx: &egui::Context, c: Control) {
        let (tx, rx) = channel();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let result = spotify_app::control(c).and_then(|()| {
                std::thread::sleep(Duration::from_millis(400));
                spotify_app::now_playing()
            });
            let _ = tx.send(result);
            repaint.request_repaint();
        });
        self.now_playing_rx = Some(rx);
        self.now_playing_at = Some(Instant::now());
    }

    fn sign_in_native(ctx: &egui::Context) {
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = spotify_app::sign_in();
            ctx.request_repaint();
        });
    }

    /// The "Native" tick and, when it is on, the Spotify app's sign-in, player buttons and
    /// what it plays.
    fn native_row(&mut self, ui: &mut egui::Ui) -> bool {
        let ctx = ui.ctx().clone();
        let tip = "Play picks in the Spotify app on this computer (Spotify Premium), started hidden and steered by playr. Off: songs play here as before.";
        let mut on = self.native;
        if ui.checkbox(&mut on, "Native").on_hover_text(tip).changed() {
            self.set_native(on);
            if on && spotify_app::state() == Link::SignedOut {
                Self::sign_in_native(&ctx);
            }
        }
        if !self.native {
            return false;
        }
        match spotify_app::state() {
            Link::NoApp(e) => {
                ui.colored_label(ui.visuals().warn_fg_color, e);
            }
            Link::Waiting => {
                ui.spinner();
                ui.weak("Finish signing in to Spotify in your browser…");
                if ui.small_button("Cancel").clicked() {
                    spotify_app::cancel_sign_in();
                }
            }
            Link::SignedIn => {
                self.ask_now_playing(&ctx);
                if ui.small_button("⏮").on_hover_text("Previous").clicked() {
                    self.send_control(&ctx, Control::Previous);
                }
                let playing = self.now_playing.as_ref().is_some_and(|(_, p)| *p);
                let (label, c) = if playing { ("⏸", Control::Pause) } else { ("▶", Control::Resume) };
                if ui.small_button(label).clicked() {
                    self.send_control(&ctx, c);
                }
                if ui.small_button("⏭").on_hover_text("Next").clicked() {
                    self.send_control(&ctx, Control::Next);
                }
                match &self.now_playing {
                    Some((what, _)) => ui.weak(format!("Spotify app: {what}")),
                    None => ui.weak("Songs play in the Spotify app."),
                };
                if let Some(note) = &self.native_note {
                    ui.weak(format!("({note})"));
                }
                if ui.small_button("Sign out").on_hover_text("Forget playr's sign-in for the Spotify app").clicked() {
                    spotify_app::sign_out();
                    self.now_playing = None;
                }
            }
            other => {
                if let Link::Failed(e) = &other {
                    ui.colored_label(ui.visuals().warn_fg_color, format!("Spotify: {e}"));
                }
                if ui.small_button("Sign in to Spotify").on_hover_text("Lets playr steer the Spotify app; opens Spotify's login in your browser.").clicked() {
                    Self::sign_in_native(&ctx);
                }
            }
        }
        true
    }

    fn contents(&mut self, ui: &mut egui::Ui, playing: &str, library: &mut Library) -> Option<String> {
        let ctx = ui.ctx().clone();
        let mut picked = None;
        let mut action = None;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let search = ui.add_enabled(!self.input.trim().is_empty(), egui::Button::new("Search"));
                let edit = egui::TextEdit::singleline(&mut self.input)
                    .hint_text("Search Spotify, or paste an artist or podcast link")
                    .desired_width(ui.available_width());
                let response = ui.add(edit);
                if std::mem::take(&mut self.focus_input) {
                    response.request_focus();
                }
                let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if (search.clicked() || enter)
                    && let Some(query) = spotify_browse::query_for(&self.input, self.filter)
                {
                    action = Some(Action::Run(query, Back::Clear));
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            for filter in Filter::EVERY {
                if ui.selectable_label(self.filter == filter, filter.label()).clicked() && self.filter != filter {
                    self.filter = filter;
                    let shown = self.nav.view.as_ref().map(|v| &v.query);
                    let text = match shown {
                        Some(Query::Search { text, .. }) => Some(text.clone()),
                        _ => spotify_browse::query_for(&self.input, filter).and_then(|q| match q {
                            Query::Search { text, .. } => Some(text),
                            _ => None,
                        }),
                    };
                    if let Some(text) = text {
                        action = Some(Action::Run(Query::Search { text, filter }, Back::Clear));
                    }
                }
            }
        });
        let native = ui.horizontal_wrapped(|ui| self.native_row(ui)).inner;
        if !native {
            Self::sound_row(ui);
        }
        ui.add_space(4.0);
        self.header(ui, &mut action, &mut picked);
        ui.separator();

        let loading_new = self.nav.pending().is_some_and(|r| !r.append);
        if loading_new {
            self.progress_row(ui, &mut action);
        }
        if let Some(failed) = self.nav.error.as_ref().filter(|f| !f.append) {
            Self::error_row(ui, &failed.message, &mut action);
        }
        let Some(view) = &self.nav.view else {
            if !loading_new && self.nav.error.is_none() {
                self.start_page(ui, &mut action);
            }
            self.act(&ctx, action);
            return picked;
        };
        if view.listing.items.is_empty() && !loading_new {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| ui.weak("Nothing found"));
        }
        let wanted: Vec<(String, String)> =
            view.listing.items.iter().filter_map(|i| Some((i.uri.clone(), i.image.clone()?))).collect();
        for (key, url) in &wanted {
            self.thumbs.want(&ctx, key, url);
        }
        let Some(view) = &self.nav.view else { return picked };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if std::mem::take(&mut self.scroll_top) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        let shown_channel = match &view.query {
            Query::Channel { channel } | Query::InChannel { channel, .. } => Some(channel.uri()),
            Query::Search { .. } => None,
        };
        scroll.show(ui, |ui| {
            for item in &view.listing.items {
                let url = item.url();
                let current = url == playing;
                let link = item.channel.as_ref().filter(|c| shown_channel.as_deref() != Some(c.uri().as_str()));
                // Artists and podcasts open a page here rather than play, so they get no marks.
                let marks = crate::library::spotify_item_markable(item.playable, item.as_channel().is_some())
                    .then(|| (library.contains(List::Favourites, &url), library.contains(List::Later, &url)));
                match self.row(ui, item, current, now, link, marks) {
                    RowClick::Play => picked = Some(url),
                    RowClick::Open(c) => action = Some(Action::Channel(c)),
                    RowClick::Mark(list) => {
                        let subtitle = [item.kind.label(), item.subtitle.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · ");
                        let entry = Entry::new(&url, &item.title, &subtitle, Category::Spotify, item.image.clone(), crate::cookies::now_unix());
                        library.toggle(list, entry);
                    }
                    RowClick::None => {}
                }
            }
            ui.add_space(6.0);
            if self.nav.pending().is_some_and(|r| r.append) {
                self.progress_row(ui, &mut action);
            } else if let Some(failed) = self.nav.error.as_ref().filter(|f| f.append) {
                Self::error_row(ui, &failed.message, &mut action);
            } else if self.nav.can_show_more() && !loading_new {
                ui.vertical_centered(|ui| {
                    if ui.button(format!("Show {} more", spotify_browse::PAGE)).clicked() {
                        action = Some(Action::More);
                    }
                });
            }
            ui.add_space(6.0);
        });
        self.act(&ctx, action);
        picked
    }

    /// Where songs' sound comes from, and the Spotify sign-in that changes it.
    fn sound_row(ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| match spotify_audio::state() {
            SignIn::SignedIn { user } => {
                let refused = spotify_audio::keys_refused();
                let line = ui.weak(spotify_audio::sound_line(&user, refused, spotify_audio::cooling_down()));
                if refused {
                    line.on_hover_text("Spotify is phasing out players built like playr; it is asked again after a day, or when you sign in again.");
                }
                if ui.small_button("Sign out").clicked() {
                    std::thread::spawn(spotify_audio::sign_out);
                }
            }
            SignIn::Waiting => {
                ui.spinner();
                ui.weak("Finish signing in to Spotify in your browser…");
                if ui.small_button("Cancel").clicked() {
                    std::thread::spawn(spotify_audio::cancel_sign_in);
                }
            }
            SignIn::Unavailable => {
                ui.weak("Songs play from YouTube (Spotify's own sound needs Windows).");
            }
            other => {
                if let SignIn::Failed(e) = &other {
                    ui.colored_label(ui.visuals().warn_fg_color, format!("Spotify: {e}"));
                }
                ui.weak("Songs play from YouTube.");
                let button = ui
                    .small_button("Sign in to Spotify")
                    .on_hover_text("Play songs with Spotify's own sound. Needs Spotify Premium; opens Spotify's login in your browser.");
                if button.clicked() {
                    let ctx = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let _ = spotify_audio::sign_in();
                        ctx.request_repaint();
                    });
                }
            }
        });
    }

    fn header(&mut self, ui: &mut egui::Ui, action: &mut Option<Action>, picked: &mut Option<String>) {
        let has_back = self.nav.back.is_some();
        let Some(view) = &self.nav.view else { return };
        match &view.query {
            Query::Search { text, filter } => {
                let what = match filter {
                    Filter::All => String::new(),
                    f => format!(" ({})", f.label().to_lowercase()),
                };
                ui.label(RichText::new(format!("Results for \u{201c}{text}\u{201d}{what}")).weak());
            }
            Query::Channel { channel } | Query::InChannel { channel, .. } => {
                let channel = view.listing.channel.clone().filter(|c| !c.name.is_empty()).unwrap_or_else(|| channel.clone());
                let podcast = channel.kind == Kind::Show;
                ui.horizontal(|ui| {
                    if has_back && ui.button("Back to results").clicked() {
                        *action = Some(Action::Back);
                    }
                    let name = if channel.name.is_empty() { channel.url() } else { channel.name.clone() };
                    ui.label(RichText::new(name).heading().strong());
                    let what = match &view.query {
                        Query::InChannel { text, .. } if podcast => format!("episodes matching \u{201c}{text}\u{201d}"),
                        Query::InChannel { text, .. } => format!("songs matching \u{201c}{text}\u{201d}"),
                        _ if podcast => "newest episodes".to_string(),
                        _ => "top tracks and releases".to_string(),
                    };
                    ui.label(RichText::new(what).weak());
                });
                ui.horizontal(|ui| {
                    let hint = if podcast { "Search this podcast…" } else { "Search this artist's songs…" };
                    let response = ui.add(egui::TextEdit::singleline(&mut self.in_channel).hint_text(hint).desired_width(260.0));
                    let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let searchable = !self.in_channel.trim().is_empty() && !channel.name.is_empty();
                    if (ui.add_enabled(searchable, egui::Button::new("Search")).clicked() || enter) && searchable {
                        *action = Some(Action::Run(
                            Query::InChannel { channel: channel.clone(), text: self.in_channel.trim().to_string() },
                            Back::Keep,
                        ));
                    }
                    if matches!(view.query, Query::InChannel { .. }) {
                        let back = if podcast { "Newest episodes" } else { "Top tracks" };
                        if ui.button(back).clicked() {
                            *action = Some(Action::Run(Query::Channel { channel: channel.clone() }, Back::Keep));
                        }
                    }
                    let (play, tip) = if podcast {
                        ("▶ Play the podcast", "Play its episodes one after another, from the podcast's own feed")
                    } else {
                        ("▶ Play top tracks", "Play the artist's top tracks one after another")
                    };
                    if ui.button(play).on_hover_text(tip).clicked() {
                        *picked = Some(channel.url());
                    }
                });
            }
        }
    }

    fn start_page(&mut self, ui: &mut egui::Ui, action: &mut Option<Action>) {
        ui.add_space(8.0);
        if !self.recent.channels.is_empty() {
            ui.label(RichText::new("Recent artists and podcasts").strong());
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                for channel in &self.recent.channels {
                    let chip = ui.add(egui::Button::new(channel.name.as_str()).corner_radius(12.0));
                    if chip.clicked() {
                        *action = Some(Action::Recent(channel.clone()));
                    }
                    chip.context_menu(|ui| {
                        if ui.button("Forget").clicked() {
                            *action = Some(Action::Forget(channel.clone()));
                            ui.close();
                        }
                    });
                    chip.on_hover_text(format!("{} · {}\nRight-click to forget", channel.kind.label(), channel.url()));
                }
            });
            ui.add_space(12.0);
        }
        ui.weak("Type what to look for and press Enter, or paste an artist or podcast link (open.spotify.com/artist/…) to open it.");
        ui.add_space(4.0);
        ui.weak("Pick a kind above to see only songs, artists, albums, playlists, podcasts or episodes and load more. Click an artist or podcast to open it, anything else to play it.");
        ui.add_space(4.0);
        ui.weak("Spotify's own sound is protected, so songs play from YouTube and podcasts from their public feed.");
    }

    fn progress_row(&self, ui: &mut egui::Ui, action: &mut Option<Action>) {
        let message = self.progress_text();
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(message);
            if ui.small_button("Cancel").clicked() {
                *action = Some(Action::Cancel);
            }
        });
    }

    fn error_row(ui: &mut egui::Ui, error: &str, action: &mut Option<Action>) {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(ui.visuals().error_fg_color, error);
            if ui.button("Try again").clicked() {
                *action = Some(Action::Retry);
            }
        });
    }

    fn act(&mut self, ctx: &egui::Context, action: Option<Action>) {
        match action {
            None => {}
            Some(Action::Run(query, back)) => self.run(ctx, query, back),
            Some(Action::Channel(channel)) => self.run(ctx, Query::Channel { channel }, Back::FromResults),
            Some(Action::Recent(channel)) => {
                self.input = channel.url();
                self.run(ctx, Query::Channel { channel }, Back::Clear);
            }
            Some(Action::More) => {
                if let Some(request) = self.nav.more() {
                    self.start(ctx, request);
                }
            }
            Some(Action::Retry) => {
                if let Some(request) = self.nav.retry() {
                    self.start(ctx, request);
                }
            }
            Some(Action::Cancel) => self.cancel(),
            Some(Action::Back) => {
                self.stop_job();
                if self.nav.go_back() {
                    self.scroll_top = true;
                }
            }
            Some(Action::Forget(channel)) => self.forget(&channel),
        }
    }

    fn row(&self, ui: &mut egui::Ui, item: &Item, current: bool, now: i64, link: Option<&Channel>, marks: Option<(bool, bool)>) -> RowClick {
        let mut click = RowClick::None;
        let opens = item.as_channel();
        let enabled = item.playable || opens.is_some();
        let background = ui.painter().add(egui::Shape::Noop);
        let inner = ui.scope_builder(egui::UiBuilder::new().sense(Sense::click()), |ui| {
            ui.set_width(ui.available_width());
            egui::Frame::new().inner_margin(6.0).show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    self.thumbnail(ui, item);
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        let room = if marks.is_some() { MARKS_WIDTH } else { 0.0 };
                        ui.set_width((ui.available_width() - room).max(40.0));
                        let title = if current { format!("Playing: {}", item.title) } else { item.title.clone() };
                        let mut title = RichText::new(title).strong().size(15.0);
                        if !enabled {
                            title = title.weak();
                        }
                        ui.add(egui::Label::new(title).wrap().selectable(false));
                        ui.add_space(2.0);
                        match link {
                            Some(channel) => {
                                let what = if channel.kind == Kind::Show { "Open this podcast" } else { "Open this artist" };
                                let label = ui
                                    .add(egui::Label::new(RichText::new(&item.subtitle).weak()).sense(Sense::click()).truncate())
                                    .on_hover_text(what)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                                if label.hovered() {
                                    ui.painter().hline(label.rect.x_range(), label.rect.bottom(), Stroke::new(1.0, ui.visuals().weak_text_color()));
                                }
                                if label.clicked() {
                                    click = RowClick::Open(channel.clone());
                                }
                            }
                            None if !item.subtitle.is_empty() => {
                                ui.add(egui::Label::new(RichText::new(&item.subtitle).weak()).truncate().selectable(false));
                            }
                            None => {}
                        }
                        let meta: Vec<String> =
                            [Some(item.kind.label().to_string()), item.released.map(|t| browse::age_label(now, t))].into_iter().flatten().collect();
                        ui.add(egui::Label::new(RichText::new(meta.join(" · ")).weak().small()).selectable(false));
                        if !enabled {
                            ui.add(egui::Label::new(RichText::new("Not available").italics().weak()).selectable(false));
                        }
                    });
                    if let Some((favourite, later)) = marks
                        && let Some(star) = controls::mark_icons(ui, favourite, later)
                    {
                        click = RowClick::Mark(if star { List::Favourites } else { List::Later });
                    }
                });
            });
        });
        let response = inner.response;
        let visuals = ui.visuals();
        let fill = if current {
            visuals.selection.bg_fill.gamma_multiply(0.35)
        } else if response.hovered() && enabled {
            visuals.widgets.hovered.weak_bg_fill
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().set(background, egui::Shape::rect_filled(response.rect, CornerRadius::same(6), fill));
        if !enabled {
            response.on_hover_text("Spotify does not offer this here");
            return click;
        }
        let tip = match item.kind {
            Kind::Artist => format!("Open \u{201c}{}\u{201d}", item.title),
            Kind::Show => format!("Open the podcast \u{201c}{}\u{201d}", item.title),
            _ => format!("Play \u{201c}{}\u{201d}", item.title),
        };
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip);
        if response.clicked() && matches!(click, RowClick::None) {
            click = match opens {
                Some(channel) => RowClick::Open(channel),
                None => RowClick::Play,
            };
        }
        click
    }

    fn thumbnail(&self, ui: &mut egui::Ui, item: &Item) {
        let (rect, _) = ui.allocate_exact_size(THUMB, Sense::hover());
        let painter = ui.painter_at(rect);
        let radius = if item.kind == Kind::Artist { CornerRadius::same(36) } else { CornerRadius::same(6) };
        match self.thumbs.get(&item.uri) {
            Some(Thumb::Ready(texture)) => {
                egui::Image::new((texture.id(), THUMB)).corner_radius(radius).paint_at(ui, rect);
            }
            Some(Thumb::Loading) => {
                painter.rect_filled(rect, radius, ui.visuals().faint_bg_color);
                painter.rect_stroke(rect, radius, Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color), egui::StrokeKind::Inside);
            }
            _ => {
                painter.rect_filled(rect, radius, ui.visuals().faint_bg_color);
                painter.text(rect.center(), Align2::CENTER_CENTER, item.kind.label(), FontId::proportional(12.0), ui.visuals().weak_text_color());
            }
        }
        if let Some(d) = item.duration {
            let galley = painter.layout_no_wrap(format_time(d), FontId::proportional(11.0), Color32::WHITE);
            let size = galley.size() + vec2(6.0, 2.0);
            let at = rect.right_bottom() - size - vec2(3.0, 3.0);
            let badge = egui::Rect::from_min_size(at, size);
            painter.rect_filled(badge, CornerRadius::same(3), Color32::from_black_alpha(200));
            painter.galley(badge.min + vec2(3.0, 1.0), galley, Color32::WHITE);
        }
    }
}

enum Action {
    Run(Query, Back),
    /// An artist or podcast picked in the results.
    Channel(Channel),
    Recent(Channel),
    More,
    Retry,
    Cancel,
    Back,
    Forget(Channel),
}

enum RowClick {
    None,
    Play,
    Open(Channel),
    /// The favourite star or the watch-later clock.
    Mark(List),
}

