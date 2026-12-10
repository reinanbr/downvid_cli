//! One attempt of a job: the download (and conversion) by kind, with a
//! progress ticker. The manager turns the outcome into the job state.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::{Event, EventType, Request};
use crate::cancel::CancelToken;
use crate::config::Limits;
use crate::error::{Error, Result, ResultExt};
use crate::hls::{self, HlsRequest, HlsResult};
use crate::media::{self, AudioSpec, Ffmpeg, Tags};
use crate::model::{AudioFormat, AudioQuality, Kind};
use crate::net::{self, DownloadOptions, Headers};
use crate::progress::{Phase, Progress};

/// The progress of an attempt: the main meter plus one per parallel input
/// (merge jobs fetch video and audio at once).
struct Meter {
    main: Arc<Progress>,
    parts: Vec<Arc<Progress>>,
}

impl Meter {
    fn event(&self, estimate: bool) -> Event {
        let s = self.main.snapshot();
        let (bytes, total) = if self.parts.is_empty() {
            (s.bytes, s.total.map_or(-1, |t| t as i64))
        } else {
            let totals: Option<u64> = self.parts.iter().map(|p| p.total()).sum();
            (
                self.parts.iter().map(|p| p.bytes()).sum::<u64>() + s.bytes,
                totals.map_or(-1, |t| t as i64),
            )
        };
        let mut ev = Event {
            kind: EventType::Progress,
            bytes,
            total,
            total_estimate: estimate || s.total_estimate,
            segments_done: s.segments_done,
            segments_total: s.segments_total,
            phase: Some(s.phase),
            ..Event::default()
        };
        ev.percent = if s.phase == Phase::Converting {
            s.percent
        } else if ev.segments_total > 0 {
            100.0 * f64::from(ev.segments_done) / f64::from(ev.segments_total)
        } else if total > 0 {
            100.0 * bytes as f64 / total as f64
        } else {
            0.0
        };
        ev
    }
}

/// What a finished attempt produced.
pub(crate) type Outcome = HlsResult;

fn tmp_of(req: &Request) -> PathBuf {
    req.tmp_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| suffixed(&req.out_path, ".parts"))
}

pub(crate) fn suffixed(p: &Path, s: &str) -> PathBuf {
    let mut o = p.as_os_str().to_owned();
    o.push(s);
    PathBuf::from(o)
}

fn options(req: &Request, limits: &Limits, keep_done: bool) -> DownloadOptions {
    let mut o = DownloadOptions::from_limits(limits);
    if req.connections > 0 {
        o.connections = req.connections;
    }
    o.chunk_size = (req.chunk_size > 0).then_some(req.chunk_size);
    o.keep_done = keep_done;
    o
}

/// Runs one attempt, emitting progress every 500 ms through `emit`.
pub(crate) fn run(
    req: &Request,
    limits: &Limits,
    ffmpeg: Option<&Ffmpeg>,
    cancel: &CancelToken,
    emit: &(dyn Fn(Event) + Sync),
) -> Result<Outcome> {
    if let Some(dir) = req.out_path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let main = Arc::new(Progress::new());
    main.set_phase(Phase::Downloading);
    let parts: Vec<Arc<Progress>> = match req.kind {
        Kind::Merge => (0..1 + usize::from(req.audio_url.is_some()))
            .map(|_| Arc::new(Progress::new()))
            .collect(),
        _ => Vec::new(),
    };
    let meter = Meter { main, parts };
    let estimate = req.kind == Kind::Hls;
    let ffmpeg = ffmpeg.filter(|f| f.available());

    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let res = std::thread::scope(|s| {
        let meter = &meter;
        s.spawn(move || {
            let mut last_bytes = 0u64;
            let mut last_t = Instant::now();
            let mut speed = 0.0f64;
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                stop_rx.recv_timeout(Duration::from_millis(500))
            {
                let mut ev = meter.event(estimate);
                let now = Instant::now();
                let dt = now.duration_since(last_t).as_secs_f64();
                if dt > 0.0 {
                    let inst = ev.bytes.saturating_sub(last_bytes) as f64 / dt;
                    speed = 0.7 * speed + 0.3 * inst;
                }
                last_bytes = ev.bytes;
                last_t = now;
                ev.speed_bps = speed;
                emit(ev);
            }
        });
        let r = match req.kind {
            Kind::Mp4 | Kind::Image => net::download_file(
                &req.url,
                &req.headers,
                &req.out_path,
                &meter.main,
                &options(req, limits, false),
                cancel,
            )
            .map(|n| HlsResult {
                path: req.out_path.clone(),
                size: n,
                ..HlsResult::default()
            }),
            Kind::Merge => run_merge(req, limits, ffmpeg, meter, cancel),
            Kind::Audio => run_audio(req, limits, ffmpeg, &meter.main, cancel),
            Kind::Hls => {
                let mut h = HlsRequest::new(&req.url, &req.out_path, tmp_of(req), limits);
                h.audio_url = req.audio_url.clone();
                h.headers = req.headers.clone();
                h.ffmpeg = ffmpeg.cloned();
                if req.connections > 0 {
                    h.connections = req.connections;
                }
                hls::download(&h, &meter.main, cancel)
            }
        };
        let _ = stop_tx.send(());
        r
    });
    // Final snapshot, so a paused or failed job shows how far it got.
    emit(meter.event(estimate));
    if let Some(reason) = cancel.reason() {
        return Err(Error::Canceled(reason));
    }
    res
}

