//! `playr::hwdec`: the bitstream helpers that feed a graphics-card decoder, the NV12 read-back,
//! and `GpuDecoder`'s hand-over to the software decoder, driven by stand-in backends. Nothing
//! here depends on `PLAYR_HWDEC` or on the graphics card; those are in tests/hwdec_env.rs.

mod common;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use common::*;
use playr::hwdec::{Backend, GpuDecoder, annexb_parameter_sets, avcc_parameter_sets, nv12_to_planar, to_annexb};
use playr::media::{VideoCodec, VideoFrame, VideoTrack};
use playr::vdec::{VideoDecoder, is_keyframe, make_software_decoder};

const SC: [u8; 4] = [0, 0, 0, 1];

const SPS_A: &[u8] = &[0x67, 0x64, 0x00, 0x1E, 0xAC];
const SPS_B: &[u8] = &[0x67, 0x42, 0x00, 0x0A];
const PPS_A: &[u8] = &[0x68, 0xEE, 0x3C, 0x80];
const PPS_B: &[u8] = &[0x68, 0xCE, 0x06];

/// An `avcC` record: version, profile, compatibility, level, the length size, then the SPS
/// count (with its three reserved bits set) and the PPS count, each set behind a 16-bit length.
fn avcc(length_size: u8, sps: &[&[u8]], pps: &[&[u8]]) -> Vec<u8> {
    let mut r = vec![1, 0x64, 0x00, 0x1E, 0xFC | (length_size - 1), 0xE0 | sps.len() as u8];
    for s in sps {
        r.extend_from_slice(&(s.len() as u16).to_be_bytes());
        r.extend_from_slice(s);
    }
    r.push(pps.len() as u8);
    for p in pps {
        r.extend_from_slice(&(p.len() as u16).to_be_bytes());
        r.extend_from_slice(p);
    }
    r
}

fn length_prefixed(length_size: usize, nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes()[4 - length_size..]);
        out.extend_from_slice(nal);
    }
    out
}

fn start_coded(nals: &[&[u8]]) -> Vec<u8> {
    nals.iter().flat_map(|nal| SC.iter().chain(nal.iter()).copied()).collect()
}

fn track(codec: VideoCodec, extra: Vec<u8>) -> VideoTrack {
    VideoTrack { codec, width: 320, height: 240, extra }
}

mod avcc_records {
    use super::*;

    #[test]
    fn lists_every_sps_then_every_pps_in_record_order() {
        let record = avcc(4, &[SPS_A, SPS_B], &[PPS_A, PPS_B]);
        assert_eq!(avcc_parameter_sets(&record), [SPS_A, SPS_B, PPS_A, PPS_B]);
    }

    #[test]
    fn a_record_without_parameter_sets_yields_none() {
        assert_eq!(avcc_parameter_sets(&avcc(4, &[], &[])), Vec::<&[u8]>::new());
    }

    #[test]
    fn a_record_cut_short_yields_the_units_before_the_cut() {
        let full = avcc(4, &[SPS_A, SPS_B], &[PPS_A, PPS_B]);
        let all: [&[u8]; 4] = [SPS_A, SPS_B, PPS_A, PPS_B];
        // End of each unit in the record; the PPS count byte sits between the SPS and the PPS.
        let sps_a_end = 6 + 2 + SPS_A.len();
        let sps_b_end = sps_a_end + 2 + SPS_B.len();
        let pps_a_end = sps_b_end + 1 + 2 + PPS_A.len();
        let ends = [sps_a_end, sps_b_end, pps_a_end, full.len()];
        assert_eq!(pps_a_end + 2 + PPS_B.len(), full.len(), "the offsets above describe the whole record");

        for cut in 0..full.len() {
            let complete = ends.iter().filter(|&&end| end <= cut).count();
            assert_eq!(avcc_parameter_sets(&full[..cut]), all[..complete], "record cut to {cut} bytes");
        }
    }

    #[test]
    fn counts_and_lengths_larger_than_the_record_yield_only_what_is_there() {
        let cases: [(&str, Vec<u8>, Vec<&[u8]>); 3] = [
            ("31 SPS announced, one present", {
                let mut r = vec![1, 0x64, 0x00, 0x1E, 0xFF, 0xFF];
                r.extend_from_slice(&(SPS_A.len() as u16).to_be_bytes());
                r.extend_from_slice(SPS_A);
                r
            }, vec![SPS_A]),
            ("an SPS length of 65535", vec![1, 0x64, 0x00, 0x1E, 0xFF, 0xE1, 0xFF, 0xFF, 0x67, 0x64], vec![]),
            ("255 PPS announced, one present", {
                let mut r = avcc(4, &[SPS_B], &[PPS_A]);
                let at = 6 + 2 + SPS_B.len();
                r[at] = 0xFF;
                r
            }, vec![SPS_B, PPS_A]),
        ];
        for (what, record, want) in cases {
            assert_eq!(avcc_parameter_sets(&record), want, "{what}");
        }
    }

    #[test]
    fn garbage_records_never_panic_and_never_yield_more_than_they_hold() {
        // A fixed-seed LCG: the same 500 records on every run.
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as u8
        };
        for n in 0..500 {
            let len = next() as usize % 48;
            let record: Vec<u8> = (0..len).map(|_| next()).collect();
            let units = avcc_parameter_sets(&record);
            let used: usize = units.iter().map(|u| 2 + u.len()).sum();
            assert!(used + 6 <= record.len().max(6), "record {n} {record:02X?}: {} units over {used} bytes", units.len());
        }
    }
}

mod parameter_sets_of_a_track {
    use super::*;

    /// Start code and an SPS header, not an avcC record (byte 0 is not 1); yet byte 5 would
    /// count one SPS and bytes 6-7 give it a length of 2 that fits.
    const ANNEX_B_EXTRA: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x67, 0x01, 0x00, 0x02, 0xAA, 0xBB, 0x00];

    #[test]
    fn h264_avcc_sets_each_get_a_start_code() {
        let t = track(VideoCodec::H264, avcc(4, &[SPS_A], &[PPS_A, PPS_B]));
        assert_eq!(annexb_parameter_sets(&t), start_coded(&[SPS_A, PPS_A, PPS_B]));
    }

    #[test]
    fn hevc_hvcc_vps_sps_and_pps_each_get_a_start_code() {
        let (vps, sps, pps): (&[u8], &[u8], &[u8]) = (&[0x40, 0x01, 0x0C], &[0x42, 0x01, 0x01, 0x21], &[0x44, 0x01, 0xC1, 0x73]);
        let mut r = vec![0u8; 22];
        r[0] = 1;
        r[21] = 0xFF;
        r.push(3);
        for (nal_type, nal) in [(32u8, vps), (33, sps), (34, pps)] {
            r.push(0x80 | nal_type);
            r.extend_from_slice(&1u16.to_be_bytes());
            r.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            r.extend_from_slice(nal);
        }
        assert_eq!(annexb_parameter_sets(&track(VideoCodec::Hevc, r)), start_coded(&[vps, sps, pps]));
    }

    #[test]
    fn tracks_that_carry_their_sets_in_band_have_none() {
        let cases = [
            ("H.264 Annex B", track(VideoCodec::H264, vec![])),
            ("HEVC Annex B", track(VideoCodec::Hevc, vec![])),
            ("MPEG-4 with a VOL header", track(VideoCodec::Mpeg4, vec![0, 0, 1, 0x20, 0x08])),
            ("H.264 Annex B that reads like an avcC record", track(VideoCodec::H264, ANNEX_B_EXTRA.to_vec())),
        ];
        assert_eq!(avcc_parameter_sets(ANNEX_B_EXTRA), [&[0xAA, 0xBB][..]], "fixture precondition: parsed as avcC it would give a unit");
        for (what, t) in cases {
            assert_eq!(annexb_parameter_sets(&t), Vec::<u8>::new(), "{what}");
        }
    }
}

mod eight_bit_420 {
    use super::*;
    use playr::hwdec::eight_bit_420;

    fn avcc_profile(profile_idc: u8) -> VideoTrack {
        let mut r = avcc(4, &[SPS_A], &[PPS_A]);
        r[1] = profile_idc;
        track(VideoCodec::H264, r)
    }

    /// An hvcC record without arrays; the reserved high bits of bytes 16-18 are set, as written.
    fn hvcc_format(chroma_format_idc: u8, luma_minus8: u8, chroma_minus8: u8) -> VideoTrack {
        let mut r = vec![0u8; 23];
        r[0] = 1;
        r[16] = 0xFC | chroma_format_idc;
        r[17] = 0xF8 | luma_minus8;
        r[18] = 0xF8 | chroma_minus8;
        r[21] = 0xFF;
        track(VideoCodec::Hevc, r)
    }

