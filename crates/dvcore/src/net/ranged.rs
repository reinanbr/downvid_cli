//! The parallel ranged downloader ("accel").
//!
//! On range-capable servers a file is split across parallel connections
//! (one TCP connection each). When a connection finishes its range it takes
//! over half of the largest range still pending, so every connection stays
//! busy until the end. Connections that fall far behind are reopened,
//! connections the server refuses (429/503/403 while others work) are
//! dropped instead of failing the download, and every range retries and
//! resumes from the exact byte. Progress is saved every second in
//! `<dst>.dvstate`, so an interrupted download continues where it stopped.
//!
//! Memory: one write buffer of [`DownloadOptions::write_buffer`] bytes per
//! connection; the bytes go to disk with positional writes.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use ureq::Agent;

use super::{Headers, RemoteInfo, agent_with, backoff, probe_with, send};
use crate::cancel::CancelToken;
use crate::config::{Limits, clamp_connections};
use crate::error::{CancelReason, Error, Result};
use crate::progress::Progress;

/// Files smaller than this are fetched in one stream.
const PARALLEL_MIN: u64 = 2 << 20;
/// A range is split only if both halves get at least this.
const MIN_SPLIT: u64 = 512 << 10;
/// A connection below 1/SLOW_FACTOR of the typical speed is "slow".
const SLOW_FACTOR: u64 = 4;
/// How often one range may be reopened for being slow.
const MAX_RESTARTS: u32 = 3;
const SIDECAR_EXT: &str = ".dvstate";

/// Tunes [`download_file`].
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadOptions {
    /// Parallel connections, clamped to 1..=16.
    pub connections: usize,
    /// Cap for each Range request (YouTube serves ~10 MB per request at full
    /// speed; yt-dlp reports it as `http_chunk_size`). `None` = no cap.
    pub chunk_size: Option<u64>,
    /// Continue a previous partial download of `dst` (`<dst>.dvstate`).
    pub resume: bool,
    /// Record a finished download in its sidecar instead of deleting it, so
    /// a resumed job does not fetch a finished input again (inputs of
    /// merge/audio jobs, whose temp dir is removed on success).
    pub keep_done: bool,
    /// Bytes each connection buffers before writing.
    pub write_buffer: usize,
    /// Refuse (and stop) files larger than this.
    pub max_size: Option<u64>,
    /// A response that delivers nothing for this long is dropped and retried.
    pub stall_timeout: Duration,
    /// Consecutive failures of one range before giving up.
    pub retries: u32,
    /// A connection slower than a quarter of the typical speed for this
    /// long is reopened.
    pub slow_after: Duration,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self::from_limits(&Limits::default())
    }
}

impl DownloadOptions {
    /// The options `limits` imply, with resume on.
    pub fn from_limits(l: &Limits) -> Self {
        DownloadOptions {
            connections: l.clamped_connections(),
            chunk_size: None,
            resume: true,
            keep_done: false,
            write_buffer: l.write_buffer.max(16 << 10),
            max_size: l.max_file_size,
            stall_timeout: l.stall_timeout,
            retries: l.retries,
            slow_after: Duration::from_secs(5),
        }
    }
}

