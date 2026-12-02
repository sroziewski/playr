//! Skip steps, skip targets and the skip chain of `playr::controls`, plus a headless egui frame
//! that checks where `paint_icon` draws.

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Key, Pos2, Rect, Shape, epaint::ColorMode, pos2, vec2};
use playr::controls::{
    CHAIN_WINDOW, DEFAULT_STEP, Icon, LATER_BLUE, MARKS_WIDTH, RESUME_NOTE, RESUME_NOTE_FOR, mutes_spotify, note_shown, seek_tip, time_at, SKIP_STEPS, SPEEDS, STAR_GOLD, Shortcut, mark_icons, toggle_icon, SkipChain, icon_button, no_skip_reason, offers_audio_only, paint_icon,
    pasted_target, shortcut, skip_label, skip_target, speed_after, speed_label, step_after, step_label,
};

const MINUS: char = '\u{2212}';

#[test]
fn the_six_steps_are_10_s_20_s_30_s_1_min_5_min_10_min() {
    let labels: Vec<String> = SKIP_STEPS.iter().map(|&s| step_label(s)).collect();

    assert_eq!(SKIP_STEPS, [10.0, 20.0, 30.0, 60.0, 300.0, 600.0]);
    assert_eq!(labels, ["10 s", "20 s", "30 s", "1 min", "5 min", "10 min"]);
}

#[test]
fn the_default_step_is_30_s() {
    assert_eq!(SKIP_STEPS[DEFAULT_STEP], 30.0);
}

#[test]
fn the_chain_window_is_1500_ms() {
    assert_eq!(CHAIN_WINDOW, Duration::from_millis(1500));
}