    #[test]
    fn only_records_that_promise_8_bit_4_2_0_pass() {
        let cases = [
            ("H.264 Baseline (66)", avcc_profile(66), true),
            ("H.264 Main (77)", avcc_profile(77), true),
            ("H.264 Extended (88)", avcc_profile(88), true),
            ("H.264 High (100)", avcc_profile(100), true),
            ("H.264 High 10 (110)", avcc_profile(110), false),
            ("H.264 High 4:2:2 (122)", avcc_profile(122), false),
            ("H.264 High 4:4:4 (244)", avcc_profile(244), false),
            ("H.264 CAVLC 4:4:4 (44)", avcc_profile(44), false),
            ("HEVC 8-bit 4:2:0", hvcc_format(1, 0, 0), true),
            ("HEVC 10-bit luma", hvcc_format(1, 2, 0), false),
            ("HEVC 10-bit chroma", hvcc_format(1, 0, 2), false),
            ("HEVC 4:2:2", hvcc_format(2, 0, 0), false),
            ("HEVC 4:4:4", hvcc_format(3, 0, 0), false),
            ("HEVC monochrome", hvcc_format(0, 0, 0), false),
            ("H.264 sets in band", track(VideoCodec::H264, vec![]), true),
            ("HEVC sets in band", track(VideoCodec::Hevc, vec![]), true),
            ("HEVC record shorter than 23 bytes, read as in band", track(VideoCodec::Hevc, hvcc_format(2, 2, 2).extra[..22].to_vec()), true),
            ("MPEG-4", track(VideoCodec::Mpeg4, vec![0, 0, 1, 0x20, 0x08]), true),
        ];
        let mut bad = Vec::new();
        for (what, t, want) in cases {
            let got = eight_bit_420(&t);
            expect!(bad, got == want, "{what}: {got}, expected {want}");
        }
        finish(bad);
    }
}

mod annexb_packets {
    use super::*;

    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21];
    const SEI: &[u8] = &[0x06, 0x05, 0x01];
    const SLICE: &[u8] = &[0x41, 0x9A, 0x02];

    #[test]
    fn every_length_size_becomes_start_codes() {
        for length_size in 1..=4 {
            let data = length_prefixed(length_size, &[SEI, SLICE, IDR]);
            assert_eq!(to_annexb(&data, Some(length_size), false, &[]), start_coded(&[SEI, SLICE, IDR]), "length size {length_size}");
        }
    }

    #[test]
    fn a_keyframe_gets_the_parameter_sets_in_front_and_another_packet_does_not() {
        let sets = start_coded(&[SPS_A, PPS_A]);
        let data = length_prefixed(2, &[SEI, IDR]);

        let mut key = sets.clone();
        key.extend(start_coded(&[SEI, IDR]));
        assert_eq!(to_annexb(&data, Some(2), true, &sets), key, "keyframe");
        assert_eq!(to_annexb(&data, Some(2), false, &sets), start_coded(&[SEI, IDR]), "other packet");
    }

    #[test]
    fn an_annex_b_packet_is_kept_as_it_is() {
        let sets = start_coded(&[SPS_B, PPS_B]);
        let data = [&[0u8, 0, 1][..], IDR, &[0, 0, 0, 1], SLICE].concat();

        let mut key = sets.clone();
        key.extend_from_slice(&data);
        assert_eq!(to_annexb(&data, None, true, &sets), key, "keyframe");
        assert_eq!(to_annexb(&data, None, false, &sets), data, "other packet");
    }

    #[test]
    fn a_truncated_packet_keeps_only_its_complete_units() {
        let data = length_prefixed(4, &[SEI, IDR]);
        let sei_end = 4 + SEI.len();
        // Inside the second length, right after it, and one byte short of the end.
        for cut in [sei_end + 2, sei_end + 4, data.len() - 1] {
            assert_eq!(to_annexb(&data[..cut], Some(4), false, &[]), start_coded(&[SEI]), "packet cut to {cut} bytes");
        }
        assert_eq!(to_annexb(&data[..2], Some(4), false, &[]), Vec::<u8>::new(), "cut inside the first length");
    }

    #[test]
    fn an_empty_packet_is_only_the_parameter_sets_of_a_keyframe() {
        let sets = start_coded(&[SPS_A, PPS_B]);
        assert_eq!(to_annexb(&[], Some(4), true, &sets), sets, "keyframe");
        assert_eq!(to_annexb(&[], Some(4), false, &sets), Vec::<u8>::new(), "other packet");
    }
}

mod nv12 {
    use super::*;

    /// An NV12 surface: `rows` luma rows of `pitch` bytes, then `rows / 2` chroma rows; the
    /// picture's luma sample at (r, c) is 10 r + c + 1, its Cb 100 + 10 r + c and Cr 200 + 10 r + c,
    /// and every byte outside the picture is 0xEE.
    fn surface(pitch: usize, rows: usize, width: usize, height: usize) -> Vec<u8> {
        let mut b = vec![0xEE; pitch * rows + pitch * rows.div_ceil(2)];
        for r in 0..height {
            for c in 0..width {
                b[r * pitch + c] = (10 * r + c + 1) as u8;
            }
        }
        for r in 0..height.div_ceil(2) {
            for c in 0..width.div_ceil(2) {
                b[pitch * rows + r * pitch + 2 * c] = (100 + 10 * r + c) as u8;
                b[pitch * rows + r * pitch + 2 * c + 1] = (200 + 10 * r + c) as u8;
            }
        }
        b
    }

    fn assert_frame(f: &VideoFrame, want: (u32, u32, u32, u32, u32, u32), y: &[u8], u: &[u8], v: &[u8], pts: f64) {
        let got = (f.width, f.height, f.chroma_width, f.chroma_height, f.y_stride, f.c_stride);
        assert_eq!(got, want, "(width, height, chroma width, chroma height, luma stride, chroma stride)");
        assert_eq!(f.y, y, "Y");
        assert_eq!(f.u, u, "U");
        assert_eq!(f.v, v, "V");
        assert_eq!(f.pts, pts);
    }

    #[test]
    fn an_odd_sized_picture_on_a_wider_taller_surface_becomes_tight_planes() {
        let bytes = surface(8, 4, 5, 3);
        let f = nv12_to_planar(&bytes, 8, 4, 5, 3, 1.25).expect("picture");
        assert_frame(
            &f,
            (5, 3, 3, 2, 5, 3),
            &[1, 2, 3, 4, 5, 11, 12, 13, 14, 15, 21, 22, 23, 24, 25],
            &[100, 101, 102, 110, 111, 112],
            &[200, 201, 202, 210, 211, 212],
            1.25,
        );
    }

    #[test]
    fn an_even_picture_that_fills_its_surface_is_split_unchanged() {
        let bytes = surface(4, 2, 4, 2);
        let f = nv12_to_planar(&bytes, 4, 2, 4, 2, 0.04).expect("picture");
        assert_frame(&f, (4, 2, 2, 1, 4, 2), &[1, 2, 3, 4, 11, 12, 13, 14], &[100, 101], &[200, 201], 0.04);
    }

    #[test]
    fn the_smallest_buffer_that_holds_the_picture_is_enough_and_one_byte_less_is_an_error() {
        // 5x3 on pitch 8, 4 rows: chroma starts at 32, its second row at 40 and needs 6 bytes.
        let bytes = surface(8, 4, 5, 3);
        let smallest = 8 * 4 + 8 + 6;
        let f = nv12_to_planar(&bytes[..smallest], 8, 4, 5, 3, 2.0).expect("smallest buffer");
        assert_eq!((f.v.len(), f.v[5]), (6, 212), "last Cr sample read from the last bytes");
        assert_eq!(
            nv12_to_planar(&bytes[..smallest - 1], 8, 4, 5, 3, 2.0).err().as_deref(),
            Some("a decoded picture is smaller than its format says")
        );
    }

    #[test]
    fn a_picture_that_does_not_fit_its_surface_is_an_error() {
        let bytes = surface(8, 4, 8, 4);
        let cases: [(&str, &[u8], usize, usize, u32, u32); 6] = [
            ("wider than the pitch", &bytes, 8, 4, 9, 4),
            ("taller than the rows", &bytes, 8, 4, 8, 5),
            ("no width", &bytes, 8, 4, 0, 4),
            ("no height", &bytes, 8, 4, 8, 0),
            ("no rows", &bytes, 8, 0, 8, 4),
            ("no bytes", &[], 8, 4, 8, 4),
        ];
        for (what, bytes, pitch, rows, width, height) in cases {
            let got = nv12_to_planar(bytes, pitch, rows, width, height, 0.0).err();
            assert_eq!(got.as_deref(), Some("a decoded picture is smaller than its format says"), "{what}");
        }
    }
}

/// A backend that returns scripted answers and records what it was given.
struct Scripted {
    name: &'static str,
    decode: VecDeque<Result<Vec<VideoFrame>, String>>,
    flush: Option<Result<Vec<VideoFrame>, String>>,
    calls: Rc<RefCell<Vec<(Vec<u8>, f64)>>>,
    flushes: Rc<Cell<usize>>,
}

impl Backend for Scripted {
    fn decode(&mut self, annexb: &[u8], pts: f64) -> Result<Vec<VideoFrame>, String> {
        self.calls.borrow_mut().push((annexb.to_vec(), pts));
        self.decode.pop_front().unwrap_or(Ok(Vec::new()))
    }

    fn flush(&mut self) -> Result<Vec<VideoFrame>, String> {
        self.flushes.set(self.flushes.get() + 1);
        self.flush.take().unwrap_or(Ok(Vec::new()))
    }

    fn name(&self) -> &'static str {
        self.name
    }
}

