//! Parallel, resumable HTTP downloads (port of the app's `netx` ranged
//! downloader).
//!
//! On range-capable servers the file is cut into chunks (at most yt-dlp's
//! `http_chunk_size`: YouTube throttles larger ranges) that N connections
//! take from a shared queue, so every connection stays busy until the end.
//! Each chunk retries and resumes from the exact byte. Finished chunks are
//! recorded in `<file>.part.dvstate`, so an interrupted download continues
//! where it stopped when the same command runs again.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use indicatif::ProgressBar;
use serde::{Deserialize, Serialize};

use crate::net::{self, Headers, HttpStatus};

/// Files smaller than this are fetched in one stream.
const PARALLEL_MIN: u64 = 2 << 20;
const MIN_CHUNK: u64 = 1 << 20;
const MAX_CHUNK: u64 = 16 << 20;
const ATTEMPTS: u32 = 6;

pub const DEFAULT_CONNECTIONS: usize = 8;
pub const MAX_CONNECTIONS: usize = 16;

pub struct FileJob<'a> {
    pub url: &'a str,
    pub headers: &'a Headers,
    /// Where the finished file goes (written as `<dst>.part` until complete).
    pub dst: &'a Path,
    /// Cap for each Range request.
    pub chunk_size: Option<u64>,
    pub connections: usize,
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    size: u64,
    chunk: u64,
    done: Vec<usize>,
}

