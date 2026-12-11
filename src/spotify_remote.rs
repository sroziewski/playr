//! What the Spotify app on this computer plays, as playr shows it (see [`crate::ui_spotify_now`])
//! and steers it: a check through the Web API every few seconds, and a stop of the app as soon
//! as playr starts playing something itself. Only with "Native" on and signed in (see
//! [`crate::spotify_app`]); players elsewhere (a phone, a browser) are never shown or touched.

use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::spotify_app::{self, Control, Playback, Stopped};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd {
    Previous,
    PlayPause,
    Next,
    /// Pause, and close the app when playr started it.
    Stop,
    /// To this many seconds into the song.
    Seek(f64),
    /// Silences the app, or brings back the volume it had.
    ToggleMute,
    /// Sets the app's volume, in percent.
    Volume(u8),
}

/// The volume unmuting sets when the one before the mute is not known.
pub const UNMUTE_VOLUME: u8 = 50;

/// The volume a press of mute sets on a player at `volume`, with `before` the one it had when
/// it was last muted from here.
pub fn mute_target(volume: u8, before: Option<u8>) -> u8 {
    if volume > 0 { 0 } else { before.filter(|&v| v > 0).unwrap_or(UNMUTE_VOLUME) }
}

pub const VOLUME_FIXED: &str = "Spotify does not let this player's volume be set";

/// How far one press of a volume key moves the app's volume, in percent.
pub const VOLUME_STEP: u8 = 5;

/// The volume one press of a volume key sets on a player at `volume`.
pub fn volume_step(volume: u8, up: bool) -> u8 {
    if up { volume.saturating_add(VOLUME_STEP).min(100) } else { volume.saturating_sub(VOLUME_STEP) }
}

/// "Title — artists" of what the app plays.
pub fn label(p: &Playback) -> String {
    if p.by.is_empty() { p.title.clone() } else { format!("{} — {}", p.title, p.by) }
}

/// Whether playr itself started playing something new: its source changed to a non-empty
/// one. (An empty source is playr stopping, which makes room rather than taking over.)
pub fn playr_took_over(before: &str, now: &str) -> bool {
    !now.is_empty() && now != before
}

/// Whether playr resumed playing what it had (unpaused, or played it again): it plays now and
/// did not a frame ago. `new_source_unplayed`: the source changed (and Spotify was stopped for
/// it) and has not played yet, so this is that new source's own start, not a resume.
pub fn playr_resumed(was_playing: bool, playing: bool, new_source_unplayed: bool) -> bool {
    playing && !was_playing && !new_source_unplayed
}

/// Seconds into the song `elapsed` after `p` was read: moving on while it plays, never past
/// its end.
pub fn position_at(p: &Playback, elapsed: Duration) -> f64 {
    let moved = if p.playing { elapsed.as_millis() as u64 } else { 0 };
    p.progress_ms.saturating_add(moved).min(p.duration_ms) as f64 / 1000.0
}

/// How long until Spotify is asked again: soon after the playing song ends (to show the next
/// one), and at most every 5 s while something plays; less often when paused or idle.
pub fn next_check(p: Option<&Playback>) -> Duration {
    match p {
        Some(p) if p.playing => {
            let left = Duration::from_millis(p.duration_ms.saturating_sub(p.progress_ms) + 500);
            left.clamp(Duration::from_secs(1), Duration::from_secs(5))
        }
        Some(_) => Duration::from_secs(10),
        None => Duration::from_secs(30),
    }
}

/// The OSD line for a finished stop; `None` when nothing needed stopping.
pub fn stop_note(result: &Result<Stopped, String>) -> Option<String> {
    match result {
        Ok(Stopped::Paused) => Some("Paused the Spotify app".into()),
        Ok(Stopped::Closed) => Some("Closed the Spotify app playr had started".into()),
        Ok(Stopped::NotPlaying) => None,
        Err(e) => Some(format!("Could not stop the Spotify app: {e}")),
    }
}

type Answer = Result<Option<Playback>, String>;