fn picture(pts: f64, luma: u8) -> VideoFrame {
    VideoFrame { pts, width: 2, height: 2, chroma_width: 1, chroma_height: 1, y: vec![luma; 4], u: vec![luma + 1], v: vec![luma + 2], y_stride: 2, c_stride: 1 }
}

struct Rig {
    dec: GpuDecoder,
    calls: Rc<RefCell<Vec<(Vec<u8>, f64)>>>,
    flushes: Rc<Cell<usize>>,
}

fn rig(t: &VideoTrack, decode: Vec<Result<Vec<VideoFrame>, String>>, flush: Option<Result<Vec<VideoFrame>, String>>) -> Rig {
    let calls = Rc::new(RefCell::new(Vec::new()));
    let flushes = Rc::new(Cell::new(0));
    let backend = Scripted { name: "Stand-in GPU", decode: decode.into(), flush, calls: calls.clone(), flushes: flushes.clone() };
    Rig { dec: GpuDecoder::with_backend(t, Box::new(backend)), calls, flushes }
}

/// (pts, first luma sample) of each frame: enough to tell the scripted pictures apart.
fn ids(frames: &[VideoFrame]) -> Vec<(f64, u8)> {
    frames.iter().map(|f| (f.pts, f.y[0])).collect()
}

const NOTE: &str = "the graphics card stopped decoding the video (Stand-in GPU: device removed); decoding it on the processor";

mod gpu_decoder {
    use super::*;

    const IDR: &[u8] = &[0x65, 0x88, 0x84];
    const SLICE: &[u8] = &[0x41, 0x9A, 0x02, 0x07];

    #[test]
    fn names_its_backend_and_has_nothing_to_tell_while_the_backend_works() {
        let mut r = rig(&track(VideoCodec::H264, vec![]), vec![Ok(vec![picture(0.04, 30)])], None);
        r.dec.decode(&start_coded(&[IDR]), 0.04);
        assert_eq!(r.dec.hardware(), Some("Stand-in GPU"));
        assert_eq!(r.dec.take_note(), None);
        assert_eq!((r.dec.errors(), r.dec.last_error()), (0, None));
    }

    #[test]
    fn hands_an_avcc_keyframe_over_with_its_parameter_sets_and_other_packets_without() {
        let t = track(VideoCodec::H264, avcc(4, &[SPS_A], &[PPS_A]));
        let mut r = rig(&t, vec![], None);
        r.dec.decode(&length_prefixed(4, &[IDR]), 0.08);
        r.dec.decode(&length_prefixed(4, &[SLICE]), 0.16);

        let calls = r.calls.borrow();
        assert_eq!(calls.len(), 2, "one backend call per packet");
        assert_eq!(calls[0], (start_coded(&[SPS_A, PPS_A, IDR]), 0.08), "keyframe");
        assert_eq!(calls[1], (start_coded(&[SLICE]), 0.16), "other packet");
    }

    #[test]
    fn hands_an_hvcc_irap_picture_over_with_vps_sps_and_pps() {
        let (vps, sps, pps): (&[u8], &[u8], &[u8]) = (&[0x40, 0x01, 0x0C], &[0x42, 0x01, 0x01], &[0x44, 0x01, 0xC1]);
        let mut r = vec![0u8; 22];
        r[0] = 1;
        r[21] = 0xFD; // 2-byte NAL lengths
        r.push(3);
        for (nal_type, nal) in [(32u8, vps), (33, sps), (34, pps)] {
            r.push(0x80 | nal_type);
            r.extend_from_slice(&1u16.to_be_bytes());
            r.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            r.extend_from_slice(nal);
        }
        // Type 19 (IDR_W_RADL) and type 1 (TRAIL_R).
        let (irap, trail): (&[u8], &[u8]) = (&[19 << 1, 0x01, 0xAF], &[1 << 1, 0x01, 0xD0, 0x11]);
        let mut rg = rig(&track(VideoCodec::Hevc, r), vec![], None);
        rg.dec.decode(&length_prefixed(2, &[irap]), 0.5);
        rg.dec.decode(&length_prefixed(2, &[trail]), 0.54);

        let calls = rg.calls.borrow();
        assert_eq!(*calls, [(start_coded(&[vps, sps, pps, irap]), 0.5), (start_coded(&[trail]), 0.54)]);
    }

    #[test]
    fn pictures_get_the_packet_times_in_ascending_order_whatever_times_the_backend_gives() {
        // Packets in decode order: I 0.00, P 0.12, B 0.04, B 0.08, P 0.24, B 0.16, B 0.20. The
        // backend gives the pictures in display order (luma 10, 20, ... 70), each with a wrong
        // time of its own (9.n), the last two only on flush.
        let t = track(VideoCodec::H264, vec![]);
        let script = vec![
            Ok(vec![]),
            Ok(vec![picture(9.1, 10)]),
            Ok(vec![picture(9.2, 20)]),
            Ok(vec![picture(9.3, 30)]),
            Ok(vec![picture(9.4, 40)]),
            Ok(vec![picture(9.5, 50)]),
            Ok(vec![]),
        ];
        let mut r = rig(&t, script, Some(Ok(vec![picture(9.6, 60), picture(9.7, 70)])));

        let mut out = Vec::new();
        for (n, pts) in [0.0, 0.12, 0.04, 0.08, 0.24, 0.16, 0.20].into_iter().enumerate() {
            out.push(ids(&r.dec.decode(&start_coded(&[if n == 0 { IDR } else { SLICE }]), pts)));
        }
        let rest = ids(&r.dec.flush());

        assert_eq!(out, [vec![], vec![(0.0, 10)], vec![(0.04, 20)], vec![(0.08, 30)], vec![(0.12, 40)], vec![(0.16, 50)], vec![]]);
        assert_eq!(rest, [(0.20, 60), (0.24, 70)], "flush");
        assert_eq!(r.flushes.get(), 1);
        assert_eq!(r.dec.hardware(), Some("Stand-in GPU"), "still on the backend after flushing");
    }

    #[test]
    fn pictures_beyond_the_packet_times_get_later_and_later_times() {
        let t = track(VideoCodec::H264, vec![]);
        let script = vec![Ok(vec![]), Ok(vec![picture(9.1, 10), picture(9.2, 20), picture(9.3, 30)])];
        let mut r = rig(&t, script, Some(Ok(vec![picture(9.4, 40)])));

        r.dec.decode(&start_coded(&[IDR]), 0.5);
        let decoded = ids(&r.dec.decode(&start_coded(&[SLICE]), 0.54));
        let flushed = ids(&r.dec.flush());

        // Past the packet times each picture comes a whole number of microseconds of 1/30 s
        // (33 333) after the one before.
        assert_eq!(decoded, [(0.5, 10), (0.54, 20), (0.573333, 30)]);
        assert_eq!(flushed, [(0.606666, 40)]);
    }

    #[test]
    fn decoding_after_a_flush_starts_from_the_new_packet_times() {
        // Two packets, one picture back on flush: 0.04 is left unused when the stream ends.
        let t = track(VideoCodec::H264, vec![]);
        let script = vec![Ok(vec![]), Ok(vec![]), Ok(vec![picture(9.1, 30)])];
        let mut r = rig(&t, script, Some(Ok(vec![picture(9.2, 10)])));

        r.dec.decode(&start_coded(&[IDR]), 0.0);
        r.dec.decode(&start_coded(&[SLICE]), 0.04);
        let flushed = ids(&r.dec.flush());
        let after = ids(&r.dec.decode(&start_coded(&[IDR]), 5.0));

        assert_eq!(flushed, [(0.0, 10)]);
        assert_eq!(after, [(5.0, 30)], "the time left over from before the flush is gone");
    }

    #[test]
    fn a_backend_error_hands_over_to_software_with_a_note_given_once_and_replays_the_group() {
        let t = track(VideoCodec::H264, vec![]);
        // What a software decoder makes of the group from its keyframe on, the failed packet
        // included, and of the packet after it.
        let packets = [(start_coded(&[IDR]), 0.0), (start_coded(&[SLICE]), 0.04), (start_coded(&[SLICE]), 0.08)];
        let mut software = make_software_decoder(&t).expect("software decoder");
        let mut want = Vec::new();
        for (data, pts) in &packets {
            want.extend(software.decode(data, *pts));
        }
        want.extend(software.flush());
        let want: Vec<f64> = want.iter().map(|f| f.pts).filter(|&p| p > 0.0).collect();
        let (want_errors, want_last) = (software.errors(), software.last_error().map(str::to_string));
        assert!(want_errors > 0, "fixture precondition: the stand-in bitstream is something the software decoder reports on");

        let mut r = rig(&t, vec![Ok(vec![picture(9.1, 10)]), Err("device removed".into())], None);
        assert_eq!(ids(&r.dec.decode(&packets[0].0, 0.0)), [(0.0, 10)]);
        let mut later = r.dec.decode(&packets[1].0, 0.04);
        later.extend(r.dec.decode(&packets[2].0, 0.08));
        later.extend(r.dec.flush());

        assert_eq!(later.iter().map(|f| f.pts).collect::<Vec<_>>(), want, "the software pictures after the one already shown");
        assert_eq!((r.dec.errors(), r.dec.last_error().map(str::to_string)), (want_errors, want_last), "the replay went to the software decoder");
        assert_eq!(r.dec.hardware(), None);
        assert_eq!(r.dec.take_note().as_deref(), Some(NOTE));
        assert_eq!(r.dec.take_note(), None, "the note is given once");
        assert_eq!(r.calls.borrow().len(), 2, "the failed backend is not asked again");
        assert_eq!(r.flushes.get(), 0, "the failed backend is not flushed");
    }

