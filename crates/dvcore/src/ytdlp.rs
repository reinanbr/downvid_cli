//! yt-dlp: the info JSON (`yt-dlp -J`) turned into download options, the
//! error messages and codes of its failures, and a runner that bounds how
//! many yt-dlp processes run at once.
//!
//! yt-dlp only extracts; downloading and muxing happen in dvcore itself.
//! On Android, yt-dlp runs from Kotlin and the app hands its output to
//! [`from_run`] (the Go core's `ytdlp` API method), which needs no process.
//!
//! Port of the Go `ytdlp` package (web backend and Android core) and the
//! web backend's `engine/ytdlp.go` runner.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};

use crate::cancel::CancelToken;
use crate::error::{CancelReason, Error, ErrorCode, Result};
use crate::model::{AudioFormat, AudioQuality, ExtractResult, HeaderMap, Kind, MediaOption};
use crate::music::Basic;

/// null and missing fields both become the type's default.
fn nullable<'de, D, T>(d: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// The subset of yt-dlp's info dict that dvcore uses. Missing and `null`
/// fields read as empty.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Info {
    /// The media id on its site.
    #[serde(deserialize_with = "nullable")]
    pub id: String,
    /// Title.
    #[serde(deserialize_with = "nullable")]
    pub title: String,
    /// Thumbnail URL.
    #[serde(deserialize_with = "nullable")]
    pub thumbnail: String,
    /// Seconds (0 when unknown).
    #[serde(deserialize_with = "nullable")]
    pub duration: f64,
    /// The account that posted it.
    #[serde(deserialize_with = "nullable")]
    pub uploader: String,
    /// yt-dlp's extractor key ("Youtube", "TikTok"...).
    #[serde(rename = "extractor_key", deserialize_with = "nullable")]
    pub extractor: String,
    /// The canonical page URL.
    #[serde(deserialize_with = "nullable")]
    pub webpage_url: String,
    /// `"video"`, `"playlist"`...
    #[serde(rename = "_type", deserialize_with = "nullable")]
    pub kind: String,
    /// The available formats.
    #[serde(deserialize_with = "nullable")]
    pub formats: Vec<Format>,
    /// Playlist entries.
    #[serde(deserialize_with = "nullable")]
    pub entries: Vec<Info>,
    /// A live stream.
    #[serde(deserialize_with = "nullable")]
    pub is_live: bool,
    /// `"is_live"`, `"was_live"`, `"not_live"`...
    #[serde(deserialize_with = "nullable")]
    pub live_status: String,
    /// The media URL of single-format results.
    #[serde(rename = "url", deserialize_with = "nullable")]
    pub direct_url: String,
    /// The extension of single-format results.
    #[serde(rename = "ext", deserialize_with = "nullable")]
    pub direct_ext: String,
    /// Request headers of single-format results.
    #[serde(deserialize_with = "nullable")]
    pub http_headers: HashMap<String, String>,
    /// Entries of a playlist.
    #[serde(deserialize_with = "nullable")]
    pub playlist_count: f64,

    // Music fields (YouTube Music, SoundCloud, Bandcamp...).
    /// Song title.
    #[serde(deserialize_with = "nullable")]
    pub track: String,
    /// Main artist.
    #[serde(deserialize_with = "nullable")]
    pub artist: String,
    /// All artists.
    #[serde(deserialize_with = "nullable")]
    pub artists: Vec<String>,
    /// Creator (older extractors).
    #[serde(deserialize_with = "nullable")]
    pub creator: String,
    /// Album.
    #[serde(deserialize_with = "nullable")]
    pub album: String,
    /// Release year.
    #[serde(deserialize_with = "nullable")]
    pub release_year: f64,
    /// The channel name.
    #[serde(deserialize_with = "nullable")]
    pub channel: String,
    /// Every thumbnail (square ones are album covers).
    #[serde(deserialize_with = "nullable")]
    pub thumbnails: Vec<Thumbnail>,
    /// The uploader's description (free-music channels state the song's
    /// license there).
    #[serde(deserialize_with = "nullable")]
    pub description: String,
    /// The site's license field (YouTube: "Creative Commons Attribution
    /// license (reuse allowed)").
    #[serde(deserialize_with = "nullable")]
    pub license: String,
}

/// A thumbnail of an [`Info`].
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Thumbnail {
    /// Image URL.
    #[serde(deserialize_with = "nullable")]
    pub url: String,
    /// Width in pixels.
    #[serde(deserialize_with = "nullable")]
    pub width: f64,
    /// Height in pixels.
    #[serde(deserialize_with = "nullable")]
    pub height: f64,
}

/// yt-dlp's per-format download hints.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct DownloaderOptions {
    /// Largest Range request the site serves at full speed (YouTube).
    #[serde(deserialize_with = "nullable")]
    pub http_chunk_size: f64,
}

/// One format of an [`Info`].
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Format {
    /// yt-dlp's format id.
    #[serde(rename = "format_id", deserialize_with = "nullable")]
    pub id: String,
    /// Media or playlist URL.
    #[serde(deserialize_with = "nullable")]
    pub url: String,
    /// Extension.
    #[serde(deserialize_with = "nullable")]
    pub ext: String,
    /// `https`, `m3u8_native`, `http_dash_segments`...
    #[serde(deserialize_with = "nullable")]
    pub protocol: String,
    /// Video codec, `"none"` for audio-only, empty when unknown.
    #[serde(deserialize_with = "nullable")]
    pub vcodec: String,
    /// Audio codec, `"none"` for video-only, empty when unknown.
    #[serde(deserialize_with = "nullable")]
    pub acodec: String,
    /// Height in pixels.
    #[serde(deserialize_with = "nullable")]
    pub height: f64,
    /// Width in pixels.
    #[serde(deserialize_with = "nullable")]
    pub width: f64,
    /// Frames per second.
    #[serde(deserialize_with = "nullable")]
    pub fps: f64,
    /// Total bitrate in kbps.
    #[serde(deserialize_with = "nullable")]
    pub tbr: f64,
    /// Audio bitrate in kbps.
    #[serde(deserialize_with = "nullable")]
    pub abr: f64,
    /// Exact size in bytes.
    #[serde(deserialize_with = "nullable")]
    pub filesize: f64,
    /// Estimated size in bytes.
    #[serde(rename = "filesize_approx", deserialize_with = "nullable")]
    pub filesize_approx: f64,
    /// Request headers the format needs.
    #[serde(rename = "http_headers", deserialize_with = "nullable")]
    pub headers: HashMap<String, String>,
    /// Cookies the format needs, as yt-dlp prints them.
    #[serde(deserialize_with = "nullable")]
    pub cookies: String,
    /// true, false or "maybe".
    pub has_drm: serde_json::Value,
    /// Free text ("watermarked", "DASH video"...).
    #[serde(deserialize_with = "nullable")]
    pub format_note: String,
    /// Download hints.
    #[serde(deserialize_with = "nullable")]
    pub downloader_options: DownloaderOptions,
}

