//! The HLS downloader: parallel segment fetches streamed to disk, then one
//! MP4 assembled by ffmpeg (when given) or by the built-in remuxer.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use super::{ByteRange, Playlist, Segment, best_variant, decrypt_aes128, fetch_playlist_with};
use crate::cancel::CancelToken;
use crate::config::{Limits, clamp_connections};
use crate::error::{Error, Result, ResultExt, bail};
use crate::media::{self, Ffmpeg, Rendition, SegmentFormat};
use crate::net::{self, Headers};
use crate::process::Feed;
use crate::progress::{Phase, Progress};

/// An HLS download.
#[derive(Debug, Clone)]
pub struct HlsRequest {
    /// Media playlist, or master playlist (its best variant is used).
    pub playlist_url: String,
    /// Separate audio media playlist (overrides the master's choice).
    pub audio_url: Option<String>,
    /// Request headers for playlists, keys and segments.
    pub headers: Headers,
    /// The final `.mp4`.
    pub out: PathBuf,
    /// Scratch space for segments. Kept when the download fails or is
    /// canceled, so the next attempt reuses finished segments; removed
    /// after success.
    pub tmp_dir: PathBuf,
    /// ffmpeg, when available, assembles the MP4; the built-in remuxer is
    /// the fallback.
    pub ffmpeg: Option<Ffmpeg>,
    /// Segments fetched in parallel (clamped to 1..=16).
    pub connections: usize,
    /// Attempts per segment.
    pub retries: u32,
    /// Largest segment accepted (and largest encrypted segment decrypted in
    /// memory).
    pub max_segment_size: u64,
    /// Refuse downloads past this many bytes.
    pub max_size: Option<u64>,
    /// Write buffer per segment file.
    pub write_buffer: usize,
}

impl HlsRequest {
    /// A request with the settings of `limits`.
    pub fn new(
        playlist_url: impl Into<String>,
        out: impl Into<PathBuf>,
        tmp_dir: impl Into<PathBuf>,
        limits: &Limits,
    ) -> Self {
        HlsRequest {
            playlist_url: playlist_url.into(),
            audio_url: None,
            headers: Headers::new(),
            out: out.into(),
            tmp_dir: tmp_dir.into(),
            ffmpeg: None,
            connections: limits.clamped_connections(),
            retries: limits.retries.max(1) + 1,
            max_segment_size: limits.max_segment_size,
            max_size: limits.max_file_size,
            write_buffer: limits.write_buffer.clamp(8 << 10, 4 << 20),
        }
    }
}

/// The assembled MP4.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HlsResult {
    /// The output path.
    pub path: PathBuf,
    /// Its size in bytes.
    pub size: u64,
    /// Duration in milliseconds.
    pub duration_ms: u64,
    /// Set when something was left out (e.g. an audio rendition in a format
    /// the built-in remuxer cannot read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Downloads every segment and assembles an MP4 at `req.out`. `progress`
/// gets segment counts, bytes and an estimated total; `cancel` stops the
/// fetches (finished segments stay in `tmp_dir` for a later attempt) and
/// kills ffmpeg.
pub fn download(req: &HlsRequest, progress: &Progress, cancel: &CancelToken) -> Result<HlsResult> {
    let res = run(req, progress, cancel)?;
    let _ = fs::remove_dir_all(&req.tmp_dir);
    Ok(res)
}

fn run(req: &HlsRequest, progress: &Progress, cancel: &CancelToken) -> Result<HlsResult> {
    progress.set_phase(Phase::Downloading);
    let (video, master_audio) = load_media(req, &req.playlist_url, cancel)?;
    let audio_url = req.audio_url.clone().or(master_audio);
    check_downloadable(&video)?;
    let audio = match &audio_url {
        Some(u) => {
            let (pl, _) = load_media(req, u, cancel).context("audio playlist")?;
            check_downloadable(&pl)?;
            Some(pl)
        }
        None => None,
    };
    fs::create_dir_all(&req.tmp_dir)?;

    let mut jobs = jobs_of(&video, &req.tmp_dir, "v");
    let n_video = jobs.len();
    if let Some(a) = &audio {
        jobs.extend(jobs_of(a, &req.tmp_dir, "a"));
    }
    fetch_all(req, &jobs, progress, cancel)?;
    let (vjobs, ajobs) = jobs.split_at(n_video);
    let vfiles: Vec<PathBuf> = vjobs.iter().map(|j| j.1.clone()).collect();
    let afiles: Vec<PathBuf> = ajobs.iter().map(|j| j.1.clone()).collect();

    progress.set_phase(Phase::Muxing);
    let vfmt = media::sniff_file(&vfiles[0])?;
    let afmt = match afiles.first() {
        Some(f) => media::sniff_file(f)?,
        None => SegmentFormat::Unknown,
    };
    let vinit = init_file(req, &video, vfmt, "v", cancel)?;
    let ainit = match &audio {
        Some(a) => init_file(req, a, afmt, "a", cancel)?,
        None => None,
    };
    let vr = Rendition {
        init: vinit,
        segments: vfiles,
        format: vfmt,
    };
    let ar = audio.as_ref().map(|_| Rendition {
        init: ainit,
        segments: afiles,
        format: afmt,
    });
    assemble(req, &video, &vr, ar.as_ref(), cancel)
}

