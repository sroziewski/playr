//! H.264 decoding on the graphics card through Vulkan Video (the `gpu-video` crate), for Linux
//! builds with the `hw-linux` feature. The Vulkan loader is opened at run time, so a machine
//! without Vulkan, or whose driver cannot decode video, decodes in software as before.

use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};

use gpu_video::parameters::{CorruptedStateHandling, DecoderParameters, VideoAdapterDescriptor, VideoDeviceDescriptor, VideoInstanceDescriptor};
use gpu_video::{BytesDecoderH264, EncodedInputChunk, OutputFrame, RawFrameData, VideoDevice, VideoInstance};

use crate::hwdec::Backend;
use crate::media::{VideoCodec, VideoFrame, VideoTrack};

const NAME: &str = "Vulkan Video";

/// One device for the decoders alive at a time: making it takes a noticeable moment, and the
/// player opens the next decoder at a seek before it lets go of the last one. It is not kept in
/// a static for good, because its waiter thread waits inside the driver: still alive when the
/// process exits, it crashes as the driver unloads. A failure to make one is kept, so a machine
/// without Vulkan video does not try again at every seek.
fn device() -> Result<Arc<VideoDevice>, String> {
    static FAILED: OnceLock<String> = OnceLock::new();
    static SHARED: Mutex<Weak<VideoDevice>> = Mutex::new(Weak::new());
    if let Some(why) = FAILED.get() {
        return Err(why.clone());
    }
    let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(device) = shared.upgrade() {
        return Ok(device);
    }
    let made = VideoInstance::new(&VideoInstanceDescriptor::default())
        .map_err(|e| format!("Vulkan: {e}"))
        .and_then(|instance| {
            let adapter = instance
                .create_adapter(&VideoAdapterDescriptor { supports_decoding: true, supports_encoding: false })
                .map_err(|e| format!("no graphics card that decodes video with Vulkan: {e}"))?;
            adapter.create_device(&VideoDeviceDescriptor::default()).map_err(|e| format!("Vulkan device: {e}"))
        });
    match made {
        Ok(device) => {
            let device = Arc::new(device);
            *shared = Arc::downgrade(&device);
            Ok(device)
        }
        Err(why) => Err(FAILED.get_or_init(|| why).clone()),
    }
}

struct VkBackend {
    decoder: BytesDecoderH264,
    _device: Arc<VideoDevice>,
    frames: mpsc::Receiver<OutputFrame<RawFrameData>>,
}

pub fn open(track: &VideoTrack) -> Result<Box<dyn Backend>, String> {
    if track.codec != VideoCodec::H264 {
        return Err("Vulkan Video decodes only H.264 here".into());
    }
    let (sender, frames) = mpsc::channel();
    let parameters = DecoderParameters {
        // A damaged reference shows as a blemish until the next keyframe rather than a frozen
        // picture, as with the software decoder.
        corrupted_state_handling: CorruptedStateHandling::Tolerant,
        // Each packet is decoded before `decode` returns, so its pictures can be handed out
        // at once; the player's own queue does the buffering.
        max_in_flight_submissions: 0,
        ..Default::default()
    };
    let device = device()?;
    let decoder = device
        .create_bytes_decoder_h264(parameters, Box::new(move |frame| {
            let _ = sender.send(frame);
        }))
        .map_err(|e| format!("Vulkan Video: {e}"))?;
    Ok(Box::new(VkBackend { decoder, _device: device, frames }))
}

impl VkBackend {
    fn collect(&self) -> Result<Vec<VideoFrame>, String> {
        self.frames.try_iter().map(nv12_frame).collect()
    }
}

impl Backend for VkBackend {
    fn decode(&mut self, annexb: &[u8], pts: f64) -> Result<Vec<VideoFrame>, String> {
        // The timestamp travels as microseconds in a u64; a negative one wraps and unwraps.
        let pts = Some((pts * 1e6).round() as i64 as u64);
        self.decoder.decode(EncodedInputChunk { data: annexb, pts }).map_err(|e| e.to_string())?;
        self.collect()
    }

    fn flush(&mut self) -> Result<Vec<VideoFrame>, String> {
        self.decoder.flush().map_err(|e| e.to_string())?;
        self.collect()
    }

    fn name(&self) -> &'static str {
        NAME
    }
}

/// A tightly packed NV12 picture as planar YUV.
fn nv12_frame(frame: OutputFrame<RawFrameData>) -> Result<VideoFrame, String> {
    let pts = frame.metadata.pts.map_or(0.0, |p| p as i64 as f64 / 1e6);
    let RawFrameData { frame: bytes, width, height } = frame.data;
    crate::hwdec::nv12_to_planar(&bytes, width as usize, height as usize, width, height, pts)
}