impl Format {
    // yt-dlp leaves vcodec/acodec empty when unknown (generic sites): only
    // an explicit "none" means the stream is absent.
    fn is_audio_only(&self) -> bool {
        (self.vcodec == "none" && self.acodec != "none")
            // Audio whose codecs yt-dlp does not name (YouTube's format 773).
            || (self.vcodec.is_empty()
                && self.height == 0.0
                && matches!(
                    self.ext.as_str(),
                    "m4a" | "mp3" | "opus" | "ogg" | "oga" | "aac" | "weba" | "flac" | "wav"
                ))
    }
    fn is_video_only(&self) -> bool {
        self.acodec == "none" && self.vcodec != "none"
    }
    fn is_muxed(&self) -> bool {
        self.vcodec != "none" && self.acodec != "none"
    }
    fn is_hls(&self) -> bool {
        self.protocol.starts_with("m3u8")
    }

    fn size(&self, dur: f64) -> Option<u64> {
        if self.filesize > 0.0 {
            Some(self.filesize as u64)
        } else if self.filesize_approx > 0.0 {
            Some(self.filesize_approx as u64)
        } else if self.tbr > 0.0 && dur > 0.0 {
            Some((self.tbr * 1000.0 / 8.0 * dur) as u64)
        } else {
            None
        }
    }

    /// Filters out what dvcore cannot fetch: DRM, storyboards, segment lists
    /// (http_dash_segments) and dynamic-range-compressed audio duplicates.
    fn usable(&self) -> bool {
        if self.url.is_empty()
            || self.has_drm == serde_json::Value::Bool(true)
            || self.ext == "mhtml"
            || self.id.ends_with("-drc")
        {
            return false;
        }
        matches!(
            self.protocol.as_str(),
            "https" | "http" | "m3u8" | "m3u8_native"
        )
    }

    fn chunk_size(&self) -> Option<u64> {
        let c = self.downloader_options.http_chunk_size;
        (c > 0.0).then_some(c as u64)
    }
}

impl Info {
    /// TikTok's "audio" format: the full background song of the post, not
    /// the sound of the video (which only the muxed files carry).
    fn is_music_track(&self, f: &Format) -> bool {
        f.is_audio_only() && (self.extractor == "TikTok" || self.extractor == "Douyin")
    }
}

/// Decodes yt-dlp -J output. Playlists yield their first entry.
pub fn parse(data: &[u8]) -> Result<Info> {
    let info: Info = serde_json::from_slice(data)
        .map_err(|e| Error::extract(ErrorCode::Failed, format!("invalid yt-dlp output: {e}")))?;
    if info.kind == "playlist" && !info.entries.is_empty() {
        let mut first = info.entries[0].clone();
        if first.title.is_empty() {
            first.title = info.title.clone();
        }
        return Ok(first);
    }
    Ok(info)
}

/// Shortens yt-dlp codec strings for labels ("avc1.640028" is "H.264").
pub fn codec_name(c: &str) -> String {
    if c.starts_with("avc") || c == "h264" {
        "H.264".into()
    } else if c.starts_with("vp09") || c == "vp9" {
        "VP9".into()
    } else if c.starts_with("av01") {
        "AV1".into()
    } else if c.starts_with("hvc") || c.starts_with("hev") || c == "h265" {
        "H.265".into()
    } else if c.is_empty() || c == "none" {
        String::new()
    } else {
        c.split('.').next().unwrap_or(c).to_uppercase()
    }
}

/// Orders video codecs for a height: H.264 plays everywhere and is preferred
/// up to 1080p; above that only VP9/AV1 exist, and VP9 decodes more widely.
fn codec_rank(c: &str, height: u32) -> u32 {
    match codec_name(c).as_str() {
        "H.264" => 3,
        "VP9" if height > 1080 => 4,
        "VP9" => 2,
        "AV1" => 1,
        "H.265" => 2,
        "" => 2, // unknown (generic sites): usually H.264
        _ => 0,
    }
}

fn is_watermarked(f: &Format) -> bool {
    f.format_note.to_lowercase().contains("watermark")
}

/// The message of the error [`video_options`] returns when no format is
/// downloadable (the Go `ErrNoFormats`).
pub const NO_FORMATS: &str = "no video format available";

/// Builds the quality list: one option per height, choosing the best
/// codec/fps and pairing video-only streams with the best compatible audio.
/// Kinds: `mp4` (single file), `hls` (playlist, optional separate audio),
/// `merge` (separate or non-MP4 streams joined into an MP4).
///
/// Fails with [`Error::Extract`]: live streams, or nothing downloadable
/// ([`NO_FORMATS`], marked `unsupported` so callers try the page scan).
pub fn video_options(info: &Info) -> Result<Vec<MediaOption>> {
    if info.is_live || info.live_status == "is_live" {
        return Err(Error::extract(
            ErrorCode::Failed,
            "live streams are not supported",
        ));
    }
    let mut formats = info.formats.clone();
    if formats.is_empty() && !info.direct_url.is_empty() {
        formats.push(Format {
            id: "0".into(),
            url: info.direct_url.clone(),
            ext: info.direct_ext.clone(),
            protocol: "https".into(),
            headers: info.http_headers.clone(),
            ..Default::default()
        });
    }

    // Drop watermarked copies (TikTok "download") when clean ones exist.
    let clean = formats
        .iter()
        .filter(|f| f.usable() && !f.is_audio_only() && !is_watermarked(f))
        .count();
    let (audio, video): (Vec<&Format>, Vec<&Format>) = formats
        .iter()
        .filter(|f| f.usable() && !(clean > 0 && is_watermarked(f)) && !info.is_music_track(f))
        .partition(|f| f.is_audio_only());

    let best_audio = |hls: bool| -> Option<&Format> {
        // AAC is native in MP4 and plays everywhere.
        let score = |f: &Format| {
            f.abr
                + if f.acodec.starts_with("mp4a") {
                    1000.0
                } else {
                    0.0
                }
        };
        audio.iter().filter(|a| a.is_hls() == hls).copied().fold(
            None,
            |best: Option<&Format>, a| match best {
                Some(b) if score(b) >= score(a) => Some(b),
                _ => Some(a),
            },
        )
    };

    // Without an audio-only stream (TikTok's H.265 renditions), a video-only
    // format takes the audio track of the smallest muxed file.
    let muxed_audio: Option<&Format> = video
        .iter()
        .copied()
        .filter(|v| v.is_muxed() && !v.is_hls())
        .min_by_key(|v| v.size(info.duration).map_or(-1, i128::from));

    // Grouped by height; formats without one (Facebook "hd"/"sd") by id.
    let mut by_height: HashMap<String, (MediaOption, f64)> = HashMap::new();
    for f in video {
        let height = f.height.max(0.0) as u32;
        let mut o = MediaOption::new(Kind::Mp4, &f.url);
        o.height = height;
        o.fps = f.fps;
        o.vcodec = codec_name(&f.vcodec);
        o.headers = headers_of(f);
        o.chunk_size = f.chunk_size();
        o.duration = info.duration;
        o.source = "ytdlp".into();
        o.group = info.webpage_url.clone();
        o.bandwidth = (f.tbr.max(0.0) * 1000.0) as u64;
        let mut size = f.size(info.duration);
        let mut paired: Option<&Format> = None;
        if f.is_hls() {
            o.kind = Kind::Hls;
            if f.is_video_only() {
                let Some(a) = best_audio(true) else { continue };
                o.audio_url = Some(a.url.clone());
                paired = Some(a);
            }
        } else if f.is_video_only() {
            let Some(a) = best_audio(false).or(muxed_audio) else {
                continue;
            };
            o.kind = Kind::Merge;
            o.audio_url = Some(a.url.clone());
            paired = Some(a);
        } else if matches!(f.ext.as_str(), "mp4" | "m4v" | "mov") {
            o.kind = Kind::Mp4;
        } else {
            o.kind = Kind::Merge; // e.g. muxed webm: copy into an MP4 container
        }
        if let Some(a) = paired {
            size = match (size, a.size(info.duration)) {
                (Some(v), Some(s)) => Some(v + s),
                _ => None,
            };
        }
        o.size = size;
        o.size_exact = f.filesize > 0.0 && paired.is_none_or(|a| a.filesize > 0.0);
        o.label = label(f);

        // Codec rank, then fps, then direct over HLS (parallel Range
        // download, no segment overhead), then bitrate.
        let mut score = codec_rank(&f.vcodec, height) as f64 * 1e10 + f.fps * 1e7;
        if !f.is_hls() {
            score += 1e6;
        }
        score += f.tbr;
        let key = if height == 0 {
            format!("id:{}", f.id)
        } else {
            height.to_string()
        };
        match by_height.get(&key) {
            Some((_, s)) if *s >= score => {}
            _ => {
                by_height.insert(key, (o, score));
            }
        }
    }

    let mut opts: Vec<MediaOption> = by_height.into_values().map(|(o, _)| o).collect();
    opts.sort_by(|a, b| b.height.cmp(&a.height).then_with(|| a.label.cmp(&b.label)));
    if opts.is_empty() {
        return Err(Error::Extract {
            code: ErrorCode::Failed,
            message: NO_FORMATS.into(),
            unsupported: true,
        });
    }
    Ok(opts)
}