    #[test]
    fn a_failing_flush_hands_over_to_software_with_the_note() {
        let t = track(VideoCodec::H264, vec![]);
        let mut r = rig(&t, vec![], Some(Err("device removed".into())));
        r.dec.decode(&start_coded(&[IDR]), 0.0);

        assert_eq!(r.dec.flush().len(), 0);
        assert_eq!(r.dec.hardware(), None);
        assert_eq!(r.dec.take_note().as_deref(), Some(NOTE));
        assert_eq!(r.dec.take_note(), None);
    }

    #[test]
    fn when_the_software_decoder_cannot_be_made_either_every_lost_packet_is_an_error() {
        // An avcC that announces one SPS of 0x50 bytes and holds two.
        let t = track(VideoCodec::H264, vec![1, 0x64, 0x00, 0x1E, 0xFF, 0xE1, 0x00, 0x50, 0x67, 0x64]);
        let why = make_software_decoder(&t).err().expect("fixture precondition: the software decoder refuses this record");
        let mut r = rig(&t, vec![Err("device removed".into())], None);

        assert_eq!(ids(&r.dec.decode(&length_prefixed(4, &[IDR]), 0.0)), []);
        assert_eq!((r.dec.errors(), r.dec.last_error()), (2, Some(why.as_str())), "the refusal and the packet");
        assert_eq!(ids(&r.dec.decode(&length_prefixed(4, &[SLICE]), 0.04)), []);
        assert_eq!(r.dec.errors(), 3, "and one per packet after it");
        assert_eq!(r.dec.take_note().as_deref(), Some(NOTE));
    }

    #[test]
    fn after_the_hand_over_errors_and_the_last_error_are_the_software_decoders() {
        // IDR slices that name a picture parameter set the stream never sent.
        let bad_idr: &[u8] = &[0x65, 0x88, 0x84, 0x21, 0xA0];
        let packets = [(start_coded(&[bad_idr]), 0.08), (start_coded(&[bad_idr]), 0.12)];
        let t = track(VideoCodec::H264, vec![]);
        let mut software = make_software_decoder(&t).expect("software decoder");
        for (data, pts) in &packets {
            software.decode(data, *pts);
        }
        let (want_errors, want_last) = (software.errors(), software.last_error().map(str::to_string));
        assert!(want_errors >= 2 && want_last.is_some(), "fixture precondition: the software decoder rejects both, got {want_errors} {want_last:?}");

        let mut r = rig(&t, vec![Ok(vec![]), Err("device removed".into())], None);
        r.dec.decode(&start_coded(&[IDR]), 0.0);
        for (data, pts) in &packets {
            r.dec.decode(data, *pts);
        }

        assert_eq!(r.dec.hardware(), None, "fixture precondition: handed over");
        assert_eq!((r.dec.errors(), r.dec.last_error().map(str::to_string)), (want_errors, want_last));
    }

    #[test]
    fn packets_before_the_first_keyframe_are_held_back_and_their_parameter_sets_go_in_front_of_it() {
        let (vps, sps, pps): (&[u8], &[u8], &[u8]) = (&[0x40, 0x01, 0x0C], &[0x42, 0x01, 0x01], &[0x44, 0x01, 0xC1]);
        let (hevc_sei, irap, trail): (&[u8], &[u8], &[u8]) = (&[39 << 1, 0x01, 0x05], &[19 << 1, 0x01, 0xAF], &[1 << 1, 0x01, 0xD0]);
        let aud: &[u8] = &[0x09, 0xF0];
        // (codec, sets packet with one NAL that is not a set, a picture before the keyframe,
        // the keyframe, a picture after it, the sets the keyframe must get)
        let cases: [(VideoCodec, Vec<u8>, &[u8], &[u8], &[u8], Vec<&[u8]>); 2] = [
            (VideoCodec::H264, start_coded(&[aud, SPS_A, PPS_A]), SLICE, IDR, SLICE, vec![SPS_A, PPS_A]),
            (VideoCodec::Hevc, start_coded(&[vps, hevc_sei, sps, pps]), trail, irap, trail, vec![vps, sps, pps]),
        ];
        for (codec, sets, before, key, after, kept) in cases {
            let mut r = rig(&track(codec.clone(), vec![]), vec![], None);
            let held = [r.dec.decode(&sets, 0.0).len(), r.dec.decode(&start_coded(&[before]), 0.02).len()];
            r.dec.decode(&start_coded(&[key]), 0.04);
            r.dec.decode(&start_coded(&[after]), 0.08);

            let mut first = start_coded(&kept);
            first.extend(start_coded(&[key]));
            assert_eq!(held, [0, 0], "{codec:?}: pictures before the first keyframe");
            assert_eq!(*r.calls.borrow(), [(first, 0.04), (start_coded(&[after]), 0.08)], "{codec:?}: what the backend was given");
        }
    }

    #[test]
    fn sets_repeated_in_the_packets_before_the_first_keyframe_go_in_front_of_it_once_each() {
        let mut r = rig(&track(VideoCodec::H264, vec![]), vec![], None);
        let before = [start_coded(&[SPS_A, PPS_A]), start_coded(&[SPS_A, PPS_A, SLICE]), start_coded(&[SPS_B]), start_coded(&[SPS_A, PPS_A])];
        for (n, packet) in before.iter().enumerate() {
            r.dec.decode(packet, 0.01 * n as f64);
        }
        r.dec.decode(&start_coded(&[IDR]), 0.04);
        r.dec.decode(&start_coded(&[IDR]), 0.08);

        let keyframe = start_coded(&[SPS_A, PPS_A, SPS_B, IDR]);
        assert_eq!(*r.calls.borrow(), [(keyframe.clone(), 0.04), (keyframe, 0.08)]);
    }

    #[test]
    fn a_packet_of_parameter_sets_alone_takes_no_picture_time() {
        // As in MPEG-TS: the second group's sets come in a packet of their own, with the time of
        // the keyframe after them. The backend gives the four pictures on flush.
        let flushed: Vec<VideoFrame> = (0..4).map(|n| picture(9.0 + n as f64, 10 * (n as u8 + 1))).collect();
        let mut r = rig(&track(VideoCodec::H264, vec![]), vec![], Some(Ok(flushed)));
        let packets = [(start_coded(&[IDR]), 0.0), (start_coded(&[SLICE]), 0.04), (start_coded(&[SPS_A, PPS_A]), 0.08), (start_coded(&[IDR]), 0.08), (start_coded(&[SLICE]), 0.12)];
        let mut out = Vec::new();
        for (data, pts) in &packets {
            out.extend(r.dec.decode(data, *pts));
        }
        out.extend(r.dec.flush());

        assert_eq!(r.calls.borrow().len(), 5, "every packet reaches the backend");
        assert_eq!(ids(&out), [(0.0, 10), (0.04, 20), (0.08, 30), (0.12, 40)]);
    }

    #[test]
    fn a_packet_of_parameter_sets_alone_stamped_before_the_starting_keyframe_is_handed_over() {
        // 0.9 is more than 1e-4 before the keyframe's 1.0, as a leading picture's time would be.
        let flushed: Vec<VideoFrame> = (0..3).map(|n| picture(9.0 + n as f64, 10 * (n as u8 + 1))).collect();
        let mut r = rig(&track(VideoCodec::H264, vec![]), vec![], Some(Ok(flushed)));
        let sets = start_coded(&[SPS_A, PPS_A]);
        let packets = [(start_coded(&[IDR]), 1.0), (sets.clone(), 0.9), (start_coded(&[SLICE]), 1.08), (start_coded(&[SLICE]), 1.04)];
        let mut out = Vec::new();
        for (data, pts) in &packets {
            out.extend(r.dec.decode(data, *pts));
        }
        out.extend(r.dec.flush());

        let given: Vec<(bool, f64)> = r.calls.borrow().iter().map(|(data, pts)| (*data == sets, *pts)).collect();
        assert_eq!(given, [(false, 1.0), (true, 0.9), (false, 1.08), (false, 1.04)], "(the sets packet, time) handed to the backend");
        assert_eq!(ids(&out), [(1.0, 10), (1.04, 20), (1.08, 30)]);
    }

    #[test]
    fn leading_packets_earlier_than_the_starting_keyframe_are_not_handed_over() {
        let mut r = rig(&track(VideoCodec::H264, vec![]), vec![], None);
        r.dec.decode(&start_coded(&[IDR]), 1.0);
        for pts in [0.92, 0.9998, 0.99995, 1.04] {
            r.dec.decode(&start_coded(&[SLICE]), pts);
        }
        let given: Vec<f64> = r.calls.borrow().iter().map(|(_, pts)| *pts).collect();
        // 0.92 is a leading picture and 0.9998 too (more than 1e-4 early); 0.99995 is the
        // keyframe's own time as rounded by a container.
        assert_eq!(given, [1.0, 0.99995, 1.04]);
    }

