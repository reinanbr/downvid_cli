//! Media assembly: the built-in remuxer (pure Rust, no ffmpeg needed) and
//! the optional ffmpeg wrapper.
//!
//! The built-in remuxer copies streams, it never re-encodes. It reads
//! MPEG-TS (H.264, H.265, AAC, MP3), packed ADTS audio and MP4 (progressive
//! or fragmented, any codec an MP4 sample entry can hold) and writes one
//! progressive MP4 with `moov` at the end:
//!
//! * [`remux_hls`]: HLS renditions (TS, fMP4 with its init section, packed
//!   audio) into one MP4.
//! * [`merge`]: a video file and an audio file into one MP4.
//! * [`remux`]: one TS or fragmented file into a progressive MP4.
//! * [`remux_audio`]: the audio stream into an M4A, with tags and cover.
//!
//! WebM/Matroska inputs and audio conversion (MP3, AAC re-encoding) need
//! ffmpeg: see [`Ffmpeg`].

pub mod ffmpeg;

pub(crate) mod codec;
pub(crate) mod mp4;
mod remux;
pub(crate) mod ts;

pub use ffmpeg::{AudioSpec, Ffmpeg};
pub use mp4::Tags;
pub use remux::{
    RemuxStats, Rendition, SegmentFormat, merge, remux, remux_audio, remux_hls, sniff, sniff_file,
};
