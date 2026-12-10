//! The download option shared by every extractor (yt-dlp, page scan,
//! Instagram, Threads) and the extraction result.
//!
//! The JSON shape is the Go cores' `scan.Option` / `scan.Result`
//! (camelCase, `size: -1` when unknown), so the web frontend and the
//! Android app read dvcore's answers unchanged.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::music::Basic;
use crate::net::Headers;

/// Extra request headers of an option (yt-dlp's `http_headers`).
pub type HeaderMap = BTreeMap<String, String>;

/// How an option is downloaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A single MP4 file, saved as is.
    #[default]
    Mp4,
    /// Separate video + audio streams (or a non-MP4 container) joined into
    /// an MP4 without re-encoding.
    Merge,
    /// An HLS playlist: segments fetched in parallel, then joined into an MP4.
    Hls,
    /// Audio only: copied or encoded to M4A/MP3 with tags and cover.
    Audio,
    /// A photo (Instagram/Threads carousels), saved as is.
    Image,
}

impl Kind {
    /// The wire name (`"mp4"`, `"hls"`...).
    pub fn name(self) -> &'static str {
        match self {
            Kind::Mp4 => "mp4",
            Kind::Merge => "merge",
            Kind::Hls => "hls",
            Kind::Audio => "audio",
            Kind::Image => "image",
        }
    }
}

/// Output format of an audio option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioFormat {
    /// AAC in an MP4 container.
    M4a,
    /// MPEG-1 Layer III.
    Mp3,
}

impl AudioFormat {
    /// File extension.
    pub fn ext(self) -> &'static str {
        match self {
            AudioFormat::M4a => "m4a",
            AudioFormat::Mp3 => "mp3",
        }
    }
}

/// What ffmpeg does with the audio stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioQuality {
    /// The source stream copied as is (lossless, instant).
    #[serde(rename = "copy")]
    Copy,
    /// AAC at 256 kbps.
    #[serde(rename = "aac256")]
    Aac256,
    /// MP3 at 320 kbps.
    #[serde(rename = "320")]
    Mp3_320,
    /// MP3 VBR V0.
    #[serde(rename = "v0")]
    Mp3V0,
}

impl AudioQuality {
    /// The wire name (`"copy"`, `"320"`...).
    pub fn name(self) -> &'static str {
        match self {
            AudioQuality::Copy => "copy",
            AudioQuality::Aac256 => "aac256",
            AudioQuality::Mp3_320 => "320",
            AudioQuality::Mp3V0 => "v0",
        }
    }
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}
fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}
fn is_zero_f64(n: &f64) -> bool {
    *n == 0.0
}
fn is_false(b: &bool) -> bool {
    !*b
}

fn ser_size<S: Serializer>(v: &Option<u64>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(n) => s.serialize_i64(*n as i64),
        None => s.serialize_i64(-1),
    }
}

fn de_size<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v = Option::<f64>::deserialize(d)?;
    Ok(v.filter(|n| *n >= 0.0).map(|n| n as u64))
}

fn ser_chunk<S: Serializer>(v: &Option<u64>, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_u64(v.unwrap_or(0))
}

fn de_chunk<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v = Option::<f64>::deserialize(d)?;
    Ok(v.filter(|n| *n > 0.0).map(|n| n as u64))
}

pub(crate) fn de_null_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

