# dvcore

DownVid's download engine: the library behind the `downvid` CLI, written to
be shared with the web server (axum) and the Android app (JNI). It turns a
shared link into download options and downloads them into finished files
with bounded memory, threads and child processes.

The API is blocking and fully documented: `cargo doc -p dvcore --open`.

## What is inside

| Module | What it does |
|---|---|
| `engine` | Link to options: platform detection, URL guard, yt-dlp, dedicated extractors, page scan, music matching (the web backend's `Extract`) |
| `ytdlp` | yt-dlp runner (process limit, timeout, cancel, cookies copy) and JSON parsing, also without running it (`from_run`, for Android) |
| `scan` | Generic page scanner (HTML, metadata, JSON-LD, scripts, iframes) |
| `instagram`, `tweet` | Instagram/Threads and X extractors without yt-dlp |
| `music`, `ytmusic` | Tags from iTunes/Deezer, Spotify/Deezer/Apple Music links, YouTube Music search and matching, music clips |
| `net` | HTTP (ureq + rustls), private address guard, retries, `download_file`: parallel ranged downloads with resume |
| `hls` | m3u8 parser and `download`: parallel segments, AES-128, MP4 assembly |
| `media` | Built-in MP4 remuxer (MPEG-TS, packed AAC, fMP4, MP4 merge, M4A tags and cover) and the optional ffmpeg wrapper |
| `jobs` | Download queue: states, events, `jobs.json` persistence, pause, resume, cancel, network retries, long-poll changes |
| `config` | `Limits`, every resource bound in one struct (`Limits::server()`, `Limits::phone()`) |
| `cancel`, `progress`, `process` | Cancellation trees, lock-free progress counters, child processes killed on cancel |

## Resource control

- `Limits` sets concurrent jobs, connections per download (at most 16),
  write buffers, maximum file size and duration, job time limit, file TTL,
  stall timeout, retries, yt-dlp processes and timeout, maximum segment size
  and event queue capacity.
- Downloads stream to disk through fixed buffers with positional writes;
  only encrypted HLS segments are held in memory, up to `max_segment_size`.
- A `CancelToken` stops a job's connections and segment workers and kills
  its yt-dlp or ffmpeg process. Its reason (paused, canceled, timeout,
  shutdown) decides what happens to the partial data.
- Event channels are bounded (`Limits::event_capacity`): progress events are
  dropped when a slow consumer falls behind, terminal events are not.

## Without ffmpeg

`media` copies streams without re-encoding: HLS (TS with H.264, H.265, AAC
or MP3; fMP4; packed AAC), separate video and audio MP4/M4A files, and the
audio stream of an MP4 into a tagged M4A. WebM/Matroska inputs and audio
conversion (MP3, AAC re-encoding) still need ffmpeg (`media::Ffmpeg`).

## Using it from a web server

- Build one `Engine` and one `jobs::Manager` at startup and share them
  (`Arc<Engine>`; `Manager` is cheap to clone).
- Call `Engine::extract` and the other blocking calls through
  `tokio::task::spawn_blocking` (or a bounded pool); the yt-dlp runner limits
  its own processes (`Limits::max_extractions`).
- Use `Limits::server()`: 1 GiB files, 2 h jobs, 30 min file TTL (the
  manager sweeps finished jobs and their files), and turn the address guard
  on with `net::set_block_private(true)`.
- Long-poll `Manager::await_changes(since, timeout)` for progress, or pass a
  listener per job. Per-IP quotas and the queue size stay in the server.
- `Manager::shutdown()` on exit: running jobs become `queued` and resume at
  the next start.

## Using it from Android (JNI)

- The JSON types match the Go core (`go/dvcore/api.go`) field by field:
  `jobs::Request`, `Event`, `Status`, `Changes`, `Saved`, `music::Meta`,
  `model::ExtractResult`, `net::Headers`.
- yt-dlp runs in Kotlin (youtubedl-android); pass its result as
  `ytdlp::RunOutput { json, stderr, exitCode, platform }` to
  `ytdlp::from_run`.
- `Manager::new` with `state_dir` (the app's files dir), `Limits::phone()`
  and the ffmpeg of youtubedl-android (`media::Ffmpeg { path, library_path }`),
  then `start`, `pause`, `resume`, `cancel`, `remove`, `replace`,
  `mark_saved`, `mark_save_failed` and `await_changes` map one to one to the
  Go core's methods.
- Checked for `aarch64-linux-android` (ring needs the NDK's clang as
  `CC_aarch64_linux_android`).

## Benchmark

```bash
cargo run --release -p dvcore --example bench -- <url> [runs] [connections] [--no-ffmpeg]
```

Downloads a direct file or an HLS playlist and prints throughput and the
assembly time, like the Go core's `dvcli bench`.
