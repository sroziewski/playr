//! H.264 and HEVC decoding on the graphics card through Media Foundation: Windows' own decoder
//! transform, given a Direct3D 11 device so that it decodes with DXVA. The pictures are read
//! back as NV12 and split into the planar form the renderer draws.
//!
//! The transform lives on a thread of its own, in COM's multithreaded apartment: playr's other
//! threads keep whatever COM state they had, which matters to the sound output (see
//! tests/audio_default_device.rs).

use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::Duration;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::core::{GUID, Interface};

use crate::hwdec::{Backend, nv12_to_planar};
use crate::media::{VideoCodec, VideoFrame, VideoTrack};

const NAME: &str = "Media Foundation (Direct3D 11)";
/// Media Foundation counts time in 100-nanosecond units.
const HNS: f64 = 10_000_000.0;

enum Request {
    Decode(Vec<u8>, f64),
    Flush,
}

enum Reply {
    Decoded(Result<Vec<VideoFrame>, String>),
    Drained(Result<Vec<VideoFrame>, String>),
}

/// Packets handed to the decoding thread and not answered yet. Waiting for each answer would
/// put the graphics card's decoding and the copy of the picture back into memory on the
/// player's own time: at 1080p that alone made every second picture late.
const IN_FLIGHT: usize = 2;

/// How long the decoding thread may take to answer before the graphics card is given up on.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// The [`Backend`] side: hands the packets to the decoding thread and passes on the pictures
/// it has answered with so far.
struct MfBackend {
    requests: mpsc::Sender<Request>,
    replies: mpsc::Receiver<Reply>,
    in_flight: usize,
}

const STOPPED: &str = "the decoding thread has stopped";

impl MfBackend {
    fn send(&self, request: Request) -> Result<(), String> {
        self.requests.send(request).map_err(|_| STOPPED.to_string())
    }

    fn wait(&self) -> Result<Reply, String> {
        self.replies.recv_timeout(ANSWER_WITHIN).map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => "the graphics card stopped answering".to_string(),
            mpsc::RecvTimeoutError::Disconnected => STOPPED.to_string(),
        })
    }
}

impl Backend for MfBackend {
    fn decode(&mut self, annexb: &[u8], pts: f64) -> Result<Vec<VideoFrame>, String> {
        self.send(Request::Decode(annexb.to_vec(), pts))?;
        self.in_flight += 1;
        let mut pictures = Vec::new();
        while self.in_flight > 0 {
            let reply = if self.in_flight > IN_FLIGHT {
                self.wait()?
            } else {
                match self.replies.try_recv() {
                    Ok(reply) => reply,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Err(STOPPED.into()),
                }
            };
            self.in_flight -= 1;
            let (Reply::Decoded(answer) | Reply::Drained(answer)) = reply;
            pictures.extend(answer?);
        }
        Ok(pictures)
    }

    fn flush(&mut self) -> Result<Vec<VideoFrame>, String> {
        self.send(Request::Flush)?;
        let mut pictures = Vec::new();
        loop {
            match self.wait()? {
                Reply::Decoded(answer) => {
                    self.in_flight = self.in_flight.saturating_sub(1);
                    pictures.extend(answer?);
                }
                Reply::Drained(answer) => {
                    pictures.extend(answer?);
                    return Ok(pictures);
                }
            }
        }
    }

    fn name(&self) -> &'static str {
        NAME
    }
}

pub fn open(track: &VideoTrack) -> Result<Box<dyn Backend>, String> {
    let subtype = match track.codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        _ => return Err("not a codec the graphics card decodes".into()),
    };
    let (width, height) = (track.width, track.height);
    let (requests, incoming) = mpsc::channel::<Request>();
    let (answer, replies) = mpsc::channel();
    let (ready, started) = mpsc::channel::<Result<(), String>>();
    std::thread::Builder::new()
        .name("playr-gpu-decode".into())
        .spawn(move || {
            let _com = Com::join();
            let mut mft = match unsafe { Mft::new(subtype, width, height) } {
                Ok(mft) => {
                    let _ = ready.send(Ok(()));
                    mft
                }
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            };
            for request in incoming {
                let reply = unsafe {
                    match request {
                        Request::Decode(data, pts) => Reply::Decoded(mft.decode(&data, pts)),
                        Request::Flush => Reply::Drained(mft.drain()),
                    }
                };
                if answer.send(reply).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| format!("cannot start the decoding thread: {e}"))?;
    started.recv().map_err(|_| "the decoding thread stopped while starting".to_string())??;
    Ok(Box::new(MfBackend { requests, replies, in_flight: 0 }))
}

/// COM on this thread for as long as it lives.
struct Com;

impl Com {
    fn join() -> Option<Com> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok().then_some(Com)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn started() -> Result<(), String> {
    static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
    STARTED
        .get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|e| format!("Media Foundation: {e}")))
        .clone()
}

