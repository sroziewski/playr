//! playr — a light media player built on pure-Rust demuxers and decoders.
//!
//! * [`demux`] / [`avi`] turn files and streams into packets,
//! * [`vdec`] and symphonia decode them,
//! * [`player`] runs the pipeline thread and owns the playback clock,
//! * [`audio_out`] plays sound, [`video_gl`] draws pictures, [`ui`] is the window,
//! * [`net`] reads internet radio and other HTTP sources.

pub mod audio_out;
pub mod avi;
pub mod bitrate;
pub mod browse;
pub mod controls;
pub mod cookies;
pub mod corner;
pub mod dash;
pub mod history;
pub mod hls;
pub mod hwdec;
#[cfg(windows)]
mod hwdec_mf;
#[cfg(all(target_os = "linux", feature = "hw-linux"))]
mod hwdec_vk;
pub mod library;
pub mod lists;
pub mod demux;
pub mod media;
pub mod mp4_hvcc;
pub mod net;
pub mod player;
pub mod privacy;
pub mod podcast;
pub mod radio;
pub mod netflix;
pub mod resume;
pub mod sites;
pub mod spotify;
pub mod spotify_app;
pub mod spotify_remote;
pub mod spotify_audio;
pub mod spotify_browse;
pub mod stretch;
pub mod subtitles;
pub mod text;
pub mod tray;
pub mod ts;
pub mod ui;
pub mod ui_browse;
pub mod ui_library;
pub mod ui_netflix;
pub mod ui_spotify;
pub mod ui_spotify_now;
pub mod ui_thumbs;
pub mod ui_via;
pub mod vdec;
pub mod via;
pub mod via_relay;
pub mod video_gl;
pub mod youtube;