/// Downloads `url` into `dst` (see the module docs) and returns its size.
/// Bytes are counted in `progress` (which several downloads may share) and
/// the size, once known, is added to its total.
pub fn download_file(
    url: &str,
    h: &Headers,
    dst: &Path,
    progress: &Progress,
    opts: &DownloadOptions,
    cancel: &CancelToken,
) -> Result<u64> {
    cancel.check()?;
    if let Some(dir) = dst.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let agent = agent_with(opts.stall_timeout);
    let info: RemoteInfo = probe_with(&agent, url, h)?;
    if let (Some(size), Some(max)) = (info.size, opts.max_size)
        && size > max
    {
        return Err(Error::TooLarge { limit: max });
    }
    if let Some(n) = info.size.filter(|n| *n > 0) {
        let t = progress.total().unwrap_or(0);
        progress.set_total(t + n);
    }
    let size = match info.size {
        Some(n) if info.accept_ranges && n > 0 => n,
        _ => {
            // No ranges: nothing to resume, always from the start.
            let _ = fs::remove_file(sidecar(dst));
            return stream_with_retry(&agent, url, h, dst, progress, opts, cancel);
        }
    };

    let mut conns = clamp_connections(opts.connections);
    if size < PARALLEL_MIN {
        conns = 1;
    }
    conns = conns.min((size / MIN_SPLIT).max(1) as usize);
    let (parts, resumed) = load_sidecar(dst, size, conns, opts.resume);
    let file = if resumed {
        OpenOptions::new().read(true).write(true).open(dst)?
    } else {
        let f = File::create(dst)?;
        f.set_len(size)?;
        f
    };
    let have: u64 = parts.iter().map(|p| p.pos() - p.start).sum();
    progress.add_bytes(have);
    if resumed && have == size {
        return Ok(size); // finished in an earlier attempt
    }

    let d = Ranged {
        agent,
        url: url.to_string(),
        h: h.clone(),
        file,
        dst: dst.to_path_buf(),
        size,
        chunk: opts.chunk_size.filter(|c| *c > 0),
        progress,
        opts,
        parts: Mutex::new(parts),
        limited: Mutex::new(None),
        fatal: Mutex::new(None),
        ok_resp: AtomicU32::new(0),
        active: AtomicI64::new(0),
        rate: AtomicU64::new(0),
        stop: cancel.child(),
    };
    if let Err(e) = d.run(conns) {
        d.save_sidecar(); // keep progress for the next attempt
        return Err(e);
    }
    if opts.keep_done {
        // The sidecar must not claim data the disk does not have.
        d.file.sync_all()?;
        let done = Part::new(0, size - 1);
        done.next.store(size, Ordering::Relaxed);
        done.pos.store(size, Ordering::Relaxed);
        save_sidecar(dst, size, &[Arc::new(done)]);
    } else {
        let _ = fs::remove_file(sidecar(dst));
    }
    Ok(size)
}

fn sidecar(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_owned();
    s.push(SIDECAR_EXT);
    PathBuf::from(s)
}

/// A byte range [start, end] of the file. Its owner reads it from one
/// connection; another connection may take over its tail (end shrinks).
#[derive(Debug)]
struct Part {
    start: u64,
    // Makes claiming bytes and taking the tail atomic.
    lock: Mutex<()>,
    end: AtomicU64,
    next: AtomicU64,
    pos: AtomicU64,
    got: AtomicU64,
    reopened: AtomicU32,
    reopen: AtomicBool,
    owned: AtomicBool,
}

impl Part {
    fn new(start: u64, end: u64) -> Self {
        Part {
            start,
            lock: Mutex::new(()),
            end: AtomicU64::new(end),
            next: AtomicU64::new(start),
            pos: AtomicU64::new(start),
            got: AtomicU64::new(0),
            reopened: AtomicU32::new(0),
            reopen: AtomicBool::new(false),
            owned: AtomicBool::new(false),
        }
    }

    fn pos(&self) -> u64 {
        self.pos.load(Ordering::Relaxed)
    }

    fn remaining(&self) -> u64 {
        let (n, e) = (
            self.next.load(Ordering::Acquire),
            self.end.load(Ordering::Acquire),
        );
        (e + 1).saturating_sub(n)
    }

    /// Accepts `n` received bytes at offset `off`; returns how many belong
    /// to this part (fewer once another connection took over the tail).
    fn claim(&self, off: u64, n: usize) -> usize {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let end = self.end.load(Ordering::Acquire);
        if off > end {
            return 0;
        }
        let k = (n as u64).min(end - off + 1);
        self.next.store(off + k, Ordering::Release);
        k as usize
    }

    /// Gives away the second half of what is left, if both halves are big
    /// enough. Returns the range of the new part.
    fn split(&self) -> Option<(u64, u64)> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let next = self.next.load(Ordering::Acquire);
        let end = self.end.load(Ordering::Acquire);
        let rem = (end + 1).saturating_sub(next);
        if rem < 2 * MIN_SPLIT {
            return None;
        }
        let mid = next + rem / 2;
        self.end.store(mid - 1, Ordering::Release);
        Some((mid, end))
    }

    /// Drops the current request; the owner continues on a new one.
    fn request_reopen(&self) {
        if self.reopened.fetch_add(1, Ordering::Relaxed) < MAX_RESTARTS {
            self.reopen.store(true, Ordering::Release);
        }
    }
}

