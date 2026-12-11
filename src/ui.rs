//! The window: video surface, overlay controls, keyboard shortcuts, drag-and-drop.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, Key, RichText, ViewportCommand};
use eframe::egui_glow;

use crate::bitrate;
use crate::browse;
use crate::cookies;
use crate::corner::{self, Corner};
use crate::history;
use crate::privacy;
use crate::controls::{
    self, Back, DEFAULT_STEP, Icon, SKIP_STEPS, SPEEDS, Shortcut, SkipChain, StageClick, icon_button, skip_label, speed_label, step_label,
};
use crate::media::format_time;
use crate::net;
use crate::player::{Player, State, Status};
use crate::radio::{self, Station};
use crate::subtitles::Subtitles;
use crate::spotify_browse;
use crate::ui_browse::Browser;
use crate::library::{Library, List};
use crate::ui_library::LibraryWindow;
use crate::ui_netflix::NetflixBrowser;
use crate::ui_spotify::SpotifyBrowser;
use crate::video_gl::VideoRenderer;
use crate::youtube::{self, Caption, CaptionKind, Choice, Video};

/// File types the open dialog offers. The installers in `install/` register playr for exactly
/// these with the desktop ("Open with"); `tests/installers.rs` keeps the lists equal.
pub const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "mp3", "flac", "aac", "m4a", "ogg", "oga", "wav", "m3u", "m3u8", "pls",
];
const CONTROLS_HIDE_AFTER: Duration = Duration::from_millis(2500);
const OSD_FOR: Duration = Duration::from_millis(1200);

pub struct App {
    player: Player,
    renderer: Arc<Mutex<VideoRenderer>>,
    frame_size: Option<(u32, u32)>,
    last_source: String,
    last_title: String,
    last_motion: Instant,
    seek_drag: Option<f64>,
    volume: f32,
    url_open: bool,
    url_text: String,
    skip_step: usize,
    skip_chain: SkipChain,
    osd: Option<(String, Instant)>,
    radio_query: String,
    captions: Captions,
    cookie_note: Option<String>,
    corner: Option<(Corner, f32)>,
    corner_share: f32,
    corner_on_top: bool,
    corner_restore: Option<(egui::Pos2, egui::Vec2)>,
    corner_pending: Option<Corner>,
    last_click_paused: bool,
    history_exists: Arc<Mutex<(Option<Instant>, HashMap<String, bool>)>>,
    history_checking: Arc<AtomicBool>,
    bitrate_shown: Option<bitrate::Display>,
    browser: Browser,
    spotify: SpotifyBrowser,
    spotify_now: crate::spotify_remote::Remote,
    netflix: NetflixBrowser,
    library: Library,
    library_window: LibraryWindow,
    /// The source that was seen ending, so it leaves watch later once.
    ended_seen: Option<String>,
    tray: crate::tray::Tray,
    via: crate::ui_via::ViaWindow,
    /// The source whose resume note is up, and since when.
    resume_note_up: Option<(String, Instant)>,
}