fn load_media(
    req: &HlsRequest,
    url: &str,
    cancel: &CancelToken,
) -> Result<(Playlist, Option<String>)> {
    let pl = fetch_playlist_with(url, &req.headers, cancel)?;
    if !pl.master {
        return Ok((pl, None));
    }
    let v = best_variant(&pl.variants)
        .ok_or_else(|| Error::Other("master playlist without variants".into()))?;
    let audio = v.audio_url.clone();
    Ok((fetch_playlist_with(&v.url, &req.headers, cancel)?, audio))
}

pub(crate) fn check_downloadable(pl: &Playlist) -> Result<()> {
    if pl.is_live() {
        return Err(Error::Extract {
            code: crate::ErrorCode::Unsupported,
            message: "live streams are not supported (the playlist has no #EXT-X-ENDLIST)".into(),
            unsupported: true,
        });
    }
    if pl.segments.is_empty() {
        bail!("the playlist has no segments");
    }
    if let Some(k) = pl
        .segments
        .iter()
        .filter_map(|s| s.key.as_ref())
        .find(|k| k.method != "AES-128")
    {
        return Err(Error::Extract {
            code: crate::ErrorCode::Unsupported,
            message: format!("protected content ({}, DRM) cannot be downloaded", k.method),
            unsupported: true,
        });
    }
    Ok(())
}

fn jobs_of(pl: &Playlist, tmp: &Path, prefix: &str) -> Vec<(Segment, PathBuf)> {
    pl.segments
        .iter()
        .enumerate()
        .map(|(i, s)| (s.clone(), tmp.join(format!("{prefix}_{i:05}.seg"))))
        .collect()
}

fn request_headers(base: &Headers, range: Option<ByteRange>) -> Headers {
    let mut h = base.clone();
    h.set("Accept-Encoding", "identity");
    if let Some(r) = range {
        h.set(
            "Range",
            format!("bytes={}-{}", r.offset, r.offset + r.length.max(1) - 1),
        );
    }
    h
}

/// The init section of an fMP4 rendition, fetched once into `tmp_dir`.
fn init_file(
    req: &HlsRequest,
    pl: &Playlist,
    fmt: SegmentFormat,
    prefix: &str,
    cancel: &CancelToken,
) -> Result<Option<PathBuf>> {
    let Some(m) = pl.segments.first().and_then(|s| s.map.as_ref()) else {
        return Ok(None);
    };
    if fmt != SegmentFormat::Fmp4 {
        return Ok(None);
    }
    let p = req.tmp_dir.join(format!("{prefix}.init"));
    if fs::metadata(&p).is_ok_and(|m| m.len() > 0) {
        return Ok(Some(p));
    }
    let h = request_headers(&req.headers, m.range);
    let (b, _) = net::retry_until(req.retries, "init segment", cancel, || {
        net::get_bytes(&m.url, &h, 64 << 20)
    })?;
    write_atomic(&p, &b)?;
    Ok(Some(p))
}

fn write_atomic(p: &Path, b: &[u8]) -> Result<()> {
    let tmp = p.with_extension("part");
    fs::write(&tmp, b)?;
    fs::rename(&tmp, p)?;
    Ok(())
}