struct Ranged<'a> {
    agent: Agent,
    url: String,
    h: Headers,
    file: File,
    dst: PathBuf,
    size: u64,
    chunk: Option<u64>,
    progress: &'a Progress,
    opts: &'a DownloadOptions,
    parts: Mutex<Vec<Arc<Part>>>,
    // The last "too many connections" refusal.
    limited: Mutex<Option<Error>>,
    // The first error that stops every worker.
    fatal: Mutex<Option<Error>>,
    ok_resp: AtomicU32,
    active: AtomicI64,
    // Typical speed of one connection (bytes/s, EWMA of finished requests).
    rate: AtomicU64,
    // Stops the workers (child of the caller's token).
    stop: CancelToken,
}

enum Fetch {
    Done,
    Reopen,
}

impl Ranged<'_> {
    fn note_rate(&self, n: u64, el: Duration) {
        if n < 256 << 10 || el.is_zero() {
            return;
        }
        let r = (n as f64 / el.as_secs_f64()) as u64;
        // A compare-exchange loop: `fetch_update` is deprecated on newer
        // toolchains and `try_update` is newer than the crate's MSRV.
        let mut old = self.rate.load(Ordering::Relaxed);
        loop {
            let new = if old > 0 { (3 * old + r) / 4 } else { r };
            match self
                .rate
                .compare_exchange_weak(old, new, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(current) => old = current,
            }
        }
    }

    /// Downloads every pending range with up to `conns` connections. If the
    /// server refused some connections and work is left when the others
    /// end, it tries again with fewer.
    fn run(&self, mut conns: usize) -> Result<()> {
        let bg_stop = CancelToken::new();
        std::thread::scope(|s| {
            s.spawn(|| self.persist_loop(&bg_stop));
            s.spawn(|| self.monitor(&bg_stop));
            let r = (|| {
                for round in 0.. {
                    self.active.store(conns as i64, Ordering::Relaxed);
                    std::thread::scope(|w| {
                        for _ in 0..conns {
                            w.spawn(|| self.worker());
                        }
                    });
                    if let Some(e) = self.fatal.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        return Err(e);
                    }
                    self.stop.check()?;
                    if self.pending() == 0 {
                        return Ok(());
                    }
                    let lim = self
                        .limited
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    match lim {
                        Some(e) if round < 2 => {
                            conns = (conns / 2).max(1);
                            let _ = e;
                        }
                        Some(e) => return Err(e),
                        None => {
                            return Err(Error::Network(
                                "download ended with ranges missing".into(),
                            ));
                        }
                    }
                }
                Ok(())
            })();
            bg_stop.cancel(CancelReason::Shutdown);
            r
        })
    }

    fn pending(&self) -> u64 {
        let parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
        parts.iter().map(|p| p.remaining()).sum()
    }

    /// A range to download: a pending one nobody owns, or the second half
    /// of the largest range in progress. `None` when nothing is left worth
    /// splitting.
    fn take(&self) -> Option<Arc<Part>> {
        let mut parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
        for p in parts.iter() {
            if !p.owned.load(Ordering::Relaxed) && p.remaining() > 0 {
                p.owned.store(true, Ordering::Relaxed);
                return Some(p.clone());
            }
        }
        let big = parts
            .iter()
            .filter(|p| p.owned.load(Ordering::Relaxed))
            .max_by_key(|p| p.remaining())?
            .clone();
        let (start, end) = big.split()?;
        let np = Arc::new(Part::new(start, end));
        np.owned.store(true, Ordering::Relaxed);
        parts.push(np.clone());
        Some(np)
    }

    fn worker(&self) {
        let mut buf = vec![0u8; self.opts.write_buffer];
        while let Some(p) = self.take() {
            let r = self.fetch_part(&p, &mut buf);
            p.owned.store(false, Ordering::Relaxed);
            let Err(e) = r else { continue };
            if self.stop.is_canceled() {
                break;
            }
            if self.can_drop(&e) {
                // The server refuses this extra connection: stop it and let
                // the others take its range.
                *self.limited.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                break;
            }
            let mut f = self.fatal.lock().unwrap_or_else(|e| e.into_inner());
            if f.is_none() {
                *f = Some(e);
            }
            self.stop.cancel(CancelReason::Canceled);
            break;
        }
        self.active.fetch_sub(1, Ordering::Relaxed);
    }

    /// `e` looks like a per-client connection limit and other connections
    /// are still downloading.
    fn can_drop(&self, e: &Error) -> bool {
        if self.active.load(Ordering::Relaxed) <= 1 || self.ok_resp.load(Ordering::Relaxed) == 0 {
            return false;
        }
        matches!(e.http_status(), Some(429 | 503 | 403))
    }

    /// Downloads `p` until it is complete (its end may shrink while it
    /// runs), in requests of at most `chunk` bytes, retrying transient
    /// errors.
    fn fetch_part(&self, p: &Part, buf: &mut [u8]) -> Result<()> {
        let mut attempt = 0;
        loop {
            let off = p.next.load(Ordering::Acquire);
            let mut end = p.end.load(Ordering::Acquire);
            if off > end {
                return Ok(());
            }
            if let Some(c) = self.chunk {
                end = end.min(off + c - 1);
            }
            p.reopen.store(false, Ordering::Release);
            let mut got = 0;
            let r = self.fetch_range(p, off, end, buf, &mut got);
            if let Some(reason) = self.stop.reason() {
                // A worker failure stops the others with "canceled"; the
                // caller reports the real error.
                return Err(Error::Canceled(reason));
            }
            let e = match r {
                Ok(Fetch::Done | Fetch::Reopen) => {
                    attempt = 0;
                    continue;
                }
                Err(e) => e,
            };
            if got > 0 {
                attempt = 0; // it was moving: the budget is for consecutive failures
            }
            if !e.is_retryable() || self.can_drop(&e) {
                return Err(e);
            }
            attempt += 1;
            if attempt > self.opts.retries {
                return Err(e.context(format!("failed after {} attempts", self.opts.retries)));
            }
            self.stop.sleep(backoff(attempt))?;
        }
    }

    /// Requests [off, end] and writes the bytes that still belong to `p`,
    /// coalescing writes in `buf`. `got` counts the bytes received.
    fn fetch_range(
        &self,
        p: &Part,
        off: u64,
        end: u64,
        buf: &mut [u8],
        got: &mut u64,
    ) -> Result<Fetch> {
        let range = format!("bytes={off}-{end}");
        let mut resp = send(
            &self.agent,
            "GET",
            &self.url,
            &self.h,
            &[("Range", &range), ("Accept-Encoding", "identity")],
            None,
        )?;
        if resp.status().as_u16() != 206 {
            return Err(Error::Other(format!(
                "server ignored Range (HTTP {})",
                resp.status().as_u16()
            )));
        }
        self.ok_resp.fetch_add(1, Ordering::Relaxed);
        let t0 = Instant::now();
        let mut reader = resp.body_mut().as_reader();
        let (mut cur, mut buf_off, mut fill) = (off, off, 0usize);
        let result = (|| -> Result<Fetch> {
            loop {
                if self.stop.is_canceled() {
                    flush(&self.file, buf, &mut fill, &mut buf_off, p)?;
                    return self.stop.check().map(|_| Fetch::Done);
                }
                if p.reopen.swap(false, Ordering::AcqRel) {
                    flush(&self.file, buf, &mut fill, &mut buf_off, p)?;
                    return Ok(Fetch::Reopen);
                }
                let n = match reader.read(&mut buf[fill..]) {
                    Ok(n) => n,
                    Err(e) => {
                        flush(&self.file, buf, &mut fill, &mut buf_off, p)?;
                        return Err(read_error(e));
                    }
                };
                if n == 0 {
                    flush(&self.file, buf, &mut fill, &mut buf_off, p)?;
                    if cur > end {
                        return Ok(Fetch::Done);
                    }
                    return Err(Error::Network("unexpected end of the response".into()));
                }
                let k = p.claim(cur, n);
                fill += k;
                cur += k as u64;
                *got += k as u64;
                self.progress.add_bytes(k as u64);
                p.got.fetch_add(k as u64, Ordering::Relaxed);
                if k < n || cur > p.end.load(Ordering::Acquire) {
                    // The rest of this response belongs to another connection.
                    flush(&self.file, buf, &mut fill, &mut buf_off, p)?;
                    return Ok(Fetch::Done);
                }
                if fill == buf.len() {
                    flush(&self.file, buf, &mut fill, &mut buf_off, p)?;
                }
            }
        })();
        self.note_rate(cur - off, t0.elapsed());
        result
    }

    /// Saves the resume state every second.
    fn persist_loop(&self, stop: &CancelToken) {
        while stop.sleep(Duration::from_secs(1)).is_ok() {
            self.save_sidecar();
        }
    }

    /// Reopens connections that stay far slower than the others. The
    /// reference is the median connection speed while at least three ranges
    /// run, otherwise the typical speed of finished requests, so a slow
    /// connection holding the last range (the classic slow tail) is
    /// reopened too.
    fn monitor(&self, stop: &CancelToken) {
        let mut last: Vec<(usize, u64)> = Vec::new();
        let mut slow: Vec<(usize, u32)> = Vec::new();
        while stop.sleep(Duration::from_secs(1)).is_ok() {
            let live: Vec<Arc<Part>> = {
                let parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
                parts
                    .iter()
                    .filter(|p| p.owned.load(Ordering::Relaxed) && p.remaining() > 0)
                    .cloned()
                    .collect()
            };
            let key = |p: &Arc<Part>| Arc::as_ptr(p) as usize;
            let speeds: Vec<u64> = live
                .iter()
                .map(|p| {
                    let g = p.got.load(Ordering::Relaxed);
                    let k = key(p);
                    let prev = match last.iter_mut().find(|(x, _)| *x == k) {
                        Some(e) => std::mem::replace(&mut e.1, g),
                        None => {
                            last.push((k, g));
                            0
                        }
                    };
                    g - prev
                })
                .collect();
            let mut reference = self.rate.load(Ordering::Relaxed);
            if live.len() >= 3 {
                let mut sorted = speeds.clone();
                sorted.sort_unstable();
                reference = sorted[sorted.len() / 2];
            }
            if reference == 0 {
                continue;
            }
            for (p, sp) in live.iter().zip(&speeds) {
                let k = key(p);
                let idx = match slow.iter().position(|(x, _)| *x == k) {
                    Some(i) => i,
                    None => {
                        slow.push((k, 0));
                        slow.len() - 1
                    }
                };
                if sp * SLOW_FACTOR < reference && p.remaining() > 64 << 10 {
                    slow[idx].1 += 1;
                } else {
                    slow[idx].1 = 0;
                }
                if Duration::from_secs(u64::from(slow[idx].1)) >= self.opts.slow_after {
                    slow[idx].1 = 0;
                    p.request_reopen();
                }
            }
        }
    }

    fn save_sidecar(&self) {
        let parts = self.parts.lock().unwrap_or_else(|e| e.into_inner()).clone();
        save_sidecar(&self.dst, self.size, &parts);
    }
}

