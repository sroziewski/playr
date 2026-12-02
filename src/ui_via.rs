//! The "Via server" tick of the URL dialog and the small window that asks for the server
//! (see [`crate::via`]).

use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, channel};

use eframe::egui::{self, Align2, Color32, Key};

use crate::via::{self, Server};

pub struct ViaWindow {
    open: bool,
    host: String,
    port: String,
    user: String,
    key: String,
    cookies: String,
    encrypt: bool,
    error: Option<String>,
    connecting: Option<Receiver<Result<(), String>>>,
    connected: Option<Result<(), String>>,
    switched: bool,
}

impl Default for ViaWindow {
    fn default() -> Self {
        Self {
            open: false,
            host: String::new(),
            port: String::new(),
            user: String::new(),
            key: String::new(),
            cookies: String::new(),
            encrypt: true,
            error: None,
            connecting: None,
            connected: None,
            switched: false,
        }
    }
}

impl ViaWindow {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Closes the window unanswered, with the dialog it belongs to.
    pub fn close(&mut self) {
        self.open = false;
    }

    /// Whether via was turned on, off or to another server since this was last asked.
    pub fn take_switched(&mut self) -> bool {
        std::mem::take(&mut self.switched)
    }

    fn ask(&mut self) {
        if let Some(s) = via::server().or_else(|| via::settings_path().and_then(|p| via::load(&p))) {
            (self.host, self.port, self.user, self.key, self.encrypt) = (s.host, s.port.to_string(), s.user, s.key, s.encrypt);
        } else if self.port.is_empty() {
            self.port = "22".into();
        }
        let cookies = via::cookies().or_else(|| via::cookies_setting_path().and_then(|p| via::load_cookies_path(&p)));
        self.cookies = cookies.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        self.error = None;
        self.open = true;
    }

    /// The tick, the server it stands for, and how connecting goes.
    pub fn row(&mut self, ui: &mut egui::Ui) {
        if let Some(rx) = &self.connecting
            && let Ok(result) = rx.try_recv()
        {
            self.connecting = None;
            self.connected = Some(result);
        }
        ui.horizontal_wrapped(|ui| {
            let mut on = via::is_on();
            let tip = "Play through your own server: playr opens an SSH tunnel to it, and videos, streams and yt-dlp reach the internet from there. Spotify and Netflix accounts are still contacted directly.";
            if ui.checkbox(&mut on, "Via server").on_hover_text(tip).changed() {
                if on {
                    self.ask();
                } else {
                    via::turn_off();
                    self.switched = true;
                    self.connecting = None;
                    self.connected = None;
                }
            }
            if !via::is_on() {
                return;
            }
            if let Some(s) = via::server()
                && ui.button(s.label()).on_hover_text("Change the server").clicked()
            {
                self.ask();
            }
            match &self.connected {
                _ if self.connecting.is_some() => {
                    ui.weak("connecting…");
                }
                Some(Ok(())) if via::connected() == Some(false) => {
                    ui.weak("not connected; reconnects with what opens next");
                }
                Some(Ok(())) => {
                    ui.colored_label(Color32::from_rgb(30, 215, 96), if via::server().is_some_and(|s| s.encrypt) { "connected, encrypted" } else { "connected" });
                }
                Some(Err(e)) => {
                    ui.colored_label(Color32::from_rgb(255, 120, 120), e);
                }
                None => {}
            }
        });
    }

    /// The window, when open.
    pub fn show(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        let (mut open, mut ok, mut cancel) = (true, false, false);
        egui::Window::new("Play via server").open(&mut open).collapsible(false).resizable(false).anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0)).order(egui::Order::Foreground).show(ctx, |ui| {
            egui::Grid::new("via_server").num_columns(2).show(ui, |ui| {
                let field = |ui: &mut egui::Ui, label: &str, text: &mut String| {
                    ui.label(label);
                    ui.add(egui::TextEdit::singleline(text).desired_width(260.0));
                    ui.end_row();
                };
                field(ui, "Host or IP", &mut self.host);
                field(ui, "User name", &mut self.user);
                field(ui, "Port", &mut self.port);
                ui.label("Private key file");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.key).desired_width(200.0));
                    if ui.button("Browse…").clicked()
                        && let Some(path) = rfd::FileDialog::new().set_title("Choose the private key file").pick_file()
                    {
                        self.key = path.to_string_lossy().into_owned();
                    }
                });
                ui.end_row();
                ui.label("Cookies file (optional)").on_hover_text("For YouTube, when it asks the server to sign in. YouTube then sees this account from the server's address; a spare account is safer.");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.cookies).desired_width(200.0).hint_text("cookies.txt"));
                    if ui.button("Browse…").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title("Choose a cookies file (Netscape cookies.txt format)")
                            .add_filter("Cookies (Netscape format)", &["txt"])
                            .add_filter("All files", &["*"])
                            .pick_file()
                    {
                        self.cookies = path.to_string_lossy().into_owned();
                    }
                });
                ui.end_row();
                ui.label("Encryption");
                ui.checkbox(&mut self.encrypt, "Encrypt links with AES-256").on_hover_text(
                    "A second lock inside the SSH tunnel, for the links and all their data. playr makes the key once and gives it to your server. The server needs python3. It does not cover the way from your server to the website.",
                );
                ui.end_row();
            });
            if let Some(e) = &self.error {
                ui.colored_label(Color32::from_rgb(255, 120, 120), e);
            }
            ui.horizontal(|ui| {
                ok = ui.button("OK").clicked() || ui.input(|i| i.key_pressed(Key::Enter));
                cancel = ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape));
            });
        });
        self.open = open && !cancel;
        if ok {
            match self.accept(ctx) {
                Ok(()) => self.open = false,
                Err(e) => self.error = Some(e),
            }
        }
    }

    fn accept(&mut self, ctx: &egui::Context) -> Result<(), String> {
        let server = Server::from_fields(&self.host, &self.port, &self.user, &self.key, self.encrypt)?;
        let cookies = via::cookies_from_field(&self.cookies)?;
        if let Some(path) = via::settings_path() {
            via::save(&path, &server)?;
        }
        if let Some(setting) = via::cookies_setting_path() {
            via::save_cookies_path(&setting, cookies.as_deref())?;
        }
        via::set_cookies(cookies);
        via::turn_on(server)?;
        let (tx, rx) = channel();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(via::ensure(&AtomicBool::new(false)));
            repaint.request_repaint();
        });
        self.switched = true;
        self.connecting = Some(rx);
        self.connected = None;
        Ok(())
    }
}
