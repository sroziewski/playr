//! Video decoding on the graphics card: Media Foundation with Direct3D 11 (DXVA) on Windows,
//! Vulkan Video on Linux when built with the `hw-linux` feature.
//!
//! A [`GpuDecoder`] hands its packets to such a [`Backend`] and, the moment the backend fails,
//! carries on with the software decoder from the backend's latest keyframe, so a driver that
//! gives up part way through costs a moment, not the rest of the video. Set `PLAYR_HWDEC=0` to
//! decode on the processor only.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::media::{VideoCodec, VideoFrame, VideoTrack};
use crate::vdec::{self, VideoDecoder};

/// A hardware decoder. Packets arrive as Annex B (start codes) with the parameter sets in band.
pub trait Backend {
    /// Decodes one access unit; returns the pictures that became displayable, in display order.
    /// `Err` means the backend cannot go on.
    fn decode(&mut self, annexb: &[u8], pts: f64) -> Result<Vec<VideoFrame>, String>;
    /// The pictures still held back for reordering, at the end of the media.
    fn flush(&mut self) -> Result<Vec<VideoFrame>, String>;
    /// "Media Foundation (Direct3D 11)", "Vulkan Video".
    fn name(&self) -> &'static str;
}

/// Whether the user has switched hardware decoding off with `PLAYR_HWDEC=0` (or `off`, `no`,
/// `false`).
pub fn disabled() -> bool {
    std::env::var("PLAYR_HWDEC").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "no" | "false"))
}

/// A hardware decoder for `track`, or `None` when there is none for it on this machine (or it is
/// switched off): the caller then decodes in software.
pub fn open(track: &VideoTrack) -> Option<Box<dyn VideoDecoder>> {
    if disabled() || !matches!(track.codec, VideoCodec::H264 | VideoCodec::Hevc) {
        return None;
    }
    if !eight_bit_420(track) {
        return None;
    }
    let backend = open_backend(track).ok()?;
    Some(Box::new(GpuDecoder::with_backend(track, backend)))
}

/// Whether the track's record promises 8-bit 4:2:0 pictures, the only kind the backends hand
/// back (NV12). Known up front, a 10-bit or 4:2:2 stream goes straight to the software decoder
/// instead of opening on the graphics card and failing at its first picture. Without a record
/// (sets in band) nothing is known, and such a stream falls back when its first picture comes.
pub fn eight_bit_420(track: &VideoTrack) -> bool {
    let x = &track.extra;
    match track.codec {
        // avcC byte 1 is profile_idc: Baseline, Main, Extended and High are 8-bit 4:2:0; High 10,
        // 4:2:2 and 4:4:4 are not.
        VideoCodec::H264 if vdec::nal_length_size(track).is_some() => matches!(x.get(1), Some(66 | 77 | 88 | 100)),
        // hvcC bytes 16-18: chroma_format_idc, then the luma and chroma bit depths minus 8.
        VideoCodec::Hevc if vdec::nal_length_size(track).is_some() => {
            matches!((x.get(16).map(|b| b & 3), x.get(17).map(|b| b & 7), x.get(18).map(|b| b & 7)), (Some(1), Some(0), Some(0)))
        }
        _ => true,
    }
}

#[cfg(windows)]
fn open_backend(track: &VideoTrack) -> Result<Box<dyn Backend>, String> {
    crate::hwdec_mf::open(track)
}

#[cfg(all(target_os = "linux", feature = "hw-linux"))]
fn open_backend(track: &VideoTrack) -> Result<Box<dyn Backend>, String> {
    crate::hwdec_vk::open(track)
}

