//! The library window: favourites and watch later, each browsable by category (files, radio,
//! addresses, YouTube, Spotify), filtered by a few words and sorted by when they were added or
//! by title. A click plays; each row can also be moved to the other list or removed.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Key, RichText, Sense, Stroke, vec2};

use crate::controls::{self, Icon};
use crate::library::{self, Category, Entry, Library, List, Order};
use crate::ui_thumbs::{Thumb, Thumbs};

const THUMB: egui::Vec2 = egui::Vec2::new(96.0, 54.0);
const CLOSE_GUARD: Duration = Duration::from_millis(500);

pub struct LibraryWindow {
    pub open: bool,
    list: List,
    category: Option<Category>,
    filter: String,
    order: Order,
    thumbs: Thumbs,
    focus_filter: bool,
    closed_at: Option<Instant>,
}

impl Default for LibraryWindow {
    fn default() -> Self {
        Self {
            open: false,
            list: List::Favourites,
            category: None,
            filter: String::new(),
            order: Order::Newest,
            thumbs: Thumbs::new("lib-thumb", crate::browse::fetch_thumbnail),
            focus_filter: false,
            closed_at: None,
        }
    }
}

/// What a row asked for.
enum RowAction {
    Play,
    Toggle(List),
    Remove,
}

impl LibraryWindow {
    pub fn show_window(&mut self, list: List) {
        self.open = true;
        self.list = list;
        self.focus_filter = true;
    }

    pub fn just_closed(&self) -> bool {
        self.closed_at.is_some_and(|t| t.elapsed() < CLOSE_GUARD)
    }

    fn close(&mut self) {
        self.open = false;
        self.closed_at = Some(Instant::now());
    }

    /// Draws the window; returns the target picked to play. `playing` is what plays now.
    pub fn show(&mut self, ctx: &egui::Context, library: &mut Library, playing: &str) -> Option<String> {
        if !self.open {
            return None;
        }
        self.thumbs.poll(ctx);
        let mut picked = None;
        let mut open = true;
        let size = ctx.content_rect().size();
        egui::Window::new("Library")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .pivot(Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .default_size(vec2(720.0f32.min(size.x - 40.0), 600.0f32.min(size.y - 60.0)))
            .max_width(size.x - 16.0)
            .max_height(size.y - 16.0)
            .show(ctx, |ui| picked = self.contents(ui, library, playing));
        if !open || picked.is_some() || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.close();
        }
        picked
    }