/// One downloadable choice shown in the quality list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MediaOption {
    /// Unique within a result (`"y0"`, `"a1"`, `"o3"`...).
    #[serde(deserialize_with = "de_null_string")]
    pub id: String,
    /// How it is downloaded.
    pub kind: Kind,
    /// "1080p · H.264 · 60 fps"...
    #[serde(deserialize_with = "de_null_string")]
    pub label: String,
    /// The media (or playlist) URL.
    #[serde(deserialize_with = "de_null_string")]
    pub url: String,
    /// Separate audio stream (merge) or rendition (hls).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_url: Option<String>,
    /// Video height in pixels; 0 when unknown.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub height: u32,
    /// HLS bandwidth in bits/s.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub bandwidth: u64,
    /// Size in bytes; `None` (`-1` in JSON) when unknown.
    #[serde(serialize_with = "ser_size", deserialize_with = "de_size")]
    pub size: Option<u64>,
    /// `size` is exact (else an estimate).
    pub size_exact: bool,
    /// Duration in seconds; 0 when unknown.
    #[serde(rename = "durationSec", skip_serializing_if = "is_zero_f64")]
    pub duration: f64,
    /// Where it came from: html | meta | jsonld | iframe | webview | direct
    /// | ytdlp | instagram | threads.
    #[serde(deserialize_with = "de_null_string")]
    pub source: String,
    /// The candidate URL it came from (page scan).
    #[serde(deserialize_with = "de_null_string")]
    pub group: String,
    /// Referer to send.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referer: Option<String>,
    /// Cookie header to send.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cookie: Option<String>,
    /// Under 1 MB: likely a preview of another video or a stream fragment.
    #[serde(skip_serializing_if = "is_false")]
    pub small: bool,
    /// Extra request headers (yt-dlp's per-format headers).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: HeaderMap,
    /// Cap for each Range request (yt-dlp's `http_chunk_size`: YouTube
    /// throttles larger ranges).
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_chunk",
        deserialize_with = "de_chunk"
    )]
    pub chunk_size: Option<u64>,
    /// Video codec family ("H.264", "VP9", "AV1").
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "de_null_string"
    )]
    pub vcodec: String,
    /// Frames per second.
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub fps: f64,
    /// Audio options: output format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_format: Option<AudioFormat>,
    /// Audio options: copy or encode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_quality: Option<AudioQuality>,
    /// Audio option whose source is an HLS playlist (read by ffmpeg).
    #[serde(rename = "sourceHls", skip_serializing_if = "is_false")]
    pub source_hls: bool,
    /// Carousel item (1-based); 0 for single media.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub item: u32,
    /// Items in the carousel.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub item_count: u32,
    /// Thumbnail of the carousel item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_thumb: Option<String>,
}

impl MediaOption {
    /// An option of `kind` for `url`, everything else empty.
    pub fn new(kind: Kind, url: impl Into<String>) -> Self {
        MediaOption {
            kind,
            url: url.into(),
            ..Default::default()
        }
    }

    /// The output file extension.
    pub fn ext(&self) -> &'static str {
        match (self.kind, self.audio_format) {
            (Kind::Audio, Some(f)) => f.ext(),
            (Kind::Image, _) => image_ext(&self.url),
            _ => "mp4",
        }
    }

    /// "12.3 MB" or "~12 MB" (estimated) or "?".
    pub fn size_label(&self) -> String {
        match self.size {
            Some(n) if self.size_exact => human_bytes(n),
            Some(n) => format!("~{}", human_bytes(n)),
            None => "?".into(),
        }
    }

    /// The request headers of a download of this option: its extra headers,
    /// Referer and Cookie.
    pub fn request_headers(&self) -> Headers {
        let mut h = Headers::from_map(&self.headers);
        if let Some(r) = &self.referer {
            h.referer = r.clone();
        }
        if let Some(c) = &self.cookie {
            h.cookie = c.clone();
        }
        h
    }

    /// Identity used to drop duplicates: kind, URLs and audio choice.
    pub fn dedupe_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.kind.name(),
            self.url,
            self.audio_url.as_deref().unwrap_or(""),
            self.audio_format.map_or("", |f| f.ext()),
            self.audio_quality.map_or("", |q| q.name()),
        )
    }
}

fn image_ext(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_lowercase();
    if path.ends_with(".png") {
        "png"
    } else if path.ends_with(".webp") {
        "webp"
    } else if path.ends_with(".heic") {
        "heic"
    } else {
        "jpg"
    }
}

