//! Ports of the Go `netx` accel and ranged tests, against a local server.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::testutil::{Reply, random_data, serve, temp_dir};

fn ranged(data: &Arc<Vec<u8>>, rate: usize) -> Reply {
    Reply::Ranged {
        body: data.clone(),
        content_type: "video/mp4",
        rate,
    }
}

fn opts(conns: usize) -> DownloadOptions {
    DownloadOptions {
        connections: conns,
        ..DownloadOptions::default()
    }
}

fn download(url: &str, o: &DownloadOptions) -> (Vec<u8>, Duration, u64) {
    let dst = temp_dir("dl").join("out.mp4");
    let p = Progress::new();
    let t0 = Instant::now();
    download_file(url, &Headers::new(), &dst, &p, o, &CancelToken::new()).unwrap();
    let el = t0.elapsed();
    (std::fs::read(&dst).unwrap(), el, p.bytes())
}

// Each connection is capped, so more connections must finish faster.
#[test]
fn connections_scale_throughput() {
    let data = Arc::new(random_data(6 << 20));
    let d = data.clone();
    let srv = serve(move |_| ranged(&d, 3 << 20));
    let (got1, t1, _) = download(&srv.url, &opts(1));
    srv.connections.store(0, Ordering::Relaxed);
    let (got8, t8, n) = download(&srv.url, &opts(8));
    assert!(got1 == *data && got8 == *data, "downloaded data differs");
    assert_eq!(n, data.len() as u64);
    assert!(t8 * 3 <= t1, "8 connections took {t8:?}, 1 took {t1:?}");
    assert!(srv.connections.load(Ordering::Relaxed) >= 4);
}

// The range that starts the file is served very slowly on its first
// request: the others take over its tail and the slow one is reopened.
#[test]
fn slow_range_is_taken_over_and_reopened() {
    let data = Arc::new(random_data(8 << 20));
    let d = data.clone();
    let slow = Arc::new(AtomicU32::new(0));
    let srv = serve(move |r| {
        let range = r.header("range");
        if range.starts_with("bytes=0-")
            && range != "bytes=0-0"
            && slow.fetch_add(1, Ordering::Relaxed) == 0
        {
            return ranged(&d, 64 << 10); // the first range alone would take ~30 s
        }
        ranged(&d, 16 << 20)
    });
    let mut o = opts(4);
    o.slow_after = Duration::from_secs(1);
    let (got, el, _) = download(&srv.url, &o);
    assert!(got == *data);
    assert!(
        el < Duration::from_secs(8),
        "slow range held the download for {el:?}"
    );
}

// A server that refuses extra connections with 429: the download finishes
// with the connections it accepts.
#[test]
fn connection_limit_reduces_connections() {
    let data = Arc::new(random_data(6 << 20));
    let d = data.clone();
    let n = Arc::new(AtomicU32::new(0));
    let refused = Arc::new(AtomicU32::new(0));
    let rf = refused.clone();
    let srv = serve(move |r| {
        if r.header("range") != "bytes=0-0" {
            let i = n.fetch_add(1, Ordering::SeqCst);
            if (2..8).contains(&i) {
                rf.fetch_add(1, Ordering::Relaxed);
                return Reply::Status(429);
            }
        }
        ranged(&d, 8 << 20)
    });
    let (got, _, _) = download(&srv.url, &opts(8));
    assert!(got == *data);
    assert!(
        refused.load(Ordering::Relaxed) > 0,
        "the limit was not exercised"
    );
}

// Without Range support the file is streamed and progress counts every byte.
#[test]
fn stream_without_ranges() {
    let data = Arc::new(random_data(3 << 20));
    let d = data.clone();
    let srv = serve(move |_| Reply::Plain {
        body: d.clone(),
        content_type: "video/mp4",
    });
    let (got, _, n) = download(&srv.url, &opts(8));
    assert!(got == *data);
    assert_eq!(n, data.len() as u64);
}

// A connection that stops sending data is dropped after the stall timeout
// and the range is fetched again.
#[test]
fn stalled_connection_is_retried() {
    let data = Arc::new(random_data(3 << 20));
    let d = data.clone();
    let stalled = Arc::new(AtomicU32::new(0));
    let srv = serve(move |r| {
        if r.header("range") != "bytes=0-0" && stalled.fetch_add(1, Ordering::Relaxed) == 0 {
            return Reply::Stall {
                body: d.clone(),
                n: 64 << 10,
                hold: Duration::from_secs(5),
            };
        }
        ranged(&d, 0)
    });
    let mut o = opts(1);
    o.stall_timeout = Duration::from_millis(300);
    let (got, el, n) = download(&srv.url, &o);
    assert!(got == *data);
    assert_eq!(n, data.len() as u64);
    assert!(el < Duration::from_secs(5), "took {el:?}");
}

