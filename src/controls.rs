//! Transport controls: skipping back and forward by a chosen step, and the painted icons of
//! the control bar (the emoji font has no reliable glyphs for skip or full screen).

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Key, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2, pos2, vec2};

/// The skip steps offered, in seconds, shortest first.
pub const SKIP_STEPS: [f64; 6] = [10.0, 20.0, 30.0, 60.0, 300.0, 600.0];
/// The step selected when playr starts (30 s).
pub const DEFAULT_STEP: usize = 2;
/// Skips this close together add up (see [`SkipChain`]).
pub const CHAIN_WINDOW: Duration = Duration::from_millis(1500);

/// How a note about a resumed playback starts (see [`note_shown`]).
pub const RESUME_NOTE: &str = "Continued from ";
/// How long that note stays over the picture.
pub const RESUME_NOTE_FOR: Duration = Duration::from_secs(15);

/// Whether a note is still drawn after being up for `shown`: the resume note goes after
/// [`RESUME_NOTE_FOR`], while notes about problems stay.
pub fn note_shown(note: &str, shown: Duration) -> bool {
    !note.starts_with(RESUME_NOTE) || shown < RESUME_NOTE_FOR
}

/// The time under the pointer at `x` on a seek bar drawn in `bar` for media `duration` long:
/// where a click there goes. The handle stays inside the bar, so its ends are inset by it.
pub fn time_at(x: f32, bar: Rect, handle: egui::style::HandleShape, duration: f64) -> f64 {
    let radius = bar.height() / 2.5;
    let inset = match handle {
        egui::style::HandleShape::Circle => radius,
        egui::style::HandleShape::Rect { aspect_ratio } => radius * aspect_ratio,
    };
    let travel = bar.width() - 2.0 * inset;
    if travel <= 0.0 {
        return 0.0;
    }
    f64::from(((x - bar.left() - inset) / travel).clamp(0.0, 1.0)) * duration
}

/// What the tooltip of the seek bar says: the time pointed at, then the time playing.
pub fn seek_tip(at: f64, playing: f64, duration: f64) -> String {
    use crate::media::format_time;
    format!("{}
Playing {} / {}", format_time(at), format_time(playing), format_time(duration))
}

/// Whether mute is meant for the Spotify app: playr itself plays nothing and shows its card.
pub fn mutes_spotify(playr_idle: bool, card_shown: bool) -> bool {
    playr_idle && card_shown
}

/// What a volume key (↑ or ↓) does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VolumeKey {
    /// Sets the Spotify app's volume to this many percent.
    Spotify(u8),
    /// The Spotify app's volume cannot be set from here.
    SpotifyFixed,
    /// Sets playr's own volume (0 to 1).
    Playr(f32),
}

/// `spotify`: the shown Spotify card's volume while mute is meant for the app (see
/// [`mutes_spotify`]), `None` otherwise. `playr`: playr's own volume.
pub fn volume_key(spotify: Option<Option<u8>>, playr: f32, up: bool) -> VolumeKey {
    match spotify {
        Some(Some(now)) => VolumeKey::Spotify(crate::spotify_remote::volume_step(now, up)),
        Some(None) => VolumeKey::SpotifyFixed,
        None => VolumeKey::Playr((playr + if up { 0.05 } else { -0.05 }).clamp(0.0, 1.0)),
    }
}

/// What Space does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpaceKey {
    Spotify,
    Playr,
    Nothing,
}

/// `spotify_card`: as for [`volume_key`]. A held key repeats: each repeat would be one more
/// request to Spotify, and they could overtake each other.
pub fn space_key(spotify_card: bool, repeat: bool) -> SpaceKey {
    match (spotify_card, repeat) {
        (true, false) => SpaceKey::Spotify,
        (true, true) => SpaceKey::Nothing,
        (false, _) => SpaceKey::Playr,
    }
}

pub const SPEEDS: [f64; 11] = [0.25, 0.5, 0.75, 1.0, 1.05, 1.1, 1.15, 1.25, 1.5, 1.75, 2.0];

pub fn speed_label(speed: f64) -> String {
    format!("{}×", (speed * 100.0).round() / 100.0)
}