#[derive(Default)]
struct Captions {
    track: Option<Caption>,
    last: Option<Caption>,
    loaded: Option<Subtitles>,
    pending: Option<Receiver<Result<Subtitles, String>>>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, initial: Option<String>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let player = Player::with_files(Box::new(move || ctx.request_repaint()), history::default_path(), crate::resume::default_path());
        if let Some(saved) = cookies::saved_path() {
            let _ = player.set_cookies(Some(saved));
        }
        if let Some(path) = privacy::settings_path() {
            privacy::set_https_only(privacy::load(&path));
        }
        #[allow(unused_mut)]
        let mut tray = crate::tray::Tray::new(window_handle(cc), player.shared.clone());
        #[cfg(target_os = "linux")]
        tray.attach(&cc.egui_ctx, on_wayland(cc));
        let mut app = Self {
            player,
            renderer: Arc::new(Mutex::new(VideoRenderer::default())),
            frame_size: None,
            last_source: String::new(),
            last_title: String::new(),
            last_motion: Instant::now(),
            seek_drag: None,
            volume: 1.0,
            url_open: false,
            url_text: String::new(),
            skip_step: DEFAULT_STEP,
            skip_chain: SkipChain::default(),
            osd: None,
            radio_query: String::new(),
            captions: Captions::default(),
            cookie_note: None,
            corner: None,
            corner_share: corner::DEFAULT_SHARE,
            corner_on_top: corner::KEEP_ON_TOP,
            corner_restore: None,
            corner_pending: None,
            last_click_paused: false,
            history_exists: Arc::new(Mutex::new((None, HashMap::new()))),
            history_checking: Arc::new(AtomicBool::new(false)),
            bitrate_shown: None,
            browser: Browser::default(),
            spotify: SpotifyBrowser::default(),
            spotify_now: crate::spotify_remote::Remote::default(),
            netflix: NetflixBrowser::default(),
            library: crate::library::default_path().map_or_else(Library::in_memory, |p| Library::open(&p)),
            library_window: LibraryWindow::default(),
            ended_seen: None,
            tray,
            via: crate::ui_via::ViaWindow::default(),
            resume_note_up: None,
        };
        app.spotify.native = app.player.spotify_native();
        if let Some(target) = initial {
            app.open_target(&cc.egui_ctx, target);
        }
        app
    }

    fn open_dialog(&mut self) {
        let picked = rfd::FileDialog::new()
            .add_filter("Media", MEDIA_EXTENSIONS)
            .add_filter("All files", &["*"])
            .pick_file();
        if let Some(path) = picked {
            self.player.open(path.to_string_lossy().into_owned());
        }
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        self.player.shared.audio.set_volume(self.volume);
    }

    /// What plays in the Spotify app, when mute is meant for it: playr itself plays nothing
    /// and shows the Spotify card.
    fn spotify_to_mute(&self, status: &Status) -> Option<&crate::spotify_app::Playback> {
        let card = self.spotify_now.shown().map(|(p, _)| p);
        card.filter(|_| controls::mutes_spotify(status.state == State::Idle, card.is_some()))
    }

    /// A press of a volume key: for the Spotify app while its card is shown, else for playr.
    fn step_volume(&mut self, ctx: &egui::Context, status: &Status, up: bool) {
        match controls::volume_key(self.spotify_to_mute(status).map(|p| p.volume), self.volume, up) {
            controls::VolumeKey::Spotify(volume) => self.spotify_now.command(ctx, crate::spotify_remote::Cmd::Volume(volume)),
            controls::VolumeKey::SpotifyFixed => self.show_osd(crate::spotify_remote::VOLUME_FIXED),
            controls::VolumeKey::Playr(volume) => self.set_volume(volume),
        }
    }

    fn toggle_mute(&mut self, ctx: &egui::Context, status: &Status) {
        if self.spotify_to_mute(status).is_some() {
            self.spotify_now.command(ctx, crate::spotify_remote::Cmd::ToggleMute);
        } else {
            let audio = &self.player.shared.audio;
            audio.set_muted(!audio.is_muted());
        }
    }

    fn skip(&mut self, status: &Status, delta: f64) {
        if !status.seekable {
            self.osd = Some((controls::no_skip_reason(status.live).to_string(), Instant::now()));
            return;
        }
        let to = self.skip_chain.skip(self.player.shared.position(), delta, status.duration, Instant::now());
        self.player.seek(to);
        self.osd = Some((format!("{}   →   {}", skip_label(delta), format_time(to)), Instant::now()));
    }

    fn set_skip_step(&mut self, step: usize) {
        self.skip_step = step;
        self.osd = Some((format!("Skip step: {}", step_label(SKIP_STEPS[self.skip_step])), Instant::now()));
    }

    fn browse_cookies(&mut self) {
        let picked = rfd::FileDialog::new()
            .set_title("Choose a cookies file (Netscape cookies.txt format)")
            .add_filter("Cookies (Netscape format)", &["txt"])
            .add_filter("All files", &["*"])
            .pick_file();
        if let Some(path) = picked {
            let note = match self.player.set_cookies(Some(path.clone())) {
                Ok(n) => format!("Using {n} cookies from {}", path.file_name().map_or_else(|| path.display().to_string(), |f| f.to_string_lossy().into_owned())),
                Err(e) => format!("Not a cookies file: {e}"),
            };
            self.show_osd(note.clone());
            self.cookie_note = Some(note);
        }
    }

    fn forget_cookies(&mut self) {
        let note = match self.player.set_cookies(None) {
            Ok(_) => "No cookies file".to_string(),
            Err(e) => format!("Could not forget the cookies file: {e}"),
        };
        self.show_osd(note.clone());
        self.cookie_note = Some(note);
    }

    fn cookie_row(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let current = self.player.shared.cookies_path();
            let name = current.as_ref().and_then(|p| p.file_name()).map(|f| f.to_string_lossy().into_owned());
            ui.label(format!("🍪 Cookies: {}", name.as_deref().unwrap_or("none")))
                .on_hover_text("A Netscape cookies.txt file exported from your browser. Only its spotify.com cookies go to Spotify and only its youtube.com / google.com cookies to YouTube.");
            if ui.button("Browse…").clicked() {
                self.browse_cookies();
            }
            if current.is_some() && ui.button("Forget").clicked() {
                self.forget_cookies();
            }
        });
        if let Some(note) = &self.cookie_note {
            ui.weak(note);
        }
    }

    fn playlist_controls(&mut self, ui: &mut egui::Ui, status: &Status) {
        let Some(list) = status.playlist.clone() else { return };
        let count = list.entries.len();
        let at = status.entry.min(count.saturating_sub(1));
        let action = controls::back_action(self.player.shared.position(), status.seekable, at);
        let back = ui
            .add_enabled(action != Back::Disabled, egui::Button::new("⏮"))
            .on_hover_text("Back to the start of this one, or the previous in the list");
        if back.clicked() {
            match action {
                Back::Restart => self.player.seek(0.0),
                Back::Previous => self.player.open_entry(status.source.clone(), at - 1),
                Back::Disabled => {}
            }
        }
        ui.menu_button(format!("📃 {}/{}", at + 1, count), |ui| {
            ui.strong(&list.name);
            ui.separator();
            egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| {
                for (i, item) in list.entries.iter().enumerate() {
                    let label = format!("{}. {}", i + 1, item.label());
                    if ui.add(egui::Button::selectable(i == at, label)).clicked() && i != at {
                        self.player.open_entry(status.source.clone(), i);
                        ui.close();
                    }
                }
            });
        })
        .response
        .on_hover_text("The list: pick any entry");
        if ui.add_enabled(at + 1 < count, egui::Button::new("⏭")).on_hover_text("Next in the list").clicked() {
            self.player.open_entry(status.source.clone(), at + 1);
        }
    }

    fn show_osd(&mut self, text: impl Into<String>) {
        self.osd = Some((text.into(), Instant::now()));
    }

    fn set_speed(&mut self, speed: f64) {
        self.player.set_speed(speed);
        self.show_osd(format!("Speed {}", speed_label(self.player.shared.speed())));
    }

    /// Opens what plays from the internet again where it is, after via was switched: its
    /// connections still go the old way.
    fn reopen_on_new_route(&mut self) {
        let status = self.player.shared.status();
        if status.state != State::Playing || !net::is_url(&status.source) || privacy::is_loopback(&status.source) {
            return;
        }
        let position = self.player.shared.position();
        let entry = status.playlist.as_ref().map(|_| status.entry);
        match entry {
            _ if status.youtube.is_some() => self.player.open_youtube_at(status.source.clone(), entry, status.choice.clone()),
            Some(index) => self.player.open_entry(status.source.clone(), index),
            None => self.player.open(status.source.clone()),
        }
        if status.seekable {
            self.player.seek(position);
        }
    }

    fn reopen_youtube(&mut self, status: &Status, choice: Choice, what: &str) {
        let position = self.player.shared.position();
        let entry = status.playlist.as_ref().map(|_| status.entry);
        self.player.open_youtube_at(status.source.clone(), entry, choice);
        self.player.seek(position);
        self.show_osd(format!("Switching to {what}…"));
    }

    fn select_caption(&mut self, ctx: &egui::Context, caption: Option<Caption>, headers: Vec<(String, String)>) {
        self.captions.loaded = None;
        self.captions.pending = None;
        if let Some(track) = self.captions.track.take() {
            self.captions.last = Some(track);
        }
        let Some(caption) = caption else {
            self.show_osd("Captions off");
            return;
        };
        let (tx, rx) = channel();
        let fetched = caption.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(youtube::fetch_caption(&fetched, &headers));
            repaint.request_repaint();
        });
        self.show_osd(format!("Captions: {}", caption.label));
        self.captions.track = Some(caption);
        self.captions.pending = Some(rx);
    }

    fn toggle_captions(&mut self, ctx: &egui::Context, status: &Status) {
        if self.captions.track.is_some() {
            self.select_caption(ctx, None, Vec::new());
            return;
        }
        let Some(video) = &status.youtube else {
            self.show_osd("No captions for this media");
            return;
        };
        let language = video.pick(&status.choice).1.and_then(|a| a.language.clone());
        let caption = self.captions.last.clone().or_else(|| video.default_caption(language.as_deref()).cloned());
        match caption {
            Some(c) => self.select_caption(ctx, Some(c), video.headers.clone()),
            None => self.show_osd("This video has no captions"),
        }
    }

    fn poll_captions(&mut self) {
        let Some(rx) = &self.captions.pending else { return };
        match rx.try_recv() {
            Ok(Ok(subs)) => {
                self.captions.loaded = Some(subs);
                self.captions.pending = None;
            }
            Ok(Err(e)) => {
                self.captions.pending = None;
                self.captions.track = None;
                self.show_osd(format!("Captions unavailable: {e}"));
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.captions.pending = None,
        }
    }

    /// Plays `target`, or shows the channel's videos when it is a YouTube channel address.
    fn open_target(&mut self, ctx: &egui::Context, target: String) {
        if let Some(artist) = spotify_browse::artist_link(&target) {
            self.spotify.open_channel(ctx, artist, self.player.shared.cookie_jar());
            return;
        }
        match browse::channel_url(&target).filter(|_| net::is_url(&target)) {
            Some(channel) => self.browser.open_channel(ctx, channel),
            None => self.player.open(target),
        }
    }

    fn open_pasted(&mut self, ctx: &egui::Context, text: &str) {
        if let Some(target) = controls::pasted_target(text) {
            self.open_target(ctx, target);
        } else {
            self.show_osd("The clipboard holds no address or file to play");
        }
    }

    /// Hides the window to the tray, playing on; where there is no tray, minimizes it.
    fn to_tray(&mut self, ctx: &egui::Context) {
        if let Some((osd, command)) = crate::tray::when_hidden(self.tray.hide(&self.last_title)) {
            self.show_osd(osd);
            ctx.send_viewport_cmd(command);
        }
    }

    fn toggle_fullscreen(ctx: &egui::Context) {
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(!fullscreen));
    }

    fn handle_input(&mut self, ctx: &egui::Context, status: &Status) {
        let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(path) = dropped {
            self.player.open(path.to_string_lossy().into_owned());
        }
        if ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO || i.pointer.any_pressed()) {
            self.last_motion = Instant::now();
        }
        // Shortcuts must not fire while the address field has focus.
        if self.url_open {
            return;
        }
        let text_focused = ctx.text_edit_focused();
        let pasted = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Paste(text) => Some(text.clone()),
                _ => None,
            })
        });
        if let Some(text) = pasted.filter(|_| !text_focused) {
            self.open_pasted(ctx, &text);
        }
        // The YouTube window owns the keys while open: Escape closes it, Space presses its
        // focused button.
        if self.browser.open || self.spotify.open || self.netflix.open || self.library_window.open {
            return;
        }
        let keys: Vec<(Key, bool)> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key { key, pressed: true, repeat, .. } => Some((*key, *repeat)),
                    _ => None,
                })
                .collect()
        });
        let step = SKIP_STEPS[self.skip_step];
        for (shortcut, repeat) in keys.into_iter().filter_map(|(key, repeat)| Some((controls::shortcut(key, text_focused)?, repeat))) {
            match shortcut {
                Shortcut::PlayPause => match controls::space_key(self.spotify_to_mute(status).is_some(), repeat) {
                    controls::SpaceKey::Spotify => self.spotify_now.command(ctx, crate::spotify_remote::Cmd::PlayPause),
                    controls::SpaceKey::Playr => self.player.toggle_pause(),
                    controls::SpaceKey::Nothing => {}
                },
                Shortcut::SkipBack => self.skip(status, -step),
                Shortcut::SkipForward => self.skip(status, step),
                Shortcut::ShorterStep => self.set_skip_step(controls::step_after(self.skip_step, -1)),
                Shortcut::LongerStep => self.set_skip_step(controls::step_after(self.skip_step, 1)),
                Shortcut::VolumeUp => self.step_volume(ctx, status, true),
                Shortcut::VolumeDown => self.step_volume(ctx, status, false),
                Shortcut::Mute => self.toggle_mute(ctx, status),
                Shortcut::OpenFile => self.open_dialog(),
                Shortcut::OpenUrl => self.url_open = true,
                Shortcut::OpenYouTube => self.browser.show_window(),
                Shortcut::OpenSpotify => self.spotify.show_window(),
                Shortcut::OpenNetflix => self.netflix.show_window(),
                Shortcut::OpenLibrary => self.library_window.show_window(List::Favourites),
                Shortcut::FromStart if status.seekable => {
                    self.player.seek(0.0);
                    // Home means "from the start": the stored point must not pull the next
                    // open back to where playback stood.
                    self.player.clear_resume(&status.source);
                    self.show_osd("From the start");
                }
                Shortcut::FromStart => {}
                Shortcut::ToggleFullscreen => Self::toggle_fullscreen(ctx),
                Shortcut::LeaveFullscreen => {
                    if ctx.input(|i| i.viewport().fullscreen.unwrap_or(false)) {
                        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
                    }
                }
                Shortcut::Slower if status.seekable => self.set_speed(controls::speed_after(self.player.shared.speed(), -1)),
                Shortcut::Faster if status.seekable => self.set_speed(controls::speed_after(self.player.shared.speed(), 1)),
                Shortcut::Slower | Shortcut::Faster => {}
                Shortcut::ToggleCaptions => self.toggle_captions(ctx, status),
                Shortcut::ToTray => self.to_tray(ctx),
            }
        }
    }

    fn draw_stage(&mut self, ui: &mut egui::Ui, status: &Status, controls_shown: bool) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0.0, Color32::BLACK);
        let response = ui.interact(rect, ui.scope_id().with("stage"), egui::Sense::click());
        let dialog = self.url_open || self.browser.open || self.browser.just_closed() || self.spotify.open || self.spotify.just_closed() || self.netflix.open || self.netflix.just_closed() || self.library_window.open || self.library_window.just_closed();
        let allowed = controls::stage_input_allowed(dialog, egui::Popup::is_any_open(ui.ctx()));
        let action = controls::stage_step(
            &mut self.last_click_paused,
            response.clicked(),
            response.double_clicked(),
            allowed,
            status.state == State::Playing,
        );
        match action {
            StageClick::Nothing => {}
            StageClick::TogglePause => self.player.toggle_pause(),
            StageClick::Fullscreen => Self::toggle_fullscreen(ui.ctx()),
            StageClick::FullscreenAndUndoPause => {
                self.player.toggle_pause();
                Self::toggle_fullscreen(ui.ctx());
            }
        }

        let size = self.frame_size.or(status.video).filter(|&(w, h)| w > 0 && h > 0);
        if let (Some((w, h)), true) = (size, status.video.is_some()) {
            // Largest rectangle with the picture's aspect ratio that fits the window.
            let scale = (rect.width() / w as f32).min(rect.height() / h as f32);
            let fitted = egui::Rect::from_center_size(rect.center(), egui::vec2(w as f32 * scale, h as f32 * scale));
            let renderer = self.renderer.clone();
            ui.painter().add(egui::PaintCallback {
                rect: fitted,
                callback: Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
                    renderer.lock().unwrap().paint(painter.gl());
                })),
            });
        } else if status.state == State::Idle
            && let Some((playback, position)) = self.spotify_now.shown()
        {
            if let Some(cmd) = crate::ui_spotify_now::card(ui, rect, playback, position) {
                self.spotify_now.command(ui.ctx(), cmd);
            }
        } else {
            let (headline, detail) = match status.state {
                State::Idle => ("playr".to_string(), "Drop a file here, press O to open one, or U for a URL".to_string()),
                State::Loading => ("Opening…".to_string(), status.title.clone()),
                State::Failed => ("Cannot play this".to_string(), status.error.clone().unwrap_or_default()),
                _ => (status.title.clone(), status.now_playing.clone().unwrap_or_else(|| status.info.clone())),
            };
            let center = rect.center();
            let painter = ui.painter();
            painter.text(center - egui::vec2(0.0, 14.0), Align2::CENTER_BOTTOM, headline, egui::FontId::proportional(26.0), Color32::WHITE);
            painter.text(center + egui::vec2(0.0, 6.0), Align2::CENTER_TOP, detail, egui::FontId::proportional(15.0), Color32::from_gray(170));
        }

        if let Some(to) = self.player.shared.seeking_to().filter(|_| status.state == State::Playing) {
            let painter = ui.painter();
            let galley = painter.layout_no_wrap(format!("Loading {}…", format_time(to)), egui::FontId::proportional(18.0), Color32::WHITE);
            let at = egui::Align2::CENTER_CENTER.anchor_size(rect.center(), galley.size());
            painter.rect_filled(at.expand2(egui::vec2(12.0, 6.0)), 6.0, Color32::from_black_alpha(185));
            painter.galley(at.min, galley, Color32::WHITE);
        }
        let mut y = rect.top() + 10.0;
        let mut lines: Vec<(String, Color32)> = Vec::new();
        if status.video.is_some()
            && let Some(e) = &status.error {
                lines.push((e.clone(), Color32::from_rgb(255, 120, 120)));
            }
        if let Some(e) = self.renderer.lock().unwrap().error() {
            lines.push((e.to_string(), Color32::from_rgb(255, 120, 120)));
        }
        let resumed = status.notes.iter().any(|n| n.starts_with(controls::RESUME_NOTE));
        if !resumed {
            self.resume_note_up = None;
        } else if self.resume_note_up.as_ref().is_none_or(|(source, _)| *source != status.source) {
            self.resume_note_up = Some((status.source.clone(), Instant::now()));
        }
        let up = self.resume_note_up.as_ref().map_or(Duration::ZERO, |(_, at)| at.elapsed());
        if resumed && up < controls::RESUME_NOTE_FOR {
            ui.ctx().request_repaint_after(controls::RESUME_NOTE_FOR - up);
        }
        lines.extend(status.notes.iter().filter(|n| controls::note_shown(n, up)).map(|n| (n.clone(), Color32::from_rgb(255, 200, 110))));
        for (text, color) in lines {
            let galley = ui.painter().text(egui::pos2(rect.left() + 12.0, y), Align2::LEFT_TOP, text, egui::FontId::proportional(13.0), color);
            y += galley.height() + 4.0;
        }
        if status.state == State::Playing || status.state == State::Ended {
            self.draw_captions(ui, rect, controls_shown);
        }
        self.draw_osd(ui, rect);
    }

    fn draw_captions(&self, ui: &mut egui::Ui, rect: egui::Rect, controls_shown: bool) {
        let Some(subs) = &self.captions.loaded else { return };
        let lines = subs.lines_at(self.player.shared.position());
        if lines.is_empty() {
            return;
        }
        let painter = ui.painter();
        let font = egui::FontId::proportional((rect.height() * 0.045).clamp(16.0, 44.0));
        let mut bottom = rect.bottom() - if controls_shown { 96.0 } else { 36.0 };
        for line in lines.iter().rev() {
            let galley = painter.layout(line.to_string(), font.clone(), Color32::WHITE, rect.width() * 0.9);
            let size = galley.size();
            let top_left = egui::pos2(rect.center().x - size.x / 2.0, bottom - size.y);
            painter.rect_filled(egui::Rect::from_min_size(top_left, size).expand2(egui::vec2(8.0, 2.0)), 4.0, Color32::from_black_alpha(185));
            painter.galley(top_left, galley, Color32::WHITE);
            bottom -= size.y + 4.0;
        }
    }

    fn draw_osd(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        let Some((text, at)) = &self.osd else { return };
        let shown = at.elapsed();
        if shown >= OSD_FOR {
            self.osd = None;
            return;
        }
        let painter = ui.painter();
        let galley = painter.layout_no_wrap(text.clone(), egui::FontId::proportional(22.0), Color32::WHITE);
        let center = egui::pos2(rect.center().x, rect.top() + 28.0 + galley.size().y / 2.0);
        let frame = egui::Rect::from_center_size(center, galley.size() + egui::vec2(28.0, 14.0));
        painter.rect_filled(frame, 8.0, Color32::from_black_alpha(170));
        painter.galley(center - galley.size() / 2.0, galley, Color32::WHITE);
        ui.ctx().request_repaint_after(OSD_FOR - shown);
    }

    fn draw_controls(&mut self, ctx: &egui::Context, status: &Status, position: f64) {
        let width = (ctx.content_rect().width() - 24.0).max(200.0);
        egui::Area::new(egui::Id::unique("playr-controls"))
            .anchor(Align2::CENTER_BOTTOM, egui::vec2(0.0, -10.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(width);
                    self.seek_row(ui, status, position);
                    self.button_row(ui, ctx, status);
                });
            });
    }

    fn seek_row(&mut self, ui: &mut egui::Ui, status: &Status, position: f64) {
        ui.horizontal(|ui| {
            let Some(duration) = status.duration.filter(|d| *d > 0.0) else {
                let label = if status.live && status.state == State::Playing { "LIVE" } else { "" };
                ui.label(format!("{}  {label}", format_time(position)));
                return;
            };
            let shown = self.seek_drag.unwrap_or(position).clamp(0.0, duration);
            ui.monospace(format_time(shown));
            let tail = format_time(duration);
            // Leave room for the trailing duration label.
            ui.spacing_mut().slider_width = (ui.available_width() - 12.0 - 9.0 * tail.len() as f32).max(60.0);
            let mut value = shown;
            let slider = ui.add_enabled(status.seekable, egui::Slider::new(&mut value, 0.0..=duration).show_value(false).smart_aim(false));
            let pointer = ui.input(|i| i.pointer.hover_pos()).filter(|_| slider.contains_pointer() || slider.dragged());
            if let Some(pointer) = pointer {
                // A jump stops short of the very end.
                let at = controls::time_at(pointer.x, slider.rect, ui.visuals().handle_shape, duration).min((duration - 0.25).max(0.0));
                // Not on_hover_text: that waits for the pointer to rest, and this follows it.
                egui::Tooltip::always_open(ui.ctx().clone(), slider.layer_id, slider.id.with("time"), egui::PopupAnchor::Pointer)
                    .gap(12.0)
                    .show(|ui| ui.label(controls::seek_tip(at, position, duration)));
            }
            if slider.dragged() {
                self.seek_drag = Some(value);
            }
            if slider.drag_stopped() {
                self.seek_drag = None;
                self.skip_chain.reset();
                self.player.seek(value);
            } else if slider.changed() && !slider.dragged() {
                self.skip_chain.reset();
                self.player.seek(value);
            }
            ui.monospace(tail);
        });
    }

    fn button_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, status: &Status) {
        ui.horizontal_wrapped(|ui| {
            let shared = self.player.shared.clone();
            let playing = status.state == State::Playing && !shared.is_paused();
            let can_play = matches!(status.state, State::Playing | State::Ended);
            let step = SKIP_STEPS[self.skip_step];
            let no_skip = controls::no_skip_reason(status.live);

            let back = icon_button(ui, Icon::SkipBack, &step_label(step), status.seekable)
                .on_hover_text(format!("Back {} (←)", step_label(step)))
                .on_disabled_hover_text(no_skip);
            if back.clicked() {
                self.skip(status, -step);
            }
            let (icon, tip) = if playing { (Icon::Pause, "Pause (Space)") } else { (Icon::Play, "Play (Space)") };
            if icon_button(ui, icon, "", can_play).on_hover_text(tip).clicked() {
                self.player.toggle_pause();
            }
            let forward = icon_button(ui, Icon::SkipForward, &step_label(step), status.seekable)
                .on_hover_text(format!("Forward {} (→)", step_label(step)))
                .on_disabled_hover_text(no_skip);
            if forward.clicked() {
                self.skip(status, step);
            }
            ui.add_enabled_ui(status.seekable, |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (i, secs) in SKIP_STEPS.iter().enumerate() {
                    let chip = ui
                        .add(egui::Button::selectable(i == self.skip_step, step_label(*secs)).small())
                        .on_hover_text("Skip step for the skip buttons and the arrow keys ([ and ] change it)");
                    if chip.clicked() {
                        self.skip_step = i;
                    }
                }
            });
            ui.separator();
            let muted = match self.spotify_to_mute(status) {
                Some(p) => p.volume == Some(0),
                None => shared.audio.is_muted(),
            };
            let mute = egui::Button::selectable(muted, if muted { "🔇 Unmute" } else { "🔊 Mute" });
            if ui.add(mute).on_hover_text("Mute or unmute (M)").clicked() {
                self.toggle_mute(ctx, status);
            }
            ui.spacing_mut().slider_width = 90.0;
            if let Some(spotify) = self.spotify_to_mute(status).map(|p| p.volume) {
                let mut volume = spotify.unwrap_or(0);
                let slider = ui
                    .add_enabled(spotify.is_some(), egui::Slider::new(&mut volume, 0..=100).show_value(false))
                    .on_hover_text("Volume of the Spotify app (↑ ↓)")
                    .on_disabled_hover_text(crate::spotify_remote::VOLUME_FIXED);
                if slider.changed() {
                    self.spotify_now.command(ctx, crate::spotify_remote::Cmd::Volume(volume));
                }
            } else {
                let mut volume = self.volume;
                if ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false)).on_hover_text("Volume (↑ ↓)").changed() {
                    self.set_volume(volume);
                }
            }
            ui.separator();
            if ui.button("Open").on_hover_text("Open a file (O)").clicked() {
                self.open_dialog();
            }
            if ui.button("URL").on_hover_text("Open an address: YouTube, Spotify, radio, file (U)").clicked() {
                self.url_open = true;
            }
            if ui.button("YouTube").on_hover_text("Search YouTube or browse a channel's newest videos (Y)").clicked() {
                self.browser.show_window();
            }
            if ui.button("Spotify").on_hover_text("Search Spotify or browse an artist or podcast (S)").clicked() {
                self.spotify.show_window();
            }
            if ui.button("Netflix").on_hover_text("Browse and search Netflix: newest, genres, popular, IMDb rating (N)
Plays in the browser: Netflix streams are DRM-protected").clicked() {
                self.netflix.show_window();
            }
            let cookie_tip = match self.player.shared.cookies_path() {
                Some(p) => format!("Cookies file: {}\nClick to choose another", p.display()),
                None => "Choose a browser cookies file (Netscape cookies.txt) for Spotify and YouTube".to_string(),
            };
            if ui.button("🍪").on_hover_text(cookie_tip).clicked() {
                self.browse_cookies();
            }
            let radio_label = if radio::find_by_url(&status.source).is_some() { "📻 Radio ●" } else { "📻 Radio" };
            ui.menu_button(radio_label, |ui| self.radio_menu(ui, status));
            ui.menu_button("🕘 History", |ui| self.history_menu(ui, status));
            if ui.button("★ Library").on_hover_text("Favourites and watch later, by category (L)").clicked() {
                self.library_window.show_window(List::Favourites);
            }
            self.mark_buttons(ui, status);
            let corner_label = if self.corner.is_some() { "◲ Corner ●" } else { "◲ Corner" };
            ui.menu_button(corner_label, |ui| self.corner_menu(ui, ctx, status))
                .response
                .on_hover_text("Play small in a corner of the screen");
            ui.separator();
            let speed = shared.speed();
            ui.add_enabled_ui(status.seekable, |ui| {
                ui.menu_button(speed_label(speed), |ui| {
                    for s in SPEEDS {
                        let label = if s == 1.0 { "1× (normal)".to_string() } else { speed_label(s) };
                        if ui.add(egui::Button::selectable((s - speed).abs() < 1e-9, label)).clicked() {
                            self.set_speed(s);
                            ui.close();
                        }
                    }
                })
                .response
                .on_hover_text("Playback speed (< and >)")
                .on_disabled_hover_text(controls::no_skip_reason(status.live));
            });
            if let Some(video) = status.youtube.clone() {
                self.youtube_menus(ui, ctx, status, &video);
            } else if let Some(page) = status.page.clone() {
                self.page_menu(ui, status, &page);
            } else if controls::offers_audio_only(status.video.is_some(), self.player.shared.audio_only(), status.has_audio, status.live) {
                self.audio_only_tick(ui, status, "this");
            }
            self.playlist_controls(ui, status);
            self.bitrate_label(ui, ctx, status);
            if icon_button(ui, Icon::ToTray, "", true).on_hover_text("Hide to the tray, playing on (T)
Click the tray icon to bring playr back").clicked() {
                self.to_tray(ctx);
            }
            let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
            let (icon, tip) = if fullscreen {
                (Icon::ExitFullscreen, "Exit full screen (F12, F, Esc)")
            } else {
                (Icon::EnterFullscreen, "Full screen (F12, F, double-click)")
            };
            if icon_button(ui, icon, "", true).on_hover_text(tip).clicked() {
                Self::toggle_fullscreen(ctx);
            }
            ui.separator();
            let text = match (&status.now_playing, status.title.is_empty()) {
                (Some(now), _) => format!("{} — {now}", status.title),
                (None, false) => format!("{}   {}", status.title, status.info),
                (None, true) => String::new(),
            };
            ui.add(egui::Label::new(RichText::new(text).weak()).truncate());
        });
    }

    /// The favourite star and the watch-later clock of what plays now (any source: a file, a
    /// radio station, an address, YouTube or Spotify).
    fn mark_buttons(&mut self, ui: &mut egui::Ui, status: &Status) {
        let Some(entry) = crate::library::entry_for(status, cookies::now_unix()) else { return };
        let favourite = self.library.contains(List::Favourites, &entry.target);
        let later = self.library.contains(List::Later, &entry.target);
        let tip = if favourite { "Remove from favourites" } else { "Add what plays now to favourites" };
        if controls::toggle_icon(ui, Icon::Star { on: favourite }, 16.0).on_hover_text(tip).clicked() {
            let now_in = self.library.toggle(List::Favourites, entry.clone());
            self.show_osd(if now_in { "★ Added to favourites" } else { "Removed from favourites" });
        }
        let tip = if later { "Remove from watch later" } else { "Watch later" };
        if controls::toggle_icon(ui, Icon::Later { on: later }, 16.0).on_hover_text(tip).clicked() {
            let now_in = self.library.toggle(List::Later, entry);
            self.show_osd(if now_in { "Added to watch later" } else { "Removed from watch later" });
        }
    }

    /// Something on the watch-later list that played to the end has been watched: it leaves
    /// the list (once per ending, so adding it back while it shows "ended" sticks).
    fn leave_watch_later_when_ended(&mut self, status: &Status) {
        if let Some(source) = crate::library::watched(status, &mut self.ended_seen)
            && self.library.remove(List::Later, &source)
        {
            self.show_osd("Watched: removed from watch later");
        }
    }

    /// The "Audio only" tick of web videos; true when it is on.
    fn audio_only_tick(&mut self, ui: &mut egui::Ui, status: &Status, site: &str) -> bool {
        let mut audio_only = self.player.shared.audio_only();
        let tip = format!("Play {site} as sound only, like radio: the picture is not shown or decoded");
        if ui.checkbox(&mut audio_only, "🎧 Audio only").on_hover_text(tip).changed() {
            self.player.set_audio_only(audio_only);
            let what = if audio_only { "sound only" } else { "video and sound" };
            self.reopen_youtube(status, status.choice.clone(), what);
        }
        audio_only
    }

    fn page_menu(&mut self, ui: &mut egui::Ui, status: &Status, page: &crate::sites::Page) {
        if self.audio_only_tick(ui, status, &page.site) || page.formats.len() < 2 {
            return;
        }
        let current = page.pick(status.choice.video.as_deref());
        let label = current.map_or_else(|| "Quality".to_string(), |f| format!("⚙ {}", f.label()));
        ui.menu_button(label, |ui| {
            for format in page.formats.iter().rev() {
                let selected = current.is_some_and(|c| c.id == format.id);
                if ui.add(egui::Button::selectable(selected, format.label())).clicked() && !selected {
                    let choice = Choice { video: Some(format.id.clone()), audio: None };
                    self.reopen_youtube(status, choice, &format.label());
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text("Picture quality");
    }

    fn youtube_menus(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, status: &Status, video: &Video) {
        let (current_video, current_audio) = video.pick(&status.choice);
        let audio_only = self.audio_only_tick(ui, status, "YouTube");
        if !video.video.is_empty() && !audio_only {
            let label = current_video.map_or_else(|| "Quality".to_string(), |f| format!("⚙ {}", f.label()));
            ui.menu_button(label, |ui| {
                for format in &video.video {
                    let selected = current_video.is_some_and(|c| c.id == format.id);
                    if ui.add(egui::Button::selectable(selected, format.label())).clicked() && !selected {
                        let choice = Choice { video: Some(format.id.clone()), ..status.choice.clone() };
                        self.reopen_youtube(status, choice, &format.label());
                        ui.close();
                    }
                }
            })
            .response
            .on_hover_text("Picture quality");
        }
        if video.audio.len() > 1 {
            let label = current_audio.map_or_else(|| "Audio".to_string(), |a| format!("🗣 {}", a.language.clone().unwrap_or_else(|| a.label.clone())));
            ui.menu_button(label, |ui| {
                egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                    for track in &video.audio {
                        let selected = current_audio.is_some_and(|c| c.id == track.id);
                        if ui.add(egui::Button::selectable(selected, &track.label)).clicked() && !selected {
                            let choice = Choice { audio: Some(track.id.clone()), ..status.choice.clone() };
                            self.reopen_youtube(status, choice, &track.label);
                            ui.close();
                        }
                    }
                });
            })
            .response
            .on_hover_text("Audio track");
        }
        let on = self.captions.track.is_some();
        let cc = if on { "CC ●" } else { "CC" };
        ui.menu_button(cc, |ui| {
            if video.captions.is_empty() {
                ui.weak("This video has no captions");
                return;
            }
            if ui.add(egui::Button::selectable(!on, "Off")).clicked() {
                self.select_caption(ctx, None, Vec::new());
                ui.close();
            }
            let current = self.captions.track.as_ref().map(|c| c.code.clone());
            let mut picked = None;
            for caption in video.captions.iter().filter(|c| c.kind != CaptionKind::Translated) {
                if ui.add(egui::Button::selectable(current.as_deref() == Some(&caption.code), &caption.label)).clicked() {
                    picked = Some(caption.clone());
                }
            }
            let translated: Vec<&Caption> = video.captions.iter().filter(|c| c.kind == CaptionKind::Translated).collect();
            if !translated.is_empty() {
                ui.menu_button("Auto-translate", |ui| {
                    egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| {
                        for caption in translated {
                            if ui.add(egui::Button::selectable(current.as_deref() == Some(&caption.code), &caption.label)).clicked() {
                                picked = Some(caption.clone());
                            }
                        }
                    });
                });
            }
            if let Some(caption) = picked {
                self.select_caption(ctx, Some(caption), video.headers.clone());
                ui.close();
            }
        })
        .response
        .on_hover_text("Subtitles / captions (C)");
    }

    fn video_aspect(status: &Status) -> Option<f32> {
        status.video.filter(|&(w, h)| w > 0 && h > 0).map(|(w, h)| w as f32 / h as f32)
    }

    fn bitrate_label(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, status: &Status) {
        if status.state != State::Playing {
            self.bitrate_shown = None;
            return;
        }
        let paused = self.player.shared.is_paused();
        let shared = self.player.shared.clone();
        self.bitrate_shown = bitrate::Display::step(self.bitrate_shown, Instant::now(), paused, || shared.bitrate());
        let Some(display) = self.bitrate_shown else {
            ui.weak("— kb/s").on_hover_text("Bitrate: measuring the first seconds");
            return;
        };
        let rate = display.rate;
        let ahead = shared.read_ahead().map_or_else(|| "—".to_string(), |s| format!("{s:+.1} s"));
        let tip = format!(
            "Bitrate over the last {:.0} s of the media\npicture {}\nsound {}\nread ahead of playback {ahead}",
            bitrate::WINDOW,
            bitrate::format(rate.video),
            bitrate::format(rate.audio)
        );
        ui.weak(bitrate::format(display.shown)).on_hover_text(tip);
        if !paused && display.settling() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn picture_aspect(status: &Status) -> f32 {
        Self::video_aspect(status).unwrap_or(16.0 / 9.0)
    }

    fn place_in_corner(&mut self, ctx: &egui::Context, corner: Corner, aspect: f32) {
        let viewport = ctx.input(|i| i.viewport().clone());
        let ppp = ctx.pixels_per_point();
        let (outer, inner) = (viewport.outer_rect, viewport.inner_rect);
        let frame = match (outer, inner) {
            (Some(o), Some(i)) => corner::Frame::between(o, i),
            _ => corner::Frame { top: 32.0, ..Default::default() },
        };
        let center = outer.map_or(egui::pos2(100.0, 100.0), |r| r.center());
        let work = corner::work_area_px(center * ppp)
            .map(|r| egui::Rect::from_min_max(r.min / ppp, r.max / ppp))
            .or_else(|| viewport.monitor_size.map(|s| egui::Rect::from_min_size(egui::Pos2::ZERO, s)));
        let Some(work) = work else {
            self.show_osd("The screen size is not known here");
            return;
        };
        let fullscreen = viewport.fullscreen.unwrap_or(false);
        let maximized = viewport.maximized.unwrap_or(false);
        if corner::defer_placement(fullscreen, maximized) {
            ctx.send_viewport_cmd(if fullscreen { ViewportCommand::Fullscreen(false) } else { ViewportCommand::Maximized(false) });
            self.corner_pending = Some(corner);
            ctx.request_repaint();
            return;
        }
        if self.corner.is_none()
            && let (Some(o), Some(i)) = (outer, inner)
        {
            self.corner_restore = Some((o.min, i.size()));
        }
        let (pos, size) = corner::placement(work, corner, self.corner_share, aspect, frame);
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(corner::CORNER_MIN_INNER));
        let level = if self.corner_on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
        self.corner = Some((corner, aspect));
    }

    fn leave_corner(&mut self, ctx: &egui::Context) {
        self.corner = None;
        self.corner_pending = None;
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::Normal));
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(corner::NORMAL_MIN_INNER));
        if let Some((pos, size)) = self.corner_restore.take() {
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
        }
    }

    fn corner_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, status: &Status) {
        let aspect = Self::picture_aspect(status);
        let current = self.corner.map(|(c, _)| c);
        egui::Grid::new("corner-grid").show(ui, |ui| {
            for (i, c) in Corner::ALL.into_iter().enumerate() {
                if ui.add(egui::Button::selectable(current == Some(c), c.label())).clicked() {
                    self.place_in_corner(ctx, c, aspect);
                }
                if i % 2 == 1 {
                    ui.end_row();
                }
            }
        });
        ui.separator();
        let mut percent = self.corner_share * 100.0;
        let slider = egui::Slider::new(&mut percent, corner::MIN_SHARE * 100.0..=corner::MAX_SHARE * 100.0)
            .suffix("% of the screen width")
            .step_by(2.5);
        if ui.add(slider).changed() {
            self.corner_share = percent / 100.0;
            if let Some(c) = current {
                self.place_in_corner(ctx, c, aspect);
            }
        }
        if ui.checkbox(&mut self.corner_on_top, "Keep on top of other windows").changed()
            && let Some(c) = current
        {
            self.place_in_corner(ctx, c, aspect);
        }
        if ui.add_enabled(current.is_some(), egui::Button::new("⤢ Back to normal")).clicked() {
            self.leave_corner(ctx);
            ui.close();
        }
    }

    fn check_history_files(&self, ctx: &egui::Context, items: &[history::Item]) {
        let mut guard = self.history_exists.lock().unwrap();
        if guard.0.is_some_and(|at| at.elapsed() < Duration::from_secs(5)) || self.history_checking.swap(true, Ordering::AcqRel) {
            return;
        }
        guard.0 = Some(Instant::now());
        let paths: Vec<String> = items.iter().map(|i| i.target.clone()).filter(|t| !net::is_url(t)).collect();
        let shared = self.history_exists.clone();
        let checking = self.history_checking.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let found: Vec<(String, bool)> = paths.into_iter().map(|p| {
                let exists = std::path::Path::new(&p).exists();
                (p, exists)
            }).collect();
            shared.lock().unwrap().1.extend(found);
            checking.store(false, Ordering::Release);
            ctx.request_repaint();
        });
    }

    fn history_menu(&mut self, ui: &mut egui::Ui, status: &Status) {
        let items = self.player.history();
        if items.is_empty() {
            ui.weak("Nothing played yet");
            return;
        }
        ui.set_min_width(320.0);
        self.check_history_files(ui.ctx(), &items);
        let exists = self.history_exists.lock().unwrap().1.clone();
        egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
            for item in &items {
                let missing = !controls::history_item_enabled(&item.target, exists.get(&item.target).copied());
                let current = item.target == status.source;
                let button = egui::Button::selectable(current, item.title.as_str());
                let resume_at = self
                    .player
                    .stored_resume(&item.target, None)
                    // A playlist keeps one point per entry; opening it replays entry 0.
                    .or_else(|| self.player.stored_resume(&item.target, Some(0)));
                let hover = match &resume_at {
                    Some(stored) => format!("{}\nstopped at {}", item.target, crate::media::format_time(stored.position)),
                    None => item.target.clone(),
                };
                let hover = if missing { format!("{hover}\n(file not found)") } else { hover };
                if ui.add_enabled(!missing, button).on_hover_text(hover).on_disabled_hover_text(format!("{}\n(file not found)", item.target)).clicked() {
                    self.player.open(item.target.clone());
                    ui.close();
                }
                // Opening resumes on its own; "from the start" forgets the point first.
                if let Some(stored) = resume_at
                    && !missing
                {
                    ui.horizontal(|ui| {
                        if ui.small_button(format!("From the start ({})", crate::media::format_time(stored.position))).on_hover_text("Forget where playback stopped and open at the beginning").clicked() {
                            self.player.clear_resume(&item.target);
                            self.player.open(item.target.clone());
                            ui.close();
                        }
                    });
                }
            }
        });
        ui.separator();
        if ui.button("Clear history").clicked() {
            if let Err(e) = self.player.clear_history() {
                self.show_osd(e);
            }
            ui.close();
        }
    }

    fn https_toggle(&mut self, ui: &mut egui::Ui) {
        let mut on = privacy::https_only();
        let tip = "On: playr fetches over https only, so the Wi-Fi or VPN sees which site you use but not what you watch or listen to. Servers without https are refused.\nOff: such servers are played over plain http, readable on the way (marked \u{1f513}).\nSite names still show to the network (through DNS and the start of every https connection). Addresses on this computer are exempt. yt-dlp makes its own connections for YouTube and web pages, over https.";
        if ui.checkbox(&mut on, "\u{1f512} Encrypted connections only (https)").on_hover_text(tip).changed() {
            privacy::set_https_only(on);
            if let Some(path) = privacy::settings_path()
                && let Err(e) = privacy::save(&path, on)
            {
                self.show_osd(e);
            }
        }
    }

    fn radio_menu(&mut self, ui: &mut egui::Ui, status: &Status) {
        ui.set_min_width(280.0);
        self.https_toggle(ui);
        ui.separator();
        ui.add(egui::TextEdit::singleline(&mut self.radio_query).hint_text("Search stations or genres…").desired_width(260.0));
        ui.separator();
        let playing = status.source.as_str();
        if self.radio_query.trim().is_empty() {
            menu_scroll(ui, 190.0, |ui| {
                // First: below the thirty genres it would be out of sight.
                self.polish_menu(ui, playing);
                ui.separator();
                for section in radio::sections().filter(|s| !radio::is_polish(s)) {
                    if std::ptr::eq(section, &radio::RUSSIAN) {
                        ui.separator();
                    }
                    let current = section.contains(playing);
                    let label = if current { format!("● {}", section.name) } else { section.name.to_string() };
                    ui.menu_button(label, |ui| self.section_stations(ui, section, playing));
                }
            });
            return;
        }
        let found = radio::search(&self.radio_query);
        if found.is_empty() {
            ui.weak("No station matches");
            return;
        }
        menu_scroll(ui, 190.0, |ui| {
            for (section, station) in found {
                self.station_button(ui, station, Some(section.name), playing);
            }
        });
    }

    fn polish_menu(&self, ui: &mut egui::Ui, playing: &str) {
        let mark = |current: bool, name: &str| if current { format!("● {name}") } else { name.to_string() };
        let current = radio::POLISH.iter().any(|s| s.contains(playing));
        ui.menu_button(mark(current, radio::POLISH_NAME), |ui| {
            menu_scroll(ui, 60.0, |ui| {
                for section in radio::POLISH {
                    ui.menu_button(mark(section.contains(playing), section.name), |ui| self.section_stations(ui, section, playing));
                }
            });
        });
    }

    fn section_stations(&self, ui: &mut egui::Ui, section: &radio::Section, playing: &str) {
        menu_scroll(ui, 60.0, |ui| {
            for station in section.stations {
                self.station_button(ui, station, None, playing);
            }
        });
    }

    fn station_button(&self, ui: &mut egui::Ui, station: &Station, section: Option<&str>, playing: &str) {
        let current = station.url == playing;
        let mut job = egui::text::LayoutJob::default();
        let label = if station.plain { format!("\u{1f513} {}", station.name) } else { station.name.to_string() };
        let tip = if station.plain { format!("{}\nNot encrypted: the network can see what is playing.", station.url) } else { station.url.to_string() };
        let name = if current { RichText::new(label).strong() } else { RichText::new(label) };
        name.append_to(&mut job, ui.style(), egui::FontSelection::Default, egui::Align::Center);
        if let Some(section) = section {
            RichText::new(format!("   {section}")).weak().small().append_to(&mut job, ui.style(), egui::FontSelection::Default, egui::Align::Center);
        }
        if ui.add(egui::Button::selectable(current, job)).on_hover_text(tip).clicked() {
            self.player.open(station.url);
            ui.close();
        }
    }

    fn draw_url_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.url_open;
        let mut submit = false;
        egui::Window::new("Open URL")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label("YouTube video or channel, Spotify link, radio stream, playlist (.m3u / .pls) or media file address:");
                let edit = ui.add(egui::TextEdit::singleline(&mut self.url_text).desired_width(420.0).hint_text("https://…   (Ctrl+V to paste)"));
                if !self.via.is_open() {
                    edit.request_focus();
                }
                let enter = !self.via.is_open() && ui.input(|i| i.key_pressed(Key::Enter));
                ui.horizontal(|ui| {
                    submit = ui.button("Play").clicked() || enter;
                });
                ui.separator();
                self.via.row(ui);
                self.https_toggle(ui);
                self.cookie_row(ui);
            });
        let asking = self.via.is_open();
        self.via.show(ctx);
        if self.via.take_switched() {
            self.reopen_on_new_route();
        }
        if !asking && ctx.input(|i| i.key_pressed(Key::Escape)) {
            open = false;
        }
        if submit {
            let url = self.url_text.trim().to_string();
            if net::is_url(&url) {
                self.open_target(ctx, url);
                open = false;
            }
        }
        if !open {
            self.via.close();
        }
        self.url_open = open;
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let shared = self.player.shared.clone();
        let status = shared.status();

        if status.source != self.last_source {
            self.last_source = status.source.clone();
            self.frame_size = None;
            self.renderer.lock().unwrap().clear();
            self.skip_chain.reset();
            self.captions = Captions::default();
        }
        self.poll_captions();
        let spotify_title = self.spotify_to_mute(&status).map(crate::spotify_remote::label);
        let title = title_for(spotify_title.as_deref(), &status.title, crate::via::is_on());
        if title != self.last_title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }

        self.handle_input(&ctx, &status);

        let (frame, next_in) = shared.take_due_frame();
        if let Some(frame) = frame {
            self.frame_size = Some((frame.width, frame.height));
            self.renderer.lock().unwrap().set_frame(frame);
        }
        let playing = status.state == State::Playing && !shared.is_paused();
        if playing {
            // Wake exactly when the next picture is due; with no picture queued, the pipeline
            // wakes us, and the slow tick only keeps the time display moving.
            let wait = (next_in.unwrap_or(0.25) / shared.speed()).clamp(0.001, 0.25);
            ctx.request_repaint_after(Duration::from_secs_f64(wait));
        }

        let idle = self.last_motion.elapsed();
        // Never hide the controls from under a slider being dragged or an open menu.
        let interacting = self.seek_drag.is_some() || ctx.egui_is_using_pointer() || ctx.any_popup_open();
        let auto_hide = status.video.is_some() && playing && !self.url_open && !self.browser.open && !self.spotify.open && !self.netflix.open && !self.library_window.open && !interacting;
        let controls_shown = !auto_hide || idle < CONTROLS_HIDE_AFTER;
        self.draw_stage(ui, &status, controls_shown);

        if controls_shown {
            let position = match status.duration {
                Some(d) => shared.position().clamp(0.0, d),
                None => shared.position().max(0.0),
            };
            self.draw_controls(&ctx, &status, position);
            if auto_hide {
                ctx.request_repaint_after(CONTROLS_HIDE_AFTER - idle);
            }
        } else {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
        if self.url_open {
            self.draw_url_dialog(&ctx);
        }
        if let Some(url) = self.browser.show(&ctx, youtube::video_id(&status.source).as_deref(), &mut self.library) {
            self.player.open(url);
        }
        if let Some(url) = self.spotify.show(&ctx, &status.source, self.player.shared.cookie_jar(), &mut self.library) {
            self.player.open(url);
        }
        let native = self.spotify.poll_native(&status.source);
        if let Some(on) = native.native_set {
            self.player.set_spotify_native(on);
        }
        if native.stop_here {
            self.player.stop();
            self.spotify_now.check_soon();
        }
        if let Some(url) = native.play_here {
            self.player.open(url);
        }
        if let Some(note) = native.note {
            self.show_osd(note);
        }
        let native_on = self.spotify.native && crate::spotify_app::signed_in();
        if let Some(cmd) = self.spotify.take_command() {
            self.spotify_now.command(&ctx, cmd);
        }
        if let Some(note) = self.spotify_now.tick(&ctx, &status.source, playing, native_on) {
            self.show_osd(note);
        }
        self.spotify.set_now_playing(self.spotify_now.summary());
        if let Some(target) = self.library_window.show(&ctx, &mut self.library, &status.source) {
            self.player.open(target);
        }
        self.leave_watch_later_when_ended(&status);
        self.netflix.show(&ctx, self.player.shared.cookie_jar());
        if self.netflix.take_wants_cookies() {
            self.browse_cookies();
        }
        let windowed = ctx.input(|i| !corner::defer_placement(i.viewport().fullscreen.unwrap_or(false), i.viewport().maximized.unwrap_or(false)));
        if let Some(c) = self.corner_pending.filter(|_| windowed) {
            self.corner_pending = None;
            self.place_in_corner(&ctx, c, Self::picture_aspect(&status));
        } else if let Some((c, applied)) = self.corner
            && let Some(aspect) = corner::needs_replace(applied, Self::video_aspect(&status))
        {
            self.place_in_corner(&ctx, c, aspect);
        }
    }
}