/// Fetches the segments with `req.connections` workers. A failure stops
/// every worker; finished segments stay on disk.
fn fetch_all(
    req: &HlsRequest,
    jobs: &[(Segment, PathBuf)],
    progress: &Progress,
    cancel: &CancelToken,
) -> Result<()> {
    let total = jobs.len() as u32;
    progress.set_segments(0, total);
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    let first_err: Mutex<Option<Error>> = Mutex::new(None);
    let keys: Mutex<HashMap<String, [u8; 16]>> = Mutex::new(HashMap::new());
    let stop = cancel.child();
    let workers = clamp_connections(req.connections).min(jobs.len()).max(1);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                while !abort.load(Ordering::Relaxed) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((seg, path)) = jobs.get(i) else {
                        return;
                    };
                    let r = fetch_segment(req, seg, path, &keys, progress, &stop).and_then(|()| {
                        let d = done.fetch_add(1, Ordering::Relaxed) as u64 + 1;
                        progress.segment_done();
                        progress.set_total_estimate(progress.bytes() / d * u64::from(total));
                        match req.max_size {
                            Some(m) if progress.bytes() > m => Err(Error::TooLarge { limit: m }),
                            _ => Ok(()),
                        }
                    });
                    if let Err(e) = r {
                        abort.store(true, Ordering::Relaxed);
                        stop.cancel(crate::CancelReason::Canceled);
                        let mut g = first_err.lock().unwrap_or_else(|p| p.into_inner());
                        // A worker stopped by another's failure is not the cause.
                        if g.is_none() || g.as_ref().is_some_and(|x| x.cancel_reason().is_some()) {
                            *g = Some(e.context(format!("segment {}", seg.seq)));
                        }
                        return;
                    }
                }
            });
        }
    });
    cancel.check()?;
    match first_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn fetch_segment(
    req: &HlsRequest,
    seg: &Segment,
    path: &Path,
    keys: &Mutex<HashMap<String, [u8; 16]>>,
    progress: &Progress,
    cancel: &CancelToken,
) -> Result<()> {
    // Segments are written through a rename, so an existing file is whole.
    if let Ok(m) = fs::metadata(path)
        && m.len() > 0
    {
        progress.add_bytes(m.len());
        return Ok(());
    }
    let h = request_headers(&req.headers, seg.range);
    match &seg.key {
        None => net::retry_until(req.retries, "segment", cancel, || {
            stream_segment(req, &seg.url, &h, path, progress, cancel)
        }),
        Some(k) => {
            let key = key_for(req, &k.uri, keys, cancel)?;
            let iv = k.iv.unwrap_or_else(|| {
                let mut iv = [0u8; 16];
                iv[8..].copy_from_slice(&seg.seq.to_be_bytes());
                iv
            });
            let (data, _) = net::retry_until(req.retries, "segment", cancel, || {
                net::get_bytes(&seg.url, &h, req.max_segment_size)
            })?;
            let data = decrypt_aes128(data, &key, &iv)?;
            net::ensure_not_html(&data, &seg.url)?;
            write_atomic(path, &data)?;
            progress.add_bytes(data.len() as u64);
            Ok(())
        }
    }
}