fn label(f: &Format) -> String {
    let mut s = String::new();
    let id = f.id.to_lowercase();
    if f.height > 0.0 {
        s.push_str(&format!("{}p", f.height as u32));
        if f.fps > 30.0 {
            s.push_str(&format!("{:.0}", f.fps));
        }
    } else if id == "hd" || id == "sd" {
        s.push_str(&format!("{} · MP4", id.to_uppercase()));
    } else if !f.format_note.is_empty() {
        s.push_str(&f.format_note);
    } else {
        s.push_str("Video");
    }
    let c = codec_name(&f.vcodec);
    if !c.is_empty() {
        s.push_str(" · ");
        s.push_str(&c);
    }
    s
}

/// Merges yt-dlp's per-format headers and cookies.
fn headers_of(f: &Format) -> HeaderMap {
    let mut h = headers_from(&f.headers);
    let c = cookie_header(&f.cookies);
    if !c.is_empty() {
        h.insert("Cookie".into(), c);
    }
    h
}

fn headers_from(m: &HashMap<String, String>) -> HeaderMap {
    m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Converts yt-dlp's cookie string ("a=1; Domain=..; Path=/; b=2; ...")
/// into a Cookie header value ("a=1; b=2").
pub fn cookie_header(s: &str) -> String {
    const ATTRS: [&str; 7] = [
        "domain", "path", "expires", "max-age", "secure", "httponly", "samesite",
    ];
    let mut out = Vec::new();
    for part in s.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        if k.is_empty() || ATTRS.contains(&k.to_lowercase().as_str()) {
            continue;
        }
        // yt-dlp quotes values containing '=' (tt_chain_token="abc=="); the
        // quotes are not part of the value (TikTok answers 403 with them).
        let v = if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
            &v[1..v.len() - 1]
        } else {
            v
        };
        out.push(format!("{k}={v}"));
    }
    out.join("; ")
}

/// What yt-dlp knows about the song. `music_context`: the link is a music
/// service (YouTube Music, SoundCloud), see [`Basic::music_context`].
pub fn music_basic(info: &Info, music_context: bool) -> Basic {
    let mut b = Basic {
        title: info.title.clone(),
        track: info.track.clone(),
        album: info.album.clone(),
        release_year: info.release_year.max(0.0) as u32,
        duration: info.duration,
        thumbnail: info.thumbnail.clone(),
        music_context,
        license: crate::music::license_from(&info.license, &info.description),
        url: info.webpage_url.clone(),
        ..Default::default()
    };
    b.artist = if !info.artist.is_empty() {
        info.artist.clone()
    } else if !info.artists.is_empty() {
        info.artists.join(", ")
    } else {
        info.creator.clone()
    };
    b.uploader = if info.uploader.is_empty() {
        info.channel.clone()
    } else {
        info.uploader.clone()
    };
    // Prefer a square thumbnail (YouTube Music album art) when listed.
    let mut best = 0.0;
    for t in &info.thumbnails {
        if t.width > 0.0 && t.width == t.height && t.width > best {
            best = t.width;
            b.thumbnail = t.url.clone();
            b.thumb_square = true;
        }
    }
    b
}

/// Ranks audio sources: Opus/Vorbis sound better than AAC/MP3 at the same
/// bitrate; direct files beat HLS.
fn audio_score(f: &Format) -> f64 {
    let mut s = f.abr;
    if f.acodec == "opus" || f.acodec == "vorbis" {
        s *= 1.25;
    }
    if !f.is_hls() {
        s += 0.5;
    }
    s
}

/// The "audio only" choices:
///   - M4A: the original AAC stream copied as is (instant, lossless), or AAC
///     256 kbps when the source has no AAC;
///   - MP3 320 kbps and MP3 V0 encoded from the best source (usually Opus),
///     or the original MP3 copied when the source is MP3.
pub fn audio_options(info: &Info) -> Vec<MediaOption> {
    let mut aac: Option<&Format> = None;
    let mut best: Option<&Format> = None;
    for f in info
        .formats
        .iter()
        .filter(|f| f.usable() && f.is_audio_only() && !info.is_music_track(f))
    {
        if f.acodec.starts_with("mp4a")
            && aac.is_none_or(|a| f.abr > a.abr || (a.is_hls() && !f.is_hls()))
        {
            aac = Some(f);
        }
        if best.is_none_or(|b| audio_score(f) > audio_score(b)) {
            best = Some(f);
        }
    }
    if best.is_none() {
        // No audio-only stream (Instagram, TikTok...): the audio track of the
        // smallest muxed video.
        best = info
            .formats
            .iter()
            .filter(|f| f.usable() && f.is_muxed())
            .min_by_key(|f| f.size(info.duration).map_or(-1, i128::from));
    }
    if best.is_none() && !info.direct_url.is_empty() && info.formats.is_empty() {
        // Single-file result (generic extractor).
        let mut opts = audio_from_source(
            &info.direct_url,
            info.direct_ext == "m3u8",
            headers_from(&info.http_headers),
            info.duration,
        );
        for o in &mut opts {
            o.source = "ytdlp".into();
            o.group = info.webpage_url.clone();
        }
        return opts;
    }
    let Some(best) = best else { return Vec::new() };

    let mk = |src: &Format, fmt: AudioFormat, q: AudioQuality, label: String, kbps: f64| {
        let mut o = MediaOption::new(Kind::Audio, &src.url);
        o.audio_format = Some(fmt);
        o.audio_quality = Some(q);
        o.label = label;
        o.source_hls = src.is_hls();
        o.headers = headers_of(src);
        o.chunk_size = src.chunk_size();
        o.duration = info.duration;
        o.source = "ytdlp".into();
        o.group = info.webpage_url.clone();
        if q == AudioQuality::Copy {
            o.size = src.size(info.duration);
            o.size_exact = src.filesize > 0.0;
        } else if info.duration > 0.0 {
            o.size = Some((kbps * 1000.0 / 8.0 * info.duration) as u64);
        }
        o
    };

    let mut opts = Vec::new();
    match aac {
        Some(a) => opts.push(mk(
            a,
            AudioFormat::M4a,
            AudioQuality::Copy,
            format!("M4A · AAC {:.0} kbps · original", a.abr),
            a.abr,
        )),
        None => opts.push(mk(
            best,
            AudioFormat::M4a,
            AudioQuality::Aac256,
            "M4A · AAC 256 kbps".into(),
            256.0,
        )),
    }
    if best.acodec == "mp3" && best.is_audio_only() {
        opts.push(mk(
            best,
            AudioFormat::Mp3,
            AudioQuality::Copy,
            format!("MP3 · {:.0} kbps · original", best.abr),
            best.abr,
        ));
    } else {
        opts.push(mk(
            best,
            AudioFormat::Mp3,
            AudioQuality::Mp3_320,
            "MP3 · 320 kbps".into(),
            320.0,
        ));
        opts.push(mk(
            best,
            AudioFormat::Mp3,
            AudioQuality::Mp3V0,
            "MP3 · V0 (~245 kbps, smaller)".into(),
            245.0,
        ));
    }
    opts
}