fn part_path(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn state_path(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_owned();
    s.push(".part.dvstate");
    PathBuf::from(s)
}

fn save_state(path: &Path, st: &State) -> Result<()> {
    let tmp = path.with_extension("dvstate.tmp");
    fs::write(&tmp, serde_json::to_vec(st)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// The chunk size for a file: small enough to keep every connection busy,
/// never above the server's cap.
fn chunk_for(size: u64, conns: usize, cap: Option<u64>) -> u64 {
    let even = size.div_ceil(conns as u64 * 4);
    let c = even.clamp(MIN_CHUNK, MAX_CHUNK);
    match cap {
        Some(cap) if cap > 0 => c.min(cap),
        _ => c,
    }
}

/// Downloads `job.url` into `job.dst`. Progress goes to `pb` in bytes; its
/// length grows by the file size once known. Returns the file size.
pub fn download_file(job: &FileJob, pb: &ProgressBar) -> Result<u64> {
    // Finished by an earlier run (inputs of merge/audio jobs).
    if let Ok(md) = fs::metadata(job.dst) {
        pb.inc_length(md.len());
        pb.inc(md.len());
        return Ok(md.len());
    }
    if let Some(dir) = job.dst.parent() {
        fs::create_dir_all(dir)?;
    }
    let info = net::retry(3, "probe", || net::probe(job.url, job.headers))?;
    let part = part_path(job.dst);
    let size = match (info.size, info.accept_ranges) {
        (Some(size), true) if size >= PARALLEL_MIN => {
            pb.inc_length(size);
            ranged(job, size, &part, pb)?;
            size
        }
        _ => {
            if let Some(s) = info.size {
                pb.inc_length(s);
            }
            single(job, &part, info.size, info.accept_ranges, pb)?
        }
    };
    fs::rename(&part, job.dst)
        .with_context(|| format!("moving the download to {}", job.dst.display()))?;
    let _ = fs::remove_file(state_path(job.dst));
    Ok(size)
}

fn ranged(job: &FileJob, size: u64, part: &Path, pb: &ProgressBar) -> Result<()> {
    let conns = job.connections.clamp(1, MAX_CONNECTIONS);
    let chunk = chunk_for(size, conns, job.chunk_size);
    let n = size.div_ceil(chunk) as usize;
    let st_path = state_path(job.dst);

    // Resume only when the earlier run cut the same file the same way.
    let mut state: State = fs::read(&st_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|s: &State| s.size == size && s.chunk == chunk && part.exists())
        .unwrap_or_default();
    if state.size == 0 {
        state = State {
            size,
            chunk,
            done: Vec::new(),
        };
        let f = File::create(part)?;
        f.set_len(size)?;
    }
    let mut done = vec![false; n];
    for &i in &state.done {
        if i < n {
            done[i] = true;
        }
    }
    let already: u64 = (0..n)
        .filter(|&i| done[i])
        .map(|i| chunk_len(i, chunk, size))
        .sum();
    pb.inc(already);

    let queue: Mutex<VecDeque<usize>> = Mutex::new((0..n).filter(|&i| !done[i]).collect());
    let state = Mutex::new(state);
    let abort = AtomicBool::new(false);
    let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);

    std::thread::scope(|s| {
        for _ in 0..conns.min(n) {
            s.spawn(|| {
                let mut file = match OpenOptions::new().write(true).open(part) {
                    Ok(f) => f,
                    Err(e) => {
                        abort.store(true, Ordering::Relaxed);
                        first_err.lock().unwrap().get_or_insert(e.into());
                        return;
                    }
                };
                loop {
                    if abort.load(Ordering::Relaxed) {
                        return;
                    }
                    let Some(i) = queue.lock().unwrap().pop_front() else {
                        return;
                    };
                    let start = i as u64 * chunk;
                    let end = (start + chunk).min(size) - 1;
                    match fetch_range(job, &mut file, start, end, pb, &abort) {
                        Ok(()) => {
                            let mut st = state.lock().unwrap();
                            st.done.push(i);
                            let _ = save_state(&st_path, &st);
                        }
                        Err(e) => {
                            abort.store(true, Ordering::Relaxed);
                            first_err.lock().unwrap().get_or_insert(e);
                            return;
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    Ok(())
}

fn chunk_len(i: usize, chunk: u64, size: u64) -> u64 {
    let start = i as u64 * chunk;
    (start + chunk).min(size) - start
}

/// Fetches bytes start..=end into `file`, resuming from the last byte
/// written when the connection drops.
fn fetch_range(
    job: &FileJob,
    file: &mut File,
    start: u64,
    end: u64,
    pb: &ProgressBar,
    abort: &AtomicBool,
) -> Result<()> {
    let mut pos = start;
    let mut last_err = anyhow!("no attempt");
    for attempt in 0..ATTEMPTS {
        if abort.load(Ordering::Relaxed) {
            bail!("aborted");
        }
        match stream_range(job, file, &mut pos, end, pb, abort) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if let Some(s) = e.downcast_ref::<HttpStatus>()
                    && (400..500).contains(&s.code)
                    && s.code != 408
                    && s.code != 429
                {
                    if s.is_expired() {
                        return Err(e.context(
                            "the media link expired or was refused; run the same command again to resume",
                        ));
                    }
                    return Err(e);
                }
                last_err = e;
                std::thread::sleep(std::time::Duration::from_secs(1 << attempt.min(4)));
            }
        }
    }
    Err(last_err.context(format!(
        "bytes {start}-{end}: giving up after {ATTEMPTS} attempts"
    )))
}

fn stream_range(
    job: &FileJob,
    file: &mut File,
    pos: &mut u64,
    end: u64,
    pb: &ProgressBar,
    abort: &AtomicBool,
) -> Result<()> {
    let mut h = job.headers.clone();
    h.insert("Range".into(), format!("bytes={}-{}", *pos, end));
    h.insert("Accept-Encoding".into(), "identity".into());
    let mut resp = net::get(job.url, &h)?;
    let code = resp.status().as_u16();
    if code != 206 {
        if (200..300).contains(&code) {
            bail!("the server ignored the byte range");
        }
        return Err(HttpStatus {
            code,
            url: job.url.to_string(),
        }
        .into());
    }
    file.seek(SeekFrom::Start(*pos))?;
    let mut w = BufWriter::with_capacity(512 << 10, &mut *file);
    let mut reader = resp.body_mut().as_reader();
    let mut buf = vec![0u8; 128 << 10];
    let mut written = 0u64;
    let result = loop {
        if abort.load(Ordering::Relaxed) {
            break Err(anyhow!("aborted"));
        }
        let want = (end + 1 - *pos - written).min(buf.len() as u64) as usize;
        if want == 0 {
            break Ok(());
        }
        match reader.read(&mut buf[..want]) {
            Ok(0) => break Err(anyhow!("connection closed early")),
            Ok(k) => {
                if let Err(e) = w.write_all(&buf[..k]) {
                    break Err(e.into());
                }
                written += k as u64;
                pb.inc(k as u64);
            }
            Err(e) => break Err(e.into()),
        }
    };
    // Whatever reached the writer is on disk once flushed: the retry starts
    // after it.
    w.flush()?;
    *pos += written;
    result
}

/// One stream from the start (servers without ranges, small files).
fn single(
    job: &FileJob,
    part: &Path,
    size: Option<u64>,
    can_resume: bool,
    pb: &ProgressBar,
) -> Result<u64> {
    let mut last_err = anyhow!("no attempt");
    let mut counted = 0u64;
    for attempt in 0..ATTEMPTS {
        let mut h = job.headers.clone();
        h.insert("Accept-Encoding".into(), "identity".into());
        let have = if can_resume {
            fs::metadata(part).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        if have > 0 {
            h.insert("Range".into(), format!("bytes={have}-"));
        }
        let res = (|| -> Result<u64> {
            let mut resp = net::get(job.url, &h)?;
            let code = resp.status().as_u16();
            if !(200..300).contains(&code) {
                return Err(HttpStatus {
                    code,
                    url: job.url.to_string(),
                }
                .into());
            }
            let append = have > 0 && code == 206;
            let mut f = if append {
                OpenOptions::new().append(true).open(part)?
            } else {
                File::create(part)?
            };
            let base = if append { have } else { 0 };
            if base < counted {
                pb.set_position(pb.position().saturating_sub(counted - base));
                counted = base;
            } else if base > counted {
                pb.inc(base - counted);
                counted = base;
            }
            let mut w = BufWriter::with_capacity(512 << 10, &mut f);
            let mut reader = resp.body_mut().as_reader();
            let mut buf = vec![0u8; 128 << 10];
            loop {
                let k = reader.read(&mut buf)?;
                if k == 0 {
                    break;
                }
                w.write_all(&buf[..k])?;
                counted += k as u64;
                pb.inc(k as u64);
            }
            w.flush()?;
            Ok(counted)
        })();
        match res {
            Ok(n) => {
                if let Some(s) = size
                    && n != s
                {
                    last_err = anyhow!("got {n} of {s} bytes");
                    continue;
                }
                return Ok(n);
            }
            Err(e) => {
                if let Some(s) = e.downcast_ref::<HttpStatus>()
                    && (400..500).contains(&s.code)
                    && s.code != 408
                    && s.code != 429
                {
                    return Err(e);
                }
                last_err = e;
                std::thread::sleep(std::time::Duration::from_secs(1 << attempt.min(4)));
            }
        }
    }
    Err(last_err.context(format!(
        "{}: giving up after {ATTEMPTS} attempts",
        net::short_url(job.url)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_sizes() {
        // 100 MB over 8 connections: 32 chunks of ~3.1 MB.
        assert_eq!(chunk_for(100 << 20, 8, None), (100u64 << 20).div_ceil(32));
        // Never above the server's cap (YouTube: 10 MB).
        assert_eq!(chunk_for(4 << 30, 8, Some(10 << 20)), 10 << 20);
        // Never below 1 MB.
        assert_eq!(chunk_for(3 << 20, 16, None), MIN_CHUNK);
        assert_eq!(chunk_for(10 << 30, 1, None), MAX_CHUNK);
    }

    #[test]
    fn chunk_lengths_cover_the_file() {
        let (size, chunk) = (10_500_000u64, 1_000_000u64);
        let n = size.div_ceil(chunk) as usize;
        let total: u64 = (0..n).map(|i| chunk_len(i, chunk, size)).sum();
        assert_eq!(total, size);
        assert_eq!(chunk_len(n - 1, chunk, size), 500_000);
    }

    /// A tiny HTTP/1.1 server for the downloader tests. `ranges`: honor
    /// Range headers; `drop_every`: cut every Nth response body in half (a
    /// dropped connection). Returns the base URL and the log of Range
    /// headers received.
    fn serve(
        data: Vec<u8>,
        ranges: bool,
        drop_every: usize,
    ) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file.bin", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let data = Arc::new(data);
        let count = Arc::new(AtomicUsize::new(0));
        let log2 = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (data, log, count) = (data.clone(), log2.clone(), count.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut range = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(v) = line.to_lowercase().strip_prefix("range: bytes=") {
                            range = Some(v.trim().to_string());
                        }
                    }
                    log.lock().unwrap().push(range.clone().unwrap_or_default());
                    let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                    let (status, start, end) = match range.filter(|_| ranges) {
                        Some(r) => {
                            let (a, b) = r.split_once('-').unwrap();
                            let a: usize = a.parse().unwrap();
                            let b: usize = if b.is_empty() {
                                data.len() - 1
                            } else {
                                b.parse().unwrap()
                            };
                            ("206 Partial Content", a, b.min(data.len() - 1))
                        }
                        None => ("200 OK", 0, data.len() - 1),
                    };
                    let body = &data[start..=end];
                    let mut head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n",
                        body.len()
                    );
                    if status.starts_with("206") {
                        head.push_str(&format!(
                            "Content-Range: bytes {start}-{end}/{}\r\n",
                            data.len()
                        ));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    // The probe (one byte) is never dropped.
                    let cut = drop_every > 0 && n % drop_every == 0 && body.len() > 1;
                    let send = if cut { &body[..body.len() / 2] } else { body };
                    let _ = stream.write_all(send);
                    let _ = stream.flush();
                });
            }
        });
        (url, log)
    }

    fn pseudo_random(n: usize) -> Vec<u8> {
        let mut x: u32 = 0x1234_5678;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("downvid-dl-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn ranged_download_survives_dropped_connections() {
        let data = pseudo_random(5 << 20);
        let (url, log) = serve(data.clone(), true, 3);
        let dir = temp("ranged");
        let dst = dir.join("out.bin");
        let pb = ProgressBar::with_draw_target(Some(0), indicatif::ProgressDrawTarget::hidden());
        let h = Headers::new();
        let job = FileJob {
            url: &url,
            headers: &h,
            dst: &dst,
            chunk_size: Some(1 << 20),
            connections: 4,
        };
        assert_eq!(download_file(&job, &pb).unwrap(), data.len() as u64);
        assert!(fs::read(&dst).unwrap() == data);
        assert!(!state_path(&dst).exists() && !part_path(&dst).exists());
        assert_eq!(pb.position(), pb.length().unwrap());
        // 5 chunks + the probe + retries of the dropped ones.
        assert!(log.lock().unwrap().len() > 6);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resume_skips_finished_chunks() {
        let data = pseudo_random(4 << 20);
        let (url, log) = serve(data.clone(), true, 0);
        let dir = temp("resume");
        let dst = dir.join("out.bin");
        // An earlier run finished chunks 0 and 1 (of 4) before stopping.
        let chunk = 1u64 << 20;
        let mut partial = data.clone();
        partial[2 << 20..].fill(0);
        fs::write(part_path(&dst), &partial).unwrap();
        save_state(
            &state_path(&dst),
            &State {
                size: data.len() as u64,
                chunk,
                done: vec![0, 1],
            },
        )
        .unwrap();

        let h = Headers::new();
        let job = FileJob {
            url: &url,
            headers: &h,
            dst: &dst,
            chunk_size: Some(chunk),
            connections: 2,
        };
        download_file(&job, &ProgressBar::hidden()).unwrap();
        assert!(fs::read(&dst).unwrap() == data);
        let starts: Vec<u64> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.as_str() != "0-0")
            .map(|r| r.split('-').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(starts.len(), 2, "{starts:?}");
        assert!(starts.iter().all(|&s| s >= 2 << 20), "{starts:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn single_stream_when_ranges_are_ignored() {
        let data = pseudo_random(3 << 20);
        let (url, _) = serve(data.clone(), false, 0);
        let dir = temp("single");
        let dst = dir.join("out.bin");
        let h = Headers::new();
        let job = FileJob {
            url: &url,
            headers: &h,
            dst: &dst,
            chunk_size: None,
            connections: 8,
        };
        download_file(&job, &ProgressBar::hidden()).unwrap();
        assert!(fs::read(&dst).unwrap() == data);
        // A finished file is not fetched again.
        let pb = ProgressBar::hidden();
        assert_eq!(download_file(&job, &pb).unwrap(), data.len() as u64);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sidecar_paths() {
        let p = Path::new("/tmp/x/video.mp4");
        assert_eq!(part_path(p), Path::new("/tmp/x/video.mp4.part"));
        assert_eq!(state_path(p), Path::new("/tmp/x/video.mp4.part.dvstate"));
    }
}