#[cfg(not(any(windows, all(target_os = "linux", feature = "hw-linux"))))]
fn open_backend(_: &VideoTrack) -> Result<Box<dyn Backend>, String> {
    Err("no hardware decoder in this build".into())
}

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// The track's parameter sets (SPS and PPS; for HEVC also the VPS) from its configuration
/// record, each behind a start code. Empty when the stream carries them in band.
pub fn annexb_parameter_sets(track: &VideoTrack) -> Vec<u8> {
    let nals: Vec<&[u8]> = match track.codec {
        VideoCodec::H264 if vdec::nal_length_size(track).is_some() => avcc_parameter_sets(&track.extra),
        VideoCodec::Hevc => vdec::hvcc_parameter_sets(&track.extra),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(nal);
    }
    out
}

/// The SPS and PPS NAL units of an `avcC` record as stored, emulation prevention bytes
/// included: byte 5 counts the SPS (low 5 bits), each a 16-bit length and the unit, then one
/// byte counts the PPS, laid out the same way. A record cut short yields the units before the cut.
pub fn avcc_parameter_sets(extra: &[u8]) -> Vec<&[u8]> {
    /// Reads `count` length-prefixed units from `at` on; `false` when the record ends early.
    fn units<'a>(extra: &'a [u8], count: usize, at: &mut usize, out: &mut Vec<&'a [u8]>) -> bool {
        for _ in 0..count {
            let Some(len) = extra.get(*at..*at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize) else { return false };
            let Some(unit) = extra.get(*at + 2..*at + 2 + len) else { return false };
            out.push(unit);
            *at += 2 + len;
        }
        true
    }
    let mut out = Vec::new();
    let mut at = 6;
    let Some(&sps) = extra.get(5) else { return out };
    if !units(extra, (sps & 0x1f) as usize, &mut at, &mut out) {
        return out;
    }
    let Some(&pps) = extra.get(at) else { return out };
    at += 1;
    units(extra, pps as usize, &mut at, &mut out);
    out
}

/// One packet as Annex B: length-prefixed NAL units get start codes; a packet that already has
/// them is kept. A keyframe is preceded by the parameter sets, so that decoding can begin at
/// any keyframe, which is where the player starts after a seek.
pub fn to_annexb(data: &[u8], length_size: Option<usize>, keyframe: bool, parameter_sets: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + parameter_sets.len() + 16);
    if keyframe {
        out.extend_from_slice(parameter_sets);
    }
    match length_size {
        Some(n) => {
            for nal in vdec::avcc_nals(data, n) {
                out.extend_from_slice(&START_CODE);
                out.extend_from_slice(nal);
            }
        }
        None => out.extend_from_slice(data),
    }
    out
}

/// A hardware decoder that falls back to the software one.
pub struct GpuDecoder {
    track: VideoTrack,
    backend: Option<Box<dyn Backend>>,
    software: Option<Box<dyn VideoDecoder>>,
    length_size: Option<usize>,
    parameter_sets: Vec<u8>,
    /// The packets' timestamps, handed out again in display order. Media Foundation stamps a
    /// reordered (B-frame) picture with the time of the packet that happened to complete it, so
    /// a backend's own picture times are not trusted.
    pts: Times,
    /// The time of the keyframe the backend started at. The leading pictures of its group (see
    /// [`Leading`]) are not handed to the backend, and each one's time goes to the picture it
    /// would have been rather than to the next one shown; nothing shows them anyway, as they
    /// are before the seek.
    start: Option<f64>,
    /// Still in the group of the keyframe the backend started at.
    first_group: bool,
    leading: Leading,
    /// The packets from the backend's latest keyframe on, as they came. When the backend fails,
    /// the software decoder decodes them again, so that the pictures up to the next keyframe
    /// are not lost: Vulkan Video, for one, refuses to start at an open GOP's recovery point,
    /// where a seek lands. `None` before the first keyframe and once they outgrow `REPLAY_CAP`.
    since_key: Option<Vec<Remembered>>,
    since_key_bytes: usize,
    /// The time of the latest picture handed out, so that a replay does not show one twice.
    shown: Option<f64>,
    /// The software decoder took over and waits for a keyframe to start at.
    waiting_key: bool,
    errors: u64,
    last_error: Option<String>,
    note: Option<String>,
}