#[test]
fn the_resume_note_goes_after_15_s_and_every_other_note_stays() {
    assert_eq!((RESUME_NOTE, RESUME_NOTE_FOR), ("Continued from ", Duration::from_secs(15)));
    let resume = "Continued from 3:07 (Home: from the start)";
    let problem = "no sound: the audio format is not supported";
    let cases = [
        ("resume note, just up", resume, 0, true),
        ("resume note, 1 ms before its end", resume, 14_999, true),
        ("resume note, at its end", resume, 15_000, false),
        ("resume note, much later", resume, 3_600_000, false),
        ("problem, just up", problem, 0, true),
        ("problem, at 15 s", problem, 15_000, true),
        ("problem, much later", problem, 3_600_000, true),
        ("the words later in another note", "Error: Continued from 3:07", 20_000, true),
        ("an empty note", "", 20_000, true),
    ];
    let mut bad = Vec::new();
    for (case, note, ms, expected) in cases {
        let actual = note_shown(note, Duration::from_millis(ms));
        if actual != expected {
            bad.push(format!("{case}: note_shown({note:?}, {ms} ms) = {actual}, expected {expected}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn mute_is_for_spotify_only_when_playr_is_idle_and_shows_its_card() {
    for (idle, card, expected) in [(true, true, true), (true, false, false), (false, true, false), (false, false, false)] {
        assert_eq!(mutes_spotify(idle, card), expected, "idle {idle}, card shown {card}");
    }
}

#[test]
fn the_time_under_the_pointer_runs_between_the_handles_ends() {
    use egui::style::HandleShape;
    // 25 high: a handle radius of 10. 210 wide from x = 100: a circle's middle goes from 110 to
    // 300, that of a handle half as wide from 105 to 305.
    let bar = Rect::from_min_size(pos2(100.0, 40.0), vec2(210.0, 25.0));
    let narrow = HandleShape::Rect { aspect_ratio: 0.5 };
    let cases = [
        ("circle, at its start", HandleShape::Circle, 110.0, 0.0),
        ("circle, a quarter", HandleShape::Circle, 157.5, 100.0),
        ("circle, the middle", HandleShape::Circle, 205.0, 200.0),
        ("circle, at its end", HandleShape::Circle, 300.0, 400.0),
        ("circle, inside the left inset", HandleShape::Circle, 104.0, 0.0),
        ("circle, inside the right inset", HandleShape::Circle, 306.0, 400.0),
        ("circle, far left", HandleShape::Circle, -500.0, 0.0),
        ("circle, far right", HandleShape::Circle, 5000.0, 400.0),
        ("narrow, at its start", narrow, 105.0, 0.0),
        ("narrow, a quarter", narrow, 155.0, 100.0),
        ("narrow, at its end", narrow, 305.0, 400.0),
    ];
    let mut bad = Vec::new();
    for (case, handle, x, expected) in cases {
        let actual = time_at(x, bar, handle, 400.0);
        if (actual - expected).abs() > 1e-3 {
            bad.push(format!("{case}: time_at({x}) = {actual}, expected {expected}"));
        }
    }
    for width in [20.0, 19.0, 0.0] {
        let no_travel = Rect::from_min_size(pos2(100.0, 40.0), vec2(width, 25.0));
        let actual = time_at(115.0, no_travel, HandleShape::Circle, 400.0);
        if actual != 0.0 {
            bad.push(format!("{width} wide: {actual}, expected 0"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn the_seek_bars_tooltip_says_the_time_pointed_at_and_the_time_playing() {
    assert_eq!(seek_tip(200.0, 65.0, 394.0), "3:20\nPlaying 1:05 / 6:34");
    assert_eq!(seek_tip(3661.0, 0.0, 7325.9), "1:01:01\nPlaying 0:00 / 2:02:05");
}

#[test]
fn step_label_uses_minutes_only_for_whole_minutes() {
    let cases = [
        (10.0, "10 s"),
        (45.0, "45 s"),
        (59.0, "59 s"),
        (60.0, "1 min"),
        (90.0, "90 s"),
        (120.0, "2 min"),
        (300.0, "5 min"),
        (600.0, "10 min"),
    ];
    let mut bad = Vec::new();
    for (secs, expected) in cases {
        let actual = step_label(secs);
        if actual != expected {
            bad.push(format!("step_label({secs}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn skip_label_has_a_plus_or_a_real_minus_sign() {
    let cases = [
        (10.0, "+10 s".to_string()),
        (30.0, "+30 s".to_string()),
        (600.0, "+10 min".to_string()),
        (-10.0, format!("{MINUS}10 s")),
        (-60.0, format!("{MINUS}1 min")),
        (-300.0, format!("{MINUS}5 min")),
    ];
    let mut bad = Vec::new();
    for (delta, expected) in cases {
        let actual = skip_label(delta);
        if actual != expected {
            bad.push(format!("skip_label({delta}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert_eq!(skip_label(-60.0).chars().next(), Some('\u{2212}'), "U+2212, not the ASCII hyphen");
}

#[test]
fn skip_target_clamps_to_the_start_and_to_a_known_end() {
    // (from, delta, duration, expected, case)
    let cases: [(f64, f64, Option<f64>, f64, &str); 15] = [
        (100.0, 30.0, Some(500.0), 130.0, "forward inside the file"),
        (100.0, -30.0, Some(500.0), 70.0, "back inside the file"),
        (30.0, -30.0, Some(500.0), 0.0, "back exactly to the start"),
        (20.0, -30.0, Some(500.0), 0.0, "back past the start"),
        (-5.0, 3.0, Some(500.0), 0.0, "negative from still lands before the start"),
        (-5.0, 10.0, Some(500.0), 5.0, "negative from moved past the start"),
        (470.0, 30.0, Some(500.0), 500.0, "forward exactly to the end"),
        (480.0, 30.0, Some(500.0), 500.0, "forward past the end"),
        (480.0, 600.0, Some(500.0), 500.0, "a whole step past the end"),
        (0.0, 10.0, Some(0.0), 0.0, "duration 0"),
        (480.0, 30.0, None, 510.0, "unknown duration: no upper clamp"),
        (20.0, -30.0, None, 0.0, "unknown duration: still clamped at the start"),
        (480.0, 30.0, Some(f64::INFINITY), 510.0, "infinite duration"),
        (480.0, 30.0, Some(f64::NAN), 510.0, "NaN duration counts as unknown"),
        (480.0, 30.0, Some(-5.0), 510.0, "negative duration counts as unknown"),
    ];
    let mut bad = Vec::new();
    for (from, delta, duration, expected, case) in cases {
        let actual = skip_target(from, delta, duration);
        if actual != expected {
            bad.push(format!("{case}: skip_target({from}, {delta}, {duration:?}) = {actual}, expected {expected}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

enum Step {
    /// Skip by `delta` at `t0 + at_ms` while playback reports `position`; expect `target`.
    Skip { at_ms: u64, position: f64, delta: f64, duration: Option<f64>, target: f64 },
    Reset,
}

fn skip(at_ms: u64, position: f64, delta: f64, duration: Option<f64>, target: f64) -> Step {
    Step::Skip { at_ms, position, delta, duration, target }
}

#[test]
fn skip_chain_cases() {
    let window = CHAIN_WINDOW.as_millis() as u64;
    let cases: Vec<(&str, Vec<Step>)> = vec![
        (
            "three +10 s within the window accumulate from 100 to 130",
            vec![skip(0, 100.0, 10.0, None, 110.0), skip(400, 100.0, 10.0, None, 120.0), skip(800, 100.0, 10.0, None, 130.0)],
        ),
        (
            "1499 ms after the previous skip still chains",
            vec![skip(0, 100.0, 10.0, None, 110.0), skip(window - 1, 104.0, 10.0, None, 120.0)],
        ),
        (
            "1500 ms after the previous skip starts from the reported position",
            vec![skip(0, 100.0, 10.0, None, 110.0), skip(window, 104.0, 10.0, None, 114.0)],
        ),
        (
            "the window counts from the latest skip, not the first of the chain",
            vec![
                skip(0, 100.0, 10.0, None, 110.0),
                skip(1400, 101.0, 10.0, None, 120.0),
                skip(2800, 102.0, 10.0, None, 130.0),
            ],
        ),
        (
            "the first skip of a fresh chain starts from the reported position",
            vec![skip(250, 42.0, 20.0, Some(500.0), 62.0)],
        ),
        (
            "reset forgets the chain",
            vec![skip(0, 100.0, 10.0, None, 110.0), Step::Reset, skip(100, 104.0, 10.0, None, 114.0)],
        ),
        (
            "mixed directions accumulate: +60 then -10 is +50",
            vec![skip(0, 100.0, 60.0, Some(1000.0), 160.0), skip(300, 100.0, -10.0, Some(1000.0), 150.0)],
        ),
        (
            "a chain past the end stays at the end and the next -10 goes from the end",
            vec![
                skip(0, 180.0, 10.0, Some(200.0), 190.0),
                skip(200, 180.0, 10.0, Some(200.0), 200.0),
                skip(400, 180.0, 10.0, Some(200.0), 200.0),
                skip(600, 180.0, -10.0, Some(200.0), 190.0),
            ],
        ),
        (
            "a chain past the start stays at 0 and the next +10 goes from 0",
            vec![
                skip(0, 15.0, -10.0, Some(200.0), 5.0),
                skip(200, 15.0, -10.0, Some(200.0), 0.0),
                skip(400, 15.0, 10.0, Some(200.0), 10.0),
            ],
        ),
    ];

    let t0 = Instant::now();
    let mut bad = Vec::new();
    for (case, steps) in cases {
        let mut chain = SkipChain::default();
        for (n, step) in steps.iter().enumerate() {
            match *step {
                Step::Reset => chain.reset(),
                Step::Skip { at_ms, position, delta, duration, target } => {
                    let actual = chain.skip(position, delta, duration, t0 + Duration::from_millis(at_ms));
                    if actual != target {
                        bad.push(format!("{case}: step {n} (at {at_ms} ms, position {position}, delta {delta}) -> {actual}, expected {target}"));
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn step_after_moves_through_the_steps_and_stops_at_both_ends() {
    let last = SKIP_STEPS.len() - 1;
    // (index, delta, expected)
    let cases: [(usize, isize, usize); 15] = [
        (2, 1, 3),
        (2, -1, 1),
        (3, 0, 3),
        (1, -1, 0),
        (0, 1, 1),
        (0, -1, 0),
        (4, 1, 5),
        (5, -1, 4),
        (last, 1, last),
        (3, 100, last),
        (3, -100, 0),
        (5, -5, 0),
        (2, isize::MAX, last),
        (2, isize::MIN, 0),
        (9, 0, last),
    ];
    let mut bad = Vec::new();
    for (index, delta, expected) in cases {
        let actual = step_after(index, delta);
        if actual != expected {
            bad.push(format!("step_after({index}, {delta}) = {actual}, expected {expected}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn no_skip_reason_tells_a_live_stream_from_other_unseekable_media() {
    assert_eq!(no_skip_reason(true), "Live stream: there is nothing to skip");
    assert_eq!(no_skip_reason(false), "This media cannot be skipped through");
}

#[test]
fn pasted_text_opens_as_a_trimmed_url_or_an_existing_unquoted_path_and_nothing_else() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let existing = root.join("Cargo.toml").to_string_lossy().into_owned();
    let missing = root.join("no-such-file.mp4").to_string_lossy().into_owned();
    let s = |x: &str| Some(x.to_string());
    let cases = [
        ("url with surrounding whitespace", "  https://youtu.be/aB3_-x9Zq0Y \r\n".to_string(), s("https://youtu.be/aB3_-x9Zq0Y")),
        ("plain http url", "http://radio.example:8000/stream".to_string(), s("http://radio.example:8000/stream")),
        ("quoted existing path", format!(" \"{existing}\" "), Some(existing.clone())),
        ("unquoted existing path", existing.clone(), Some(existing.clone())),
        ("missing path", format!("\"{missing}\""), None),
        ("existing folder", env!("CARGO_MANIFEST_DIR").to_string(), None),
        ("plain words", "not a link".to_string(), None),
        ("other scheme", "ftp://files.example/a.mp3".to_string(), None),
        ("empty", String::new(), None),
        ("whitespace", " \t\n ".to_string(), None),
        ("empty quotes", "\"\"".to_string(), None),
    ];
    let mut bad = Vec::new();
    for (case, text, expected) in cases {
        let actual = pasted_target(&text);
        if actual != expected {
            bad.push(format!("{case}: pasted_target({text:?}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn the_speeds_are_youtubes_eight_steps_plus_fine_steps_just_above_normal() {
    assert_eq!(SPEEDS, [0.25, 0.5, 0.75, 1.0, 1.05, 1.1, 1.15, 1.25, 1.5, 1.75, 2.0]);
}

#[test]
fn speed_label_drops_trailing_zeros_and_uses_the_multiplication_sign() {
    let cases = [(1.0, "1×"), (1.25, "1.25×"), (0.5, "0.5×"), (0.25, "0.25×"), (2.0, "2×"), (1.333_333, "1.33×"), (0.756, "0.76×"), (1.05, "1.05×"), (1.1, "1.1×"), (1.15, "1.15×")];
    let mut bad = Vec::new();
    for (speed, expected) in cases {
        let actual = speed_label(speed);
        if actual != expected {
            bad.push(format!("speed_label({speed}) = {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert!(speed_label(1.5).ends_with('\u{d7}'), "U+00D7, not the letter x");
}

#[test]
fn speed_after_steps_through_the_speeds_and_stops_at_both_ends() {
    let cases: [(f64, isize, f64); 24] = [
        (1.0, 1, 1.05),
        (1.05, -1, 1.0),
        (1.05, 1, 1.1),
        (1.1, -1, 1.05),
        (1.15, 1, 1.25),
        (1.0, -1, 0.75),
        (1.0, 0, 1.0),
        (1.0, 3, 1.15),
        (1.0, 4, 1.25),
        (1.25, -1, 1.15),
        (1.0, -3, 0.25),
        (0.5, 2, 1.0),
        (2.0, 1, 2.0),
        (0.25, -1, 0.25),
        (1.0, 100, 2.0),
        (0.5, -100, 0.25),
        (1.0, isize::MAX, 2.0),
        (1.0, isize::MIN, 0.25),
        (1.2, 1, 1.25),
        (1.2, -1, 1.15),
        (1.2, 0, 1.2),
        (3.0, -1, 2.0),
        (0.1, 1, 0.25),
        (1.25 + 1e-12, 1, 1.5),
    ];
    let mut bad = Vec::new();
    for (current, delta, expected) in cases {
        let actual = speed_after(current, delta);
        if actual != expected {
            bad.push(format!("speed_after({current}, {delta}) = {actual}, expected {expected}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn speed_after_clamps_speeds_outside_the_range_into_it() {
    assert_eq!(speed_after(3.0, 1), 2.0);
    assert_eq!(speed_after(0.1, -1), 0.25);
}

const BOUND_KEYS: [(Key, Shortcut); 22] = [
    (Key::Space, Shortcut::PlayPause),
    (Key::ArrowLeft, Shortcut::SkipBack),
    (Key::ArrowRight, Shortcut::SkipForward),
    (Key::OpenBracket, Shortcut::ShorterStep),
    (Key::CloseBracket, Shortcut::LongerStep),
    (Key::ArrowUp, Shortcut::VolumeUp),
    (Key::ArrowDown, Shortcut::VolumeDown),
    (Key::M, Shortcut::Mute),
    (Key::O, Shortcut::OpenFile),
    (Key::U, Shortcut::OpenUrl),
    (Key::Y, Shortcut::OpenYouTube),
    (Key::S, Shortcut::OpenSpotify),
    (Key::N, Shortcut::OpenNetflix),
    (Key::L, Shortcut::OpenLibrary),
    (Key::Home, Shortcut::FromStart),
    (Key::F, Shortcut::ToggleFullscreen),
    (Key::F12, Shortcut::ToggleFullscreen),
    (Key::Escape, Shortcut::LeaveFullscreen),
    (Key::Comma, Shortcut::Slower),
    (Key::Period, Shortcut::Faster),
    (Key::C, Shortcut::ToggleCaptions),
    (Key::T, Shortcut::ToTray),
];

#[test]
fn every_bound_key_gives_its_shortcut() {
    let mut bad = Vec::new();
    for (key, expected) in BOUND_KEYS {
        let actual = shortcut(key, false);
        if actual != Some(expected) {
            bad.push(format!("{key:?}: {actual:?}, expected {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn every_other_key_gives_no_shortcut() {
    let unbound: Vec<Key> = Key::ALL.iter().copied().filter(|k| !BOUND_KEYS.iter().any(|(b, _)| b == k)).collect();
    let bound_hits: Vec<(Key, Shortcut)> = unbound.iter().filter_map(|&k| shortcut(k, false).map(|s| (k, s))).collect();

    assert_eq!(unbound.len(), Key::ALL.len() - 22, "22 distinct keys are bound");
    for key in [Key::A, Key::Enter, Key::F11, Key::Tab, Key::Num5] {
        assert!(unbound.contains(&key), "{key:?} must be among the unbound keys tested");
    }
    assert_eq!(bound_hits, Vec::<(Key, Shortcut)>::new());
}

#[test]
fn no_key_is_a_shortcut_while_a_text_field_has_focus() {
    let hits: Vec<(Key, Shortcut)> = Key::ALL.iter().filter_map(|&k| shortcut(k, true).map(|s| (k, s))).collect();

    assert!(Key::ALL.contains(&Key::F) && Key::ALL.contains(&Key::F12) && Key::ALL.contains(&Key::Space) && Key::ALL.contains(&Key::Y));
    assert!(Key::ALL.contains(&Key::T), "T (to tray) must be among the keys tested");
    assert!(Key::ALL.contains(&Key::S), "S (Spotify) must be among the keys tested");
    assert!(Key::ALL.contains(&Key::N) && Key::ALL.contains(&Key::Home), "N (Netflix) and Home (from the start) must be among the keys tested");
    assert!(Key::ALL.contains(&Key::L), "L (library) must be among the keys tested");
    assert_eq!(hits, Vec::<(Key, Shortcut)>::new());
}

#[test]
fn l_opens_the_library_unless_a_text_field_has_focus() {
    assert_eq!((shortcut(Key::L, false), shortcut(Key::L, true)), (Some(Shortcut::OpenLibrary), None));
}

#[test]
fn audio_only_is_offered_for_a_picture_or_when_already_on_with_sound_and_never_live() {
    // (has_picture, audio_only_on, has_audio, live, offered)
    let cases = [
        (false, false, false, false, false),
        (false, false, false, true, false),
        (false, false, true, false, false),
        (false, false, true, true, false),
        (false, true, false, false, false),
        (false, true, false, true, false),
        (false, true, true, false, true),
        (false, true, true, true, false),
        (true, false, false, false, false),
        (true, false, false, true, false),
        (true, false, true, false, true),
        (true, false, true, true, false),
        (true, true, false, false, false),
        (true, true, false, true, false),
        (true, true, true, false, true),
        (true, true, true, true, false),
    ];
    let mut bad = Vec::new();
    for (has_picture, audio_only_on, has_audio, live, expected) in cases {
        let actual = offers_audio_only(has_picture, audio_only_on, has_audio, live);
        if actual != expected {
            bad.push(format!(
                "picture {has_picture}, audio only {audio_only_on}, sound {has_audio}, live {live}: {actual}, expected {expected}"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Lays out one `icon_button` and clicks its centre: press in one frame, release in the next.
/// Returns `enabled()` as seen in every frame and whether any frame reported `clicked()`.
fn click_icon_button(enabled: bool) -> (Vec<bool>, bool) {
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0));
    let mut seen_enabled = Vec::new();
    let mut clicked = false;
    let mut frame = |time: f64, events: Vec<egui::Event>| -> Rect {
        let input = egui::RawInput { screen_rect: Some(screen), time: Some(time), events, ..Default::default() };
        let mut rect = Rect::NOTHING;
        let mut output = ctx.run_ui(input, |ui| {
            let response = icon_button(ui, Icon::SkipForward, "+30 s", enabled);
            rect = response.rect;
            seen_enabled.push(response.enabled());
            clicked |= response.clicked();
        });
        output.textures_delta.clear();
        rect
    };
    let rect = frame(0.0, vec![]);
    assert!(rect.width() > 0.0 && rect.height() > 0.0, "the button has no area: {rect:?}");
    let at = rect.center();
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    frame(0.1, vec![egui::Event::PointerMoved(at), button(true)]);
    frame(0.2, vec![button(false)]);
    frame(0.3, vec![]);
    (seen_enabled, clicked)
}

#[test]
fn an_enabled_icon_button_reports_a_click() {
    assert_eq!(click_icon_button(true), (vec![true; 4], true));
}

#[test]
fn a_disabled_icon_button_is_disabled_and_ignores_a_click() {
    assert_eq!(click_icon_button(false), (vec![false; 4], false));
}

/// What one frame of a clickable result row with [`mark_icons`] at its right reported.
struct RowFrame {
    marks: Option<bool>,
    row_clicked: bool,
    /// Where the two icons together and the row's title were laid out.
    icons: Rect,
    title: Rect,
}

/// Lays out a result row (a click-sensing scope, as the YouTube, Spotify and library windows
/// build it) holding a title and `mark_icons`, then clicks the point `at` picks from the first
/// frame's layout: press in one frame, release in the next.
fn click_in_row(at: impl Fn(&RowFrame) -> Pos2) -> Vec<RowFrame> {
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0));
    let frame = |time: f64, events: Vec<egui::Event>| -> RowFrame {
        let input = egui::RawInput { screen_rect: Some(screen), time: Some(time), events, ..Default::default() };
        let mut seen = None;
        let mut output = ctx.run_ui(input, |ui| {
            let row = ui.scope_builder(egui::UiBuilder::new().sense(egui::Sense::click()), |ui| {
                ui.set_width(300.0);
                ui.horizontal_top(|ui| {
                    ui.set_width(300.0 - MARKS_WIDTH);
                    let title = ui.add(egui::Label::new("A result row title").selectable(false)).rect;
                    ui.add_space(60.0);
                    let icons = ui.scope(|ui| mark_icons(ui, false, true));
                    (title, icons.response.rect, icons.inner)
                })
                .inner
            });
            let (title, icons, marks) = row.inner;
            seen = Some(RowFrame { marks, row_clicked: row.response.clicked(), icons, title });
        });
        output.textures_delta.clear();
        seen.expect("the row was laid out")
    };
    let first = frame(0.0, vec![]);
    let point = at(&first);
    let button = |pressed| egui::Event::PointerButton { pos: point, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    vec![first, frame(0.1, vec![egui::Event::PointerMoved(point), button(true)]), frame(0.2, vec![button(false)]), frame(0.3, vec![])]
}

/// The icons are 18 px with 4 px of padding around each, the star above the clock.
fn star_centre(f: &RowFrame) -> Pos2 {
    pos2(f.icons.center().x, f.icons.top() + 13.0)
}

fn clock_centre(f: &RowFrame) -> Pos2 {
    pos2(f.icons.center().x, f.icons.bottom() - 13.0)
}

#[test]
fn the_mark_icons_are_two_26_px_squares_one_above_the_other() {
    let frames = click_in_row(|f| f.title.center());

    assert_eq!((frames[0].icons.width(), frames[0].icons.height()), (26.0, 26.0 + 2.0 + 26.0));
}

#[test]
fn clicking_the_star_or_the_clock_in_a_clickable_row_reports_that_icon() {
    let seen = |frames: Vec<RowFrame>| -> (Vec<Option<bool>>, Vec<bool>) { (frames.iter().map(|f| f.marks).collect(), frames.iter().map(|f| f.row_clicked).collect()) };
    let (star, row_under_star) = seen(click_in_row(star_centre));
    let (clock, row_under_clock) = seen(click_in_row(clock_centre));

    // The click completes on release, in the third frame; the row under the icon must not
    // report it, or the click would also start playback.
    assert_eq!(star, [None, None, Some(true), None]);
    assert_eq!(clock, [None, None, Some(false), None]);
    assert_eq!(row_under_star, [false; 4], "the row reported the star's click");
    assert_eq!(row_under_clock, [false; 4], "the row reported the clock's click");
}

#[test]
fn clicking_elsewhere_in_the_row_clicks_the_row_and_no_icon() {
    let frames = click_in_row(|f| f.title.center());

    let marks: Vec<Option<bool>> = frames.iter().map(|f| f.marks).collect();
    let row: Vec<bool> = frames.iter().map(|f| f.row_clicked).collect();
    assert_eq!(marks, [None; 4]);
    assert_eq!(row, [false, false, true, false]);
}

/// The stroke colours of the closed outlines `toggle_icon` paints for a star that is off, in the
/// second of two frames with the pointer at `pointer` (none: no pointer).
fn star_outline_colours(pointer: Option<Pos2>) -> (Vec<Color32>, Color32, Color32) {
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(200.0, 200.0));
    let mut last = Vec::new();
    for time in [0.0, 0.1] {
        let events = pointer.map(|p| vec![egui::Event::PointerMoved(p)]).unwrap_or_default();
        let input = egui::RawInput { screen_rect: Some(screen), time: Some(time), events, ..Default::default() };
        let mut output = ctx.run_ui(input, |ui| {
            toggle_icon(ui, Icon::Star { on: false }, 18.0);
        });
        output.textures_delta.clear();
        let mut shapes = Vec::new();
        for clipped in output.shapes {
            flatten(clipped.shape, &mut shapes);
        }
        last = shapes
            .into_iter()
            .filter_map(|s| match s {
                Shape::Path(p) if p.closed && p.points.len() == 10 => match p.stroke.color {
                    ColorMode::Solid(c) => Some(c),
                    _ => None,
                },
                _ => None,
            })
            .collect();
    }
    let visuals = ctx.global_style().visuals.clone();
    (last, visuals.weak_text_color(), visuals.strong_text_color())
}

#[test]
fn a_star_that_is_off_is_drawn_weak_and_strong_under_the_pointer() {
    // The icon is the first widget: a 26 px square at the panel's top left.
    let (away, weak, strong) = star_outline_colours(None);
    let (over, _, _) = star_outline_colours(Some(pos2(20.0, 20.0)));

    assert_ne!(weak, strong, "the two colours must differ for this test to mean anything");
    assert_eq!(away, [weak]);
    assert_eq!(over, [strong]);
}

// ---- paint_icon in a headless egui frame ----

/// A colour nothing else in the frame uses, so the icon's shapes can be told apart.
const INK: Color32 = Color32::from_rgb(201, 17, 93);
/// Not at the origin and not a round size, so a hard-coded rectangle would show.
fn icon_rect() -> Rect {
    Rect::from_min_size(pos2(37.0, 51.0), vec2(18.0, 18.0))
}

#[derive(Debug)]
enum Drawn {
    Polygon(Vec<Pos2>),
    Rect(Rect),
    Line([Pos2; 2], f32),
    /// A stroked path that is not filled (`Shape::line`).
    Polyline(Vec<Pos2>, f32),
}

fn flatten(shape: Shape, out: &mut Vec<Shape>) {
    match shape {
        Shape::Vec(shapes) => shapes.into_iter().for_each(|s| flatten(s, out)),
        s => out.push(s),
    }
}

/// The shapes `paint_icon` adds for `icon` inside [`icon_rect`] in [`INK`].
fn painted(icon: Icon) -> Vec<Drawn> {
    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        paint_icon(ui.painter(), icon_rect(), icon, INK);
    });
    output.textures_delta.clear();
    let mut shapes = Vec::new();
    for clipped in output.shapes {
        flatten(clipped.shape, &mut shapes);
    }
    shapes
        .into_iter()
        .filter_map(|shape| match shape {
            Shape::Path(p) if p.fill == INK => Some(Drawn::Polygon(p.points)),
            Shape::Path(p) if p.fill == Color32::TRANSPARENT && p.stroke.color == ColorMode::Solid(INK) => {
                Some(Drawn::Polyline(p.points, p.stroke.width))
            }
            Shape::Rect(r) if r.fill == INK => Some(Drawn::Rect(r.rect)),
            Shape::LineSegment { points, stroke } if stroke.color == INK => Some(Drawn::Line(points, stroke.width)),
            _ => None,
        })
        .collect()
}

const ALL_ICONS: [Icon; 7] = [
    Icon::Play,
    Icon::Pause,
    Icon::SkipBack,
    Icon::SkipForward,
    Icon::EnterFullscreen,
    Icon::ExitFullscreen,
    Icon::ToTray,
];

#[test]
fn every_icon_draws_in_its_colour_inside_its_rect() {
    let rect = icon_rect();
    let mut bad = Vec::new();
    for icon in ALL_ICONS {
        let drawn = painted(icon);
        if drawn.is_empty() {
            bad.push(format!("{icon:?}: nothing drawn in the given colour"));
        }
        for d in &drawn {
            // A stroked line may reach half its width past its end points.
            let (points, slack): (Vec<Pos2>, f32) = match d {
                Drawn::Polygon(p) => (p.clone(), 0.0),
                Drawn::Rect(r) => (vec![r.min, r.max], 0.0),
                Drawn::Line(p, w) => (p.to_vec(), w / 2.0),
                Drawn::Polyline(p, w) => (p.clone(), w / 2.0),
            };
            let allowed = rect.expand(slack + 0.01);
            for p in points {
                if !allowed.contains(p) {
                    bad.push(format!("{icon:?}: {p:?} of {d:?} lies outside {rect:?}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The point of a skip arrowhead is its vertex at the vertical centre; the other two form its
/// back edge.
fn arrow_directions(icon: Icon) -> Vec<&'static str> {
    let mid = icon_rect().center().y;
    painted(icon)
        .into_iter()
        .map(|d| match d {
            Drawn::Polygon(p) => {
                assert_eq!(p.len(), 3, "{icon:?}: an arrowhead is a triangle, got {p:?}");
                let tip = p.iter().find(|q| (q.y - mid).abs() < 0.01).unwrap_or_else(|| panic!("{icon:?}: no tip in {p:?}"));
                let back = p.iter().filter(|q| (q.y - mid).abs() >= 0.01).map(|q| q.x).sum::<f32>() / 2.0;
                if tip.x > back { "right" } else { "left" }
            }
            other => panic!("{icon:?}: expected arrowheads, got {other:?}"),
        })
        .collect()
}

#[test]
fn skip_icons_are_two_arrowheads_pointing_the_way_of_the_skip() {
    assert_eq!(arrow_directions(Icon::SkipForward), ["right", "right"]);
    assert_eq!(arrow_directions(Icon::SkipBack), ["left", "left"]);
}

#[test]
fn play_is_one_triangle_pointing_right() {
    assert_eq!(arrow_directions(Icon::Play), ["right"]);
}

#[test]
fn pause_is_two_filled_bars_side_by_side() {
    let bars: Vec<Rect> = painted(Icon::Pause)
        .into_iter()
        .map(|d| match d {
            Drawn::Rect(r) => r,
            other => panic!("Pause: expected filled bars, got {other:?}"),
        })
        .collect();

    assert_eq!(bars.len(), 2, "{bars:?}");
    assert!(bars[0].right() < bars[1].left(), "the bars overlap: {bars:?}");
    assert!(bars.iter().all(|b| b.height() > b.width()), "bars are taller than wide: {bars:?}");
}

#[test]
fn enter_fullscreen_brackets_sit_in_the_corners_and_exit_brackets_do_not() {
    let rect = icon_rect();
    let corners = [rect.left_top(), rect.right_top(), rect.left_bottom(), rect.right_bottom()];
    let touched = |icon: Icon| -> Vec<Pos2> {
        let ends: Vec<Pos2> = painted(icon)
            .into_iter()
            .flat_map(|d| match d {
                Drawn::Line(p, _) => p.to_vec(),
                other => panic!("{icon:?}: expected bracket lines, got {other:?}"),
            })
            .collect();
        corners.iter().copied().filter(|c| ends.iter().any(|e| e.distance(*c) < 0.01)).collect()
    };

    assert_eq!(touched(Icon::EnterFullscreen), corners.to_vec());
    assert_eq!(touched(Icon::ExitFullscreen), Vec::<Pos2>::new());
}

/// Every shape `paint_icon` adds for `icon` in an `size`-pixel square at a non-round position,
/// whatever its colour, with the square.
fn all_shapes(icon: Icon, size: f32) -> (Rect, Vec<Shape>) {
    let rect = Rect::from_min_size(pos2(29.0, 43.0), vec2(size, size));
    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        paint_icon(ui.painter(), rect, icon, INK);
    });
    output.textures_delta.clear();
    let mut shapes = Vec::new();
    for clipped in output.shapes {
        flatten(clipped.shape, &mut shapes);
    }
    (rect, shapes)
}

/// Whether a shape is filled with `color` (a polygon, a rectangle or a disc).
fn fills(shape: &Shape, color: Color32) -> bool {
    match shape {
        Shape::Path(p) => p.fill == color,
        Shape::Rect(r) => r.fill == color,
        Shape::Circle(c) => c.fill == color,
        _ => false,
    }
}

const TOGGLE_ICONS: [Icon; 4] = [Icon::Star { on: false }, Icon::Star { on: true }, Icon::Later { on: false }, Icon::Later { on: true }];

#[test]
fn star_and_later_icons_draw_inside_their_rect_at_small_sizes() {
    let mut bad = Vec::new();
    for size in [8.0, 16.0, 18.0] {
        for icon in TOGGLE_ICONS {
            let (rect, shapes) = all_shapes(icon, size);
            if shapes.is_empty() {
                bad.push(format!("{icon:?} at {size} px: nothing drawn"));
            }
            for shape in &shapes {
                // Where the geometry lies; a stroke may reach half its width past it, as above.
                let (extent, slack) = match shape {
                    Shape::Path(p) => (Rect::from_points(&p.points), p.stroke.width / 2.0),
                    Shape::Circle(c) => (Rect::from_center_size(c.center, vec2(c.radius, c.radius) * 2.0), c.stroke.width / 2.0),
                    Shape::LineSegment { points, stroke } => (Rect::from_two_pos(points[0], points[1]), stroke.width / 2.0),
                    Shape::Rect(r) => (r.rect, r.stroke.width / 2.0),
                    other => (other.visual_bounding_rect(), 0.0),
                };
                if !rect.expand(slack + 0.01).contains_rect(extent) {
                    bad.push(format!("{icon:?} at {size} px: {extent:?} of {shape:?} lies outside {rect:?}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn a_star_that_is_on_is_filled_gold_and_one_that_is_off_is_an_outline_in_the_given_colour() {
    let (_, on) = all_shapes(Icon::Star { on: true }, 18.0);
    let (_, off) = all_shapes(Icon::Star { on: false }, 18.0);
    let outline_in_ink = |s: &Shape| matches!(s, Shape::Path(p) if p.closed && p.fill == Color32::TRANSPARENT && p.stroke.color == ColorMode::Solid(INK));

    assert_eq!(STAR_GOLD, Color32::from_rgb(255, 193, 7));
    assert!(on.iter().any(|s| fills(s, STAR_GOLD)), "the star that is on is not filled gold: {on:?}");
    assert_eq!(off.iter().filter(|s| fills(s, STAR_GOLD)).count(), 0, "the star that is off is filled gold: {off:?}");
    assert_eq!(off.iter().filter(|s| outline_in_ink(s)).count(), 1, "the star that is off is one outline in the given colour: {off:?}");
}

#[test]
fn a_later_clock_that_is_on_is_filled_blue_and_one_that_is_off_has_no_blue() {
    let (_, on) = all_shapes(Icon::Later { on: true }, 18.0);
    let (_, off) = all_shapes(Icon::Later { on: false }, 18.0);

    assert_eq!(LATER_BLUE, Color32::from_rgb(64, 156, 255));
    assert!(on.iter().any(|s| fills(s, LATER_BLUE)), "the clock that is on is not filled blue: {on:?}");
    assert_eq!(off.iter().filter(|s| fills(s, LATER_BLUE)).count(), 0, "the clock that is off is filled blue: {off:?}");
    assert!(off.iter().any(|s| matches!(s, Shape::Circle(c) if c.stroke.color == INK)), "the clock that is off has no face in the given colour: {off:?}");
}

#[test]
fn to_tray_is_an_arrow_pointing_down_into_a_tray_open_at_the_top() {
    let rect = icon_rect();
    let drawn = painted(Icon::ToTray);
    let heads: Vec<&Vec<Pos2>> = drawn.iter().filter_map(|d| if let Drawn::Polygon(p) = d { Some(p) } else { None }).collect();
    let trays: Vec<&Vec<Pos2>> = drawn.iter().filter_map(|d| if let Drawn::Polyline(p, _) = d { Some(p) } else { None }).collect();

    assert_eq!(heads.len(), 1, "one arrowhead: {drawn:?}");
    let head = heads[0];
    assert_eq!(head.len(), 3, "the arrowhead is a triangle: {head:?}");
    let tip = head.iter().copied().max_by(|a, b| a.y.total_cmp(&b.y)).unwrap();
    let back: Vec<Pos2> = head.iter().copied().filter(|p| *p != tip).collect();
    assert!(back.iter().all(|p| p.y < tip.y - 0.01), "the arrowhead points down: {head:?}");
    assert!((tip.x - rect.center().x).abs() < 0.01, "the arrow is centred: {head:?}");

    let shafts: Vec<[Pos2; 2]> = drawn.iter().filter_map(|d| if let Drawn::Line(p, _) = d { Some(*p) } else { None }).collect();
    assert_eq!(shafts.len(), 1, "one shaft: {drawn:?}");
    let [from, to] = shafts[0];
    let (upper, lower) = if from.y <= to.y { (from, to) } else { (to, from) };
    assert!(upper.distance(pos2(rect.center().x, rect.top())) < 0.01, "the shaft starts at the top centre: {:?}", shafts[0]);
    assert!((lower.x - rect.center().x).abs() < 0.01, "the shaft is vertical: {:?}", shafts[0]);
    let back_y = back[0].y.min(back[1].y);
    assert!(lower.y >= back_y - 0.01 && lower.y <= tip.y + 0.01, "the shaft runs into the arrowhead: {:?}, head {head:?}", shafts[0]);

    assert_eq!(trays.len(), 1, "one tray: {drawn:?}");
    let tray = trays[0];
    let has = |c: Pos2| tray.iter().any(|p| p.distance(c) < 0.01);
    assert!(has(rect.left_bottom()) && has(rect.right_bottom()), "the tray spans the bottom corners: {tray:?}");
    let (first, last) = (tray[0], tray[tray.len() - 1]);
    assert!(first.y < rect.bottom() - 0.01 && last.y < rect.bottom() - 0.01, "the tray is open at the top: {tray:?}");
    assert!(tip.y >= first.y - 0.01 && tip.y >= last.y - 0.01, "the arrow reaches the tray's rim: tip {tip:?}, tray {tray:?}");
}
