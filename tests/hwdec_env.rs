//! `PLAYR_HWDEC` and the real graphics-card decoder. The variable is process-wide, so every test
//! in this binary sets it under one lock, and no other test binary sets it.

mod common;

use std::sync::Mutex;

use common::*;
use playr::media::{VideoCodec, VideoTrack};
use playr::vdec::make_decoder;

static ENV: Mutex<()> = Mutex::new(());

/// Runs `f` with `PLAYR_HWDEC` set to `value` (`None`: unset).
fn with_hwdec<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
    let _lock = ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // SAFETY: every test of this binary that reads or writes the environment holds ENV.
    unsafe {
        match value {
            Some(v) => std::env::set_var("PLAYR_HWDEC", v),
            None => std::env::remove_var("PLAYR_HWDEC"),
        }
    }
    f()
}

fn video_track(file: &str) -> VideoTrack {
    demux_file(file).info.video.expect("video track")
}

const OFF_WORDS: [&str; 4] = ["0", "off", "no", "false"];

mod switch {
    use super::*;

    #[test]
    fn only_the_off_words_switch_hardware_decoding_off() {
        let cases: [(Option<&str>, bool); 16] = [
            (Some("0"), true),
            (Some("off"), true),
            (Some("no"), true),
            (Some("false"), true),
            (Some("OFF"), true),
            (Some("False"), true),
            (Some(" no "), true),
            (None, false),
            (Some(""), false),
            (Some("1"), false),
            (Some("on"), false),
            (Some("yes"), false),
            (Some("true"), false),
            (Some("00"), false),
            (Some("nope"), false),
            (Some("of"), false),
        ];
        let mut bad = Vec::new();
        for (value, off) in cases {
            let got = with_hwdec(value, playr::hwdec::disabled);
            expect!(bad, got == off, "PLAYR_HWDEC={value:?}: disabled() is {got}, expected {off}");
        }
        finish(bad);
    }

    #[test]
    fn switched_off_no_hardware_decoder_is_opened_and_the_software_one_decodes() {
        let track = video_track("h264_aac.mp4");
        let mut bad = Vec::new();
        for word in OFF_WORDS {
            let (opened, hardware) = with_hwdec(Some(word), || {
                (playr::hwdec::open(&track).map(|d| d.hardware()), make_decoder(&track).expect("decoder").hardware())
            });
            expect!(bad, opened.is_none(), "PLAYR_HWDEC={word}: hwdec::open gave a decoder ({opened:?})");
            expect!(bad, hardware.is_none(), "PLAYR_HWDEC={word}: make_decoder decodes on {hardware:?}");
        }
        let frames = with_hwdec(Some("0"), || decode_video(&demux_file("h264_aac.mp4")));
        let reference = read_framecrc("h264_aac.mp4");
        let crcs: Vec<u32> = frames.frames.iter().map(|f| adler32_ffmpeg(&packed_yuv(f))).collect();
        let want: Vec<u32> = reference.iter().map(|(_, c)| *c).collect();
        expect!(bad, crcs == want, "PLAYR_HWDEC=0: software pictures differ from FFmpeg's");
        finish(bad);
    }
}

#[cfg(windows)]
mod graphics_card {
    use super::*;

    const MEDIA_FOUNDATION: &str = "Media Foundation (Direct3D 11)";

    /// Decodes `file` with `make_decoder` and lists every way it differs from FFmpeg's
    /// pictures and timestamps, or from decoding on `hardware`.
    fn check(file: &str, hardware: Option<&str>, bad: &mut Vec<String>) {
        let d = demux_file(file);
        let track = d.info.video.as_ref().expect("video track");
        let mut dec = make_decoder(track).expect("decoder");
        expect!(bad, dec.hardware() == hardware, "{file}: decodes on {:?}, expected {hardware:?}", dec.hardware());
        let mut frames = Vec::new();
        let mut notes = Vec::new();
        for (pts, data) in &d.video {
            frames.extend(dec.decode(data, *pts));
            notes.extend(dec.take_note());
        }
        frames.extend(dec.flush());
        notes.extend(dec.take_note());

        let reference = read_framecrc(file);
        expect!(bad, frames.len() == reference.len(), "{file}: {} pictures, FFmpeg decodes {}", frames.len(), reference.len());
        let mistimed: Vec<String> = frames
            .iter()
            .zip(&reference)
            .enumerate()
            .filter(|(_, (f, (pts, _)))| (f.pts - pts).abs() > 0.001)
            .map(|(n, (f, (pts, _)))| format!("#{n} at {:.3} (FFmpeg {pts:.3})", f.pts))
            .collect();
        let differing: Vec<usize> = frames
            .iter()
            .zip(&reference)
            .enumerate()
            .filter(|(_, (f, (_, crc)))| adler32_ffmpeg(&packed_yuv(f)) != *crc)
            .map(|(n, _)| n)
            .collect();
        expect!(bad, mistimed.is_empty(), "{file}: {} pictures mistimed: {mistimed:?}", mistimed.len());
        expect!(bad, differing.is_empty(), "{file}: pictures {differing:?} (in output order) differ from FFmpeg's");
        expect!(bad, notes.is_empty(), "{file}: notes {notes:?}");
        expect!(bad, dec.hardware() == hardware, "{file}: decodes on {:?} at the end, expected {hardware:?}", dec.hardware());
        expect!(bad, dec.errors() == 0, "{file}: {} errors, last {:?}", dec.errors(), dec.last_error());
    }