// A finished input (keep_done) is not fetched again when the job resumes.
#[test]
fn finished_download_is_not_fetched_again() {
    let data = Arc::new(random_data(3 << 20));
    let d = data.clone();
    let ranges = Arc::new(AtomicU32::new(0));
    let rc = ranges.clone();
    let srv = serve(move |r| {
        let h = r.header("range");
        if !h.is_empty() && h != "bytes=0-0" {
            rc.fetch_add(1, Ordering::Relaxed);
        }
        ranged(&d, 0)
    });
    let dst = temp_dir("keep").join("in0");
    let mut o = opts(4);
    o.keep_done = true;
    let p = Progress::new();
    download_file(&srv.url, &Headers::new(), &dst, &p, &o, &CancelToken::new()).unwrap();
    let first = ranges.load(Ordering::Relaxed);
    assert!(first > 0);
    let p2 = Progress::new();
    let n = download_file(
        &srv.url,
        &Headers::new(),
        &dst,
        &p2,
        &o,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(n, data.len() as u64);
    assert_eq!(p2.bytes(), data.len() as u64);
    assert_eq!(
        ranges.load(Ordering::Relaxed),
        first,
        "finished file fetched again"
    );
    assert!(std::fs::read(&dst).unwrap() == *data);
}

// Interrupted at ~40%, the second attempt resumes instead of starting over.
#[test]
fn download_resume() {
    let data = Arc::new(random_data(12 << 20));
    let d = data.clone();
    let served = Arc::new(AtomicU64::new(0));
    let sv = served.clone();
    let srv = serve(move |r| {
        let h = r.header("range");
        if let Some((a, b)) = h.strip_prefix("bytes=").and_then(|v| v.split_once('-')) {
            let a: u64 = a.parse().unwrap_or(0);
            let b: u64 = b.parse().unwrap_or(d.len() as u64 - 1);
            sv.fetch_add(b - a + 1, Ordering::Relaxed);
        }
        ranged(&d, 24 << 20)
    });
    let dst = temp_dir("resume").join("out.mp4");
    let cancel = CancelToken::new();
    let p1 = Arc::new(Progress::new());
    let (c, pp) = (cancel.clone(), p1.clone());
    let total = data.len() as u64;
    let watcher = std::thread::spawn(move || {
        while pp.bytes() < total * 4 / 10 {
            std::thread::sleep(Duration::from_millis(5));
        }
        c.cancel(CancelReason::Paused);
    });
    let r = download_file(&srv.url, &Headers::new(), &dst, &p1, &opts(4), &cancel);
    watcher.join().unwrap();
    assert!(
        matches!(r, Err(Error::Canceled(CancelReason::Paused))),
        "{r:?}"
    );
    assert!(
        sidecar(&dst).exists(),
        "sidecar not kept after interruption"
    );
    let first = p1.bytes();

    let p2 = Progress::new();
    let n = download_file(
        &srv.url,
        &Headers::new(),
        &dst,
        &p2,
        &opts(4),
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(n, total);
    assert!(std::fs::read(&dst).unwrap() == *data);
    assert_eq!(p2.bytes(), total);
    assert!(!sidecar(&dst).exists(), "sidecar not removed after success");
    assert!(first > 0);
}

#[test]
fn resume_ignores_mismatched_state() {
    let data = Arc::new(random_data(2 << 20));
    let d = data.clone();
    let srv = serve(move |_| ranged(&d, 0));
    let dst = temp_dir("stale").join("out.mp4");
    std::fs::write(sidecar(&dst), br#"{"size":999,"parts":[[0,998,500]]}"#).unwrap();
    std::fs::write(&dst, vec![0u8; 999]).unwrap();
    let p = Progress::new();
    download_file(
        &srv.url,
        &Headers::new(),
        &dst,
        &p,
        &opts(4),
        &CancelToken::new(),
    )
    .unwrap();
    assert!(std::fs::read(&dst).unwrap() == *data);
}

#[test]
fn too_large_is_refused_before_downloading() {
    let data = Arc::new(random_data(3 << 20));
    let d = data.clone();
    let srv = serve(move |_| ranged(&d, 0));
    let mut o = opts(4);
    o.max_size = Some(1 << 20);
    let dst = temp_dir("big").join("out.mp4");
    let r = download_file(
        &srv.url,
        &Headers::new(),
        &dst,
        &Progress::new(),
        &o,
        &CancelToken::new(),
    );
    assert!(matches!(r, Err(Error::TooLarge { .. })));
}

#[test]
fn expired_link_is_an_http_error() {
    let srv = serve(|_| Reply::Status(403));
    let dst = temp_dir("exp").join("out.mp4");
    let e = download_file(
        &srv.url,
        &Headers::new(),
        &dst,
        &Progress::new(),
        &opts(2),
        &CancelToken::new(),
    )
    .unwrap_err();
    assert!(e.is_expired(), "{e}");
}