    #[test]
    fn a_time_the_backend_claims_never_moves_a_picture_off_the_packet_times() {
        // (what the backend claims for the two pictures it gives after four packets)
        for claimed in [(1.08, 7.0), (7.0, 7.1), (7.0, 1.12), (1.12, 1.0)] {
            let script = vec![Ok(vec![]), Ok(vec![]), Ok(vec![]), Ok(vec![picture(claimed.0, 30), picture(claimed.1, 40)])];
            let mut r = rig(&track(VideoCodec::H264, vec![]), script, None);
            let mut out = Vec::new();
            for (n, pts) in [1.0, 1.12, 1.04, 1.08].into_iter().enumerate() {
                out.extend(r.dec.decode(&start_coded(&[if n == 0 { IDR } else { SLICE }]), pts));
            }
            assert_eq!(ids(&out), [(1.0, 30), (1.04, 40)], "claimed {claimed:?}");
        }
    }

    #[test]
    fn a_picture_when_no_packet_time_is_known_keeps_the_time_the_backend_claims() {
        let mut r = rig(&track(VideoCodec::H264, vec![]), vec![], Some(Ok(vec![picture(7.25, 20)])));
        assert_eq!(ids(&r.dec.flush()), [(7.25, 20)], "a decoder that was never given a packet");
    }

    #[test]
    fn leading_packets_with_display_times_are_left_out_and_their_times_go_to_no_picture() {
        // Matroska-style display times. The starting keyframe shows at 1.0; 0.92 and 0.96 are its
        // group's leading pictures. 1.96 comes after the next keyframe, in a later group, and is
        // decoded. The backend gives every picture on flush, claiming times of its own.
        let packets: [(&[u8], f64); 7] = [(IDR, 1.0), (SLICE, 0.92), (SLICE, 0.96), (SLICE, 1.08), (SLICE, 1.04), (IDR, 2.0), (SLICE, 1.96)];
        let flushed: Vec<VideoFrame> = (0..5).map(|n| picture(9.0 + n as f64, 10 * (n as u8 + 1))).collect();
        let mut r = rig(&track(VideoCodec::H264, vec![]), vec![], Some(Ok(flushed)));
        let mut out = Vec::new();
        for (nal, pts) in packets {
            out.extend(r.dec.decode(&start_coded(&[nal]), pts));
        }
        out.extend(r.dec.flush());

        let given: Vec<f64> = r.calls.borrow().iter().map(|(_, pts)| *pts).collect();
        assert_eq!(given, [1.0, 1.08, 1.04, 2.0, 1.96], "what the backend was given");
        assert_eq!(ids(&out), [(1.0, 10), (1.04, 20), (1.08, 30), (1.96, 40), (2.0, 50)]);
    }

    #[test]
    fn hevc_rasl_pictures_after_the_starting_cra_are_left_out_and_those_of_later_groups_are_not() {
        // NAL types: CRA 21, RASL_N 8, RASL_R 9, RADL_N 6 (decodable, so handed over), TRAIL_R 1.
        // MP4-style decode times, so the leading pictures' times are later than the CRA's.
        let nal = |t: u8, payload: u8| -> Vec<u8> { vec![t << 1, 0x01, payload] };
        let packets: [(u8, f64); 8] = [(21, 1.0), (8, 1.04), (9, 1.08), (6, 1.12), (1, 1.16), (21, 2.0), (8, 2.04), (1, 2.08)];
        let flushed: Vec<VideoFrame> = (0..6).map(|n| picture(9.0 + n as f64, 10 * (n as u8 + 1))).collect();
        let mut r = rig(&track(VideoCodec::Hevc, vec![]), vec![], Some(Ok(flushed)));
        let mut out = Vec::new();
        for (n, (t, pts)) in packets.into_iter().enumerate() {
            out.extend(r.dec.decode(&start_coded(&[&nal(t, n as u8)]), pts));
        }
        out.extend(r.dec.flush());

        let given: Vec<(u8, f64)> = r.calls.borrow().iter().map(|(data, pts)| ((data[4] >> 1) & 0x3f, *pts)).collect();
        assert_eq!(given, [(21, 1.0), (6, 1.12), (1, 1.16), (21, 2.0), (8, 2.04), (1, 2.08)], "(NAL type, time) handed to the backend");
        // Eight times queued; the two earliest are the left-out RASL pictures'.
        assert_eq!(ids(&out), [(1.08, 10), (1.12, 20), (1.16, 30), (2.0, 40), (2.04, 50), (2.08, 60)]);
    }

    #[test]
    fn the_group_is_replayed_up_to_32_mib_of_packets_and_past_that_software_waits_for_a_keyframe() {
        const CAP: usize = 32 << 20;
        let fail = start_coded(&[SLICE]);
        // (bytes in the group up to and with the failed packet, replayed)
        for (total, replayed) in [(CAP, true), (CAP + 1, false)] {
            // The keyframe packet is padded with zero bytes, which end no NAL unit.
            let mut key = start_coded(&[IDR]);
            key.resize(total - fail.len(), 0);
            let t = track(VideoCodec::H264, vec![]);
            let mut software = make_software_decoder(&t).expect("software decoder");
            software.decode(&key, 0.0);
            software.decode(&fail, 0.04);
            software.decode(&start_coded(&[SLICE]), 0.08);
            let replay_errors = software.errors();
            assert!(replay_errors > 0, "fixture precondition: the software decoder reports on the stand-in packets");

            let mut r = rig(&t, vec![Ok(vec![]), Err("device removed".into())], None);
            r.dec.decode(&key, 0.0);
            r.dec.decode(&fail, 0.04);
            r.dec.decode(&start_coded(&[SLICE]), 0.08);

            let want = if replayed { replay_errors } else { 0 };
            assert_eq!(r.dec.errors(), want, "{total} bytes: errors (0 means nothing reached the software decoder)");
            assert_eq!(r.dec.take_note().as_deref(), Some(NOTE), "{total} bytes");
        }
    }

    #[test]
    fn no_hardware_decoder_is_offered_for_other_codecs() {
        for codec in [VideoCodec::Mpeg4, VideoCodec::Unsupported("VP9".into())] {
            assert!(playr::hwdec::open(&track(codec.clone(), vec![])).is_none(), "{codec:?}");
        }
    }
}

/// A backend that is really the software decoder fed with the Annex B packets `GpuDecoder`
/// makes, that hands its pictures out with wrong times, and that fails at packet `fail_at` or,
/// with `fail_flush`, at the flush.
struct FailingSoftware {
    dec: Box<dyn VideoDecoder>,
    fail_at: usize,
    fail_flush: bool,
    packets: usize,
    returned: Rc<RefCell<Vec<f64>>>,
    errors: Rc<Cell<u64>>,
}

impl Backend for FailingSoftware {
    fn decode(&mut self, annexb: &[u8], pts: f64) -> Result<Vec<VideoFrame>, String> {
        if self.packets == self.fail_at {
            return Err("device removed".into());
        }
        self.packets += 1;
        let frames = self.dec.decode(annexb, pts);
        self.errors.set(self.dec.errors());
        self.returned.borrow_mut().extend(frames.iter().map(|f| f.pts));
        Ok(mistimed(frames))
    }

    fn flush(&mut self) -> Result<Vec<VideoFrame>, String> {
        if self.fail_flush {
            return Err("device removed".into());
        }
        Ok(mistimed(self.dec.flush()))
    }

    fn name(&self) -> &'static str {
        "Stand-in GPU"
    }
}

/// The pictures with times no packet has, as a backend that cannot be trusted with them.
fn mistimed(mut frames: Vec<VideoFrame>) -> Vec<VideoFrame> {
    for f in &mut frames {
        f.pts += 100.0;
    }
    frames
}

fn micros(pts: f64) -> i64 {
    (pts * 1e6).round() as i64
}

mod failing_mid_stream_on_real_files {
    use super::*;

    /// The backend fails at packet `fail_at` (`None`: at the final flush). The pictures come out
    /// as: those the backend gave before it failed, then the software decoder's pictures of the
    /// whole group the failure fell in, from that group's keyframe on, less those already
    /// given, then the rest of the file: each picture once, in order, identical to FFmpeg's.
    /// Pictures of an earlier group that the backend still held when it failed are not
    /// replayed; with the threaded stand-in there may be some, so the expectation starts at the
    /// group's keyframe. `key_shown` is when that keyframe shows (`None`: at its packet time);
    /// the replay shows nothing earlier, so an open GOP's leading pictures are left out.
    /// Returns the time (us) of the backend's last picture.
    fn check(file: &str, fail_at: Option<usize>, failed_packet_is_key: bool, key_shown: Option<f64>, bad: &mut Vec<String>) -> i64 {
        check_with(file, (0, Vec::new()), fail_at, failed_packet_is_key, key_shown, bad)
    }