    #[test]
    fn h264_decodes_on_the_graphics_card_bit_exact_with_ffmpeg_and_in_display_order() {
        let files = ["h264_aac.mp4", "h264_bframes_aac.mp4", "h264_vorbis.mkv", "h264_gop4_aac.mp4", "h264_opengop_aac.mp4", "h264_1080p_aac.mp4"];
        let mut bad = Vec::new();
        with_hwdec(None, || {
            for file in files {
                check(file, Some(MEDIA_FOUNDATION), &mut bad);
            }
        });
        finish(bad);
    }

    #[test]
    fn values_other_than_the_off_words_leave_the_graphics_card_on() {
        let track = video_track("h264_aac.mp4");
        let mut bad = Vec::new();
        for value in ["1", "on", "", "yes"] {
            let hardware = with_hwdec(Some(value), || make_decoder(&track).expect("decoder").hardware());
            expect!(bad, hardware == Some(MEDIA_FOUNDATION), "PLAYR_HWDEC={value:?}: decodes on {hardware:?}");
        }
        finish(bad);
    }

    /// Whether Windows lists a decoder transform for HEVC, independently of playr.
    fn windows_lists_an_hevc_decoder() -> bool {
        use windows::Win32::Media::MediaFoundation::*;
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
        std::thread::spawn(|| unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_HEVC };
            let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, flags, Some(&input), None, &mut list, &mut count).expect("MFTEnumEx");
            if !list.is_null() {
                for activate in std::slice::from_raw_parts_mut(list, count as usize) {
                    drop(activate.take());
                }
                CoTaskMemFree(Some(list as *const _));
            }
            if com {
                CoUninitialize();
            }
            count > 0
        })
        .join()
        .expect("enumerating decoders")
    }

    #[test]
    fn hevc_uses_the_graphics_card_exactly_when_windows_has_a_decoder_and_is_correct_either_way() {
        let hardware = windows_lists_an_hevc_decoder().then_some(MEDIA_FOUNDATION);
        let mut bad = Vec::new();
        with_hwdec(None, || {
            for file in ["hevc_aac.mp4", "hevc_vorbis.mkv", "hevc_intra_aac.mp4"] {
                check(file, hardware, &mut bad);
            }
        });
        finish(bad);
    }

    /// Whether the packet holds an IDR slice (NAL type 5), as opposed to a recovery-point I picture.
    fn has_idr(track: &VideoTrack, data: &[u8]) -> bool {
        let n = playr::vdec::nal_length_size(track).expect("fixture precondition: avcC track");
        playr::vdec::avcc_nals(data, n).any(|nal| nal.first().is_some_and(|b| b & 0x1f == 5))
    }

    /// What the player does after a seek: a new decoder fed from keyframe `k` on, which shows at
    /// `shown`. The pictures are FFmpeg's from `shown` on, every one with FFmpeg's time, and none
    /// earlier: an open GOP's leading pictures are left out.
    fn check_from_keyframe(file: &str, k: usize, shown: f64, bad: &mut Vec<String>) {
        let d = demux_file(file);
        let track = d.info.video.as_ref().expect("video track");
        let mut dec = make_decoder(track).expect("decoder");
        expect!(bad, dec.hardware() == Some(MEDIA_FOUNDATION), "{file}: decodes on {:?}", dec.hardware());
        let mut frames = Vec::new();
        for (pts, data) in &d.video[k..] {
            frames.extend(dec.decode(data, *pts));
        }
        frames.extend(dec.flush());

        let micros = |p: f64| (p * 1e6).round() as i64;
        let from = micros(shown);
        let got: Vec<(i64, u32)> = frames.iter().map(|f| (micros(f.pts), adler32_ffmpeg(&packed_yuv(f)))).collect();
        let want: Vec<(i64, u32)> = read_framecrc(file).into_iter().map(|(p, c)| (micros(p), c)).filter(|(p, _)| *p >= from).collect();
        let times = |v: &[(i64, u32)]| v.iter().map(|(p, _)| *p).collect::<Vec<_>>();
        expect!(bad, times(&got) == times(&want), "{file} from packet {k}: picture times (us)\n got {:?}\nwant {:?}", times(&got), times(&want));
        expect!(bad, got == want, "{file} from packet {k}: pictures differ from FFmpeg's");
        expect!(bad, dec.take_note().is_none(), "{file}: a note while decoding from packet {k}");
    }

    #[test]
    fn after_a_seek_to_a_recovery_point_of_an_open_gop_the_pictures_and_times_are_ffmpegs() {
        let file = "h264_opengop_aac.mp4";
        let d = demux_file(file);
        let track = d.info.video.clone().expect("video track");
        let recovery_points: Vec<usize> = (1..d.video.len())
            .filter(|&n| playr::vdec::is_keyframe(&track, &d.video[n].1) && !has_idr(&track, &d.video[n].1))
            .collect();
        assert_eq!(recovery_points, [25, 48, 73], "fixture precondition: keyframes that are not IDR pictures");
        // When each shows (ffprobe -show_entries packet=pts_time); 48 and 73 have two leading
        // pictures each, 25 none.
        let mut bad = Vec::new();
        with_hwdec(None, || {
            for (k, shown) in [(25, 1.0), (48, 2.0), (73, 3.0)] {
                check_from_keyframe(file, k, shown, &mut bad);
            }
        });
        finish(bad);
    }

    #[test]
    fn after_a_seek_to_an_idr_in_the_middle_the_pictures_and_times_are_ffmpegs() {
        let file = "h264_gop4_aac.mp4";
        let d = demux_file(file);
        let track = d.info.video.clone().expect("video track");
        let k = (d.video.len() / 2..d.video.len())
            .find(|&n| has_idr(&track, &d.video[n].1))
            .expect("fixture precondition: an IDR picture in the second half");
        let mut bad = Vec::new();
        // An IDR picture shows before every picture after it, at its packet's time here.
        with_hwdec(None, || check_from_keyframe(file, k, d.video[k].0, &mut bad));
        finish(bad);
    }

    #[test]
    fn a_record_that_announces_10_bit_goes_to_the_software_decoder_silently() {
        // h264_aac.mp4 is 8-bit High; only its avcC profile byte is changed to High 10 (110),
        // as no 10-bit fixture exists.
        let mut d = demux_file("h264_aac.mp4");
        let eight_bit = d.info.video.clone().expect("video track");
        assert_eq!(eight_bit.extra[1], 100, "fixture precondition: avcC profile byte");
        let mut ten_bit = eight_bit.clone();
        ten_bit.extra[1] = 110;
        d.info.video = Some(ten_bit.clone());

        let (opened_8, opened_10, decoder_on, decoded) = with_hwdec(None, || {
            let mut dec = make_decoder(&ten_bit).expect("decoder");
            let mut frames = Vec::new();
            let mut notes = Vec::new();
            for (pts, data) in &d.video {
                frames.extend(dec.decode(data, *pts));
                notes.extend(dec.take_note());
            }
            frames.extend(dec.flush());
            notes.extend(dec.take_note());
            (playr::hwdec::open(&eight_bit).is_some(), playr::hwdec::open(&ten_bit).is_some(), dec.hardware(), (frames, notes))
        });

        assert_eq!((opened_8, opened_10, decoder_on), (true, false, None), "(8-bit opens, 10-bit opens, make_decoder decodes on)");
        let (frames, notes) = decoded;
        assert_eq!(notes, Vec::<String>::new());
        let got: Vec<(i64, u32)> = frames.iter().map(|f| ((f.pts * 1e6).round() as i64, adler32_ffmpeg(&packed_yuv(f)))).collect();
        let want: Vec<(i64, u32)> = read_framecrc("h264_aac.mp4").into_iter().map(|(p, c)| ((p * 1e6).round() as i64, c)).collect();
        assert_eq!(got, want, "(time in us, checksum) per picture");
    }

    /// Plays `file` until it is playing and returns `Status.info`.
    fn info_while_playing(file: &str) -> String {
        let target = fixture(file).to_str().expect("path").to_string();
        let player = playr::player::Player::new(Box::new(|| {}));
        player.shared.audio.set_volume(0.0);
        player.open(target.clone());
        let started = std::time::Instant::now();
        let status = loop {
            let status = player.shared.status();
            if status.source == target && !matches!(status.state, playr::player::State::Idle | playr::player::State::Loading) {
                break status;
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(30), "timed out opening {file}: {status:?}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        player.stop();
        assert_eq!((status.state, status.error.as_deref()), (playr::player::State::Playing, None), "{file}");
        status.info
    }

    #[test]
    fn the_player_marks_a_video_decoded_on_the_graphics_card_and_only_then() {
        let on = with_hwdec(None, || info_while_playing("h264_aac.mp4"));
        let off = with_hwdec(Some("0"), || info_while_playing("h264_aac.mp4"));
        assert_eq!(playr::player::GPU_MARK, " · GPU", "the mark as shown");
        assert_eq!(on, format!("isomp4 · H.264 320×240{}", playr::player::GPU_MARK), "hardware on");
        assert_eq!(off, "isomp4 · H.264 320×240", "PLAYR_HWDEC=0");
    }

    #[test]
    fn other_codecs_never_open_on_the_graphics_card() {
        let track = video_track("xvid_mp3.avi");
        assert_eq!(track.codec, VideoCodec::Mpeg4, "fixture precondition");
        let (opened, hardware) =
            with_hwdec(None, || (playr::hwdec::open(&track).is_some(), make_decoder(&track).expect("decoder").hardware()));
        assert_eq!((opened, hardware), (false, None));
    }
}