/// Audio choices for a source that is a whole video (page scan, single-file
/// results): ffmpeg extracts and encodes its audio track.
pub fn audio_from_source(
    url: &str,
    hls: bool,
    headers: HeaderMap,
    duration: f64,
) -> Vec<MediaOption> {
    let mk = |fmt, q, label: &str, kbps: f64| {
        let mut o = MediaOption::new(Kind::Audio, url);
        o.audio_format = Some(fmt);
        o.audio_quality = Some(q);
        o.label = label.into();
        o.source_hls = hls;
        o.headers = headers.clone();
        o.duration = duration;
        if duration > 0.0 {
            o.size = Some((kbps * 1000.0 / 8.0 * duration) as u64);
        }
        o
    };
    vec![
        mk(
            AudioFormat::M4a,
            AudioQuality::Aac256,
            "M4A · AAC 256 kbps",
            256.0,
        ),
        mk(
            AudioFormat::Mp3,
            AudioQuality::Mp3_320,
            "MP3 · 320 kbps",
            320.0,
        ),
        mk(
            AudioFormat::Mp3,
            AudioQuality::Mp3V0,
            "MP3 · V0 (~245 kbps, smaller)",
            245.0,
        ),
    ]
}

/// The options of an [`Info`] as an [`ExtractResult`]: video options (ids
/// `y0`, `y1`...), audio options (`a0`...), the song metadata. Audio-only
/// sources (SoundCloud, Bandcamp) have no video options and succeed.
///
/// Fails with the [`video_options`] error when there is nothing at all.
pub fn to_result(info: &Info, music_context: bool) -> Result<ExtractResult> {
    let audio = audio_options(info);
    let opts = match video_options(info) {
        Ok(o) => o,
        Err(_) if !audio.is_empty() => Vec::new(),
        Err(e) => return Err(e),
    };
    let mut r = ExtractResult {
        page_url: info.webpage_url.clone(),
        title: info.title.clone(),
        thumbnail: info.thumbnail.clone(),
        extractor: info.extractor.clone(),
        options: opts,
        audio_options: audio,
        ..Default::default()
    };
    for (i, o) in r.options.iter_mut().enumerate() {
        o.id = format!("y{i}");
    }
    for (i, o) in r.audio_options.iter_mut().enumerate() {
        o.id = format!("a{i}");
    }
    let basic = music_basic(info, music_context);
    r.uploader = basic.uploader.clone();
    r.music = Some(basic);
    Ok(r)
}

// ---------------------------------------------------------------- errors

/// Maps yt-dlp's stderr to a short message. `platform` names the site
/// ("YouTube"); empty means "The site".
pub fn friendly_error(stderr: &str, platform: &str) -> String {
    let l = stderr.to_lowercase();
    let platform = if platform.is_empty() {
        "The site"
    } else {
        platform
    };
    let rules: [(&[&str], String); 15] = [
        // A yt-dlp older than the flags passed (e.g. --js-runtimes) prints
        // its usage and "yt-dlp: error: no such option", with no "ERROR:"
        // line. First, so "no such option: --cookies" is not read as a login.
        (
            &["no such option"],
            "yt-dlp is outdated. Update it (yt-dlp -U) and try again.".into(),
        ),
        // Instagram's deliberately ambiguous message.
        (
            &["rate-limit reached or login required"],
            format!(
                "{platform} rate-limited the access or requires login for this content. Try again in a few minutes."
            ),
        ),
        (
            &["private video", "this video is private", "is private"],
            "Private video: only the owner (or people they allowed) can watch it.".into(),
        ),
        (
            &[
                "sign in to confirm your age",
                "age-restricted",
                "age restricted",
                "inappropriate for some users",
            ],
            format!("Age-restricted video: requires signing in to {platform}."),
        ),
        (
            &["sign in to confirm you", "not a bot"],
            format!(
                "{platform} asked for a bot check for this IP. Try later or on another network."
            ),
        ),
        (
            &[
                "login required",
                "requires authentication",
                "log in",
                "login_required",
                "you need to log in",
                "cookies",
            ],
            format!("{platform} requires login for this content."),
        ),
        (
            &[
                "rate-limit",
                "rate limit",
                "too many requests",
                "http error 429",
                // YouTube's temporary block of an IP: "Video unavailable.
                // This content isn't available, try again later."
                "try again later",
            ],
            format!("{platform} is rate-limiting requests. Try again in a few minutes."),
        ),
        (
            &[
                "not available in your country",
                "geo restrict",
                "geo-restrict",
                "not available in your location",
            ],
            "Content blocked in your region.".into(),
        ),
        (
            &[
                "members-only",
                "join this channel",
                "premium",
                "requires payment",
                "paid",
            ],
            "Content for subscribers/members only.".into(),
        ),
        (
            &["drm"],
            "DRM-protected content: it cannot be downloaded.".into(),
        ),
        (
            &["live event will begin", "premieres in", "is upcoming"],
            "The live stream/premiere has not started yet.".into(),
        ),
        (
            &[
                "video unavailable",
                "this video is unavailable",
                "has been removed",
                "does not exist",
                "http error 404",
                "no longer available",
                "account has been terminated",
            ],
            "Video unavailable or removed.".into(),
        ),
        (
            &[
                "there is no video in this",
                "no video formats found",
                "no media found",
                "requested format is not available",
            ],
            "No video found at this link.".into(),
        ),
        (
            &["unsupported url"],
            "Link not supported by the extractor.".into(),
        ),
        (
            &[
                "unable to download webpage",
                "connection",
                "timed out",
                "name or service not known",
                "network is unreachable",
            ],
            format!("Network error while accessing {platform}."),
        ),
    ];
    for (keys, msg) in rules {
        if keys.iter().any(|k| l.contains(k)) {
            return msg;
        }
    }
    last_error(stderr).unwrap_or_else(|| format!("Failed to extract the video ({platform})."))
}

static ERROR_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^ERROR: (?:\[[^\]]+\] )?(?:[\w-]+: )?(.+)$").expect("valid regex")
});