impl GpuDecoder {
    /// Wraps an already opened backend (tests use this with a stand-in backend).
    pub fn with_backend(track: &VideoTrack, backend: Box<dyn Backend>) -> Self {
        Self {
            track: track.clone(),
            backend: Some(backend),
            software: None,
            length_size: vdec::nal_length_size(track),
            parameter_sets: annexb_parameter_sets(track),
            pts: Times::default(),
            start: None,
            first_group: true,
            leading: Leading::new(track),
            since_key: None,
            since_key_bytes: 0,
            shown: None,
            waiting_key: false,
            errors: 0,
            last_error: None,
            note: None,
        }
    }

    /// Hands over to the software decoder and, when the packets since the latest keyframe are
    /// at hand, decodes them again and returns their pictures not yet shown. `None`: nothing
    /// was replayed, and the software decoder waits for the next keyframe.
    fn fall_back(&mut self, why: String) -> Option<Vec<VideoFrame>> {
        let name = self.backend.take().map_or("the graphics card", |b| b.name());
        self.note = Some(format!("the graphics card stopped decoding the video ({name}: {why}); decoding it on the processor"));
        match vdec::make_software_decoder(&self.track) {
            Ok(dec) => self.software = Some(dec),
            Err(e) => {
                self.errors += 1;
                self.last_error = Some(e);
            }
        }
        let packets = self.since_key.take();
        self.since_key_bytes = 0;
        let (Some(software), Some(packets)) = (self.software.as_mut(), packets) else {
            self.waiting_key = true;
            return None;
        };
        let mut frames = Vec::new();
        for packet in &packets {
            frames.extend(software.decode(&packet.data, packet.pts));
        }
        // The group's leading pictures refer to the group before, which is not replayed, so
        // they come out damaged. Shown first, they take the group's earliest times.
        let mut times: Vec<f64> = packets.iter().filter(|p| self.has_picture(&p.data)).map(|p| p.pts).collect();
        times.sort_by(f64::total_cmp);
        let leading = packets.iter().filter(|p| p.leading).count();
        if let Some(last_leading) = leading.checked_sub(1).and_then(|i| times.get(i).copied()) {
            self.shown = Some(self.shown.map_or(last_leading, |shown| shown.max(last_leading)));
        }
        Some(self.unseen(frames))
    }

    fn remember(&mut self, data: &[u8], pts: f64, keyframe: bool, picture: bool, leading: bool) {
        if keyframe {
            self.since_key = Some(Vec::new());
            self.since_key_bytes = 0;
        }
        let Some(packets) = self.since_key.as_mut() else { return };
        self.since_key_bytes += data.len();
        if self.since_key_bytes > REPLAY_CAP {
            self.since_key = None;
            self.since_key_bytes = 0;
        } else {
            let leading = picture && (leading || packets.first().is_some_and(|key| pts < key.pts - LEADING_SLACK));
            packets.push(Remembered { data: data.to_vec(), pts, leading });
        }
    }

    /// The software decoder's pictures less those the backend showed before it failed.
    fn unseen(&self, mut frames: Vec<VideoFrame>) -> Vec<VideoFrame> {
        if let Some(shown) = self.shown {
            frames.retain(|f| f.pts > shown + SAME_TIME);
        }
        frames
    }

    /// Sets that travel in band ahead of the first keyframe (in a packet of their own, as in
    /// MPEG-TS) are put in front of the keyframes, since the packet itself is not handed over.
    fn keep_in_band_sets(&mut self, data: &[u8]) {
        if self.length_size.is_some() {
            return;
        }
        for nal in vdec::annexb_nals(data) {
            let set = match self.track.codec {
                VideoCodec::H264 => nal.first().is_some_and(|b| matches!(b & 0x1f, 7 | 8)),
                _ => nal.first().is_some_and(|b| matches!((b >> 1) & 0x3f, 32..=34)),
            };
            // A stream joined mid-group repeats them in the packets before its first keyframe.
            let known = vdec::annexb_nals(&self.parameter_sets).contains(&nal);
            if set && !known {
                self.parameter_sets.extend_from_slice(&[0, 0, 0, 1]);
                self.parameter_sets.extend_from_slice(nal);
            }
        }
    }