/// Streams one segment to `<path>.part` with a fixed buffer, then renames
/// it. Bytes count in `progress` as they arrive and are taken back if the
/// attempt fails.
fn stream_segment(
    req: &HlsRequest,
    url: &str,
    h: &Headers,
    path: &Path,
    progress: &Progress,
    cancel: &CancelToken,
) -> Result<()> {
    let mut counted = 0u64;
    let r = (|| -> Result<()> {
        let mut resp = net::get(url, h)?;
        let mut body = resp
            .body_mut()
            .with_config()
            .limit(req.max_segment_size)
            .reader();
        let tmp = path.with_extension("part");
        let mut w = BufWriter::with_capacity(req.write_buffer, File::create(&tmp)?);
        let mut buf = vec![0u8; 64 << 10];
        let mut first = true;
        loop {
            cancel.check()?;
            let n = body
                .read(&mut buf)
                .map_err(|e| Error::Network(format!("reading segment: {e}")))?;
            if n == 0 {
                break;
            }
            if first {
                net::ensure_not_html(&buf[..n], url)?;
                first = false;
            }
            w.write_all(&buf[..n])?;
            counted += n as u64;
            progress.add_bytes(n as u64);
        }
        w.flush()?;
        drop(w);
        if counted == 0 {
            return Err(Error::Network("empty segment".into()));
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if r.is_err() {
        progress.sub_bytes(counted);
    }
    r
}

fn key_for(
    req: &HlsRequest,
    uri: &str,
    keys: &Mutex<HashMap<String, [u8; 16]>>,
    cancel: &CancelToken,
) -> Result<[u8; 16]> {
    if let Some(k) = keys.lock().unwrap_or_else(|p| p.into_inner()).get(uri) {
        return Ok(*k);
    }
    let (b, _) = net::retry_until(req.retries, "AES key", cancel, || {
        net::get_bytes(uri, &req.headers, 4096)
    })?;
    let key: [u8; 16] = b
        .as_slice()
        .try_into()
        .map_err(|_| Error::Media(format!("AES key has {} bytes (expected 16)", b.len())))?;
    keys.lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(uri.to_string(), key);
    Ok(key)
}

/// Writes a rendition (init section, then segments) into `w`.
fn write_rendition(r: &Rendition, w: &mut dyn Write) -> std::io::Result<()> {
    for p in r.init.iter().chain(&r.segments) {
        std::io::copy(&mut File::open(p)?, w)?;
    }
    Ok(())
}

fn join_rendition(r: &Rendition, out: &Path) -> Result<()> {
    let mut w = BufWriter::with_capacity(256 << 10, File::create(out)?);
    write_rendition(r, &mut w)?;
    w.flush()?;
    Ok(())
}

fn assemble(
    req: &HlsRequest,
    video: &Playlist,
    vr: &Rendition,
    ar: Option<&Rendition>,
    cancel: &CancelToken,
) -> Result<HlsResult> {
    let playlist_ms = (video.total_duration * 1000.0) as u64;
    if let Some(ff) = req.ffmpeg.as_ref().filter(|f| f.available()) {
        match assemble_ffmpeg(req, ff, vr, ar, cancel) {
            Ok(()) => return finish(req, playlist_ms, None),
            Err(e) if e.cancel_reason().is_some() => return Err(e),
            Err(_) => {} // the built-in remuxer gets a try
        }
    }
    let mut warning = None;
    let audio = match ar {
        Some(a) if a.format == SegmentFormat::Unknown => {
            warning = Some("the separate audio is in a format the built-in remuxer cannot read; saved the video only".into());
            None
        }
        a => a,
    };
    match media::remux_hls(vr, audio, &req.out, cancel) {
        Ok(st) => finish(req, st.duration_ms.max(1), warning),
        Err(e) if e.cancel_reason().is_some() => Err(e),
        Err(e) if vr.format == SegmentFormat::Fmp4 => {
            // Keep the fragmented MP4 as is (video rendition only).
            join_rendition(vr, &req.out)?;
            let w = if audio.is_some() {
                format!("could not merge the separate audio ({e}); saved the video only")
            } else {
                format!("saved as fragmented MP4 ({e})")
            };
            finish(req, playlist_ms, Some(w))
        }
        Err(e) => Err(e.context("MP4 conversion")),
    }
}

/// ffmpeg copies the streams: the video rendition through its standard
/// input, the audio rendition joined into one file. If the pipe fails, both
/// are joined into files first.
fn assemble_ffmpeg(
    req: &HlsRequest,
    ff: &Ffmpeg,
    vr: &Rendition,
    ar: Option<&Rendition>,
    cancel: &CancelToken,
) -> Result<()> {
    let ajoin = req.tmp_dir.join("audio.join");
    let mut others: Vec<&Path> = Vec::new();
    if let Some(a) = ar {
        join_rendition(a, &ajoin)?;
        others.push(&ajoin);
    }
    let v = vr.clone();
    let feed: Feed = Box::new(move |stdin| write_rendition(&v, stdin));
    let r = ff.copy_feed_to_mp4(feed, &others, &req.out, cancel);
    match r {
        Err(e) if e.cancel_reason().is_none() => {
            let vjoin = req.tmp_dir.join("video.join");
            join_rendition(vr, &vjoin)?;
            let mut inputs: Vec<&Path> = vec![&vjoin];
            inputs.extend(others);
            ff.copy_to_mp4(&inputs, &req.out, cancel)
        }
        r => r,
    }
}

fn finish(req: &HlsRequest, duration_ms: u64, warning: Option<String>) -> Result<HlsResult> {
    let size = fs::metadata(&req.out)?.len();
    Ok(HlsResult {
        path: req.out.clone(),
        size,
        duration_ms,
        warning,
    })
}

#[cfg(test)]
#[path = "download_tests.rs"]
mod tests;