/// The last "ERROR:" line without yt-dlp's prefixes.
fn last_error(stderr: &str) -> Option<String> {
    let m = ERROR_LINE.captures_iter(stderr).last()?;
    let mut msg = m[1].trim().to_string();
    if let Some(i) = msg.find("; please report")
        && i > 0
    {
        msg.truncate(i);
    }
    Some(msg)
}

/// Errors that mean "try the generic page scan".
pub fn is_unsupported(stderr: &str) -> bool {
    let l = stderr.to_lowercase();
    [
        "unsupported url",
        "no video formats found",
        "no media found",
        "there is no video",
    ]
    .iter()
    .any(|k| l.contains(k))
}

/// The API error code of a failed run.
pub fn classify(stderr: &str) -> ErrorCode {
    let s = stderr.to_lowercase();
    let has = |k: &str| s.contains(k);
    // YouTube's bot check on a datacenter IP says "Sign in to confirm you're
    // not a bot" and mentions cookies, but no user login would help: it is
    // the server's problem (cookies, PO token), not "signed-in users only".
    if has("not a bot") {
        ErrorCode::Failed
    } else if has("login")
        || has("sign in")
        || has("cookies")
        || has("private")
        || has("age-restricted")
    {
        ErrorCode::LoginRequired
    } else if has("404") || has("not found") || has("removed") || has("unavailable") {
        ErrorCode::NotFound
    } else {
        ErrorCode::Failed
    }
}

/// The [`Error::Extract`] of a failed run: [`classify`]'s code, the
/// [`friendly_error`] message and [`is_unsupported`].
pub fn run_error(stderr: &str, platform: &str) -> Error {
    Error::Extract {
        code: classify(stderr),
        message: friendly_error(stderr, platform),
        unsupported: is_unsupported(stderr),
    }
}

/// The last line of yt-dlp's stderr, at most 300 bytes (for logs).
pub fn last_line(s: &str) -> &str {
    let s = s.trim();
    let s = s.rsplit('\n').next().unwrap_or(s);
    let mut end = s.len().min(300);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ---------------------------------------------------------------- Android

/// One yt-dlp run made by someone else (the Android app runs yt-dlp from
/// Kotlin): the Go core's `ytdlp` API request, same JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RunOutput {
    /// Standard output (`yt-dlp -J`).
    pub json: String,
    /// Standard error.
    pub stderr: String,
    /// Exit code.
    pub exit_code: i32,
    /// The platform's display name, for messages ("YouTube").
    pub platform: String,
}

/// Turns a yt-dlp run into options without running anything (the Go
/// core's `ytdlp` API method).
///
/// Failures are [`Error::Extract`]; `unsupported` tells the caller to try
/// the page scan.
pub fn from_run(r: &RunOutput) -> Result<ExtractResult> {
    if r.exit_code != 0 || r.json.trim().is_empty() {
        return Err(run_error(&r.stderr, &r.platform));
    }
    let info = parse(r.json.as_bytes())?;
    let music = crate::link::host_of(&info.webpage_url).is_some_and(|h| {
        h == "music.youtube.com"
            || matches!(crate::link::detect(&h), crate::link::Platform::SoundCloud)
    });
    to_result(&info, music)
}

// ---------------------------------------------------------------- runner

/// A counting semaphore whose wait can be canceled.
#[derive(Debug)]
struct Semaphore {
    free: Mutex<usize>,
    cv: Condvar,
}