/// A candidate that was not usable, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Skipped {
    /// The URL.
    pub url: String,
    /// Why it was skipped.
    pub reason: String,
}

/// What a page, a yt-dlp run or an Instagram/Threads answer offers (the Go
/// cores' `scan.Result`, extended with the fields the Android API adds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ExtractResult {
    /// The page (canonical URL when known).
    pub page_url: String,
    /// Title of the media.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Thumbnail URL.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub thumbnail: String,
    /// Video (and photo) options.
    pub options: Vec<MediaOption>,
    /// Candidates that could not be used.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<Skipped>,
    /// Which extractor answered (yt-dlp's extractor key, "instagram"...).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub extractor: String,
    /// The account that posted it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub uploader: String,
    /// Audio-only options.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub audio_options: Vec<MediaOption>,
    /// What the extractor knows about the song.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music: Option<Basic>,
    /// Carousels whose items the user picks (stories): items start
    /// unticked, except `focus_item`.
    #[serde(skip_serializing_if = "is_false")]
    pub pick_items: bool,
    /// The linked item (1-based) of a `pick_items` carousel.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub focus_item: u32,
}

/// "12.3 MB", "2.50 GB", "512 B".
pub fn human_bytes(n: u64) -> String {
    let f = n as f64;
    if f >= 1e9 {
        format!("{:.2} GB", f / 1e9)
    } else if f >= 1e6 {
        format!("{:.1} MB", f / 1e6)
    } else if f >= 1e3 {
        format!("{:.0} KB", f / 1e3)
    } else {
        format!("{n} B")
    }
}

/// "3:45", "1:02:05".
pub fn human_duration(sec: f64) -> String {
    let s = sec.round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_durations() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(3_600_000), "3.6 MB");
        assert_eq!(human_bytes(2_500_000_000), "2.50 GB");
        assert_eq!(human_duration(225.4), "3:45");
        assert_eq!(human_duration(3725.0), "1:02:05");
    }

    #[test]
    fn size_label_marks_estimates() {
        let mut o = MediaOption::new(Kind::Mp4, "u");
        assert_eq!(o.size_label(), "?");
        o.size = Some(1_000_000);
        assert_eq!(o.size_label(), "~1.0 MB");
        o.size_exact = true;
        assert_eq!(o.size_label(), "1.0 MB");
    }

    #[test]
    fn json_matches_the_go_shape() {
        let mut o = MediaOption::new(Kind::Audio, "https://a/x.m4a");
        o.id = "a0".into();
        o.audio_format = Some(AudioFormat::Mp3);
        o.audio_quality = Some(AudioQuality::Mp3_320);
        o.duration = 12.5;
        let v = serde_json::to_value(&o).unwrap();
        assert_eq!(v["kind"], "audio");
        assert_eq!(v["size"], -1);
        assert_eq!(v["sizeExact"], false);
        assert_eq!(v["audioFormat"], "mp3");
        assert_eq!(v["audioQuality"], "320");
        assert_eq!(v["durationSec"], 12.5);
        assert!(v.get("height").is_none());
        assert!(v.get("chunkSize").is_none());
        // Round trip, and Kotlin's defaults (nulls, -1) are accepted.
        let back: MediaOption = serde_json::from_value(v).unwrap();
        assert_eq!(back, o);
        let k: MediaOption = serde_json::from_str(
            r#"{"kind":"mp4","url":"u","size":-1,"audioUrl":null,"chunkSize":0,"vcodec":null}"#,
        )
        .unwrap();
        assert_eq!(k.size, None);
        assert_eq!(k.chunk_size, None);
        assert_eq!(k.audio_url, None);
    }

    #[test]
    fn image_extension_from_url() {
        let o = MediaOption::new(Kind::Image, "https://cdn/x/photo.webp?se=1");
        assert_eq!(o.ext(), "webp");
        assert_eq!(MediaOption::new(Kind::Image, "https://cdn/y").ext(), "jpg");
    }
}
