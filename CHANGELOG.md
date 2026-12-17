# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.5.0] - 2026-12-17

### Added

- **MP3 (or M4A) tracks from a YouTube playlist**: a link to a playlist page
  (`youtube.com/playlist?list=…`, also on YouTube Music) downloads every
  entry without `--playlist`, e.g.
  `downvid --audio-format mp3 https://www.youtube.com/playlist?list=…`.
  A `watch?v=…&list=…` link is still the one video unless `--playlist`.
- `--items 1,3,5-8`: only these entries of a playlist (implies `--playlist`).
- Running the same playlist again resumes it: an entry whose file is already
  in the folder is skipped ("Already saved") instead of saved again as
  "Name (2)", and the summary says how many were already there.
- The license an uploader states in the description ("… is under a Creative
  Commons BY 3.0 license", a creativecommons.org link, or YouTube's own
  Creative Commons field) is shown before the download and written into the
  file's `copyright` tag, with the source page in the `comment` tag (MP3,
  and M4A from both ffmpeg and the built-in remuxer). `music::license_from`
  and `Meta::tags` in dvcore.

### Changed

- Song names from free-music channels: `"Eden" by Onycs 🇫🇷` becomes
  "Onycs - Eden" (straight or curly quotes, `by @Artist`), and emoji, flags
  and promo notes such as "(No Copyright)", "(Royalty Free Music)" or
  "(Music For Videos)" are removed from titles. Before, the channel was the
  artist and the whole video title the song.

## [0.4.1] - 2026-12-11

### Fixed

- CI: four lints that newer stable toolchains flag in dvcore (a deprecated
  atomic `fetch_update`, now a compare-exchange loop; a manual multiple-of
  check; a loop that reads better as `while let`). No behavior change.

## [0.4.0] - 2026-12-09

### Added

- **dvcore** (`crates/dvcore`), the download engine as a library, shared
  with the web server and the Android app. The repository is now a Cargo
  workspace; the `downvid` CLI keeps its commands, flags and output and runs
  on top of it.
- A built-in MP4 remuxer, so ffmpeg is no longer needed to join streams:
  HLS in MPEG-TS (H.264, H.265, AAC, MP3), fMP4 and packed AAC; separate
  video and audio files; the audio stream into a tagged M4A with its cover.
  Timestamps that wrap or jump (HLS discontinuities) are stitched. The CLI
  falls back to it when ffmpeg fails to merge.
- The Android and web cores' features in Rust: the extraction flow
  (platforms, URL guard, yt-dlp runner with a process limit and timeout,
  Instagram, Threads and X extractors, music clips), the job queue (states,
  persistence, pause, resume, cancel, automatic retries after network
  errors, long-poll changes), and parsing of a yt-dlp run made elsewhere.
- One `Limits` struct for every resource bound, cancellation that also
  kills yt-dlp and ffmpeg, bounded event queues.
- A downloader benchmark (`cargo run --release -p dvcore --example bench`).
- CI checks dvcore for Android (aarch64) and runs the remuxer's tests with
  ffmpeg on Linux.

### Changed

- Parallel downloads balance themselves: a connection that finishes takes
  over half of the largest range left, a much slower one is reopened, and
  connections the server refuses (HTTP 429/503/403) are dropped instead of
  failing the download. Data is written in place with fixed buffers.
- HLS segments stream to disk instead of passing through memory (only
  AES-128 segments are decrypted in memory), and ffmpeg reads the video
  rendition through a pipe instead of a joined copy.
- Fixed the page scan's JavaScript unescaping of `\u002F`, `\u0026` and
  `\u003D` in URLs.

## [0.3.0] - 2026-12-08

### Added

- Colored output, so each kind of information reads at a glance: titles in
  bold; markers and numbers (`▶`, `♪`, `[2/5]`, list numbers) in cyan;
  secondary details (years, plays, estimated sizes, paths in parentheses,
  hints) dimmed; `✓ Saved` in green, warnings in yellow, errors in red. The
  song list, `-l`, `downvid tools`, the progress bars, the prompt and
  `--help` use the same palette.
- `--color auto|always|never`. Colors are left out when the output goes to a
  pipe or a file, with `NO_COLOR` set or `TERM=dumb` (standard output and
  standard error are decided separately); the text is the same without
  them.
- Downloads of several songs, links or playlist entries end with a summary
  (`✓ 3 songs saved`, or how many failed), and each item is separated by a
  blank line under its `[2/5]` counter.