fn failed(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// Where the planes of the pictures are, as the output type says.
#[derive(Default)]
struct Layout {
    /// Rows of the decoded surface, which may be more than the picture shows (1088 for 1080p).
    rows: u32,
    /// The part of the surface that is the picture.
    width: u32,
    height: u32,
    /// Bytes per row when the buffer does not say.
    stride: u32,
}

struct Mft {
    transform: IMFTransform,
    /// Kept alive for as long as the transform decodes on it.
    _device: ID3D11Device,
    _manager: IMFDXGIDeviceManager,
    layout: Layout,
}

impl Mft {
    unsafe fn new(subtype: GUID, width: u32, height: u32) -> Result<Self, String> {
        started()?;
        let transform = unsafe { find_decoder(subtype)? };
        let attributes = unsafe { transform.GetAttributes() }.map_err(failed("the decoder's attributes"))?;
        if unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) == 0 {
            return Err("the decoder cannot use Direct3D 11".into());
        }
        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        }
        .map_err(failed("no Direct3D 11 video device"))?;
        let device = device.ok_or("no Direct3D 11 video device")?;
        // The decoder uses the device from its own threads as well.
        if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
            let _ = unsafe { multithread.SetMultithreadProtected(true) };
        }
        let mut token = 0u32;
        let mut manager = None;
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }.map_err(failed("the Direct3D device manager"))?;
        let manager = manager.ok_or("no Direct3D device manager")?;
        unsafe { manager.ResetDevice(&device, token) }.map_err(failed("the Direct3D device manager"))?;
        unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) }
            .map_err(failed("the decoder refuses Direct3D 11"))?;

        let input = unsafe { MFCreateMediaType() }.map_err(failed("a media type"))?;
        unsafe {
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(failed("the input type"))?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(failed("the input type"))?;
            if width > 0 && height > 0 {
                input.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64).map_err(failed("the input type"))?;
            }
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(failed("the input type"))?;
            // Refused with MF_E_UNSUPPORTED_D3D_TYPE when the card cannot decode this stream
            // (its size, say); the transform would then decode on the processor, which playr's
            // own decoder does as well.
            transform.SetInputType(0, &input, 0).map_err(failed("the graphics card cannot decode this video"))?;
        }
        let mut mft = Self { transform, _device: device, _manager: manager, layout: Layout::default() };
        unsafe {
            mft.choose_output()?;
            mft.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(failed("starting the decoder"))?;
            mft.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(failed("starting the decoder"))?;
        }
        Ok(mft)
    }

    /// Sets NV12 output and notes its layout; again whenever the stream changes.
    unsafe fn choose_output(&mut self) -> Result<(), String> {
        for index in 0.. {
            let Ok(kind) = (unsafe { self.transform.GetOutputAvailableType(0, index) }) else { break };
            if unsafe { kind.GetGUID(&MF_MT_SUBTYPE) }.ok() != Some(MFVideoFormat_NV12) {
                continue;
            }
            unsafe { self.transform.SetOutputType(0, &kind, 0) }.map_err(failed("the output type"))?;
            let size = unsafe { kind.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
            let (surface_width, rows) = ((size >> 32) as u32, size as u32);
            let mut area = MFVideoArea::default();
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(&mut area as *mut MFVideoArea as *mut u8, std::mem::size_of::<MFVideoArea>())
            };
            let aperture = unsafe { kind.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) }.is_ok()
                && area.Area.cx > 0
                && area.Area.cy > 0;
            let (width, height) =
                if aperture { (area.Area.cx as u32, area.Area.cy as u32) } else { (surface_width, rows) };
            let stride = unsafe { kind.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.map_or(surface_width, |s| s as i32 as u32);
            self.layout = Layout { rows, width: width.min(surface_width), height: height.min(rows), stride };
            return Ok(());
        }
        Err("the decoder offers no NV12 pictures (10-bit video?)".into())
    }

    unsafe fn decode(&mut self, data: &[u8], pts: f64) -> Result<Vec<VideoFrame>, String> {
        let sample = unsafe { input_sample(data, pts)? };
        let mut frames = Vec::new();
        loop {
            match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    let before = frames.len();
                    unsafe { self.take_output(&mut frames)? };
                    if frames.len() == before {
                        return Err("the decoder takes no more input and gives no pictures".into());
                    }
                }
                Err(e) => return Err(format!("decoding: {e}")),
            }
        }
        unsafe { self.take_output(&mut frames)? };
        Ok(frames)
    }

    unsafe fn drain(&mut self) -> Result<Vec<VideoFrame>, String> {
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.map_err(failed("draining the decoder"))?;
        let mut frames = Vec::new();
        unsafe { self.take_output(&mut frames)? };
        Ok(frames)
    }

    /// Collects every picture the decoder has ready.
    unsafe fn take_output(&mut self, frames: &mut Vec<VideoFrame>) -> Result<(), String> {
        loop {
            let info = unsafe { self.transform.GetOutputStreamInfo(0) }.map_err(failed("the output stream"))?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let own = if info.dwFlags & provides == 0 { Some(unsafe { empty_sample(info.cbSize)? }) } else { None };
            let mut output = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(own), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            let mut status = 0u32;
            let result = unsafe { self.transform.ProcessOutput(0, &mut output, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut output[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut output[0].pEvents) });
            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        frames.push(unsafe { self.picture(&sample)? });
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => unsafe { self.choose_output()? },
                Err(e) => return Err(format!("decoding: {e}")),
            }
        }
    }

    /// The NV12 picture in `sample` as planar YUV.
    unsafe fn picture(&self, sample: &IMFSample) -> Result<VideoFrame, String> {
        let pts = unsafe { sample.GetSampleTime() }.map_or(0.0, |t| t as f64 / HNS);
        let buffer = unsafe { sample.GetBufferByIndex(0) }.map_err(failed("a decoded picture"))?;
        let layout = &self.layout;
        if let Ok(planes) = buffer.cast::<IMF2DBuffer2>() {
            let (mut scan0, mut pitch, mut start, mut len) = (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
            unsafe { planes.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut scan0, &mut pitch, &mut start, &mut len) }
                .map_err(failed("reading a decoded picture"))?;
            let available = (len as usize).saturating_sub(scan0 as usize - start as usize);
            let bytes = unsafe { std::slice::from_raw_parts(scan0 as *const u8, available) };
            let frame = match usize::try_from(pitch) {
                // The buffer holds the luma rows and half as many chroma rows.
                Ok(pitch) if pitch > 0 => nv12_to_planar(bytes, pitch, bytes.len() * 2 / (3 * pitch), layout.width, layout.height, pts),
                _ => Err("a decoded picture is stored upside down".into()),
            };
            let _ = unsafe { planes.Unlock2D() };
            return frame;
        }
        let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
        unsafe { buffer.Lock(&mut data, None, Some(&mut len)) }.map_err(failed("reading a decoded picture"))?;
        let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) };
        let frame = nv12_to_planar(bytes, layout.stride as usize, layout.rows as usize, layout.width, layout.height, pts);
        let _ = unsafe { buffer.Unlock() };
        frame
    }
}