pub fn speed_after(current: f64, delta: isize) -> f64 {
    const EPS: f64 = 1e-9;
    let mut speed = current;
    for _ in 0..delta.unsigned_abs() {
        let next = if delta > 0 {
            SPEEDS.iter().copied().find(|&s| s > speed + EPS)
        } else {
            SPEEDS.iter().rev().copied().find(|&s| s < speed - EPS)
        };
        match next {
            Some(s) => speed = s,
            None => break,
        }
    }
    if delta == 0 { current } else { speed.clamp(SPEEDS[0], SPEEDS[SPEEDS.len() - 1]) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageClick {
    Nothing,
    TogglePause,
    Fullscreen,
    FullscreenAndUndoPause,
}

pub fn stage_click(clicked: bool, double_clicked: bool, playing: bool, last_click_paused: bool) -> StageClick {
    match (double_clicked, clicked && playing) {
        (true, _) if playing && last_click_paused => StageClick::FullscreenAndUndoPause,
        (true, _) => StageClick::Fullscreen,
        (false, true) => StageClick::TogglePause,
        (false, false) => StageClick::Nothing,
    }
}

pub fn stage_step(
    last_click_paused: &mut bool,
    clicked: bool,
    double_clicked: bool,
    allowed: bool,
    playing: bool,
) -> StageClick {
    let action = stage_click(clicked && allowed, double_clicked && allowed, playing, *last_click_paused);
    if clicked {
        *last_click_paused = action == StageClick::TogglePause;
    }
    action
}

pub fn stage_input_allowed(url_dialog_open: bool, popup_open: bool) -> bool {
    !url_dialog_open && !popup_open
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Back {
    Restart,
    Previous,
    Disabled,
}

pub const RESTART_AFTER_SECS: f64 = 3.0;

pub fn back_action(position: f64, seekable: bool, entry: usize) -> Back {
    if seekable && position > RESTART_AFTER_SECS {
        Back::Restart
    } else if entry > 0 {
        Back::Previous
    } else {
        Back::Disabled
    }
}

pub fn history_item_enabled(target: &str, exists: Option<bool>) -> bool {
    crate::net::is_url(target) || exists != Some(false)
}

pub fn pasted_target(text: &str) -> Option<String> {
    let text = text.trim().trim_matches('"').trim();
    (!text.is_empty() && (crate::net::is_url(text) || std::path::Path::new(text).is_file())).then(|| text.to_string())
}

/// "10 s", "1 min", "10 min".
pub fn step_label(secs: f64) -> String {
    if secs >= 60.0 && secs % 60.0 == 0.0 { format!("{} min", secs as u64 / 60) } else { format!("{} s", secs as u64) }
}

/// "+30 s", "−1 min" (a real minus sign, as on the buttons).
pub fn skip_label(delta: f64) -> String {
    format!("{}{}", if delta < 0.0 { '−' } else { '+' }, step_label(delta.abs()))
}

/// The index of the step `delta` places away from `index`, stopping at the shortest and the
/// longest step.
pub fn step_after(index: usize, delta: isize) -> usize {
    index.saturating_add_signed(delta).min(SKIP_STEPS.len() - 1)
}

/// Why skipping is unavailable, for the tooltip and the on-screen message.
pub fn no_skip_reason(live: bool) -> &'static str {
    if live { "Live stream: there is nothing to skip" } else { "This media cannot be skipped through" }
}

/// What a key does in the player window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortcut {
    PlayPause,
    SkipBack,
    SkipForward,
    ShorterStep,
    LongerStep,
    VolumeUp,
    VolumeDown,
    Mute,
    OpenFile,
    OpenUrl,
    OpenYouTube,
    OpenSpotify,
    OpenNetflix,
    OpenLibrary,
    FromStart,
    ToggleFullscreen,
    LeaveFullscreen,
    Slower,
    Faster,
    ToggleCaptions,
    ToTray,
}

/// The shortcut bound to `key`. While a text field has focus the keys belong to the text
/// (typing "f" in the station search must not go full screen), so there is none.
pub fn shortcut(key: Key, text_field_focused: bool) -> Option<Shortcut> {
    if text_field_focused {
        return None;
    }
    Some(match key {
        Key::Space => Shortcut::PlayPause,
        Key::ArrowLeft => Shortcut::SkipBack,
        Key::ArrowRight => Shortcut::SkipForward,
        Key::OpenBracket => Shortcut::ShorterStep,
        Key::CloseBracket => Shortcut::LongerStep,
        Key::ArrowUp => Shortcut::VolumeUp,
        Key::ArrowDown => Shortcut::VolumeDown,
        Key::M => Shortcut::Mute,
        Key::O => Shortcut::OpenFile,
        Key::U => Shortcut::OpenUrl,
        Key::Y => Shortcut::OpenYouTube,
        Key::S => Shortcut::OpenSpotify,
        Key::N => Shortcut::OpenNetflix,
        Key::L => Shortcut::OpenLibrary,
        Key::Home => Shortcut::FromStart,
        Key::F | Key::F12 => Shortcut::ToggleFullscreen,
        Key::Escape => Shortcut::LeaveFullscreen,
        Key::Comma => Shortcut::Slower,
        Key::Period => Shortcut::Faster,
        Key::C => Shortcut::ToggleCaptions,
        Key::T => Shortcut::ToTray,
        _ => return None,
    })
}

/// Where a skip of `delta` seconds from `from` lands: never before the start, and with a known
/// duration never past the end.
pub fn skip_target(from: f64, delta: f64, duration: Option<f64>) -> f64 {
    let to = (from + delta).max(0.0);
    match duration {
        Some(d) if d.is_finite() && d >= 0.0 => to.min(d),
        _ => to,
    }
}

/// Makes quick repeated skips add up.
///
/// The player reports its new position only after the pipeline has carried out a seek, so
/// three clicks on "+10 s" in a row would each start from the old position and move 10 s in
/// total. Within [`CHAIN_WINDOW`] of the previous skip, the next one starts from where the
/// previous one was headed instead.
#[derive(Debug, Default, Clone)]
pub struct SkipChain {
    last: Option<(f64, Instant)>,
}

impl SkipChain {
    /// The seek target for a skip of `delta` requested at `now` while playback is at `position`.
    pub fn skip(&mut self, position: f64, delta: f64, duration: Option<f64>, now: Instant) -> f64 {
        let from = match self.last {
            Some((target, at)) if now.saturating_duration_since(at) < CHAIN_WINDOW => target,
            _ => position,
        };
        let to = skip_target(from, delta, duration);
        self.last = Some((to, now));
        to
    }

    /// Forgets the previous skip, for when the position changed some other way (a new file, the
    /// seek bar).
    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Play,
    Pause,
    SkipBack,
    SkipForward,
    EnterFullscreen,
    ExitFullscreen,
    ToTray,
    /// A favourite: an outlined star, filled gold when on.
    Star { on: bool },
    /// Watch later: a clock with a plus, filled when on.
    Later { on: bool },
}

/// The gold of a filled favourite star.
pub const STAR_GOLD: Color32 = Color32::from_rgb(255, 193, 7);
/// The blue of a "watch later" clock that is on.
pub const LATER_BLUE: Color32 = Color32::from_rgb(64, 156, 255);

/// A frameless icon that toggles: the star of a favourite or the clock of watch later, with
/// a soft round highlight under the pointer. Returns the click response.
pub fn toggle_icon(ui: &mut Ui, icon: Icon, size: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size + 8.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if response.hovered() {
            painter.circle_filled(rect.center(), rect.width() / 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
        }
        let on = matches!(icon, Icon::Star { on: true } | Icon::Later { on: true });
        let color = if on || response.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() };
        paint_icon(painter, Rect::from_center_size(rect.center(), Vec2::splat(size)), icon, color);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Room kept at the right of a result row for [`mark_icons`]: two 18 px icons with their
/// padding, and the row's spacing.
pub const MARKS_WIDTH: f32 = 34.0;

/// The favourite star over the watch-later clock, at the right end of a result row; true for
/// the one clicked: `Some(true)` the star, `Some(false)` the clock.
pub fn mark_icons(ui: &mut Ui, favourite: bool, later: bool) -> Option<bool> {
    let mut clicked = None;
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        let tip = if favourite { "Remove from favourites" } else { "Add to favourites" };
        if toggle_icon(ui, Icon::Star { on: favourite }, 18.0).on_hover_text(tip).clicked() {
            clicked = Some(true);
        }
        let tip = if later { "Remove from watch later" } else { "Watch later" };
        if toggle_icon(ui, Icon::Later { on: later }, 18.0).on_hover_text(tip).clicked() {
            clicked = Some(false);
        }
    });
    clicked
}