#[derive(Default)]
pub struct Remote {
    shown: Option<Playback>,
    read_at: Option<Instant>,
    check: Option<Receiver<Answer>>,
    /// `check` carries out a button, so its failure is worth telling.
    commanding: bool,
    volume_before_mute: Option<u8>,
    /// The volume asked for while another command was on its way: sent once that one
    /// answered, so that a drag's requests cannot overtake each other on the network.
    volume_wanted: Option<u8>,
    /// The volume before the first of a run of volume commands (a drag of the slider): what
    /// unmuting brings back when the run ends at 0, rather than the last step before it.
    volume_slide_from: Option<u8>,
    stop: Option<Receiver<Result<Stopped, String>>>,
    /// playr's source and whether it played, at the last tick; `None` before the first.
    last: Option<(String, bool)>,
    /// playr's source changed and has not started playing yet (see [`playr_resumed`]).
    new_source_unplayed: bool,
}

impl Remote {
    /// What the Spotify app on this computer plays (or has paused), with the seconds into it.
    pub fn shown(&self) -> Option<(&Playback, f64)> {
        let p = self.shown.as_ref()?;
        Some((p, position_at(p, self.read_at.map_or(Duration::ZERO, |t| t.elapsed()))))
    }

    /// Asks Spotify again at the next tick (after a pick started playing in the app).
    pub fn check_soon(&mut self) {
        self.read_at = None;
    }

    /// "Title — artists" and whether it plays, for the Spotify window's line.
    pub fn summary(&self) -> Option<(String, bool)> {
        let p = self.shown.as_ref()?;
        Some((label(p), p.playing))
    }

    fn start_stop(&mut self, ctx: &egui::Context, job: impl FnOnce() -> Result<Stopped, String> + Send + 'static) {
        // A read already on its way could bring back a card for an app that is closing.
        self.check = None;
        self.commanding = false;
        self.volume_wanted = None;
        self.volume_slide_from = None;
        self.stop = Some(spawn(ctx, job));
    }

