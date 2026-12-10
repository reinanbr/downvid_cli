//! # dvcore: DownVid's download engine
//!
//! The library behind the `downvid` CLI, meant to be shared with the web
//! server (axum) and the Android app (JNI). It turns a shared link into
//! download options and downloads them into finished files, with bounded
//! memory, threads and processes.
//!
//! The API is blocking (threads, no async runtime). In an async server, run
//! calls through `tokio::task::spawn_blocking` or a bounded worker pool;
//! [`jobs::Manager`] is already its own pool (`Limits::max_jobs`).
//!
//! ## Module map
//!
//! | Module | What it does |
//! |---|---|
//! | [`engine`] | Link to options: platform detection, URL guard, yt-dlp, dedicated extractors, page scan, music matching |
//! | [`ytdlp`] | yt-dlp runner (process limit, timeout, cancel) and parsing of its JSON, also without running it ([`ytdlp::from_run`]) |
//! | [`scan`] | Generic page scanner: media URLs in HTML, iframes, JSON-LD, players |
//! | [`instagram`], [`tweet`] | Instagram/Threads and X (Twitter) extractors without yt-dlp |
//! | [`music`], [`ytmusic`] | Song metadata (iTunes, Deezer, Spotify, Apple Music), YouTube Music search, music clips |
//! | [`net`] | HTTP client with the private address guard, retries, and [`net::download_file`]: ranged parallel downloads with resume |
//! | [`hls`] | m3u8 parsing and [`hls::download`]: parallel segments, AES-128, MP4 assembly |
//! | [`media`] | Built-in MP4 remuxer (TS, packed audio, fMP4, MP4 merge, M4A tags) and the optional ffmpeg wrapper |
//! | [`jobs`] | Download queue: states, events, persistence, pause/resume/cancel, retries, long-poll changes |
//! | [`config`] | [`Limits`]: one struct for every resource bound |
//! | [`cancel`], [`progress`], [`process`] | Cooperative cancellation, lock-free progress counters, child processes that die with their job |
//! | [`model`], [`error`], [`link`], [`names`] | Shared types (JSON like the Go cores), typed errors, link parsing, file names |
//!
//! ## Extract, then download as a job
//!
//! ```no_run
//! use dvcore::engine::Engine;
//! use dvcore::jobs::{Manager, ManagerConfig, Meta, Request};
//! use dvcore::ytdlp::YtDlp;
//! use dvcore::{CancelToken, Limits};
//!
//! let limits = Limits::server();
//! let engine = Engine::new(Some(YtDlp::new("yt-dlp").with_limits(&limits)));
//! let found = engine.extract("https://example.com/watch/1", &CancelToken::new())?;
//! let opt = &found.options[0];
//!
//! let (jobs, _restored) = Manager::new(ManagerConfig {
//!     state_dir: Some("/var/lib/downvid".into()),
//!     ffmpeg: None, // the built-in remuxer joins video and audio
//!     limits,
//! })?;
//! let mut req = Request::new(opt.kind, &opt.url, "/srv/files/1.mp4");
//! req.audio_url = opt.audio_url.clone();
//! req.headers = opt.request_headers();
//! let id = jobs.start(req, Meta::default(), None)?;
//!
//! // Progress: long-poll the changes (or pass a listener, or use
//! // start_with_channel for a bounded event channel).
//! let changes = jobs.await_changes(0, std::time::Duration::from_secs(25));
//! println!("{:?}", changes.jobs);
//! jobs.pause(id); // keeps partial data
//! jobs.resume(id); // continues from it
//! jobs.cancel(id); // removes it
//! # Ok::<(), dvcore::Error>(())
//! ```
//!
//! ## One download, without the queue
//!
//! ```no_run
//! use dvcore::net::{self, DownloadOptions, Headers};
//! use dvcore::{CancelToken, Limits, Progress};
//!
//! let progress = Progress::new();
//! let cancel = CancelToken::new();
//! let opts = DownloadOptions::from_limits(&Limits::phone());
//! let n = net::download_file(
//!     "https://example.com/v.mp4",
//!     &Headers::new(),
//!     "/tmp/v.mp4".as_ref(),
//!     &progress,
//!     &opts,
//!     &cancel, // cancel.cancel(CancelReason::Paused) from another thread stops it
//! )?;
//! println!("{n} bytes, {:?}", progress.snapshot());
//! # Ok::<(), dvcore::Error>(())
//! ```
//!
//! ## Resource control
//!
//! * [`Limits`] bounds concurrent jobs, connections per download, buffers,
//!   file size, durations, retries, yt-dlp processes and event queues
//!   ([`Limits::server`], [`Limits::phone`]).
//! * Downloads stream to disk through fixed buffers (positional writes);
//!   only encrypted HLS segments are decrypted in memory, up to
//!   `max_segment_size`.
//! * [`CancelToken`] trees: canceling a job stops its connections, its
//!   segment workers and kills its child processes (yt-dlp, ffmpeg).
//!   Reasons tell pause, cancel, timeout and shutdown apart.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cancel;
pub mod config;
pub mod engine;
pub mod error;
pub mod hls;
pub mod instagram;
pub mod jobs;
pub mod link;
pub mod media;
pub mod model;
pub mod music;
pub mod names;
pub mod net;
pub mod process;
pub mod progress;
pub mod scan;
pub mod tweet;
pub mod ytdlp;
pub mod ytmusic;

pub use cancel::CancelToken;
pub use config::Limits;
pub use error::{CancelReason, Error, ErrorCode, HttpError, Result};
pub use progress::{Phase, Progress, ProgressSnapshot};

#[cfg(test)]
pub(crate) mod testutil;