    /// `check` with more packets, each (time, data), put in before packet `insert.0`.
    fn check_with(
        file: &str,
        insert: (usize, Vec<(f64, Vec<u8>)>),
        fail_at: Option<usize>,
        failed_packet_is_key: bool,
        key_shown: Option<f64>,
        bad: &mut Vec<String>,
    ) -> i64 {
        let mut d = demux_file(file);
        let (at, packets) = insert;
        for (n, (pts, data)) in packets.into_iter().enumerate() {
            d.video.insert(at + n, (pts, data.into_boxed_slice()));
        }
        let t = d.info.video.clone().expect("video track");
        let keys: Vec<usize> = (0..d.video.len()).filter(|&n| is_keyframe(&t, &d.video[n].1)).collect();
        let failing = fail_at.unwrap_or(d.video.len() - 1);
        assert_eq!(keys.contains(&failing), failed_packet_is_key, "{file}: fixture precondition on packet {failing}, keyframes {keys:?}");
        let group = *keys.iter().rev().find(|&&n| n <= failing).expect("a keyframe before the failure");
        assert!(failed_packet_is_key || group + 1 < failing, "{file}: fixture precondition: packets to replay from {group} to {failing}");

        let in_band = VideoTrack { extra: Vec::new(), ..t.clone() };
        let returned = Rc::new(RefCell::new(Vec::new()));
        let errors = Rc::new(Cell::new(0));
        let backend = FailingSoftware {
            dec: make_software_decoder(&in_band).expect("software decoder"),
            fail_at: fail_at.unwrap_or(usize::MAX),
            fail_flush: fail_at.is_none(),
            packets: 0,
            returned: returned.clone(),
            errors: errors.clone(),
        };
        let mut dec = GpuDecoder::with_backend(&t, Box::new(backend));
        let mut frames = Vec::new();
        let mut notes = Vec::new();
        for (pts, data) in &d.video {
            frames.extend(dec.decode(data, *pts));
            notes.extend(dec.take_note());
        }
        frames.extend(dec.flush());
        notes.extend(dec.take_note());

        let reference = read_framecrc(file);
        let from = micros(key_shown.unwrap_or(d.video[group].0));
        // The threaded software decoder may still hold every picture when the failure comes, so
        // the backend may have given none.
        let given: Vec<i64> = returned.borrow().iter().map(|&p| micros(p)).collect();
        let last_given = given.last().copied().unwrap_or(i64::MIN);
        let got: Vec<i64> = frames.iter().map(|f| micros(f.pts)).collect();
        expect!(bad, got.windows(2).all(|w| w[0] < w[1]), "{file}, failing at {fail_at:?}: a picture twice or out of order: {got:?}");
        expect!(bad, got.starts_with(&given), "{file}, failing at {fail_at:?}: the backend's pictures {given:?} are not first in {got:?}");
        let after: Vec<i64> = got.iter().copied().filter(|&p| p > last_given).collect();
        let required: Vec<i64> = reference.iter().map(|(p, _)| micros(*p)).filter(|&p| p >= from && p > last_given).collect();
        let missing: Vec<i64> = required.iter().copied().filter(|p| !after.contains(p)).collect();
        expect!(bad, missing.is_empty(), "{file}, failing at {fail_at:?}: pictures (us) missing from the replay on: {missing:?}\n got {got:?}");
        let early: Vec<i64> = after.iter().copied().filter(|&p| p < from).collect();
        expect!(bad, early.is_empty(), "{file}, failing at {fail_at:?}: the replay showed pictures (us) from before its keyframe: {early:?}");
        for f in &frames {
            let crc = reference.iter().find(|(p, _)| micros(*p) == micros(f.pts)).map(|(_, c)| *c);
            expect!(bad, crc == Some(adler32_ffmpeg(&packed_yuv(f))), "{file}: picture at {:.2} differs from FFmpeg's", f.pts);
        }
        expect!(bad, notes == [NOTE], "{file}: notes {notes:?}");
        expect!(bad, dec.hardware().is_none(), "{file}: hardware {:?} after the failure", dec.hardware());
        expect!(bad, (errors.get(), dec.errors()) == (0, 0), "{file}: errors (backend, decoder) {:?}", (errors.get(), dec.errors()));
        last_given
    }

    #[test]
    fn h264_failing_inside_a_group_replays_that_group_from_its_keyframe() {
        // An IDR every fourth picture, with B-frames: packet 42 is the third of the group at 40.
        let mut bad = Vec::new();
        check("h264_gop4_aac.mp4", Some(42), false, None, &mut bad);
        finish(bad);
    }

    #[test]
    fn h264_failing_inside_a_long_open_gop_group_replays_it_from_its_recovery_point_without_its_leading_pictures() {
        // Recovery points at packets 25, 48 and 73. Packet 48 shows at 2.00; packets 49 and 50,
        // its leading pictures, show at 1.92 and 1.96 (ffprobe -show_entries packet=pts_time).
        // Failing at 51 the backend has not shown them yet; at 60, deeper in, it may have.
        let mut bad = Vec::new();
        let last_given = check("h264_opengop_aac.mp4", Some(51), false, Some(2.0), &mut bad);
        assert!(last_given < micros(1.92), "fixture precondition: the backend showed up to {last_given} us before failing at 51");
        check("h264_opengop_aac.mp4", Some(60), false, Some(2.0), &mut bad);
        finish(bad);
    }

    #[test]
    fn a_packet_of_parameter_sets_alone_in_the_replayed_group_does_not_let_a_leading_picture_through() {
        // The file's own SPS and PPS in a packet of their own straight after the recovery point
        // at 48, with its time (1.92, the earliest of the group). Counted as a picture, it would
        // put the cut for the two leading pictures at 1.92, and 1.96 would be shown.
        let t = demux_file("h264_opengop_aac.mp4").info.video.expect("video track");
        let d = demux_file("h264_opengop_aac.mp4");
        let length_size = playr::vdec::nal_length_size(&t).expect("fixture precondition: avcC track");
        let sets = length_prefixed(length_size, &avcc_parameter_sets(&t.extra));
        let mut bad = Vec::new();
        let last_given = check_with("h264_opengop_aac.mp4", (49, vec![(d.video[48].0, sets)]), Some(52), false, Some(2.0), &mut bad);
        assert!(last_given < micros(1.92), "fixture precondition: the backend showed up to {last_given} us before failing");
        finish(bad);
    }

    #[test]
    fn packets_of_parameter_sets_alone_stamped_before_the_keyframe_cost_the_replay_no_picture() {
        // h264_gop4 has an IDR picture every fourth packet and no leading pictures. Behind the
        // one at 40, SPS-and-PPS packets 0.02 s earlier than it; the backend fails on the
        // picture after them, so the replay holds two pictures: one or three such packets are
        // fewer or more than those.
        let file = "h264_gop4_aac.mp4";
        let d = demux_file(file);
        let t = d.info.video.clone().expect("video track");
        assert!(is_keyframe(&t, &d.video[40].1), "fixture precondition: packet 40 is a keyframe");
        let length_size = playr::vdec::nal_length_size(&t).expect("fixture precondition: avcC track");
        let sets = length_prefixed(length_size, &avcc_parameter_sets(&t.extra));
        let early = d.video[40].0 - 0.02;
        let mut bad = Vec::new();
        for count in [1, 3] {
            let last_given = check_with(file, (41, vec![(early, sets.clone()); count]), Some(41 + count), false, None, &mut bad);
            assert!(last_given < micros(d.video[40].0), "fixture precondition: with {count}, the backend showed up to {last_given} us before failing");
        }
        finish(bad);
    }

    #[test]
    fn h264_failing_on_a_keyframe_decodes_that_keyframe_in_software() {
        let mut bad = Vec::new();
        check("h264_gop4_aac.mp4", Some(48), true, None, &mut bad);
        finish(bad);
    }

    #[test]
    fn h264_failing_at_the_final_flush_replays_the_last_group() {
        let mut bad = Vec::new();
        check("h264_gop4_aac.mp4", None, false, None, &mut bad);
        finish(bad);
    }

    #[test]
    fn hevc_failing_on_an_intra_stream_resumes_at_the_failed_picture() {
        let mut bad = Vec::new();
        check("hevc_intra_aac.mp4", Some(37), true, None, &mut bad);
        finish(bad);
    }
}

/// h264_opengop_aac.mp4 as a player feeds it after a seek, to a backend that holds four
/// pictures back for reordering and gives them with times of its own. Its pictures' POC lsb is 6 bits and counts by 2, so
/// it wraps every 32 pictures (at packets 30 and 61); the keyframes' lsb are 0 (packet 0, the
/// IDR), 50 (25), 36 (48) and 22 (73) (ffmpeg -bsf:v trace_headers).
mod leading_pictures_of_a_real_open_gop {
    use super::*;

    /// Feeds packets `from..` and returns (the packets handed to the backend, the times of the
    /// pictures that came out).
    fn feed(from: usize, pictures: usize) -> (Vec<usize>, Vec<i64>) {
        let d = demux_file("h264_opengop_aac.mp4");
        let t = d.info.video.clone().expect("video track");
        const HELD: usize = 4;
        let mut made = (0..pictures).map(|n| picture(50.0 + n as f64, (n % 200) as u8));
        let script: Vec<Result<Vec<VideoFrame>, String>> =
            (0..pictures).map(|n| Ok(if n < HELD { vec![] } else { made.next().into_iter().collect() })).collect();
        let mut r = rig(&t, script, Some(Ok(made.collect())));
        let mut out = Vec::new();
        for (pts, data) in &d.video[from..] {
            out.extend(r.dec.decode(data, *pts));
        }
        out.extend(r.dec.flush());
        let calls = r.calls.borrow();
        let handed: Vec<usize> = calls
            .iter()
            .map(|(_, pts)| from + d.video[from..].iter().position(|(p, _)| p == pts).expect("a packet's time"))
            .collect();
        (handed, out.iter().map(|f| micros(f.pts)).collect())
    }

