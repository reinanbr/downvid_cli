//! Downloads a direct file or an HLS playlist with dvcore's downloaders (no
//! job queue) and prints how long it took. Comparable to the Go core's
//! `dvcli bench`:
//!
//! ```text
//! cargo run --release --example bench -- <url> [runs] [connections] [--no-ffmpeg]
//! ```
//!
//! HLS reports the segment download and the MP4 assembly separately.
//! `--no-ffmpeg` assembles with the built-in remuxer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dvcore::hls::{self, HlsRequest};
use dvcore::media::Ffmpeg;
use dvcore::net::{self, DownloadOptions, Headers};
use dvcore::{CancelToken, Limits, Phase, Progress};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let no_ffmpeg = args.iter().any(|a| a == "--no-ffmpeg");
    let args: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let Some(url) = args.first() else {
        eprintln!("usage: bench <url> [runs] [connections] [--no-ffmpeg]");
        std::process::exit(2);
    };
    let runs: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
    let mut limits = Limits::default();
    if let Some(c) = args.get(2).and_then(|s| s.parse().ok()) {
        limits.connections = c;
    }
    println!("connections: {}", limits.clamped_connections());
    let ffmpeg = if no_ffmpeg {
        None
    } else {
        std::env::var_os("DV_FFMPEG")
            .map(PathBuf::from)
            .or_else(|| {
                ["/usr/bin/ffmpeg", "/usr/local/bin/ffmpeg"]
                    .iter()
                    .map(PathBuf::from)
                    .find(|p| p.exists())
            })
            .map(Ffmpeg::new)
    };
    for r in 1..=runs {
        let dir = std::env::temp_dir().join(format!("dvbench-{}-{r}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let t0 = Instant::now();
        let progress = Progress::new();
        if url.to_lowercase().contains(".m3u8") {
            let mut req = HlsRequest::new(
                url.as_str(),
                dir.join("out.mp4"),
                dir.join("parts"),
                &limits,
            );
            req.ffmpeg = ffmpeg.clone();
            // The time the last segment arrived (the phase turns to muxing).
            let done = AtomicBool::new(false);
            let (res, fetched) = std::thread::scope(|s| {
                let watcher = s.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        if progress.phase() == Phase::Muxing {
                            return Some(t0.elapsed());
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    None
                });
                let res = hls::download(&req, &progress, &CancelToken::none());
                done.store(true, Ordering::Relaxed);
                (res, watcher.join().ok().flatten())
            });
            let total = t0.elapsed();
            let res = res.unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1)
            });
            let fetched = fetched.unwrap_or(total);
            let bytes = progress.bytes() as f64;
            println!(
                "run {r}: hls {:.1} MB fetched in {:?} ({:.2} MB/s), assembled in {:?} ({}), mp4 {:.1} MB, total {:?}",
                bytes / 1e6,
                round(fetched),
                bytes / 1e6 / fetched.as_secs_f64(),
                round(total - fetched),
                if req.ffmpeg.is_some() {
                    "ffmpeg"
                } else {
                    "built-in"
                },
                res.size as f64 / 1e6,
                round(total),
            );
        } else {
            let opts = DownloadOptions::from_limits(&limits);
            let n = net::download_file(
                url,
                &Headers::new(),
                &dir.join("out.bin"),
                &progress,
                &opts,
                &CancelToken::none(),
            )
            .unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1)
            });
            let el = t0.elapsed();
            println!(
                "run {r}: file {:.1} MB in {:?} ({:.2} MB/s)",
                n as f64 / 1e6,
                round(el),
                n as f64 / 1e6 / el.as_secs_f64()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn round(d: Duration) -> Duration {
    Duration::from_millis(d.as_millis() as u64)
}