/// Downloads the video and the optional audio in parallel, then joins them
/// into an MP4 without re-encoding: ffmpeg when available, else the
/// built-in remuxer.
fn run_merge(
    req: &Request,
    limits: &Limits,
    ffmpeg: Option<&Ffmpeg>,
    meter: &Meter,
    cancel: &CancelToken,
) -> Result<Outcome> {
    let tmp = tmp_of(req);
    fs::create_dir_all(&tmp)?;
    let mut urls = vec![req.url.as_str()];
    if let Some(a) = &req.audio_url {
        urls.push(a);
    }
    let inputs: Vec<PathBuf> = (0..urls.len())
        .map(|i| tmp.join(format!("in{i}")))
        .collect();
    let opts = options(req, limits, true);
    // A failed input stops the other.
    let stop = cancel.child();
    let results: Vec<Result<u64>> = std::thread::scope(|s| {
        let handles: Vec<_> = urls
            .iter()
            .zip(&inputs)
            .zip(&meter.parts)
            .map(|((u, p), prog)| {
                let (opts, stop) = (&opts, &stop);
                s.spawn(move || {
                    let r = net::download_file(u, &req.headers, p, prog, opts, stop);
                    if r.is_err() {
                        stop.cancel(crate::CancelReason::Canceled);
                    }
                    r
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::Other("download thread panicked".into())))
            })
            .collect()
    });
    cancel.check()?;
    // The real failure, not the input stopped because of it.
    if let Some(e) = results
        .iter()
        .filter_map(|r| r.as_ref().err())
        .find(|e| e.cancel_reason().is_none())
    {
        return Err(clone_err(e));
    }
    for r in results {
        r?;
    }
    meter.main.set_phase(Phase::Muxing);
    let refs: Vec<&Path> = inputs.iter().map(PathBuf::as_path).collect();
    let mut duration_ms = 0;
    let done = match ffmpeg {
        Some(ff) => match ff.copy_to_mp4(&refs, &req.out_path, cancel) {
            Ok(()) => true,
            Err(e) if e.cancel_reason().is_some() => return Err(e),
            Err(_) => false,
        },
        None => false,
    };
    if !done {
        let st = match refs.as_slice() {
            [v, a] => media::merge(v, a, &req.out_path, cancel),
            [v] => media::remux(v, &req.out_path, cancel),
            _ => unreachable!("one or two inputs"),
        }
        .context("MP4 conversion")?;
        duration_ms = st.duration_ms;
    }
    let size = fs::metadata(&req.out_path)?.len();
    let _ = fs::remove_dir_all(&tmp);
    Ok(HlsResult {
        path: req.out_path.clone(),
        size,
        duration_ms,
        warning: None,
    })
}

/// Errors are not `Clone`; keeps the message and the classification that
/// matters to the manager.
fn clone_err(e: &Error) -> Error {
    match e.root() {
        Error::Http(h) => Error::Http(h.clone()),
        Error::Network(m) => Error::Network(m.clone()),
        Error::TooLarge { limit } => Error::TooLarge { limit: *limit },
        _ => Error::Other(e.to_string()),
    }
}