fn flush(file: &File, buf: &[u8], fill: &mut usize, buf_off: &mut u64, p: &Part) -> Result<()> {
    if *fill == 0 {
        return Ok(());
    }
    write_at(file, &buf[..*fill], *buf_off)?;
    *buf_off += *fill as u64;
    *fill = 0;
    p.pos.store(*buf_off, Ordering::Release);
    Ok(())
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}

#[cfg(windows)]
fn write_at(f: &File, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

fn read_error(e: std::io::Error) -> Error {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            Error::Network("read timeout: the server stopped sending data".into())
        }
        _ => Error::Network(e.to_string()),
    }
}

// ---- resume state: <dst>.dvstate = {"size":N,"parts":[[start,end,pos],...]}

#[derive(Serialize, Deserialize)]
struct Sidecar {
    size: u64,
    parts: Vec<[u64; 3]>,
}

fn new_parts(size: u64, n: usize) -> Vec<Arc<Part>> {
    let l = size / n as u64;
    (0..n as u64)
        .map(|i| {
            let end = if i == n as u64 - 1 {
                size - 1
            } else {
                i * l + l - 1
            };
            Arc::new(Part::new(i * l, end))
        })
        .collect()
}

/// Saved parts when they match the remote size and the partial file is
/// intact; otherwise fresh parts.
fn load_sidecar(dst: &Path, size: u64, n: usize, resume: bool) -> (Vec<Arc<Part>>, bool) {
    if resume
        && let Ok(b) = fs::read(sidecar(dst))
        && let Ok(meta) = fs::metadata(dst)
        && meta.len() == size
        && let Ok(st) = serde_json::from_slice::<Sidecar>(&b)
        && st.size == size
        && !st.parts.is_empty()
        && st
            .parts
            .iter()
            .all(|v| v[2] >= v[0] && v[2] <= v[1] + 1 && v[1] < size)
    {
        let parts = st
            .parts
            .iter()
            .map(|v| {
                let p = Part::new(v[0], v[1]);
                p.next.store(v[2], Ordering::Relaxed);
                p.pos.store(v[2], Ordering::Relaxed);
                Arc::new(p)
            })
            .collect();
        return (parts, true);
    }
    (new_parts(size, n), false)
}