    fn has_picture(&self, data: &[u8]) -> bool {
        let nals: Vec<&[u8]> = match self.length_size {
            Some(n) => vdec::avcc_nals(data, n).collect(),
            None => vdec::annexb_nals(data),
        };
        nals.iter().filter_map(|nal| nal.first()).any(|b| match self.track.codec {
            VideoCodec::H264 => matches!(b & 0x1f, 1..=5),
            _ => (b >> 1) & 0x3f < 32,
        })
    }

    fn restamp(&mut self, mut frames: Vec<VideoFrame>) -> Vec<VideoFrame> {
        for frame in &mut frames {
            frame.pts = self.pts.pop(frame.pts);
            self.shown = Some(self.shown.map_or(frame.pts, |s| s.max(frame.pts)));
        }
        frames
    }

    fn decode_in_software(&mut self, data: &[u8], pts: f64) -> Vec<VideoFrame> {
        let Some(software) = self.software.as_mut() else {
            self.errors += 1;
            return Vec::new();
        };
        if self.waiting_key {
            if !vdec::is_keyframe(&self.track, data) {
                return Vec::new();
            }
            self.waiting_key = false;
        }
        let frames = software.decode(data, pts);
        self.unseen(frames)
    }
}

impl VideoDecoder for GpuDecoder {
    fn decode(&mut self, data: &[u8], pts: f64) -> Vec<VideoFrame> {
        if self.backend.is_some() {
            let keyframe = vdec::is_keyframe(&self.track, data);
            let picture = self.has_picture(data);
            let leading = self.leading.observe(data, self.length_size, keyframe);
            self.remember(data, pts, keyframe, picture, leading);
            match self.start {
                None if !keyframe => {
                    self.keep_in_band_sets(data);
                    return Vec::new();
                }
                None => self.start = Some(pts),
                Some(_) if keyframe => self.first_group = false,
                Some(start) if self.first_group && picture && (leading || pts < start - LEADING_SLACK) => {
                    self.pts.push_leading(pts);
                    return Vec::new();
                }
                Some(_) => {}
            }
            let annexb = to_annexb(data, self.length_size, keyframe, &self.parameter_sets);
            match self.backend.as_mut().map(|b| b.decode(&annexb, pts)) {
                None => {}
                Some(Ok(frames)) => {
                    // A packet of parameter sets alone (as in MPEG-TS) makes no picture to take
                    // its time.
                    if self.has_picture(data) {
                        self.pts.push(pts);
                    }
                    return self.restamp(frames);
                }
                Some(Err(e)) => {
                    if let Some(frames) = self.fall_back(e) {
                        return frames;
                    }
                }
            }
        }
        self.decode_in_software(data, pts)
    }

    fn flush(&mut self) -> Vec<VideoFrame> {
        if let Some(backend) = self.backend.as_mut() {
            match backend.flush() {
                Ok(frames) => {
                    let frames = self.restamp(frames);
                    self.pts = Times::default();
                    return frames;
                }
                Err(e) => {
                    let mut frames = self.fall_back(e).unwrap_or_default();
                    frames.extend(self.software.as_mut().map(|s| s.flush()).unwrap_or_default());
                    return self.unseen(frames);
                }
            }
        }
        let frames = self.software.as_mut().map(|s| s.flush()).unwrap_or_default();
        self.unseen(frames)
    }

    fn errors(&self) -> u64 {
        self.errors + self.software.as_ref().map_or(0, |s| s.errors())
    }

    fn last_error(&self) -> Option<&str> {
        self.software.as_ref().and_then(|s| s.last_error()).or(self.last_error.as_deref())
    }

    fn hardware(&self) -> Option<&'static str> {
        self.backend.as_ref().map(|b| b.name())
    }

    fn take_note(&mut self) -> Option<String> {
        self.note.take()
    }
}