/// Downloads the audio source and the cover in parallel, then makes the
/// M4A/MP3 (copy or encode, tags, cover) in one ffmpeg pass. Without
/// ffmpeg, AAC sources are copied into an M4A by the built-in remuxer.
fn run_audio(
    req: &Request,
    limits: &Limits,
    ffmpeg: Option<&Ffmpeg>,
    progress: &Progress,
    cancel: &CancelToken,
) -> Result<Outcome> {
    let tmp = tmp_of(req);
    fs::create_dir_all(&tmp)?;
    let meta = req.meta.clone().unwrap_or_default();
    let format = req.audio_format.unwrap_or(AudioFormat::M4a);
    let quality = req.audio_quality.unwrap_or(AudioQuality::Copy);
    if ffmpeg.is_none() && (format == AudioFormat::Mp3 || quality != AudioQuality::Copy) {
        return Err(Error::Media(
            "converting audio (MP3 or AAC re-encoding) needs ffmpeg".into(),
        ));
    }
    let cover_path = tmp.join("cover");
    let (src, cover) = std::thread::scope(|s| {
        let cover = s.spawn(|| -> Option<Vec<u8>> {
            if meta.cover_url.is_empty() {
                return None;
            }
            let (b, _) = net::get_bytes(&meta.cover_url, &Headers::new(), 10 << 20).ok()?;
            (b.len() >= 100).then_some(b)
        });
        let src = if req.source_hls {
            if ffmpeg.is_some() {
                Ok(None)
            } else {
                // No ffmpeg to read the playlist: fetch it into an MP4 first.
                let mut h = HlsRequest::new(&req.url, tmp.join("src.mp4"), tmp.join("hls"), limits);
                h.headers = req.headers.clone();
                hls::download(&h, progress, cancel).map(|r| Some(r.path))
            }
        } else {
            let p = tmp.join("src");
            net::download_file(
                &req.url,
                &req.headers,
                &p,
                progress,
                &options(req, limits, true),
                cancel,
            )
            .map(|_| Some(p))
        };
        (src, cover.join().ok().flatten())
    });
    let src = src?;
    cancel.check()?;
    progress.set_phase(Phase::Converting);
    match ffmpeg {
        Some(ff) => {
            let cover = match &cover {
                Some(b) => fs::write(&cover_path, b).ok().map(|()| cover_path.clone()),
                None => None,
            };
            let mut tags: Vec<(&'static str, String)> = vec![
                ("title", meta.title.clone()),
                ("artist", meta.artist.clone()),
                ("album", meta.album.clone()),
                ("album_artist", meta.album_artist.clone()),
                ("date", meta.year.clone()),
            ];
            if meta.track > 0 {
                tags.push(("track", meta.track.to_string()));
            }
            tags.retain(|(_, v)| !v.is_empty());
            let spec = AudioSpec {
                format,
                quality,
                tags,
                cover,
                crop_cover: !meta.cover_square,
                duration: meta.duration,
                headers: req.headers.clone(),
            };
            let input = match &src {
                Some(p) => p.to_string_lossy().into_owned(),
                None => req.url.clone(),
            };
            ff.encode_audio(&input, &spec, &req.out_path, cancel, &mut |f| {
                progress.set_convert(f)
            })
            .context("audio conversion")?;
        }
        None => {
            let src = src.ok_or_else(|| Error::Media("no audio source".into()))?;
            let tags = Tags {
                title: meta.title.clone(),
                artist: meta.artist.clone(),
                album: meta.album.clone(),
                album_artist: meta.album_artist.clone(),
                date: meta.year.clone(),
                track: meta.track,
                cover,
            };
            media::remux_audio(&src, &req.out_path, Some(tags), cancel)
                .context("audio conversion")?;
        }
    }
    let size = fs::metadata(&req.out_path)?.len();
    let _ = fs::remove_dir_all(&tmp);
    Ok(HlsResult {
        path: req.out_path.clone(),
        size,
        duration_ms: (meta.duration * 1000.0) as u64,
        warning: None,
    })
}