/// The ten corners of a five-pointed star in `rect`, outer then inner, from the top point.
fn star_points(rect: Rect) -> Vec<Pos2> {
    let c = rect.center();
    let outer = rect.width().min(rect.height()) / 2.0;
    let inner = outer * 0.45;
    (0..10)
        .map(|i| {
            let r = if i % 2 == 0 { outer } else { inner };
            let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
            pos2(c.x + r * a.cos(), c.y + r * a.sin() + outer * 0.06)
        })
        .collect()
}

/// A button showing `icon` (and `text` after it, if any). A disabled one ignores clicks and
/// shows the `on_disabled_hover_text` of its response instead of the `on_hover_text`.
pub fn icon_button(ui: &mut Ui, icon: Icon, text: &str, enabled: bool) -> Response {
    ui.add_enabled_ui(enabled, |ui| paint_button(ui, icon, text)).inner
}

fn paint_button(ui: &mut Ui, icon: Icon, text: &str) -> Response {
    let enabled = ui.is_enabled();
    let icon_size = 14.0;
    let galley = (!text.is_empty()).then(|| {
        ui.painter().layout_no_wrap(text.to_string(), egui::TextStyle::Button.resolve(ui.style()), Color32::PLACEHOLDER)
    });
    let pad = ui.spacing().button_padding;
    let gap = if galley.is_some() { 4.0 } else { 0.0 };
    let text_w = galley.as_ref().map_or(0.0, |g| g.size().x);
    let height = ui.spacing().interact_size.y.max(icon_size + 2.0 * pad.y);
    let size = vec2(pad.x * 2.0 + icon_size + gap + text_w, height);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let visuals = if enabled { ui.style().interact(&response) } else { &ui.visuals().widgets.noninteractive };
        let painter = ui.painter();
        if enabled {
            painter.rect(rect, visuals.corner_radius, visuals.weak_bg_fill, visuals.bg_stroke, egui::StrokeKind::Inside);
        }
        let color = if enabled { visuals.fg_stroke.color } else { ui.visuals().weak_text_color() };
        let icon_rect = Rect::from_center_size(pos2(rect.left() + pad.x + icon_size / 2.0, rect.center().y), Vec2::splat(icon_size));
        paint_icon(painter, icon_rect, icon, color);
        if let Some(galley) = galley {
            let at = pos2(icon_rect.right() + gap, rect.center().y - galley.size().y / 2.0);
            painter.galley(at, galley, color);
        }
    }
    response
}