/// The native handle of the window (an HWND on Windows, the window id on X11), for hiding
/// it to the tray.
fn window_handle(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        RawWindowHandle::Xlib(h) => Some(h.window as isize),
        RawWindowHandle::Xcb(h) => Some(h.window.get() as isize),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn on_wayland(cc: &eframe::CreationContext<'_>) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    cc.window_handle().is_ok_and(|h| matches!(h.as_raw(), RawWindowHandle::Wayland(_)))
}

/// The window's title for what plays: just "playr" while playing via the user's server,
/// because other programs (taskbar, Alt+Tab, window lists) can read it.
pub fn window_title(title: &str, via_on: bool) -> String {
    if title.is_empty() || via_on { "playr".to_string() } else { format!("{title} — playr") }
}

/// [`window_title`] for what the Spotify app plays (`spotify`, while its card is shown) or
/// else for what playr plays.
pub fn title_for(spotify: Option<&str>, playr_title: &str, via_on: bool) -> String {
    window_title(spotify.unwrap_or(playr_title), via_on)
}

/// The window and taskbar icon, decoded from `assets/playr.png`.
pub fn window_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/playr.png")).expect("assets/playr.png is a valid PNG")
}

pub fn run(initial: Option<String>) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("playr")
            // On Linux the window is matched to playr.desktop (and its icon) by this app id.
            .with_app_id("playr")
            .with_icon(std::sync::Arc::new(window_icon()))
            .with_inner_size([960.0, 600.0])
            .with_min_inner_size(corner::NORMAL_MIN_INNER)
            .with_drag_and_drop(true),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native("playr", options, Box::new(|cc| Ok(Box::new(App::new(cc, initial)))))
}

/// A menu's list, as tall as the window allows but for `other` points, with a scroll bar that
/// is always in sight when there is more.
fn menu_scroll(ui: &mut egui::Ui, other: f32, content: impl FnOnce(&mut egui::Ui)) {
    ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
    let height = (ui.ctx().content_rect().height() - other).max(120.0);
    egui::ScrollArea::vertical().max_height(height).show(ui, content);
}