    /// Call every frame with what playr plays and whether it is playing (not paused).
    /// `active`: Native on and signed in. Returns a line for the OSD.
    pub fn tick(&mut self, ctx: &egui::Context, playr_source: &str, playr_playing: bool, active: bool) -> Option<String> {
        let before = self.last.replace((playr_source.to_string(), playr_playing));
        if !active {
            *self = Remote { last: self.last.take(), volume_before_mute: self.volume_before_mute, ..Remote::default() };
            return None;
        }
        let mut note = None;
        let changed = before.as_ref().is_some_and(|(s, _)| playr_took_over(s, playr_source));
        let resumed = before.as_ref().is_some_and(|(_, was)| playr_resumed(*was, playr_playing, self.new_source_unplayed));
        if changed {
            self.new_source_unplayed = !playr_playing;
        } else if playr_playing {
            self.new_source_unplayed = false;
        }
        let took_over = changed || resumed;
        if took_over && self.stop.is_none() {
            self.start_stop(ctx, spotify_app::stop_if_playing_here);
        }
        if let Some(rx) = &self.stop
            && let Ok(result) = rx.try_recv()
        {
            self.stop = None;
            note = stop_note(&result);
            if let Ok(Stopped::Closed) = result {
                self.shown = None;
            }
            self.read_at = None;
        }
        if let Some(rx) = &self.check
            && let Ok(answer) = rx.try_recv()
        {
            self.check = None;
            let mut failed = false;
            let commanded = std::mem::take(&mut self.commanding);
            let volume_wanted = self.volume_wanted.take();
            // A failed read leaves the card as it was; the next one may get through.
            match answer {
                Ok(p) => self.shown = p,
                Err(e) if commanded => {
                    failed = true;
                    note = note.or(Some(format!("Spotify: {e}")));
                }
                Err(_) => {}
            }
            // The card shows what the command was meant to do; ask again at once.
            self.read_at = (!failed).then(Instant::now);
            if let Some(volume) = volume_wanted.filter(|_| !failed) {
                self.command(ctx, Cmd::Volume(volume));
            }
            if !self.commanding {
                self.volume_slide_from = None;
            }
        }
        let due = next_check(self.shown.as_ref());
        let waited = self.read_at.map(|t| t.elapsed());
        if self.check.is_none() && self.stop.is_none() && waited.is_none_or(|w| w >= due) {
            self.check = Some(spawn(ctx, spotify_app::playback_here));
        }
        if let Some(w) = waited {
            ctx.request_repaint_after(due.saturating_sub(w).max(Duration::from_millis(100)));
        }
        if self.shown.as_ref().is_some_and(|p| p.playing) {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        note
    }

    /// Runs a button of the Spotify card; the card shows the change at once and Spotify is
    /// asked again right after.
    pub fn command(&mut self, ctx: &egui::Context, cmd: Cmd) {
        // Past the end, Spotify would skip to the next song.
        let cmd = match (cmd, &self.shown) {
            (Cmd::Seek(secs), Some(p)) => Cmd::Seek(secs.clamp(0.0, p.duration_ms as f64 / 1000.0)),
            (cmd, _) => cmd,
        };
        let Some(shown) = self.shown.clone() else { return };
        if cmd == Cmd::Stop {
            self.start_stop(ctx, move || spotify_app::stop_app(&shown));
            return;
        }
        let mut volume = 0;
        if cmd == Cmd::ToggleMute {
            // A second press before the first got through could overtake it on the network.
            if self.commanding || self.stop.is_some() {
                return;
            }
            let Some(now) = shown.volume else { return };
            volume = mute_target(now, self.volume_before_mute);
            if now > 0 {
                self.volume_before_mute = Some(now);
            }
        }
        if let Cmd::Volume(wanted) = cmd {
            let Some(now) = shown.volume else { return };
            if self.stop.is_some() {
                return;
            }
            volume = wanted.min(100);
            let from = *self.volume_slide_from.get_or_insert(now);
            if volume == 0 && from > 0 {
                self.volume_before_mute = Some(from);
            }
            if self.commanding {
                self.volume_wanted = Some(volume);
                if let Some(p) = &mut self.shown {
                    p.volume = Some(volume);
                }
                return;
            }
            if volume == now {
                return;
            }
        }
        let playing = shown.playing;
        let device = shown.id;
        if let Some(p) = &mut self.shown {
            let (at, now) = (self.read_at.map_or(Duration::ZERO, |t| t.elapsed()), Instant::now());
            match cmd {
                Cmd::PlayPause => {
                    p.progress_ms = (position_at(p, at) * 1000.0) as u64;
                    p.playing = !p.playing;
                    self.read_at = Some(now);
                }
                Cmd::Seek(secs) => {
                    p.progress_ms = ((secs.max(0.0) * 1000.0) as u64).min(p.duration_ms);
                    self.read_at = Some(now);
                }
                Cmd::ToggleMute | Cmd::Volume(_) => p.volume = Some(volume),
                _ => {}
            }
        }
        let action = move || -> Answer {
            let device = Some(device.as_str());
            match cmd {
                Cmd::Previous => spotify_app::control_on(Control::Previous, device),
                Cmd::Next => spotify_app::control_on(Control::Next, device),
                Cmd::PlayPause => spotify_app::control_on(if playing { Control::Pause } else { Control::Resume }, device),
                Cmd::Seek(secs) => spotify_app::seek((secs.max(0.0) * 1000.0) as u64, device),
                Cmd::ToggleMute | Cmd::Volume(_) => spotify_app::set_volume(volume, device),
                Cmd::Stop => Ok(()),
            }?;
            std::thread::sleep(Duration::from_millis(400));
            spotify_app::playback_here()
        };
        self.commanding = true;
        self.check = Some(spawn(ctx, action));
    }
}

fn spawn<T: Send + 'static>(ctx: &egui::Context, job: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = channel();
    let repaint = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(job());
        repaint.request_repaint();
    });
    rx
}