impl Semaphore {
    fn acquire(self: &Arc<Self>, cancel: &CancelToken) -> Result<Permit> {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            cancel.check()?;
            if *free > 0 {
                *free -= 1;
                return Ok(Permit(Arc::clone(self)));
            }
            free = self
                .cv
                .wait_timeout(free, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

struct Permit(Arc<Semaphore>);

impl Drop for Permit {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.0.cv.notify_one();
    }
}

/// One yt-dlp run (the Go `InfoResult`).
#[derive(Debug, Clone, Default)]
pub struct RunResult {
    /// Standard output: the JSON.
    pub json: Vec<u8>,
    /// Standard error, plus `ERROR: timed out` or the spawn error.
    pub stderr: String,
    /// Exit code (1 when it could not run or timed out).
    pub exit_code: i32,
    /// How long it took.
    pub elapsed: Duration,
}

impl RunResult {
    /// True when yt-dlp exited 0 with output.
    pub fn success(&self) -> bool {
        self.exit_code == 0 && !self.json.trim_ascii().is_empty()
    }

    /// The JSON, or the run's [`Error::Extract`] (see [`run_error`]).
    pub fn into_json(self, platform: &str) -> Result<Vec<u8>> {
        if self.success() {
            Ok(self.json)
        } else {
            Err(run_error(&self.stderr, platform))
        }
    }

    /// The same run in the Android request shape.
    pub fn to_output(&self, platform: &str) -> RunOutput {
        RunOutput {
            json: String::from_utf8_lossy(&self.json).into_owned(),
            stderr: self.stderr.clone(),
            exit_code: self.exit_code,
            platform: platform.into(),
        }
    }
}

/// Largest JSON read from yt-dlp (playlists of thousands of entries).
const MAX_JSON: usize = 64 << 20;

/// Runs the yt-dlp executable. Clones share the process limit.
///
/// ```no_run
/// use dvcore::{CancelToken, ytdlp::YtDlp};
/// let yt = YtDlp::new("yt-dlp").max_processes(4);
/// let run = yt.info("https://youtu.be/xyz", &CancelToken::new())?;
/// let opts = dvcore::ytdlp::from_run(&run.to_output("YouTube"))?;
/// # Ok::<(), dvcore::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct YtDlp {
    /// The executable ("yt-dlp" looks it up on the PATH).
    pub path: PathBuf,
    /// Arguments added to every run before the link (the CLI's
    /// `--cookies-from-browser`, `--remote-components`...).
    pub base_args: Vec<String>,
    /// `--js-runtimes` (YouTube's JS challenges), e.g. "node" or "deno".
    pub js_runtimes: Option<String>,
    /// `--cache-dir`; `None` passes `--no-cache-dir`.
    pub cache_dir: Option<PathBuf>,
    /// A Netscape cookies.txt of a YouTube account, used for YouTube links
    /// only. Each run gets its own copy because yt-dlp rewrites the file.
    pub cookies: Option<PathBuf>,
    /// `--extractor-args` values (a PO token provider's base URL...).
    pub extractor_args: Vec<String>,
    /// `--plugin-dirs` values.
    pub plugin_dirs: Vec<String>,
    /// Longest run; the process is killed after it.
    pub timeout: Duration,
    sem: Arc<Semaphore>,
    version: Arc<OnceLock<String>>,
}

impl YtDlp {
    /// A runner for `path` allowing 4 processes at once and 90 s per run.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        YtDlp {
            path: path.into(),
            base_args: Vec::new(),
            js_runtimes: None,
            cache_dir: None,
            cookies: None,
            extractor_args: Vec::new(),
            plugin_dirs: Vec::new(),
            timeout: Duration::from_secs(90),
            sem: Arc::new(Semaphore {
                free: Mutex::new(4),
                cv: Condvar::new(),
            }),
            version: Arc::new(OnceLock::new()),
        }
    }

    /// Takes the process limit and timeout from [`Limits`](crate::Limits)
    /// (`max_extractions`, `extract_timeout`).
    pub fn with_limits(self, l: &crate::Limits) -> Self {
        let mut y = self.max_processes(l.max_extractions);
        y.timeout = l.extract_timeout;
        y
    }

    /// Caps simultaneous processes (each is a Python VM); at least 1.
    pub fn max_processes(mut self, n: usize) -> Self {
        self.sem = Arc::new(Semaphore {
            free: Mutex::new(n.max(1)),
            cv: Condvar::new(),
        });
        self
    }

    /// `yt-dlp -J` for a single video.
    pub fn info(&self, url: &str, cancel: &CancelToken) -> Result<RunResult> {
        self.run(url, &[], cancel)
    }

    /// A flat search (a YouTube Music search URL): entries only, at most 10.
    pub fn search(&self, url: &str, cancel: &CancelToken) -> Result<RunResult> {
        self.run(url, &["--flat-playlist", "--playlist-end", "10"], cancel)
    }

    /// `yt-dlp -J` with `extra` arguments (`--yes-playlist`...).
    ///
    /// Waits for a free process slot. A failed or timed-out run is a
    /// [`RunResult`] with a nonzero exit code; `Err` only when `cancel`
    /// stopped it (the process is killed).
    pub fn run(&self, url: &str, extra: &[&str], cancel: &CancelToken) -> Result<RunResult> {
        let _permit = self.sem.acquire(cancel)?;
        let mut args: Vec<String> = [
            "-J",
            "--no-playlist",
            "--socket-timeout",
            "20",
            "--no-update",
            "--no-warnings",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        match &self.cache_dir {
            Some(d) => {
                args.push("--cache-dir".into());
                args.push(d.to_string_lossy().into_owned());
            }
            None => args.push("--no-cache-dir".into()),
        }
        if let Some(js) = &self.js_runtimes {
            args.push("--js-runtimes".into());
            args.push(js.clone());
        }
        for d in &self.plugin_dirs {
            args.push("--plugin-dirs".into());
            args.push(d.clone());
        }
        for a in &self.extractor_args {
            args.push("--extractor-args".into());
            args.push(a.clone());
        }
        args.extend(self.base_args.iter().cloned());
        let mut cookie_note = String::new();
        let _cookies = match &self.cookies {
            Some(c) if is_youtube(url) => match TempCopy::of(c) {
                Ok(t) => {
                    args.push("--cookies".into());
                    args.push(t.0.to_string_lossy().into_owned());
                    Some(t)
                }
                Err(e) => {
                    cookie_note =
                        format!("\nWARNING: cookies file unusable, running without it: {e}");
                    None
                }
            },
            _ => None,
        };
        args.extend(extra.iter().map(|s| s.to_string()));
        // "--" ends the options: a link can never be read as a flag.
        args.push("--".into());
        args.push(url.into());

        let mut cmd = Command::new(&self.path);
        cmd.args(&args).stdin(Stdio::null());
        let run_cancel = cancel.child_with_timeout(self.timeout);
        let t0 = std::time::Instant::now();
        match crate::process::run(&mut cmd, &run_cancel, MAX_JSON) {
            Ok(o) => Ok(RunResult {
                exit_code: o.code.unwrap_or(1),
                json: o.stdout,
                stderr: o.stderr + &cookie_note,
                elapsed: o.elapsed,
            }),
            Err(e) => match e.cancel_reason() {
                Some(CancelReason::Timeout) if !cancel.is_canceled() => Ok(RunResult {
                    stderr: "ERROR: timed out".into(),
                    exit_code: 1,
                    elapsed: t0.elapsed(),
                    ..Default::default()
                }),
                Some(_) => Err(e),
                None => Ok(RunResult {
                    stderr: format!("ERROR: could not run {}: {e}", self.path.display()),
                    exit_code: 1,
                    elapsed: t0.elapsed(),
                    ..Default::default()
                }),
            },
        }
    }

    /// [`run`](Self::run) returning the JSON, or [`run_error`] with
    /// `platform` in the message.
    pub fn json(
        &self,
        url: &str,
        extra: &[&str],
        platform: &str,
        cancel: &CancelToken,
    ) -> Result<Vec<u8>> {
        self.run(url, extra, cancel)?.into_json(platform)
    }

    /// yt-dlp's version (empty when it cannot run). Cached.
    pub fn version(&self) -> String {
        self.version
            .get_or_init(|| {
                let mut cmd = Command::new(&self.path);
                cmd.arg("--version").stdin(Stdio::null());
                let c = CancelToken::new().child_with_timeout(Duration::from_secs(20));
                crate::process::run(&mut cmd, &c, 4096)
                    .ok()
                    .filter(|o| o.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default()
            })
            .clone()
    }
}

/// YouTube and YouTube Music links (and their searches).
pub fn is_youtube(link: &str) -> bool {
    crate::link::host_of(link)
        .is_some_and(|h| crate::link::detect(&h) == crate::link::Platform::YouTube)
}

/// A private copy of a file, removed on drop.
struct TempCopy(PathBuf);

impl TempCopy {
    fn of(src: &Path) -> std::io::Result<Self> {
        static N: AtomicU64 = AtomicU64::new(0);
        let b = fs::read(src)?;
        let p = std::env::temp_dir().join(format!(
            "dvcore-ytdlp-cookies-{}-{}.txt",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut o = fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let t = TempCopy(p);
        std::io::Write::write_all(&mut o.open(&t.0)?, &b)?;
        Ok(t)
    }
}

impl Drop for TempCopy {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Info {
        parse(include_bytes!("../testdata/youtube.json")).unwrap()
    }

    fn fmt(id: &str, url: &str, ext: &str, proto: &str, v: &str, a: &str) -> Format {
        Format {
            id: id.into(),
            url: url.into(),
            ext: ext.into(),
            protocol: proto.into(),
            vcodec: v.into(),
            acodec: a.into(),
            ..Default::default()
        }
    }

    #[test]
    fn parses_nulls_and_floats() {
        let i = parse(br#"{"id":"x","title":null,"duration":12.5,"formats":[{"format_id":"1","height":null,"filesize":1.0e3,"has_drm":"maybe"}]}"#).unwrap();
        assert_eq!(i.title, "");
        assert_eq!(i.formats[0].filesize, 1000.0);
        assert_eq!(i.formats[0].height, 0.0);
    }

    #[test]
    fn playlist_yields_first_entry() {
        let i = parse(br#"{"_type":"playlist","title":"P","entries":[{"id":"a","title":""}]}"#)
            .unwrap();
        assert_eq!(i.id, "a");
        assert_eq!(i.title, "P");
    }

    #[test]
    fn video_options_prefer_h264_up_to_1080() {
        let opts = video_options(&fixture()).unwrap();
        let heights: Vec<u32> = opts.iter().map(|o| o.height).collect();
        assert_eq!(heights, vec![2160, 1080, 720, 360]);
        assert_eq!(opts[0].vcodec, "VP9"); // 4K exists only as VP9/AV1
        assert_eq!(opts[1].vcodec, "H.264");
        assert_eq!(opts[1].kind, Kind::Merge);
        // Paired with the AAC audio, which is native in MP4.
        assert_eq!(
            opts[1].audio_url.as_deref(),
            Some("https://example.com/140")
        );
        assert_eq!(opts[1].chunk_size, Some(10_485_760));
        assert!(opts[1].size_exact);
        assert_eq!(opts[1].size, Some(50_000_000 + 3_600_000));
        assert_eq!(opts[3].kind, Kind::Mp4); // muxed format 18
        assert_eq!(opts[1].label, "1080p · H.264");
        assert_eq!(opts[1].source, "ytdlp");
    }

    #[test]
    fn video_options_skip_drm_storyboards_and_drc() {
        let opts = video_options(&fixture()).unwrap();
        assert!(
            opts.iter()
                .all(|o| !o.url.contains("drm") && !o.url.contains("sb0"))
        );
    }

    // Go: TestOptionsSelection.
    #[test]
    fn options_selection() {
        let mut f = vec![
            fmt("140", "a140", "m4a", "https", "none", "mp4a.40.2"),
            fmt("251", "a251", "webm", "https", "none", "opus"),
            fmt("251-drc", "drc", "webm", "https", "none", "opus"),
            fmt("137", "v1080avc", "mp4", "https", "avc1.640028", "none"),
            fmt("248", "v1080vp9", "webm", "https", "vp9", "none"),
            fmt("313", "v2160vp9", "webm", "https", "vp9", "none"),
            fmt("401", "v2160av1", "mp4", "https", "av01.0.12M.08", "none"),
            fmt("18", "m360", "mp4", "https", "avc1.42001E", "mp4a.40.2"),
            fmt("sb0", "sb", "mhtml", "mhtml", "none", "none"),
            fmt(
                "hls-720",
                "h720",
                "mp4",
                "m3u8_native",
                "avc1.4d401f",
                "none",
            ),
            fmt(
                "hls-audio",
                "haudio",
                "mp4",
                "m3u8_native",
                "none",
                "mp4a.40.2",
            ),
        ];
        f[0].abr = 129.0;
        f[1].abr = 140.0;
        f[2].abr = 150.0;
        for (i, h, tbr) in [
            (3, 1080.0, 4000.0),
            (4, 1080.0, 3000.0),
            (5, 2160.0, 20000.0),
            (6, 2160.0, 18000.0),
            (7, 360.0, 500.0),
            (9, 720.0, 2000.0),
        ] {
            f[i].height = h;
            f[i].tbr = tbr;
            f[i].fps = if i == 9 { 0.0 } else { 30.0 };
        }
        f[3].filesize = 50_000_000.0;
        f[10].abr = 128.0;
        let info = Info {
            webpage_url: "https://example.com/v".into(),
            duration: 100.0,
            formats: f,
            ..Default::default()
        };
        let opts = video_options(&info).unwrap();
        let got: HashMap<u32, String> = opts
            .iter()
            .map(|o| {
                (
                    o.height,
                    format!(
                        "{}:{}+{}",
                        o.kind.name(),
                        o.url,
                        o.audio_url.as_deref().unwrap_or("")
                    ),
                )
            })
            .collect();
        assert_eq!(got[&2160], "merge:v2160vp9+a140");
        assert_eq!(got[&1080], "merge:v1080avc+a140");
        assert_eq!(got[&720], "hls:h720+haudio");
        assert_eq!(got[&360], "mp4:m360+");
        assert_eq!(opts[0].height, 2160);
        assert_eq!(opts[0].group, "https://example.com/v");
    }

    // Go: TestOptionsTikTokMusicTrack.
    #[test]
    fn tiktok_background_song_is_not_the_audio() {
        let mut f = vec![
            fmt("audio", "song", "m4a", "https", "none", "aac"),
            fmt("download", "wm", "mp4", "https", "h264", "aac"),
            fmt("h264_540p", "m540", "mp4", "https", "h264", "aac"),
            fmt("bytevc1_720p", "v720", "mp4", "https", "h265", "none"),
            fmt("bytevc1_1080p", "v1080", "mp4", "https", "h265", "none"),
        ];
        f[1].format_note = "watermarked".into();
        for (i, h, tbr, size) in [
            (2, 576.0, 255.0, 4e6),
            (3, 720.0, 380.0, 5e6),
            (4, 1080.0, 614.0, 9e6),
        ] {
            f[i].height = h;
            f[i].tbr = tbr;
            f[i].filesize = size;
        }
        let info = Info {
            extractor: "TikTok".into(),
            webpage_url: "https://www.tiktok.com/@u/video/1".into(),
            duration: 135.0,
            formats: f,
            ..Default::default()
        };
        let opts = video_options(&info).unwrap();
        let got: Vec<String> = opts
            .iter()
            .map(|o| {
                format!(
                    "{}:{}:{}+{}",
                    o.height,
                    o.kind.name(),
                    o.url,
                    o.audio_url.as_deref().unwrap_or("")
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                "1080:merge:v1080+m540",
                "720:merge:v720+m540",
                "576:mp4:m540+"
            ]
        );
        assert_eq!(opts[0].size, Some(13_000_000));
        assert!(audio_options(&info).iter().all(|o| o.url != "song"));
    }

    #[test]
    fn audio_options_copy_aac_and_encode_mp3_from_opus() {
        let opts = audio_options(&fixture());
        assert_eq!(opts.len(), 3);
        assert_eq!(opts[0].audio_format, Some(AudioFormat::M4a));
        assert_eq!(opts[0].audio_quality, Some(AudioQuality::Copy));
        assert_eq!(opts[0].url, "https://example.com/140");
        assert_eq!(opts[0].label, "M4A · AAC 129 kbps · original");
        assert_eq!(opts[1].audio_quality, Some(AudioQuality::Mp3_320));
        assert_eq!(opts[1].url, "https://example.com/251"); // Opus is the best source
        assert_eq!(opts[2].audio_quality, Some(AudioQuality::Mp3V0));
    }

    #[test]
    fn music_fields_and_square_cover() {
        let b = music_basic(&fixture(), true);
        assert_eq!(b.track, "Song");
        assert_eq!(b.artist, "Artist A, Artist B");
        assert_eq!(b.thumbnail, "https://example.com/square.jpg");
        assert!(b.thumb_square);
    }

    #[test]
    fn cookies_become_a_header() {
        assert_eq!(
            cookie_header(r#"a=1; Domain=.x.com; Path=/; tt="abc=="; Secure; b=2"#),
            "a=1; tt=abc==; b=2"
        );
        assert_eq!(
            cookie_header(
                "VISITOR=abc; Domain=.youtube.com; Path=/; Secure; Expires=123; PREF=f1=5; HttpOnly"
            ),
            "VISITOR=abc; PREF=f1=5"
        );
    }

    #[test]
    fn single_file_result() {
        let i = parse(br#"{"title":"t","url":"https://e.com/v.mp4","ext":"mp4","duration":10}"#)
            .unwrap();
        let o = video_options(&i).unwrap();
        assert_eq!(o.len(), 1);
        assert_eq!(o[0].kind, Kind::Mp4);
        assert_eq!(audio_options(&i).len(), 3);
    }

    #[test]
    fn live_is_rejected() {
        let i = parse(br#"{"is_live":true,"formats":[]}"#).unwrap();
        assert!(video_options(&i).is_err());
    }

    #[test]
    fn no_formats_is_unsupported() {
        let i = parse(br#"{"title":"t","formats":[]}"#).unwrap();
        let e = video_options(&i).unwrap_err();
        assert!(
            matches!(
                e,
                Error::Extract {
                    unsupported: true,
                    ..
                }
            ),
            "{e:?}"
        );
        assert_eq!(e.to_string(), NO_FORMATS);
    }

    #[test]
    fn friendly_errors() {
        assert_eq!(
            friendly_error("ERROR: [youtube] x: Private video. Sign in", "YouTube"),
            "Private video: only the owner (or people they allowed) can watch it."
        );
        assert!(
            friendly_error(
                "ERROR: [youtube] x: Sign in to confirm you\u{2019}re not a bot",
                "YouTube"
            )
            .contains("bot check")
        );
        // A temporary block, not a removed video.
        assert!(
            friendly_error(
                "ERROR: [youtube] x: Video unavailable. This content isn't available, try again later.",
                "YouTube Music"
            )
            .contains("rate-limiting")
        );
        assert_eq!(
            friendly_error("ERROR: [youtube] x: Video unavailable", "YouTube"),
            "Video unavailable or removed."
        );
        assert_eq!(
            friendly_error(
                "ERROR: [generic] x: Something odd; please report this issue",
                ""
            ),
            "Something odd"
        );
        assert!(is_unsupported("ERROR: Unsupported URL: https://x"));
        // Go: TestFriendlyError.
        for (input, want) in [
            (
                "ERROR: [youtube] abc: Sign in to confirm your age.",
                "Age-restricted",
            ),
            (
                "ERROR: [Instagram] xyz: Requested content is not available, rate-limit reached or login required",
                "rate-limited",
            ),
            (
                "ERROR: Unsupported URL: https://x.example/",
                "not supported",
            ),
            (
                "ERROR: [generic] weird thing happened; please report this issue",
                "weird thing happened",
            ),
            (
                "Usage: yt-dlp [OPTIONS] URL [URL...]\n\nyt-dlp: error: no such option: --js-runtimes",
                "outdated",
            ),
        ] {
            let got = friendly_error(input, "YouTube");
            assert!(got.contains(want), "{input:?} -> {got:?}");
        }
    }

    // Go: TestClassifyBotCheckIsNotLoginRequired.
    #[test]
    fn classify_bot_check_is_not_login_required() {
        let bot = "ERROR: [youtube] abc: Sign in to confirm you're not a bot. Use --cookies-from-browser or --cookies for the authentication.";
        assert_eq!(classify(bot), ErrorCode::Failed);
        assert_eq!(
            classify("ERROR: [youtube] abc: Private video. Sign in if you've been granted access"),
            ErrorCode::LoginRequired
        );
        assert_eq!(
            classify("ERROR: [youtube] abc: Video unavailable"),
            ErrorCode::NotFound
        );
    }

    #[test]
    fn android_run_output() {
        let ok = RunOutput {
            json: String::from_utf8(include_bytes!("../testdata/youtube.json").to_vec()).unwrap(),
            exit_code: 0,
            platform: "YouTube".into(),
            ..Default::default()
        };
        let r = from_run(&ok).unwrap();
        assert_eq!(r.options[0].id, "y0");
        assert_eq!(r.audio_options[0].id, "a0");
        assert!(r.music.is_some());

        let req: RunOutput = serde_json::from_str(
            r#"{"json":"","stderr":"ERROR: Unsupported URL: https://x","exitCode":1,"platform":"Link"}"#,
        )
        .unwrap();
        match from_run(&req).unwrap_err() {
            Error::Extract {
                unsupported,
                message,
                ..
            } => {
                assert!(unsupported);
                assert_eq!(message, "Link not supported by the extractor.");
            }
            e => panic!("{e:?}"),
        }
        // Audio-only sources (SoundCloud) have no video options.
        let audio = RunOutput {
            json: r#"{"title":"s","webpage_url":"https://soundcloud.com/a/b","formats":[{"format_id":"mp3","url":"https://x/a.mp3","ext":"mp3","protocol":"https","vcodec":"none","acodec":"mp3","abr":128}]}"#.into(),
            ..Default::default()
        };
        let r = from_run(&audio).unwrap();
        assert!(r.options.is_empty());
        assert_eq!(r.audio_options.len(), 2);
        assert!(r.music.as_ref().unwrap().music_context);
    }

    #[test]
    fn last_line_is_short() {
        assert_eq!(last_line("a\nb\n"), "b");
        assert_eq!(last_line(&"x".repeat(400)).len(), 300);
    }

    #[cfg(unix)]
    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("yt-dlp");
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn runner_passes_arguments_and_cookies() {
        let d = crate::testutil::temp_dir("ytdlp-args");
        let cookies = d.join("cookies.txt");
        fs::write(&cookies, "# Netscape").unwrap();
        // Prints its arguments (one per line) as the "JSON".
        let mut y = YtDlp::new(script(
            &d,
            r#"for a in "$@"; do echo "$a"; done; echo oops >&2"#,
        ));
        y.cookies = Some(cookies);
        y.js_runtimes = Some("node".into());
        y.cache_dir = Some(d.join("cache"));
        y.base_args = vec!["--no-progress".into()];
        let r = y.info("https://youtu.be/abc", &CancelToken::new()).unwrap();
        assert_eq!(r.exit_code, 0);
        let args = String::from_utf8(r.json).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(&args[..2], ["-J", "--no-playlist"]);
        assert!(args.contains(&"--js-runtimes") && args.contains(&"node"));
        assert!(args.contains(&"--no-progress"));
        let ci = args
            .iter()
            .position(|a| *a == "--cookies")
            .expect("cookies for YouTube");
        assert_ne!(Path::new(args[ci + 1]), d.join("cookies.txt"), "a copy");
        assert!(!Path::new(args[ci + 1]).exists(), "the copy is removed");
        assert_eq!(&args[args.len() - 2..], ["--", "https://youtu.be/abc"]);
        assert_eq!(r.stderr.trim(), "oops");
        // Other sites do not get the YouTube cookies.
        let r = y
            .search("https://soundcloud.com/x", &CancelToken::new())
            .unwrap();
        let s = String::from_utf8(r.json).unwrap();
        assert!(!s.contains("--cookies") && s.contains("--flat-playlist"));
    }

    #[cfg(unix)]
    #[test]
    fn runner_times_out_and_cancels() {
        let d = crate::testutil::temp_dir("ytdlp-timeout");
        let mut y = YtDlp::new(script(&d, "sleep 5")).max_processes(1);
        y.timeout = Duration::from_millis(200);
        let r = y.info("https://x", &CancelToken::new()).unwrap();
        assert_eq!(r.exit_code, 1);
        assert!(r.stderr.contains("timed out"));
        assert!(r.elapsed < Duration::from_secs(3));

        y.timeout = Duration::from_secs(30);
        let c = CancelToken::new();
        let c2 = c.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            c2.cancel(CancelReason::Canceled);
        });
        let e = y.info("https://x", &c).unwrap_err();
        assert_eq!(e.cancel_reason(), Some(CancelReason::Canceled));
    }

    #[cfg(unix)]
    #[test]
    fn runner_limits_processes() {
        let d = crate::testutil::temp_dir("ytdlp-sem");
        let y = YtDlp::new(script(&d, "sleep 0.3; echo '{}'")).max_processes(1);
        let t0 = std::time::Instant::now();
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| assert!(y.info("https://x", &CancelToken::new()).unwrap().success()));
            }
        });
        assert!(
            t0.elapsed() >= Duration::from_millis(850),
            "{:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn missing_executable_is_a_failed_run() {
        let r = YtDlp::new("/nonexistent/yt-dlp")
            .info("https://x", &CancelToken::new())
            .unwrap();
        assert_eq!(r.exit_code, 1);
        assert!(r.stderr.contains("could not run"));
        assert!(YtDlp::new("/nonexistent/yt-dlp").version().is_empty());
    }
}