/// Draws `icon` inside `rect` (a square) in `color`.
pub fn paint_icon(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let (l, r, t, b) = (rect.left(), rect.right(), rect.top(), rect.bottom());
    let (w, h) = (rect.width(), rect.height());
    let triangle = |points: Vec<Pos2>| egui::Shape::convex_polygon(points, color, Stroke::NONE);
    match icon {
        Icon::Play => {
            painter.add(triangle(vec![pos2(l + w * 0.2, t), pos2(r - w * 0.05, rect.center().y), pos2(l + w * 0.2, b)]));
        }
        Icon::Pause => {
            let bar = w * 0.28;
            painter.rect_filled(Rect::from_min_max(pos2(l + w * 0.12, t), pos2(l + w * 0.12 + bar, b)), 1.0, color);
            painter.rect_filled(Rect::from_min_max(pos2(r - w * 0.12 - bar, t), pos2(r - w * 0.12, b)), 1.0, color);
        }
        Icon::SkipBack | Icon::SkipForward => {
            let (y0, y1, ym) = (t + h * 0.12, b - h * 0.12, rect.center().y);
            let half = w / 2.0;
            for start in [l, l + half] {
                let points = if icon == Icon::SkipForward {
                    vec![pos2(start, y0), pos2(start + half, ym), pos2(start, y1)]
                } else {
                    vec![pos2(start + half, y0), pos2(start + half, y1), pos2(start, ym)]
                };
                painter.add(triangle(points));
            }
        }
        Icon::ToTray => {
            // An arrow down into an open tray.
            let stroke = Stroke::new(1.8, color);
            let (cx, tray_top) = (rect.center().x, t + h * 0.62);
            painter.line_segment([pos2(cx, t), pos2(cx, t + h * 0.5)], stroke);
            painter.add(triangle(vec![pos2(cx - w * 0.22, t + h * 0.36), pos2(cx + w * 0.22, t + h * 0.36), pos2(cx, t + h * 0.62)]));
            painter.add(egui::Shape::line(vec![pos2(l, tray_top), pos2(l, b), pos2(r, b), pos2(r, tray_top)], stroke));
        }
        Icon::EnterFullscreen | Icon::ExitFullscreen => {
            // Four corner brackets: pointing out to enter full screen, in to leave it.
            let stroke = Stroke::new(1.8, color);
            let arm = w * 0.36;
            for (cx, cy, dx, dy) in [(l, t, 1.0, 1.0), (r, t, -1.0, 1.0), (l, b, 1.0, -1.0), (r, b, -1.0, -1.0)] {
                let (corner, ax, ay) = if icon == Icon::EnterFullscreen {
                    (pos2(cx, cy), pos2(cx + dx * arm, cy), pos2(cx, cy + dy * arm))
                } else {
                    let c = pos2(cx + dx * arm, cy + dy * arm);
                    (c, pos2(c.x - dx * arm, c.y), pos2(c.x, c.y - dy * arm))
                };
                painter.line_segment([ax, corner], stroke);
                painter.line_segment([corner, ay], stroke);
            }
        }
        Icon::Star { on } => {
            let points = star_points(rect);
            if on {
                // A star is not convex: its centre pentagon and five point triangles are.
                let inner: Vec<Pos2> = points.iter().skip(1).step_by(2).copied().collect();
                painter.add(egui::Shape::convex_polygon(inner.clone(), STAR_GOLD, Stroke::NONE));
                for i in 0..5 {
                    let tip = points[i * 2];
                    let left = points[(i * 2 + 9) % 10];
                    let right = points[i * 2 + 1];
                    painter.add(egui::Shape::convex_polygon(vec![tip, right, left], STAR_GOLD, Stroke::NONE));
                }
                painter.add(egui::Shape::closed_line(points, Stroke::new(1.0, STAR_GOLD.linear_multiply(0.8))));
            } else {
                painter.add(egui::Shape::closed_line(points, Stroke::new(1.5, color)));
            }
        }
        Icon::Later { on } => {
            // A clock face at nine o'clock-ish with a small plus badge at the lower right.
            let face = Rect::from_min_size(rect.min, rect.size() * 0.86);
            let (c, radius) = (face.center(), face.width() / 2.0);
            let hands = if on { Color32::WHITE } else { color };
            if on {
                painter.circle_filled(c, radius, LATER_BLUE);
            } else {
                painter.circle_stroke(c, radius - 0.75, Stroke::new(1.5, color));
            }
            let stroke = Stroke::new(1.5, hands);
            painter.line_segment([c, pos2(c.x, c.y - radius * 0.6)], stroke);
            painter.line_segment([c, pos2(c.x + radius * 0.45, c.y + radius * 0.2)], stroke);
            let badge_c = pos2(r - w * 0.2, b - h * 0.2);
            let badge_r = w * 0.2;
            let badge_fill = if on { LATER_BLUE } else { color };
            painter.circle_filled(badge_c, badge_r, badge_fill);
            let mark = if on { Color32::WHITE } else { Color32::BLACK };
            let arm = badge_r * 0.6;
            if on {
                // A tick: it is on the list.
                painter.add(egui::Shape::line(
                    vec![pos2(badge_c.x - arm, badge_c.y), pos2(badge_c.x - arm * 0.2, badge_c.y + arm * 0.7), pos2(badge_c.x + arm, badge_c.y - arm * 0.7)],
                    Stroke::new(1.3, mark),
                ));
            } else {
                painter.line_segment([pos2(badge_c.x - arm, badge_c.y), pos2(badge_c.x + arm, badge_c.y)], Stroke::new(1.3, mark));
                painter.line_segment([pos2(badge_c.x, badge_c.y - arm), pos2(badge_c.x, badge_c.y + arm)], Stroke::new(1.3, mark));
            }
        }
    }
}

/// Whether the "Audio only" tick is offered for a source that is not YouTube or a web page:
/// when there is a picture to leave out (or audio only already left it out), the source has
/// sound, and it is not live (a live stream cannot be reopened at the same moment).
pub fn offers_audio_only(has_picture: bool, audio_only_on: bool, has_audio: bool, live: bool) -> bool {
    (has_picture || audio_only_on) && has_audio && !live
}