fn save_sidecar(dst: &Path, size: u64, parts: &[Arc<Part>]) {
    let st = Sidecar {
        size,
        parts: parts
            .iter()
            .map(|p| [p.start, p.end.load(Ordering::Relaxed), p.pos()])
            .collect(),
    };
    let Ok(b) = serde_json::to_vec(&st) else {
        return;
    };
    let path = sidecar(dst);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    if fs::write(&tmp, b).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

// ---- single stream (no Range support)

/// Fetches a resource without range support, restarting from the beginning
/// after transient errors.
fn stream_with_retry(
    agent: &Agent,
    url: &str,
    h: &Headers,
    dst: &Path,
    progress: &Progress,
    opts: &DownloadOptions,
    cancel: &CancelToken,
) -> Result<u64> {
    let mut last: Option<Error> = None;
    for attempt in 0..=opts.retries {
        if attempt > 0 {
            cancel.sleep(backoff(attempt))?;
        }
        let mut counted = 0u64;
        let r = stream_once(agent, url, h, dst, progress, opts, cancel, &mut counted);
        match r {
            Ok(n) => return Ok(n),
            Err(e) => {
                progress.sub_bytes(counted);
                if cancel.is_canceled() || !e.is_retryable() {
                    return Err(e);
                }
                last = Some(e);
            }
        }
    }
    Err(last
        .unwrap_or_else(|| Error::Network("no attempt made".into()))
        .context(format!("failed after {} attempts", opts.retries)))
}

#[allow(clippy::too_many_arguments)]
fn stream_once(
    agent: &Agent,
    url: &str,
    h: &Headers,
    dst: &Path,
    progress: &Progress,
    opts: &DownloadOptions,
    cancel: &CancelToken,
    counted: &mut u64,
) -> Result<u64> {
    let mut resp = send(
        agent,
        "GET",
        url,
        h,
        &[("Accept-Encoding", "identity")],
        None,
    )?;
    let mut w = BufWriter::with_capacity(opts.write_buffer, File::create(dst)?);
    let mut r = resp.body_mut().as_reader();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        cancel.check()?;
        let n = r.read(&mut buf).map_err(read_error)?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n])?;
        *counted += n as u64;
        progress.add_bytes(n as u64);
        if let Some(max) = opts.max_size
            && *counted > max
        {
            return Err(Error::TooLarge { limit: max });
        }
    }
    w.flush()?;
    Ok(*counted)
}

#[cfg(test)]
#[path = "ranged/tests.rs"]
mod tests;