/// How much earlier than the starting keyframe a packet must be to count as one of its leading
/// pictures, so that rounding in a container's timestamps does not drop a picture.
const LEADING_SLACK: f64 = 1e-4;

/// Two picture times this close are the same picture's.
const SAME_TIME: f64 = 1e-4;

/// The most packet bytes kept for a replay: a group of pictures of many seconds at a high
/// bitrate. Past it the software decoder starts at the next keyframe instead.
const REPLAY_CAP: usize = 32 << 20;

/// Far above the pictures any decoder holds back for reordering; a backstop against growth.
const PTS_QUEUE_CAP: usize = 64;

/// The times of the packets a backend has taken and not yet answered with a picture.
#[derive(Default)]
struct Times {
    queued: BinaryHeap<Reverse<i64>>,
    last: Option<i64>,
    /// Leading pictures left out: the earliest times queued are theirs.
    skip: usize,
}

impl Times {
    fn micros(pts: f64) -> i64 {
        (pts * 1e6).round() as i64
    }

    fn push(&mut self, pts: f64) {
        self.queued.push(Reverse(Self::micros(pts)));
        while self.queued.len() > PTS_QUEUE_CAP {
            self.queued.pop();
        }
    }

    /// The time of a leading picture that is not decoded. Shown before the keyframe, it would
    /// have taken the earliest time; MP4 packets carry decode times, so its own may be later.
    fn push_leading(&mut self, pts: f64) {
        self.push(pts);
        self.skip += 1;
    }

    /// The time of the next picture in display order. `claimed`, the backend's own time for it,
    /// is used only when no packet time is known: Media Foundation hands out the packets'
    /// times in an order of its own, whichever pictures it shows.
    fn pop(&mut self, claimed: f64) -> f64 {
        while self.skip > 0 && self.queued.pop().is_some() {
            self.skip -= 1;
        }
        let next = match (self.queued.pop(), self.last) {
            (Some(Reverse(t)), _) => t,
            (None, Some(last)) => last + EXTRAPOLATED_STEP,
            (None, None) => Self::micros(claimed),
        };
        self.last = Some(next);
        next as f64 / 1e6
    }
}

/// A packet kept for a replay.
struct Remembered {
    data: Vec<u8>,
    pts: f64,
    /// One of its group's leading pictures.
    leading: bool,
}

/// Finds an open GOP's leading pictures: decoded after a keyframe that is not an IDR picture
/// (an H.264 recovery point, an HEVC CRA picture) but shown before it. They refer to the group
/// before, so a decoder started at that keyframe cannot make them: Media Foundation leaves them
/// out, Vulkan Video gives up on them, the software decoder shows them damaged. Their times do
/// not tell them in an MP4 file, whose packets carry decode times: H.264's are found by their
/// picture order count, lower than the keyframe's; HEVC marks them (RASL pictures).
struct Leading {
    codec: VideoCodec,
    /// What a slice header's layout needs from each sequence parameter set, by its id.
    sps: Vec<(u32, SliceLayout)>,
    /// Each picture parameter set's sequence parameter set, by its id.
    pps: Vec<(u32, u32)>,
    /// The latest H.264 keyframe's picture order count, counted from 0 at its own lsb; `None`
    /// after an IDR picture or when the order count is not coded as an lsb (type 1 is rare,
    /// and with type 2 pictures are shown in decode order).
    key: Option<i64>,
    /// The previous reference picture's order count msb and lsb, which the next picture's msb
    /// follows from (H.264 8.2.1.1).
    previous: (i64, i64),
}

#[derive(Clone, Copy)]
struct SliceLayout {
    separate_colour_planes: bool,
    frame_num_bits: u32,
    /// `None`: the picture order count is not coded as an lsb (type 1 or 2).
    order_lsb_bits: Option<u32>,
    frames_only: bool,
}