## [0.2.0] - 2026-12-08

### Added

- `downvid music -s` downloads several songs at once: type `1, 3, 6` at the
  prompt (or `1 3 6`, ranges such as `2-5`), or pass `--pick 1,3,6`. Each
  song is downloaded in turn, and one that fails does not stop the others.

### Changed

- Music is saved in the current folder instead of `~/Music/DownVid`: music
  links (YouTube Music, SoundCloud, Spotify, Deezer, Apple Music), `-a` and
  `downvid music -s` (`-o DIR` still picks another folder; with
  `downvid music`, `-O FILE` takes one song only). Videos still go to
  `~/Videos/DownVid`.
- Unfinished downloads keep their pieces in DownVid's cache
  (`~/.cache/downvid/parts`, `%LOCALAPPDATA%\downvid\parts`) instead of a
  `.parts` folder or `.part` files next to the output; running the same
  command again still resumes them, and those abandoned for over a week are
  deleted. `downvid tools` shows the folder.

## [0.1.0] - 2026-12-06

### Added

- First release of the command-line version of
  [DownVid](https://github.com/reinanbr/downvid), written in Rust, for Linux
  (x86_64 and aarch64, static binaries) and Windows (x86_64).
- Downloads from YouTube, YouTube Music, TikTok, X/Twitter, Instagram,
  Facebook, SoundCloud and the thousands of other sites yt-dlp supports;
  plain web pages with MP4/HLS players through DownVid's own page scan
  (tags, metadata, JSON-LD, URLs inside scripts, iframes one level deep).
- `downvid music -s "song or artist"`: searches YouTube Music and lists the
  songs found, with the total, each with artist, duration, year, album
  (album, single or EP), play count and the explicit mark; typing a number
  downloads that song (M4A with tags and cover, or `--audio-format`,
  `--video`). `-n` lists up to 100 songs, `--pick N` chooses without
  asking, `--list` only lists.
- Spotify, Deezer and Apple Music track links: the track's metadata is read
  from the service and the same recording is found on YouTube Music (same
  duration ±5 s; the closest artist wins among the versions found, checked
  in parallel).
- Video: one option per resolution, H.264 preferred up to 1080p, always
  saved as MP4; separate video/audio streams merged with `ffmpeg -c copy`.
  `--quality best|worst|<height>`, `--pick N` and `--list`.
- Audio only (the default for music links): M4A with the original AAC
  stream (no conversion), MP3 320 kbps or MP3 V0, with title, artist,
  album, year, track number and a square cover found on iTunes/Deezer.
- Parallel downloads: files split into chunks over up to 16 connections
  (`--connections`, default 8), each chunk capped at the size the site
  serves at full speed, retried and resumed from the exact byte; an
  interrupted download continues when the same command runs again.
- HLS downloads with parallel segments, AES-128 decryption, byte ranges and
  fMP4 init sections; live streams and DRM are refused with a reason.
- Managed tools: DownVid downloads its own yt-dlp and keeps it updated
  (every 3 days, or `downvid update`), uses Deno/Node.js/Bun for YouTube's
  JavaScript challenges or downloads QuickJS, and downloads a static ffmpeg
  when none is installed. `downvid tools` shows what is in use. Several
  DownVid processes started together install each tool only once.
- Playlists (`--playlist`), several links per call, links read from a file
  or standard input (`-i`), browser cookies for content that needs login
  (`--cookies-from-browser`, `--cookies`).
- Short error messages per platform (private, age-restricted, login
  required, rate-limited, geo-blocked, DRM…).
- One-line installers: `install.sh` (Linux x86_64/aarch64, into
  `~/.local/bin`) and `install.ps1` (Windows, into
  `%LOCALAPPDATA%\Programs\downvid`, added to the user's `PATH`), both
  checking the release's SHA-256 checksums.
- CI: formatting, clippy and tests on Linux and Windows, a real download
  test (the YouTube Music song that was the project's first test), release
  builds published to GitHub Releases with stable file names and SHA-256
  checksums, and an install test of each published release with the
  one-line installers.

[Unreleased]: https://github.com/reinanbr/downvid_cli/compare/v0.4.1...HEAD
[0.4.1]: https://github.com/reinanbr/downvid_cli/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/reinanbr/downvid_cli/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/reinanbr/downvid_cli/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/reinanbr/downvid_cli/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/reinanbr/downvid_cli/releases/tag/v0.1.0
