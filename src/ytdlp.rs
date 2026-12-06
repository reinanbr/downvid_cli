//! yt-dlp only extracts (`-J`); this module turns its JSON into download
//! options (port of the app's Go `ytdlp` package). Downloading and muxing
//! happen in DownVid itself.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Deserializer};

use crate::model::{AudioFormat, AudioQuality, DlOption, Kind};
use crate::music::Basic;
use crate::net::Headers;

/// null and missing fields both become the type's default.
fn nullable<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// The subset of yt-dlp's info dict that DownVid uses.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Info {
    #[serde(deserialize_with = "nullable")]
    pub id: String,
    #[serde(deserialize_with = "nullable")]
    pub title: String,
    #[serde(deserialize_with = "nullable")]
    pub thumbnail: String,
    #[serde(deserialize_with = "nullable")]
    pub duration: f64,
    #[serde(deserialize_with = "nullable")]
    pub uploader: String,
    #[serde(rename = "extractor_key", deserialize_with = "nullable")]
    pub extractor: String,
    #[serde(deserialize_with = "nullable")]
    pub webpage_url: String,
    #[serde(rename = "_type", deserialize_with = "nullable")]
    pub kind: String,
    #[serde(deserialize_with = "nullable")]
    pub formats: Vec<Format>,
    #[serde(deserialize_with = "nullable")]
    pub entries: Vec<Info>,
    #[serde(deserialize_with = "nullable")]
    pub is_live: bool,
    #[serde(deserialize_with = "nullable")]
    pub live_status: String,
    /// Single-format results.
    #[serde(rename = "url", deserialize_with = "nullable")]
    pub direct_url: String,
    #[serde(rename = "ext", deserialize_with = "nullable")]
    pub direct_ext: String,
    #[serde(deserialize_with = "nullable")]
    pub http_headers: HashMap<String, String>,
    #[serde(deserialize_with = "nullable")]
    pub playlist_count: f64,

    // Music fields (YouTube Music, SoundCloud, Bandcamp...).
    #[serde(deserialize_with = "nullable")]
    pub track: String,
    #[serde(deserialize_with = "nullable")]
    pub artist: String,
    #[serde(deserialize_with = "nullable")]
    pub artists: Vec<String>,
    #[serde(deserialize_with = "nullable")]
    pub creator: String,
    #[serde(deserialize_with = "nullable")]
    pub album: String,
    #[serde(deserialize_with = "nullable")]
    pub release_year: f64,
    #[serde(deserialize_with = "nullable")]
    pub channel: String,
    #[serde(deserialize_with = "nullable")]
    pub thumbnails: Vec<Thumbnail>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Thumbnail {
    #[serde(deserialize_with = "nullable")]
    pub url: String,
    #[serde(deserialize_with = "nullable")]
    pub width: f64,
    #[serde(deserialize_with = "nullable")]
    pub height: f64,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct DownloaderOptions {
    #[serde(deserialize_with = "nullable")]
    pub http_chunk_size: f64,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Format {
    #[serde(rename = "format_id", deserialize_with = "nullable")]
    pub id: String,
    #[serde(deserialize_with = "nullable")]
    pub url: String,
    #[serde(deserialize_with = "nullable")]
    pub ext: String,
    #[serde(deserialize_with = "nullable")]
    pub protocol: String,
    #[serde(deserialize_with = "nullable")]
    pub vcodec: String,
    #[serde(deserialize_with = "nullable")]
    pub acodec: String,
    #[serde(deserialize_with = "nullable")]
    pub height: f64,
    #[serde(deserialize_with = "nullable")]
    pub width: f64,
    #[serde(deserialize_with = "nullable")]
    pub fps: f64,
    #[serde(deserialize_with = "nullable")]
    pub tbr: f64,
    #[serde(deserialize_with = "nullable")]
    pub abr: f64,
    #[serde(deserialize_with = "nullable")]
    pub filesize: f64,
    #[serde(rename = "filesize_approx", deserialize_with = "nullable")]
    pub filesize_approx: f64,
    #[serde(rename = "http_headers", deserialize_with = "nullable")]
    pub headers: HashMap<String, String>,
    #[serde(deserialize_with = "nullable")]
    pub cookies: String,
    /// true, false or "maybe".
    pub has_drm: serde_json::Value,
    #[serde(deserialize_with = "nullable")]
    pub format_note: String,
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
                && matches!(self.ext.as_str(), "m4a" | "mp3" | "opus" | "ogg" | "oga" | "aac" | "weba" | "flac" | "wav"))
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

    /// Filters out what DownVid cannot fetch: DRM, storyboards, segment lists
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

/// Decodes yt-dlp -J output. Playlists yield their first entry.
pub fn parse(data: &[u8]) -> Result<Info> {
    let info: Info =
        serde_json::from_slice(data).map_err(|e| anyhow!("invalid yt-dlp output: {e}"))?;
    if info.kind == "playlist" && !info.entries.is_empty() {
        let mut first = info.entries[0].clone();
        if first.title.is_empty() {
            first.title = info.title.clone();
        }
        return Ok(first);
    }
    Ok(info)
}

/// Shortens yt-dlp codec strings for labels.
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

/// Builds the quality list: one option per height, choosing the best
/// codec/fps and pairing video-only streams with the best compatible audio.
pub fn video_options(info: &Info) -> Result<Vec<DlOption>> {
    if info.is_live || info.live_status == "is_live" {
        bail!("live streams are not supported");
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
        .filter(|f| f.usable() && !(clean > 0 && is_watermarked(f)))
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

    // Grouped by height; formats without one (Facebook "hd"/"sd") by id.
    let mut by_height: HashMap<String, (DlOption, f64)> = HashMap::new();
    for f in video {
        let height = f.height.max(0.0) as u32;
        let mut o = DlOption::new(Kind::Mp4, &f.url);
        o.height = height;
        o.fps = f.fps;
        o.vcodec = codec_name(&f.vcodec);
        o.headers = headers_of(f);
        o.chunk_size = f.chunk_size();
        o.duration = info.duration;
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
            let Some(a) = best_audio(false) else { continue };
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

    let mut opts: Vec<DlOption> = by_height.into_values().map(|(o, _)| o).collect();
    opts.sort_by(|a, b| b.height.cmp(&a.height).then_with(|| a.label.cmp(&b.label)));
    if opts.is_empty() {
        bail!("no video format available");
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
fn headers_of(f: &Format) -> Headers {
    let mut h: Headers = f
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let c = cookie_header(&f.cookies);
    if !c.is_empty() {
        h.insert("Cookie".into(), c);
    }
    h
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

/// What yt-dlp knows about the song.
pub fn music_basic(info: &Info, music_context: bool) -> Basic {
    let mut b = Basic {
        title: info.title.clone(),
        track: info.track.clone(),
        album: info.album.clone(),
        release_year: info.release_year as u32,
        duration: info.duration,
        thumbnail: info.thumbnail.clone(),
        music_context,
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
pub fn audio_options(info: &Info) -> Vec<DlOption> {
    let mut aac: Option<&Format> = None;
    let mut best: Option<&Format> = None;
    for f in info
        .formats
        .iter()
        .filter(|f| f.usable() && f.is_audio_only())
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
        let size = |f: &Format| f.size(info.duration).unwrap_or(u64::MAX);
        best = info
            .formats
            .iter()
            .filter(|f| f.usable() && f.is_muxed())
            .min_by_key(|f| size(f));
    }
    if best.is_none() && !info.direct_url.is_empty() && info.formats.is_empty() {
        // Single-file result (generic extractor).
        return audio_from_source(
            &info.direct_url,
            info.direct_ext == "m3u8",
            headers_from(&info.http_headers),
            info.duration,
        );
    }
    let Some(best) = best else { return Vec::new() };

    let mk = |src: &Format, fmt: AudioFormat, q: AudioQuality, label: String, kbps: f64| {
        let mut o = DlOption::new(Kind::Audio, &src.url);
        o.audio_format = Some(fmt);
        o.audio_quality = Some(q);
        o.label = label;
        o.source_hls = src.is_hls();
        o.headers = headers_of(src);
        o.chunk_size = src.chunk_size();
        o.duration = info.duration;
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

fn headers_from(m: &HashMap<String, String>) -> Headers {
    m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Audio choices for a source that is a whole video (page scan, single-file
/// results): ffmpeg extracts and encodes its audio track.
pub fn audio_from_source(url: &str, hls: bool, headers: Headers, duration: f64) -> Vec<DlOption> {
    let mk = |fmt, q, label: &str, kbps: f64| {
        let mut o = DlOption::new(Kind::Audio, url);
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

// ---------------------------------------------------------------- errors

/// Maps yt-dlp's stderr to a short message. `platform` names the site.
pub fn friendly_error(stderr: &str, platform: &str) -> String {
    let l = stderr.to_lowercase();
    let platform = if platform.is_empty() {
        "The site"
    } else {
        platform
    };
    let rules: [(&[&str], String); 14] = [
        // Instagram's deliberately ambiguous message.
        (
            &["rate-limit reached or login required"],
            format!(
                "{platform} rate-limited the access or requires login for this content. Try again in a few minutes, or pass --cookies-from-browser."
            ),
        ),
        (
            &["private video", "this video is private", "is private"],
            "Private video — only the owner (or people they allowed) can watch it.".into(),
        ),
        (
            &[
                "sign in to confirm your age",
                "age-restricted",
                "age restricted",
                "inappropriate for some users",
            ],
            format!(
                "Age-restricted video — requires signing in to {platform} (--cookies-from-browser)."
            ),
        ),
        (
            &["sign in to confirm you", "not a bot"],
            format!(
                "{platform} asked for a bot check for this IP. Try later, on another network, or with --cookies-from-browser."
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
            format!("{platform} requires login for this content (--cookies-from-browser)."),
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
            "DRM-protected content — it cannot be downloaded.".into(),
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

static ERROR_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^ERROR: (?:\[[^\]]+\] )?(?:[\w-]+: )?(.+)$").unwrap());

/// The last "ERROR:" line without yt-dlp's prefixes.
fn last_error(stderr: &str) -> Option<String> {
    let m = ERROR_LINE.captures_iter(stderr).last()?;
    let mut msg = m[1].trim().to_string();
    if let Some(i) = msg.find("; please report") {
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

// ---------------------------------------------------------------- runner

/// A ready-to-run yt-dlp with the arguments every call shares.
#[derive(Debug, Clone)]
pub struct YtDlp {
    pub path: PathBuf,
    pub base_args: Vec<String>,
}

/// yt-dlp exited with an error; stderr is kept for messages and fallbacks.
#[derive(Debug)]
pub struct ExtractError {
    pub stderr: String,
}

impl std::fmt::Display for ExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&friendly_error(&self.stderr, ""))
    }
}

impl std::error::Error for ExtractError {}

impl YtDlp {
    /// Runs `yt-dlp -J <url>` and returns its JSON.
    pub fn json(&self, url: &str, extra: &[&str]) -> Result<Vec<u8>> {
        let mut cmd = Command::new(&self.path);
        cmd.arg("-J")
            .args(&self.base_args)
            .args(extra)
            .arg("--")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if std::env::var_os("DOWNVID_DEBUG").is_some() {
            eprintln!("debug: {:?}", cmd);
        }
        let out = cmd
            .output()
            .map_err(|e| anyhow!("could not run {}: {e}", self.path.display()))?;
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if std::env::var_os("DOWNVID_DEBUG").is_some() && !stderr.is_empty() {
            eprintln!("debug: yt-dlp stderr:\n{stderr}");
        }
        if !out.status.success() || out.stdout.is_empty() {
            return Err(ExtractError { stderr }.into());
        }
        Ok(out.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Info {
        parse(include_bytes!("../tests/fixtures/youtube.json")).unwrap()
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
    }

    #[test]
    fn video_options_skip_drm_storyboards_and_drc() {
        let opts = video_options(&fixture()).unwrap();
        assert!(
            opts.iter()
                .all(|o| !o.url.contains("drm") && !o.url.contains("sb0"))
        );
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
    fn friendly_errors() {
        assert_eq!(
            friendly_error("ERROR: [youtube] x: Private video. Sign in", "YouTube"),
            "Private video — only the owner (or people they allowed) can watch it."
        );
        assert!(
            friendly_error(
                "ERROR: [youtube] x: Sign in to confirm you’re not a bot",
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
    }
}