impl Leading {
    fn new(track: &VideoTrack) -> Self {
        let mut leading = Self { codec: track.codec.clone(), sps: Vec::new(), pps: Vec::new(), key: None, previous: (0, 0) };
        if track.codec == VideoCodec::H264 {
            leading.learn(&rust_h264::nal::parse_annex_b(&annexb_parameter_sets(track)));
        }
        leading
    }

    fn learn(&mut self, nals: &[rust_h264::nal::NalUnit<'_>]) {
        use rust_h264::nal::NalUnitType;
        for nal in nals {
            match nal.nal_unit_type {
                NalUnitType::Sps => {
                    if let Some((id, layout)) = sps_layout(&nal.rbsp) {
                        self.sps.retain(|(known, _)| *known != id);
                        self.sps.push((id, layout));
                    }
                }
                NalUnitType::Pps => {
                    let mut bits = Bits::new(&nal.rbsp);
                    if let (Some(id), Some(sps)) = (bits.ue(), bits.ue()) {
                        self.pps.retain(|(known, _)| *known != id);
                        self.pps.push((id, sps));
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether the packet is a leading picture of the latest keyframe's group; a keyframe
    /// starts a new group.
    fn observe(&mut self, data: &[u8], length_size: Option<usize>, keyframe: bool) -> bool {
        match self.codec {
            VideoCodec::H264 => self.observe_h264(data, length_size, keyframe),
            _ => {
                let nals: Vec<&[u8]> = match length_size {
                    Some(n) => vdec::avcc_nals(data, n).collect(),
                    None => vdec::annexb_nals(data),
                };
                let picture = nals.iter().filter_map(|nal| nal.first().map(|b| (b >> 1) & 0x3f)).find(|t| *t < 32);
                !keyframe && matches!(picture, Some(8 | 9))
            }
        }
    }

    fn observe_h264(&mut self, data: &[u8], length_size: Option<usize>, keyframe: bool) -> bool {
        use rust_h264::nal::NalUnitType;
        let nals = match length_size {
            Some(n) => rust_h264::nal::parse_avcc(data, n),
            None => rust_h264::nal::parse_annex_b(data),
        };
        self.learn(&nals);
        let Some(slice) = nals.iter().find(|n| matches!(n.nal_unit_type, NalUnitType::Slice | NalUnitType::SliceIdr)) else {
            return false;
        };
        let idr = slice.nal_unit_type == NalUnitType::SliceIdr;
        let order = self.order_count_lsb(&slice.rbsp, idr);
        if keyframe {
            self.key = if idr { None } else { order.map(|(lsb, _)| lsb) };
            self.previous = (0, order.map_or(0, |(lsb, _)| lsb));
            return false;
        }
        let (Some(key), Some((lsb, max))) = (self.key, order) else { return false };
        let (previous_msb, previous_lsb) = self.previous;
        let msb = if lsb < previous_lsb && previous_lsb - lsb >= max / 2 {
            previous_msb + max
        } else if lsb > previous_lsb && lsb - previous_lsb > max / 2 {
            previous_msb - max
        } else {
            previous_msb
        };
        if slice.nal_ref_idc != 0 {
            self.previous = (msb, lsb);
        }
        msb + lsb < key
    }

    /// The slice's pic_order_cnt_lsb and its modulus (H.264 7.3.3).
    fn order_count_lsb(&self, rbsp: &[u8], idr: bool) -> Option<(i64, i64)> {
        let mut bits = Bits::new(rbsp);
        let _first_mb = bits.ue()?;
        let _slice_type = bits.ue()?;
        let pps = bits.ue()?;
        let sps = self.pps.iter().find(|(id, _)| *id == pps)?.1;
        let layout = self.sps.iter().find(|(id, _)| *id == sps)?.1;
        let lsb_bits = layout.order_lsb_bits?;
        if layout.separate_colour_planes {
            bits.skip(2)?;
        }
        bits.skip(layout.frame_num_bits)?;
        if !layout.frames_only && bits.read(1)? == 1 {
            bits.skip(1)?;
        }
        if idr {
            bits.ue()?;
        }
        Some((bits.read(lsb_bits)? as i64, 1i64 << lsb_bits))
    }
}

/// A sequence parameter set's id and slice layout (H.264 7.3.2.1.1).
fn sps_layout(rbsp: &[u8]) -> Option<(u32, SliceLayout)> {
    let mut bits = Bits::new(rbsp);
    let profile = bits.read(8)?;
    bits.skip(16)?;
    let id = bits.ue()?;
    let mut separate_colour_planes = false;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma_format = bits.ue()?;
        if chroma_format == 3 {
            separate_colour_planes = bits.read(1)? == 1;
        }
        bits.ue()?;
        bits.ue()?;
        bits.skip(1)?;
        if bits.read(1)? == 1 {
            for list in 0..if chroma_format == 3 { 12 } else { 8 } {
                if bits.read(1)? == 1 {
                    let size = if list < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + bits.se()? + 256).rem_euclid(256);
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    let frame_num_bits = bits.ue()? + 4;
    let order_type = bits.ue()?;
    let order_lsb_bits = if order_type == 0 { Some(bits.ue()? + 4) } else { None };
    if order_type == 1 {
        bits.skip(1)?;
        bits.se()?;
        bits.se()?;
        for _ in 0..bits.ue()? {
            bits.se()?;
        }
    }
    bits.ue()?;
    bits.skip(1)?;
    bits.ue()?;
    bits.ue()?;
    let frames_only = bits.read(1)? == 1;
    (frame_num_bits <= 16 && order_lsb_bits.is_none_or(|b| b <= 16))
        .then_some((id, SliceLayout { separate_colour_planes, frame_num_bits, order_lsb_bits, frames_only }))
}

/// Reads a NAL unit's payload bit by bit, emulation prevention already removed.
struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn read(&mut self, n: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..n {
            let byte = self.bytes.get(self.at / 8)?;
            value = (value << 1) | ((byte >> (7 - self.at % 8)) & 1) as u32;
            self.at += 1;
        }
        Some(value)
    }

    fn skip(&mut self, n: u32) -> Option<()> {
        self.read(n).map(|_| ())
    }

    /// An unsigned Exp-Golomb number.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.read(zeros)? as u64;
        u32::try_from((1u64 << zeros) - 1 + rest).ok()
    }

    /// A signed Exp-Golomb number.
    fn se(&mut self) -> Option<i64> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) })
    }
}

/// The step, in microseconds, of a picture that came without a packet time of its own.
const EXTRAPOLATED_STEP: i64 = 1_000_000 / 30;

/// Splits an NV12 picture (`rows` rows of luma `pitch` bytes apart, then the interleaved Cb/Cr
/// rows at half height) into the planar frame the renderer draws, keeping the top-left
/// `width` x `height`. A decoder's surface is often taller than the picture: 1088 rows for 1080p.
pub fn nv12_to_planar(bytes: &[u8], pitch: usize, rows: usize, width: u32, height: u32, pts: f64) -> Result<VideoFrame, String> {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let uv_at = pitch * rows;
    if w == 0 || h == 0 || w > pitch || h > rows || uv_at + pitch * (ch - 1) + cw * 2 > bytes.len() {
        return Err("a decoded picture is smaller than its format says".into());
    }
    let mut y = Vec::with_capacity(w * h);
    for row in bytes[..pitch * h].chunks(pitch) {
        y.extend_from_slice(&row[..w]);
    }
    let (mut u, mut v) = (Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch));
    for r in 0..ch {
        let row = &bytes[uv_at + r * pitch..uv_at + r * pitch + cw * 2];
        for pair in row.chunks_exact(2) {
            u.push(pair[0]);
            v.push(pair[1]);
        }
    }
    Ok(VideoFrame { pts, width, height, chroma_width: cw as u32, chroma_height: ch as u32, y, u, v, y_stride: width, c_stride: cw as u32 })
}