/// The first synchronous decoder Media Foundation lists for `subtype`.
unsafe fn find_decoder(subtype: GUID) -> Result<IMFTransform, String> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe { MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, flags, Some(&input), None, &mut list, &mut count) }
        .map_err(failed("listing the decoders"))?;
    if list.is_null() {
        return Err("Windows has no decoder for this video".into());
    }
    let activates = unsafe { std::slice::from_raw_parts_mut(list, count as usize) };
    let mut found = None;
    for activate in activates.iter_mut() {
        if let Some(activate) = activate.take()
            && found.is_none()
        {
            found = unsafe { activate.ActivateObject::<IMFTransform>() }.ok();
        }
    }
    unsafe { CoTaskMemFree(Some(list as *const _)) };
    found.ok_or_else(|| "Windows has no decoder for this video".into())
}

unsafe fn input_sample(data: &[u8], pts: f64) -> Result<IMFSample, String> {
    let buffer = unsafe { MFCreateMemoryBuffer(data.len() as u32) }.map_err(failed("an input buffer"))?;
    let mut target = std::ptr::null_mut();
    unsafe {
        buffer.Lock(&mut target, None, None).map_err(failed("an input buffer"))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
        let _ = buffer.Unlock();
        buffer.SetCurrentLength(data.len() as u32).map_err(failed("an input buffer"))?;
    }
    let sample = unsafe { MFCreateSample() }.map_err(failed("an input sample"))?;
    unsafe {
        sample.AddBuffer(&buffer).map_err(failed("an input sample"))?;
        sample.SetSampleTime((pts * HNS).round() as i64).map_err(failed("an input sample"))?;
    }
    Ok(sample)
}

unsafe fn empty_sample(size: u32) -> Result<IMFSample, String> {
    let buffer = unsafe { MFCreateMemoryBuffer(size) }.map_err(failed("an output buffer"))?;
    let sample = unsafe { MFCreateSample() }.map_err(failed("an output sample"))?;
    unsafe { sample.AddBuffer(&buffer) }.map_err(failed("an output sample"))?;
    Ok(sample)
}