    #[test]
    fn only_the_starting_groups_leading_pictures_are_left_out_and_the_rest_get_ffmpegs_times() {
        let d = demux_file("h264_opengop_aac.mp4");
        let t = d.info.video.clone().expect("video track");
        let keys: Vec<usize> = (0..d.video.len()).filter(|&n| is_keyframe(&t, &d.video[n].1)).collect();
        assert_eq!((keys, d.video.len()), (vec![0, 25, 48, 73], 100), "fixture precondition: keyframes and packets");
        let reference = read_framecrc("h264_opengop_aac.mp4");

        // (seek to, the packets left out, when the keyframe shows)
        let cases: [(usize, &[usize], f64); 4] = [
            (0, &[], 0.0),
            (25, &[], 1.0),
            (48, &[49, 50], 2.0),
            (73, &[74, 75], 3.0),
        ];
        let mut bad = Vec::new();
        for (from, left_out, shown) in cases {
            let want_handed: Vec<usize> = (from..100).filter(|n| !left_out.contains(n)).collect();
            let want_times: Vec<i64> = reference.iter().map(|(p, _)| micros(*p)).filter(|&p| p >= micros(shown)).collect();
            let (handed, times) = feed(from, want_handed.len());
            expect!(bad, handed == want_handed, "from {from}: packets handed over\n got {handed:?}\nwant {want_handed:?}");
            expect!(bad, times == want_times, "from {from}: picture times (us)\n got {times:?}\nwant {want_times:?}");
        }
        finish(bad);
    }

    #[test]
    fn after_an_idr_a_picture_whose_order_count_reads_lower_is_not_left_out() {
        // Packet 31 (lsb 62, a reference picture) straight after the IDR (lsb 0): 62 is more than
        // half the lsb range above 0, so its order count reads as -2, below the IDR's.
        let d = demux_file("h264_opengop_aac.mp4");
        let t = d.info.video.clone().expect("video track");
        let mut r = rig(&t, vec![], None);
        for n in [0, 31, 32] {
            r.dec.decode(&d.video[n].1, d.video[n].0);
        }
        let given: Vec<f64> = r.calls.borrow().iter().map(|(_, pts)| *pts).collect();
        assert_eq!(given, [d.video[0].0, d.video[31].0, d.video[32].0]);
    }
}

/// Hand-built H.264 streams, written field by field from the syntax tables of the spec
/// (7.3.2.1.1 SPS, 7.3.2.2 PPS, 7.3.3 slice header), that start at a recovery point. Which
/// pictures are leading follows from the picture order count (8.2.1.1), worked out by hand in
/// each row.
mod h264_slice_headers {
    use super::*;

    /// u(n), ue(v) and se(v) of 7.2, most significant bit first.
    #[derive(Default)]
    struct Bits {
        bytes: Vec<u8>,
        len: usize,
    }

    impl Bits {
        fn bit(&mut self, one: bool) {
            if self.len % 8 == 0 {
                self.bytes.push(0);
            }
            if one {
                *self.bytes.last_mut().expect("a byte") |= 0x80 >> (self.len % 8);
            }
            self.len += 1;
        }

        fn u(&mut self, n: u32, value: u64) {
            for i in (0..n).rev() {
                self.bit((value >> i) & 1 == 1);
            }
        }

        fn ue(&mut self, value: u64) {
            let coded = value + 1;
            let len = 64 - coded.leading_zeros();
            self.u(len - 1, 0);
            self.u(len, coded);
        }

        fn se(&mut self, value: i64) {
            self.ue(if value > 0 { 2 * value as u64 - 1 } else { (-2 * value) as u64 });
        }

        /// rbsp_trailing_bits (7.3.2.11), emulation prevention (7.4.1) and the NAL header.
        fn nal(mut self, header: u8) -> Vec<u8> {
            self.bit(true);
            while self.len % 8 != 0 {
                self.bit(false);
            }
            let mut out = vec![header];
            let mut zeros = 0;
            for b in self.bytes {
                if zeros >= 2 && b <= 3 {
                    out.push(3);
                    zeros = 0;
                }
                out.push(b);
                zeros = if b == 0 { zeros + 1 } else { 0 };
            }
            out
        }
    }

    #[derive(Clone)]
    enum Poc {
        Lsb(u32),
        Type1(Vec<i64>),
        Type2,
    }

    #[derive(Clone)]
    struct Sps {
        profile: u64,
        /// For the High profiles: chroma_format_idc, separate_colour_plane_flag, and the scaling
        /// lists present, as (index, delta_scale values).
        high: Option<(u64, bool, Option<Vec<(usize, Vec<i64>)>>)>,
        frame_num_bits: u32,
        poc: Poc,
        frames_only: bool,
    }

    fn sps(s: &Sps) -> Vec<u8> {
        let mut b = Bits::default();
        b.u(8, s.profile);
        b.u(8, 0); // constraint_set flags, reserved_zero_2bits
        b.u(8, 30); // level_idc
        b.ue(0); // seq_parameter_set_id
        if let Some((chroma, separate, scaling)) = &s.high {
            b.ue(*chroma);
            if *chroma == 3 {
                b.u(1, *separate as u64);
            }
            b.ue(0); // bit_depth_luma_minus8
            b.ue(0); // bit_depth_chroma_minus8
            b.u(1, 0); // qpprime_y_zero_transform_bypass_flag
            b.u(1, scaling.is_some() as u64);
            if let Some(lists) = scaling {
                for i in 0..if *chroma != 3 { 8 } else { 12 } {
                    let list = lists.iter().find(|(at, _)| *at == i);
                    b.u(1, list.is_some() as u64);
                    if let Some((_, deltas)) = list {
                        // scaling_list() of 7.3.2.1.1.1: a delta is coded while nextScale is not 0.
                        let (mut last, mut next) = (8i64, 8i64);
                        for j in 0..if i < 6 { 16 } else { 64 } {
                            if next != 0 {
                                let delta = deltas[j];
                                b.se(delta);
                                next = (last + delta + 256) % 256;
                            }
                            last = if next == 0 { last } else { next };
                        }
                    }
                }
            }
        }
        b.ue((s.frame_num_bits - 4) as u64);
        match &s.poc {
            Poc::Lsb(bits) => {
                b.ue(0);
                b.ue((bits - 4) as u64);
            }
            Poc::Type1(offsets) => {
                b.ue(1);
                b.u(1, 0); // delta_pic_order_always_zero_flag
                b.se(-2); // offset_for_non_ref_pic
                b.se(1); // offset_for_top_to_bottom_field
                b.ue(offsets.len() as u64);
                for o in offsets {
                    b.se(*o);
                }
            }
            Poc::Type2 => b.ue(2),
        }
        b.ue(2); // max_num_ref_frames
        b.u(1, 0); // gaps_in_frame_num_value_allowed_flag
        b.ue(19); // pic_width_in_mbs_minus1
        b.ue(14); // pic_height_in_map_units_minus1
        b.u(1, s.frames_only as u64);
        if !s.frames_only {
            b.u(1, 0); // mb_adaptive_frame_field_flag
        }
        b.u(1, 1); // direct_8x8_inference_flag
        b.u(1, 0); // frame_cropping_flag
        b.u(1, 0); // vui_parameters_present_flag
        b.nal(0x67)
    }

    fn pps() -> Vec<u8> {
        let mut b = Bits::default();
        b.ue(0); // pic_parameter_set_id
        b.ue(0); // seq_parameter_set_id
        b.u(1, 0); // entropy_coding_mode_flag
        b.u(1, 0); // bottom_field_pic_order_in_frame_present_flag
        b.ue(0); // num_slice_groups_minus1
        b.ue(0); // num_ref_idx_l0_default_active_minus1
        b.ue(0); // num_ref_idx_l1_default_active_minus1
        b.u(1, 0); // weighted_pred_flag
        b.u(2, 0); // weighted_bipred_idc
        b.se(0); // pic_init_qp_minus26
        b.se(0); // pic_init_qs_minus26
        b.se(0); // chroma_qp_index_offset
        b.u(1, 1); // deblocking_filter_control_present_flag
        b.u(1, 0); // constrained_intra_pred_flag
        b.u(1, 0); // redundant_pic_cnt_present_flag
        b.nal(0x68)
    }

    /// A recovery point SEI (D.1.8): payloadType 6, payloadSize 1, recovery_frame_cnt 0, three
    /// flags 0, changing_slice_group_idc 0, then the payload and RBSP alignment bits.
    const RECOVERY_POINT: &[u8] = &[0x06, 0x06, 0x01, 0x84, 0x80];

    /// How a row's slices are laid out beyond what the SPS says.
    #[derive(Clone, Copy)]
    struct Layout {
        colour_plane: Option<u64>,
        /// `None`: a frame; `Some(bottom)`: a field.
        field: Option<bool>,
    }

    const FRAME: Layout = Layout { colour_plane: None, field: None };