    fn contents(&mut self, ui: &mut egui::Ui, library: &mut Library, playing: &str) -> Option<String> {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            for list in List::ALL {
                let count = library.entries(list).len();
                let icon = match list {
                    List::Favourites => Icon::Star { on: self.list == list },
                    List::Later => Icon::Later { on: self.list == list },
                };
                let response = ui.scope(|ui| {
                    let selected = self.list == list;
                    let (rect, response) = ui.allocate_exact_size(vec2(150.0, 30.0), Sense::click());
                    let visuals = ui.style().interact_selectable(&response, selected);
                    ui.painter().rect(rect, CornerRadius::same(15), visuals.weak_bg_fill, visuals.bg_stroke, egui::StrokeKind::Inside);
                    let icon_rect = egui::Rect::from_center_size(egui::pos2(rect.left() + 20.0, rect.center().y), egui::Vec2::splat(16.0));
                    controls::paint_icon(ui.painter(), icon_rect, icon, visuals.text_color());
                    ui.painter().text(
                        egui::pos2(rect.left() + 36.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        format!("{}  {count}", list.label()),
                        FontId::proportional(14.0),
                        visuals.text_color(),
                    );
                    response
                });
                if response.inner.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    self.list = list;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("lib-order").selected_text(self.order.label()).show_ui(ui, |ui| {
                    for order in [Order::Newest, Order::Title] {
                        ui.selectable_value(&mut self.order, order, order.label());
                    }
                });
                let edit = egui::TextEdit::singleline(&mut self.filter).hint_text("Filter").desired_width(ui.available_width().min(220.0));
                let response = ui.add(edit);
                if std::mem::take(&mut self.focus_filter) {
                    response.request_focus();
                }
            });
        });
        ui.add_space(4.0);
        let entries = library.entries(self.list).to_vec();
        let counts = library::counts(&entries);
        ui.horizontal_wrapped(|ui| {
            if ui.selectable_label(self.category.is_none(), format!("All  {}", entries.len())).clicked() {
                self.category = None;
            }
            for (i, category) in Category::ALL.into_iter().enumerate() {
                let label = format!("{} {}  {}", category_glyph(category), category.label(), counts[i]);
                let chip = ui.add_enabled(counts[i] > 0 || self.category == Some(category), egui::Button::selectable(self.category == Some(category), label));
                if chip.clicked() {
                    self.category = Some(category);
                }
            }
        });
        if !library.is_persistent() {
            ui.colored_label(ui.visuals().warn_fg_color, "The library file could not be opened (another playr may have it): changes last only until playr closes.");
        }
        ui.separator();

        let shown: Vec<Entry> = library::select(&entries, self.category, &self.filter, self.order).into_iter().cloned().collect();
        if shown.is_empty() {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                let (title, hint) = empty_message(self.list, entries.is_empty());
                ui.label(RichText::new(title).size(16.0));
                ui.add_space(4.0);
                ui.weak(hint);
            });
            return None;
        }
        let keep: HashSet<String> = shown.iter().filter(|e| e.thumb.is_some()).map(|e| e.target.clone()).collect();
        self.thumbs.retain(&keep);
        let playing = library::canonical(playing);
        let mut picked = None;
        let mut actions = Vec::new();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for entry in &shown {
                if let Some(url) = &entry.thumb {
                    self.thumbs.want(&ctx, &entry.target, url);
                }
                let marks = (library.contains(List::Favourites, &entry.target), library.contains(List::Later, &entry.target));
                if let Some(action) = self.row(ui, entry, marks, entry.target == playing) {
                    actions.push((entry.clone(), action));
                }
            }
        });
        for (entry, action) in actions {
            match action {
                RowAction::Play => picked = Some(entry.target.clone()),
                RowAction::Toggle(list) => {
                    library.toggle(list, Entry { added: crate::cookies::now_unix(), ..entry });
                }
                RowAction::Remove => {
                    library.remove(self.list, &entry.target);
                }
            }
        }
        picked
    }

    fn row(&self, ui: &mut egui::Ui, entry: &Entry, marks: (bool, bool), current: bool) -> Option<RowAction> {
        let mut action = None;
        let background = ui.painter().add(egui::Shape::Noop);
        let inner = ui.scope_builder(egui::UiBuilder::new().sense(Sense::click()), |ui| {
            ui.set_width(ui.available_width());
            egui::Frame::new().inner_margin(6.0).show(ui, |ui| {
                ui.horizontal(|ui| {
                    self.thumbnail(ui, entry);
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.set_width((ui.available_width() - 110.0).max(40.0));
                        let title = if current { format!("Playing: {}", entry.title) } else { entry.title.clone() };
                        ui.add(egui::Label::new(RichText::new(title).strong().size(15.0)).truncate().selectable(false));
                        if !entry.subtitle.is_empty() {
                            ui.add(egui::Label::new(RichText::new(&entry.subtitle).weak()).truncate().selectable(false));
                        }
                        let now = crate::cookies::now_unix() as i64;
                        let added = crate::browse::age_label(now, entry.added as i64);
                        let detail = match entry.category {
                            Category::File | Category::Url | Category::Radio => format!("{} · added {added} · {}", entry.category.label(), entry.target),
                            _ => format!("{} · added {added}", entry.category.label()),
                        };
                        ui.add(egui::Label::new(RichText::new(detail).weak().small()).truncate().selectable(false));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(egui::Button::new("✕").frame(false)).on_hover_text(format!("Remove from {}", self.list.label().to_lowercase())).clicked() {
                            action = Some(RowAction::Remove);
                        }
                        let tip = if marks.1 { "Remove from watch later" } else { "Watch later" };
                        if controls::toggle_icon(ui, Icon::Later { on: marks.1 }, 18.0).on_hover_text(tip).clicked() {
                            action = Some(RowAction::Toggle(List::Later));
                        }
                        let tip = if marks.0 { "Remove from favourites" } else { "Add to favourites" };
                        if controls::toggle_icon(ui, Icon::Star { on: marks.0 }, 18.0).on_hover_text(tip).clicked() {
                            action = Some(RowAction::Toggle(List::Favourites));
                        }
                    });
                });
            });
        });
        let response = inner.response;
        let visuals = ui.visuals();
        let fill = if current {
            visuals.selection.bg_fill.gamma_multiply(0.35)
        } else if response.hovered() {
            visuals.widgets.hovered.weak_bg_fill
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().set(background, egui::Shape::rect_filled(response.rect, CornerRadius::same(6), fill));
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(format!("Play \u{201c}{}\u{201d}", entry.title));
        if response.clicked() && action.is_none() {
            action = Some(RowAction::Play);
        }
        action
    }

    fn thumbnail(&self, ui: &mut egui::Ui, entry: &Entry) {
        let (rect, _) = ui.allocate_exact_size(THUMB, Sense::hover());
        let radius = CornerRadius::same(6);
        if let Some(Thumb::Ready(texture)) = self.thumbs.get(&entry.target) {
            egui::Image::new((texture.id(), THUMB)).corner_radius(radius).paint_at(ui, rect);
            return;
        }
        let painter = ui.painter_at(rect);
        let tint = category_color(entry.category);
        painter.rect_filled(rect, radius, tint.gamma_multiply(0.25));
        painter.rect_stroke(rect, radius, Stroke::new(1.0, tint.gamma_multiply(0.6)), egui::StrokeKind::Inside);
        painter.text(rect.center(), Align2::CENTER_CENTER, category_glyph(entry.category), FontId::proportional(24.0), tint);
    }
}

fn category_glyph(category: Category) -> &'static str {
    match category {
        Category::File => "🎞",
        Category::Radio => "📻",
        Category::Url => "🌐",
        Category::YouTube => "▶",
        Category::Spotify => "🎵",
    }
}

fn category_color(category: Category) -> Color32 {
    match category {
        Category::File => Color32::from_rgb(150, 160, 175),
        Category::Radio => Color32::from_rgb(255, 152, 0),
        Category::Url => Color32::from_rgb(64, 156, 255),
        Category::YouTube => Color32::from_rgb(255, 48, 48),
        Category::Spotify => Color32::from_rgb(30, 215, 96),
    }
}

/// The heading and hint of an empty list (or of a filter that matched nothing).
fn empty_message(list: List, list_empty: bool) -> (&'static str, &'static str) {
    match (list, list_empty) {
        (List::Favourites, true) => (
            "No favourites yet",
            "Click the ☆ next to a YouTube or Spotify result, or the ☆ in the top bar while a file, radio station or address plays.",
        ),
        (List::Later, true) => (
            "Nothing to watch later",
            "Click the clock next to a YouTube or Spotify result, or in the top bar. Things played to the end leave this list by themselves.",
        ),
        (_, false) => ("Nothing matches", "Try another category or fewer words in the filter."),
    }
}
