//! The Spotify card on playr's idle stage: what the Spotify app on this computer plays, how far
//! in, and its buttons (see [`crate::spotify_remote`]).

use eframe::egui::{self, Align, Color32, FontId, Layout, RichText, UiBuilder, vec2};

use crate::media::format_time;
use crate::spotify_app::Playback;
use crate::spotify_remote::{Cmd, VOLUME_FIXED};

const WIDTH: f32 = 460.0;

/// Draws the card in the middle of `rect`; returns the button pressed or the place clicked
/// on the progress bar.
pub fn card(ui: &mut egui::Ui, rect: egui::Rect, p: &Playback, position: f64) -> Option<Cmd> {
    let width = WIDTH.min(rect.width() - 24.0).max(120.0);
    let area = egui::Rect::from_center_size(rect.center(), vec2(width, 204.0));
    let mut cmd = None;
    ui.scope_builder(UiBuilder::new().max_rect(area).layout(Layout::top_down(Align::Center)), |ui| {
        ui.label(RichText::new(if p.playing { "Spotify app · playing" } else { "Spotify app · paused" }).color(Color32::from_rgb(30, 215, 96)).size(13.0));
        ui.label(RichText::new(&p.title).color(Color32::WHITE).font(FontId::proportional(24.0)));
        let detail = [p.by.as_str(), p.album.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · ");
        if !detail.is_empty() {
            ui.label(RichText::new(detail).color(Color32::from_gray(170)).size(15.0));
        }
        ui.add_space(8.0);
        let duration = p.duration_ms as f64 / 1000.0;
        ui.horizontal(|ui| {
            let tail = format_time(duration);
            ui.monospace(format_time(position));
            ui.spacing_mut().slider_width = (ui.available_width() - 12.0 - 9.0 * tail.len() as f32).max(60.0);
            let mut value = position;
            let slider = ui.add_enabled(duration > 0.0, egui::Slider::new(&mut value, 0.0..=duration.max(0.001)).show_value(false));
            if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                cmd = Some(Cmd::Seek(value));
            }
            ui.monospace(tail);
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let buttons = 5.0 * 36.0 + 4.0 * ui.spacing().item_spacing.x;
            ui.add_space(((ui.available_width() - buttons) / 2.0).max(0.0));
            let big = |t: &str| egui::Button::new(RichText::new(t).size(18.0)).min_size(vec2(36.0, 30.0));
            if ui.add(big("⏮")).on_hover_text("Previous").clicked() {
                cmd = Some(Cmd::Previous);
            }
            let (label, tip) = if p.playing { ("⏸", "Pause") } else { ("▶", "Play") };
            if ui.add(big(label)).on_hover_text(tip).clicked() {
                cmd = Some(Cmd::PlayPause);
            }
            if ui.add(big("⏭")).on_hover_text("Next").clicked() {
                cmd = Some(Cmd::Next);
            }
            if ui.add(big("⏹")).on_hover_text("Stop: pause the Spotify app, and close it if playr started it").clicked() {
                cmd = Some(Cmd::Stop);
            }
            let muted = p.volume == Some(0);
            let mute = ui
                .add_enabled(p.volume.is_some(), big(if muted { "🔇" } else { "🔊" }))
                .on_hover_text(if muted { "Unmute the Spotify app (M)" } else { "Mute the Spotify app (M)" })
                .on_disabled_hover_text(VOLUME_FIXED);
            if mute.clicked() {
                cmd = Some(Cmd::ToggleMute);
            }
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let slider_width = (ui.available_width() - 56.0).clamp(40.0, 160.0);
            ui.add_space(((ui.available_width() - slider_width - 56.0) / 2.0).max(0.0));
            ui.spacing_mut().slider_width = slider_width;
            let mut volume = p.volume.unwrap_or(0);
            let slider = ui
                .add_enabled(p.volume.is_some(), egui::Slider::new(&mut volume, 0..=100).show_value(false))
                .on_hover_text("Volume of the Spotify app (↑ ↓)")
                .on_disabled_hover_text(VOLUME_FIXED);
            if slider.changed() {
                cmd = Some(Cmd::Volume(volume));
            }
            ui.monospace(p.volume.map_or("—".to_string(), |v| format!("{v}%")));
        });
    });
    cmd
}