    /// A slice header up to pic_order_cnt_lsb, then a few bytes standing in for the rest. Where
    /// the SPS codes no lsb (types 1 and 2) the `lsb` bits are written anyway, as slice data a
    /// reader must not take for one.
    fn slice(s: &Sps, layout: Layout, idr: bool, ref_idc: u8, frame_num: u64, lsb: u64) -> Vec<u8> {
        let mut b = Bits::default();
        b.ue(0); // first_mb_in_slice
        b.ue(if idr { 7 } else { 5 }); // slice_type: I or P
        b.ue(0); // pic_parameter_set_id
        if let Some(plane) = layout.colour_plane {
            b.u(2, plane);
        }
        b.u(s.frame_num_bits, frame_num % (1 << s.frame_num_bits));
        if !s.frames_only {
            b.u(1, layout.field.is_some() as u64);
            if let Some(bottom) = layout.field {
                b.u(1, bottom as u64);
            }
        }
        if idr {
            b.ue(3); // idr_pic_id
        }
        match s.poc {
            Poc::Lsb(bits) => b.u(bits, lsb),
            _ => b.u(6, lsb),
        }
        b.u(16, 0xA5C3);
        b.nal((ref_idc << 5) | (if idr { 5 } else { 1 }))
    }

    const HIGH: Sps = Sps { profile: 100, high: Some((1, false, None)), frame_num_bits: 4, poc: Poc::Lsb(6), frames_only: true };

    struct Row {
        what: &'static str,
        sps: Sps,
        layout: Layout,
        idr_key: bool,
        key_lsb: u64,
        /// (pic_order_cnt_lsb, nal_ref_idc) of the pictures after the keyframe, in decode order.
        pictures: &'static [(u64, u8)],
        /// Which of them are leading pictures.
        leading: &'static [usize],
    }

    /// The keyframe at 0.0, picture n at 0.04 (n + 1): MP4-style decode times, so only the
    /// order count tells the leading pictures. (times handed to the backend, picture times), in us.
    fn run(row: &Row) -> (Vec<i64>, Vec<i64>) {
        let s = &row.sps;
        let mut key = start_coded(&[&sps(s), &pps()]);
        if !row.idr_key {
            key.extend(start_coded(&[RECOVERY_POINT]));
        }
        key.extend(start_coded(&[&slice(s, row.layout, row.idr_key, 3, 0, row.key_lsb)]));
        let handed = 1 + row.pictures.len() - row.leading.len();
        let flushed: Vec<VideoFrame> = (0..handed).map(|n| picture(50.0 + n as f64, 10 + n as u8)).collect();
        let mut r = rig(&track(VideoCodec::H264, vec![]), vec![], Some(Ok(flushed)));
        r.dec.decode(&key, 0.0);
        for (n, &(lsb, ref_idc)) in row.pictures.iter().enumerate() {
            r.dec.decode(&start_coded(&[&slice(s, row.layout, false, ref_idc, n as u64 + 1, lsb)]), 0.04 * (n + 1) as f64);
        }
        let out = r.dec.flush();
        let given = r.calls.borrow().iter().map(|(_, pts)| micros(*pts)).collect();
        (given, out.iter().map(|f| micros(f.pts)).collect())
    }

    /// Key lsb 2 (reference). 62 (reference) is more than half the range above 2: msb -64,
    /// order count -2, leading. 60 (non-reference) follows 62: msb -64, -4, leading. 6
    /// (reference) is more than half below 62: msb back to 0, 6, not leading; 4 likewise.
    const DOWN: &[(u64, u8)] = &[(62, 2), (60, 0), (6, 2), (4, 0)];

    #[test]
    fn leading_pictures_are_found_from_the_order_count_whatever_the_header_layout() {
        let high_scaling = |lists: Vec<(usize, Vec<i64>)>| Sps { high: Some((1, false, Some(lists))), ..HIGH };
        // List 0: 8+4=12, 12+4=16, 16-16=0, so nextScale is 0 and no more deltas follow. List 1:
        // sixteen zero deltas. List 6: 64 zero deltas.
        let scaling = vec![(0, vec![4, 4, -16]), (1, vec![0; 16]), (6, vec![0; 64])];
        let rows = [
            Row { what: "msb going down below the keyframe", sps: HIGH, layout: FRAME, idr_key: false, key_lsb: 2, pictures: DOWN, leading: &[0, 1] },
            Row {
                // Key 50. 46 and 48 are below it. 58, 54 not. 2 (reference) is more than half
                // below 58: msb 64, 66, not leading. 62 (non-reference) then is more than half
                // above 2: msb 0, 62, not leading.
                what: "msb going up past the wrap",
                sps: HIGH,
                layout: FRAME,
                idr_key: false,
                key_lsb: 50,
                pictures: &[(46, 2), (48, 0), (58, 2), (54, 0), (2, 2), (62, 0)],
                leading: &[0, 1],
            },
            Row {
                // Key 2. 62 (non-reference): -2, leading, and not the base for what follows. 34
                // is exactly half above the base 2: msb stays 0, 34, not leading (from 62 it
                // would read as -30). 50 (reference): 50. 0 (non-reference) is more than half
                // below 50: msb 64, 64, not leading (from the keyframe's 2 it would read as 0).
                what: "only reference pictures move the base",
                sps: HIGH,
                layout: FRAME,
                idr_key: false,
                key_lsb: 2,
                pictures: &[(62, 0), (34, 2), (50, 2), (0, 0)],
                leading: &[0],
            },
            Row {
                // 8.2.1.1: msb goes up when prevLsb - lsb >= 32, down only when lsb - prevLsb > 32.
                // Key 60. 56 (non-reference): 56, leading. 28 is exactly 32 below the base 60:
                // msb 64, 92, not leading. 20: 84. 52 (non-reference) is exactly 32 above the
                // base 20: msb stays 64, 116, not leading (with the msb back at 0 it would be
                // 52, below 60).
                what: "exactly half the range down, then up",
                sps: HIGH,
                layout: FRAME,
                idr_key: false,
                key_lsb: 60,
                pictures: &[(56, 0), (28, 2), (20, 2), (52, 0)],
                leading: &[0],
            },
            Row { what: "Baseline SPS (66)", sps: Sps { profile: 66, high: None, ..HIGH }, layout: FRAME, idr_key: false, key_lsb: 2, pictures: DOWN, leading: &[0, 1] },
            Row { what: "Main SPS (77)", sps: Sps { profile: 77, high: None, ..HIGH }, layout: FRAME, idr_key: false, key_lsb: 2, pictures: DOWN, leading: &[0, 1] },
            Row { what: "High SPS with scaling lists", sps: high_scaling(scaling), layout: FRAME, idr_key: false, key_lsb: 2, pictures: DOWN, leading: &[0, 1] },
            Row {
                what: "High 4:4:4 (244), separate colour planes, 12 scaling lists",
                sps: Sps { profile: 244, high: Some((3, true, Some(vec![(0, vec![4, 4, -16]), (10, vec![-8])]))), frame_num_bits: 5, ..HIGH },
                layout: Layout { colour_plane: Some(2), field: None },
                idr_key: false,
                key_lsb: 2,
                pictures: DOWN,
                leading: &[0, 1],
            },
            Row {
                what: "frame_mbs_only 0, frame pictures",
                sps: Sps { frames_only: false, ..HIGH },
                layout: FRAME,
                idr_key: false,
                key_lsb: 2,
                pictures: DOWN,
                leading: &[0, 1],
            },
            Row {
                what: "frame_mbs_only 0, bottom fields",
                sps: Sps { frames_only: false, ..HIGH },
                layout: Layout { colour_plane: None, field: Some(true) },
                idr_key: false,
                key_lsb: 2,
                pictures: DOWN,
                leading: &[0, 1],
            },
            Row { what: "lsb of 8 bits, frame_num of 7", sps: Sps { poc: Poc::Lsb(8), frame_num_bits: 7, ..HIGH }, layout: FRAME, idr_key: false, key_lsb: 2, pictures: &[(254, 2), (250, 0), (6, 2)], leading: &[0, 1] },
            Row { what: "POC type 1", sps: Sps { poc: Poc::Type1(vec![3, -1, 2]), ..HIGH }, layout: FRAME, idr_key: false, key_lsb: 2, pictures: DOWN, leading: &[] },
            Row { what: "POC type 2", sps: Sps { poc: Poc::Type2, ..HIGH }, layout: FRAME, idr_key: false, key_lsb: 2, pictures: DOWN, leading: &[] },
            Row { what: "an IDR keyframe", sps: HIGH, layout: FRAME, idr_key: true, key_lsb: 2, pictures: DOWN, leading: &[] },
        ];

        let mut bad = Vec::new();
        for row in &rows {
            let times: Vec<i64> = (0..=row.pictures.len()).map(|n| micros(0.04 * n as f64)).collect();
            let want_given: Vec<i64> = (0..=row.pictures.len()).filter(|&n| n == 0 || !row.leading.contains(&(n - 1))).map(|n| times[n]).collect();
            // Each left-out picture drops the earliest time queued.
            let want_pictures: Vec<i64> = times[row.leading.len()..].to_vec();
            let (given, pictures) = run(row);
            expect!(bad, given == want_given, "{}: times handed to the backend {given:?}, want {want_given:?}", row.what);
            expect!(bad, pictures == want_pictures, "{}: picture times {pictures:?}, want {want_pictures:?}", row.what);
        }
        finish(bad);
    }
}
