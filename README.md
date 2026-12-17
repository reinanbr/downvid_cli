<p align="center"><img src="assets/brand/logo.svg" width="112" alt="DownVid logo"></p>

<h1 align="center">DownVid CLI</h1>

Open-source command-line downloader for videos and music from public links
(YouTube, YouTube Music, TikTok, X/Twitter, Instagram, Facebook, SoundCloud,
plain web pages with MP4/HLS players) — and music links from Spotify, Deezer
and Apple Music, matched to the same recording on YouTube Music.

The desktop version of the [DownVid Android app](https://github.com/reinanbr/downvid),
written in Rust, for **Linux** and **Windows**. One small binary (~5 MB): it
fetches the tools it needs (yt-dlp, a JavaScript runtime, ffmpeg) on first
use and keeps yt-dlp up to date.

> **Use DownVid only with content that is your own, public, or that you are
> authorized to download**, respecting each platform's terms of service and
> copyright. You are responsible for how you use the downloaded files.

```console
$ downvid https://music.youtube.com/watch?v=dyVCd0MkCcw
▶ B Lou - Bank Account (Instrumental)
  YouTube Music · 2:21 · M4A · AAC 130 kbps · original · 2.3 MB
  Bank Account (Instrumental) - Single · 2017 · track 1 (tags: itunes)
✓ Saved /home/me/B Lou - Bank Account (Instrumental).m4a (2.3 MB)
```

## Install

**Linux** (x86_64 or ARM64, any distribution):

```bash
curl -fsSL https://raw.githubusercontent.com/reinanbr/downvid_cli/main/install.sh | sh
```

**Windows** (PowerShell):

```powershell
irm https://raw.githubusercontent.com/reinanbr/downvid_cli/main/install.ps1 | iex
```

Then open a new terminal and run `downvid <link>`. Other ways to install
(release files, from source) are under [Download](#download).

---

## Contents

- [Install](#install)
- [Download](#download)
- [Using DownVid](#using-downvid)
  - [Search YouTube Music](#search-youtube-music)
- [Features](#features)
- [How it works](#how-it-works)
  - [Architecture](#architecture)
  - [From a link to a file](#from-a-link-to-a-file)
  - [Searching YouTube Music](#searching-youtube-music)
  - [Extractors](#extractors)
  - [Downloading and muxing](#downloading-and-muxing)
  - [Audio only](#audio-only)
  - [Managed tools](#managed-tools)
  - [Privacy](#privacy)
- [Building](#building)
- [Testing](#testing)
- [Releases and CI](#releases-and-ci)
- [Project layout](#project-layout)
- [Debugging](#debugging)
- [Limitations](#limitations)
- [License and third-party software](#license-and-third-party-software)

---

## Download

The [one-line installers](#install) download the latest release for your
machine, check its SHA-256 against the release's `SHA256SUMS.txt` and
install `downvid`:

| | Linux (`install.sh`) | Windows (`install.ps1`) |
|---|---|---|
| Installs to | `~/.local/bin/downvid` | `%LOCALAPPDATA%\Programs\downvid\downvid.exe`, added to your user `PATH` (no admin rights needed) |
| Another folder | `curl -fsSL …/install.sh \| sudo env DOWNVID_INSTALL_DIR=/usr/local/bin sh` | `$env:DOWNVID_INSTALL_DIR = 'D:\Tools'` before running it |
| A given version | `curl -fsSL …/install.sh \| DOWNVID_VERSION=v0.1.0 sh` | `$env:DOWNVID_VERSION = 'v0.1.0'` before running it |
| Update | run the same command again | run the same command again |
| Uninstall | `rm ~/.local/bin/downvid; rm -rf ~/.local/share/downvid ~/.cache/downvid` | delete `%LOCALAPPDATA%\Programs\downvid` and `%LOCALAPPDATA%\downvid` |

Every version is built by CI and published on the
[Releases page](https://github.com/reinanbr/downvid_cli/releases/latest). The
links below always point to the latest release:

| File | For |
|---|---|
| [`downvid-linux-x86_64.tar.gz`](https://github.com/reinanbr/downvid_cli/releases/latest/download/downvid-linux-x86_64.tar.gz) | Linux on Intel/AMD PCs — static binary, any distribution |
| [`downvid-linux-aarch64.tar.gz`](https://github.com/reinanbr/downvid_cli/releases/latest/download/downvid-linux-aarch64.tar.gz) | Linux on ARM (Raspberry Pi 4/5 with a 64-bit OS, ARM servers) |
| [`downvid-windows-x86_64.zip`](https://github.com/reinanbr/downvid_cli/releases/latest/download/downvid-windows-x86_64.zip) | Windows 10/11 (64-bit; Windows 11 on ARM runs it through x64 emulation) |

**By hand, Linux**:

```bash
curl -L https://github.com/reinanbr/downvid_cli/releases/latest/download/downvid-linux-x86_64.tar.gz | tar xz
mkdir -p ~/.local/bin && mv downvid-linux-x86_64/downvid ~/.local/bin/
downvid --version
```

**By hand, Windows**: unzip `downvid-windows-x86_64.zip`, move `downvid.exe`
to a folder on your `PATH` (or run it from the unzipped folder) and use it
from PowerShell or the Command Prompt.

**From source** (Rust 1.89+): `cargo install --git https://github.com/reinanbr/downvid_cli`

`SHA256SUMS.txt` in each release lets you check the files
(`sha256sum -c SHA256SUMS.txt --ignore-missing`).

## Using DownVid

Paste a link. That is all most downloads need:

```bash
downvid https://www.youtube.com/watch?v=aqz-KE-bpKQ           # best quality, MP4
downvid https://music.youtube.com/watch?v=dyVCd0MkCcw         # a song: tagged M4A
downvid https://open.spotify.com/track/0DiWol3AO6WpXZgp0goxAV # found on YouTube Music
downvid "Look at this https://youtu.be/aqz-KE-bpKQ?si=x !"    # any text with a link works
```

**Choose what to save**

| Command | Saves |
|---|---|
| `downvid URL` | Video: the best quality, as **MP4**. Music links (YouTube Music, SoundCloud, Spotify, Deezer, Apple Music): audio, as below |
| `downvid -q 720 URL` | The best video at or below 720p (`best`, `worst` or any height) |
| `downvid -a URL` | Audio only: **M4A original** — the source AAC stream, no conversion (fastest, lossless) |
| `downvid --audio-format mp3 URL` | MP3 320 kbps (`mp3-v0`: V0, ~245 kbps, smaller) |
| `downvid --video URL` | Video, also for a music link |
| `downvid -l URL` | Lists every option with its size, then `downvid -p N URL` picks one |
| `downvid --audio-format mp3 https://www.youtube.com/playlist?list=…` | Every track of a playlist as MP3 (a playlist link needs no flag; `--playlist` also takes albums, channels and `watch?v=…&list=…` links) |
| `downvid --audio-format mp3 --items 1,3,5-8 PLAYLIST` | Only these entries of the playlist. Running a playlist again skips the entries already saved |
| `downvid -i links.txt` | Every link in a file (one per line, `#` comments); `-i -` reads standard input |
| `downvid music -s "song or artist"` | Searches YouTube Music, lists the songs and downloads the ones you pick into the current folder ([below](#search-youtube-music)) |

```console
$ downvid -l https://www.youtube.com/watch?v=aqz-KE-bpKQ
Big Buck Bunny 60fps 4K - Official Blender Foundation Short Film
  [ 1] 2160p60 · VP9                      merge     1.39 GB
  [ 2] 1440p60 · VP9                      merge    504.1 MB
  [ 3] 1080p60 · H.264                    merge    288.4 MB
  [ 4] 720p60 · H.264                     merge    181.3 MB
  [ 5] 480p · H.264                       merge     59.0 MB
  [ 6] 360p · H.264                       mp4      ~28.5 MB
  ...
```

Audio files get the song's **title, artist, album, year, track number and a
square cover** written into them, so music players show them properly.

**Colors.** On a terminal the output is colored so each kind of information
reads at a glance: titles in bold, DownVid's markers and numbers (`▶`, `[2/5]`,
list numbers) in cyan, secondary details (years, plays, separators, hints)
dimmed, `✓ Saved` in green, warnings in yellow and errors in red. The text is
the same without colors: they are left out when the output goes to a pipe or
a file, with [`NO_COLOR`](https://no-color.org) set or `TERM=dumb`;
`--color always` keeps them (e.g. `| less -R`) and `--color never` turns them
off.

### Search YouTube Music

No link? Search for it: `downvid music -s` lists the songs YouTube Music
finds, with the total, and asks which ones to download. Type one number, or
several separated by commas (`1, 3, 6`; ranges such as `2-5` work too). The
songs are saved in the **folder you run the command from**:

```console
$ downvid music -s "account bank instrumental"
20 songs found on YouTube Music for "account bank instrumental":

   1. Bank account
      Conan Doobie · 2:53 · 2022 · Written on the heart (album) · 36 plays
   2. Bank Account
      DJ Max Star · 3:30 · 2020 · Bank Account (single) · 99M plays · explicit
   3. Laughin' To The Bank
      Chief Keef · 3:48 · 2012 · Finally Rich (album) · 11M plays
  …
  18. Bank Account (Instrumental)
      B Lou · 2:22 · 2017 · Bank Account (single) · 18M plays
  …

? Download which songs? [1-20, several as 1,3,6; Enter to cancel]: 18
▶ B Lou - Bank Account (Instrumental)
  YouTube Music · 2:21 · M4A · AAC 130 kbps · original · 2.3 MB
  Bank Account (Instrumental) - Single · 2017 · track 1 (tags: itunes)
✓ Saved /home/me/B Lou - Bank Account (Instrumental).m4a (2.3 MB)
```

Each song shows the **artist, duration, year, album (album, single or EP),
play count** and whether it is **explicit**. Each chosen song is saved like
any YouTube Music link: M4A with tags and cover. With several songs, each
one shows `[2/3]` before it; one that fails does not stop the others, and
a last line says how many were saved or failed.

| Option | Does |
|---|---|
| `-s, --search TEXT` | What to look for: song, artist or both (quotes are optional: `-s b lou bank account`) |
| `-n, --limit N` | How many songs to list, 1–100 (default 20) |
| `-p, --pick N` | Download these songs without asking (scripts): `--pick 3`, `--pick 1,3,6`, `--pick 2-5` |
| `-l, --list` | Only list the songs |
| `-o DIR` | Another folder (default: the current folder) |
| `-O FILE` | An exact file name (one song only) |
| `--audio-format mp3`, `--video` | As for links |

Enter (or `q`) cancels. The answer can also be piped:
`echo 1,3 | downvid music -s "b lou bank account"`.

**Where files go**

| Type | Folder |
|---|---|
| Videos | `~/Videos/DownVid` (Windows: `%USERPROFILE%\Videos\DownVid`) |
| Music (music links, `-a`, `downvid music -s`) | The current folder: where you run `downvid` |
| Unfinished downloads | `~/.cache/downvid/parts` (Windows: `%LOCALAPPDATA%\downvid\parts`), never next to your files |

`-o DIR` picks another folder, `-O FILE` an exact file name. Names come from
the title ("Artist - Title" for songs); an existing file is never
overwritten (`Title (2).mp4`). When the output is piped, DownVid prints only
the saved path, for scripts: `file=$(downvid URL)`.

**Interrupted?** Run the same command again (for music, from the same
folder): the download continues where it stopped. Its pieces wait in
DownVid's cache folder; those of a download left unfinished for over a week
are deleted.

**Content that needs login** (age-restricted videos, private Instagram
accounts you follow…): `--cookies-from-browser firefox` (or `chrome`,
`edge`, `brave`…) uses the session of a browser you are signed in with;
`--cookies cookies.txt` takes a Netscape cookies file. Both are passed to
yt-dlp and never leave your computer.

**All options**: `downvid --help`. `downvid tools` shows the yt-dlp, ffmpeg
and JavaScript runtime in use and the folders; `downvid update` updates
yt-dlp now.

## Features

- **Sites**: YouTube, YouTube Music, TikTok, X/Twitter, Instagram, Facebook,
  SoundCloud and the thousands of other sites yt-dlp supports, plus any page
  with an MP4/HLS player (DownVid's own page scan).
- **Music services**: Spotify, Deezer and Apple Music links are matched to
  the same recording on YouTube Music (their own audio is DRM-protected).
- **Search**: `downvid music -s "song or artist"` lists YouTube Music songs
  with artist, duration, year, album and plays; type one or more numbers
  (`1, 3, 6`) to download them into the current folder.
- **Video**: one option per resolution — H.264 up to 1080p for
  compatibility, VP9/AV1 above — always saved as **MP4**; separate
  video/audio streams and HLS are copied without re-encoding.
- **Audio only**: original M4A (no conversion) or MP3 320/V0 with title,
  artist, album, year, track number and an embedded square cover. Titles from
  free-music channels (`"Song" by Artist 🇫🇷 (No Copyright)`) become
  "Artist - Song".
- **Fast, resumable downloads**: up to 16 parallel connections per file
  (`-c`, default 8), retries that resume from the exact byte, and resume
  across runs.
- **HLS**: parallel segments, AES-128 decryption, byte-range segments, fMP4
  init sections, separate audio renditions.
- **Batch**: several links, playlists (`--items` picks entries; a second run
  skips what is already saved), links from a file or standard input; each
  item is numbered (`[2/5]`) and a summary says how many were saved or
  failed.
- **Licenses travel with the file**: the license stated in the video's
  description (e.g. Creative Commons BY 3.0, as on free-music channels) goes
  into the `copyright` tag and the source link into `comment`, so the credit
  is at hand when you use the song.
- **Readable output**: colors that separate titles, details, progress,
  warnings and errors on any terminal theme, and plain text for pipes and
  scripts (`--color`, `NO_COLOR`).
- **Self-contained**: one static binary; yt-dlp, a JavaScript runtime and
  ffmpeg are fetched when needed and yt-dlp stays current on its own.

## How it works

### Architecture

DownVid CLI is the Android app's pipeline without the Android parts. The
repository is a Cargo workspace: the `downvid` CLI on top of **dvcore**
(`crates/dvcore`), the download engine shared with the web server and the
Android app. yt-dlp still only **extracts** (`-J`); dvcore downloads the
media itself and assembles MP4 files, with ffmpeg when it is there and
with its own pure Rust remuxer when it is not.

```
┌─────────────────────────── downvid (CLI, Rust) ─────────────────────────┐
│ main      CLI (clap), pipeline, option choice                           │
│ ui/meter  colors, progress bars (indicatif) fed by dvcore's counters    │
│ tools     managed yt-dlp / JavaScript runtime / ffmpeg                  │
│ paths     output and cache folders                                      │
└────────────────────────────────┬────────────────────────────────────────┘
┌────────────────────────── dvcore (library) ─────────────────────────────┐
│ engine    link → options: platforms, URL guard, extractor order         │
│ ytdlp     yt-dlp runner (limit, timeout, cancel), JSON → options        │
│ scan      generic page scan: tags, metadata, scripts, iframes           │
│ instagram, tweet       Instagram/Threads and X without yt-dlp           │
│ music, ytmusic         tags (iTunes/Deezer), music links, YouTube Music │
│ net       HTTP (ureq + rustls), guard, parallel resumable downloads     │
│ hls       m3u8 parser, parallel segments, AES-128, MP4 assembly         │
│ media     built-in MP4 remuxer (TS, fMP4, ADTS, merge, tags), ffmpeg   │
│ jobs      queue: states, events, pause/resume, persistence              │
│ config, cancel, progress, process      limits and control              │
└───────────┬───────────────────────────────┬─────────────────────────────┘
            │ child processes               │ HTTPS
            ▼                               ▼
   yt-dlp (+ Deno/Node/Bun/QuickJS)    media CDNs, YouTube Music search,
   ffmpeg (optional)                   iTunes Search API, Deezer API,
                                       GitHub (tool downloads)
```

dvcore's API is blocking and documented (`cargo doc -p dvcore --open`);
see [`crates/dvcore/README.md`](crates/dvcore/README.md) for how a server
or the Android app uses it.

### From a link to a file

```mermaid
sequenceDiagram
    autonumber
    actor U as User
    participant M as downvid
    participant Y as yt-dlp
    participant C as iTunes / Deezer
    participant N as Media CDN
    participant F as ffmpeg
    U->>M: downvid <link>
    M->>M: classify the link (platform, music link?)
    M->>Y: yt-dlp -J <link>
    Y-->>M: formats, title, music fields
    M->>M: options (one per height, or audio choices) → pick one
    opt audio only
        M->>C: search (in parallel), duration ±3 s, similar title/artist
        C-->>M: album, year, track, 1000×1000 cover
    end
    par parallel Range requests (resumable)
        M->>N: chunks of video / audio / cover
    end
    M->>F: -c copy into MP4, or audio copy/encode + tags + cover
    F-->>M: file
    M-->>U: ~/Videos/DownVid or the current folder
```

| Link | Route |
|---|---|
| Spotify / Deezer / Apple Music | Read the track (Spotify embed page, Deezer API, iTunes lookup) → search YouTube Music → extract the best candidates in parallel → keep the one with the same duration (±5 s) and the closest artist |
| YouTube, TikTok, X, Instagram, Facebook, SoundCloud… | yt-dlp; if it finds no media, the generic page scan |
| Any other page | yt-dlp **and** the page scan in parallel (yt-dlp has extractors for thousands of sites and embedded players) |

The **page scan** downloads the HTML and collects candidates from
`<video>`/`<source>`, `og:video`, JSON-LD `contentUrl`, absolute and
relative URLs ending in `.mp4/.m3u8/.m4v/.mov` inside scripts (with `\/`,
`/` and percent-encoding undone), and iframes one level deep (with the
iframe as `Referer`). Each candidate is resolved: HLS master playlists
expand into one option per variant (resolution, bandwidth × duration size),
live streams and DRM are rejected, direct files are probed
(`Range: bytes=0-0`) for type and size, and files under 1 MB (previews)
are hidden when the page has a real video.

### Searching YouTube Music

`downvid music -s` (`crates/dvcore/src/ytmusic.rs`) calls the InnerTube API that
music.youtube.com itself uses (`WEB_REMIX` client), with the page's "Songs"
filter: one request returns 20 songs with title, artists, album, duration,
play count and the explicit badge; continuation tokens bring more pages
(`-n` up to 100). The album pages of the results are then read in parallel
for the **year** and the release type (album, single, EP) — a failed page
only leaves the year blank. No region is sent, so YouTube answers for the
region of your IP, the same one that will download the song. If YouTube
ever refuses the built-in client version, the current one is read from
music.youtube.com and the request repeated.

yt-dlp is not used for the list: its flat search gives only titles and IDs,
and a full extraction per result would take seconds each. The chosen song
then goes through the normal pipeline (yt-dlp extraction, iTunes/Deezer
tags, ffmpeg).

### Extractors

- **yt-dlp** runs as a child process (`yt-dlp -J --no-playlist`, with its
  cache in `~/.cache/downvid/yt-dlp`). YouTube's JavaScript challenges need a
  runtime: Deno (yt-dlp's default), Node.js ≥ 20 or Bun from the `PATH`,
  otherwise DownVid downloads [QuickJS-ng](https://github.com/quickjs-ng/quickjs)
  (2 MB) — the Android app uses QuickJS too.
- `crates/dvcore/src/ytdlp.rs` turns yt-dlp's JSON into options: one per height,
  preferring H.264 up to 1080p (plays everywhere), VP9 above, direct HTTPS
  over HLS (faster), the best AAC audio for merges, and watermark-free
  copies; formats with DRM, storyboards, DASH segment lists and DRC audio
  duplicates are skipped. yt-dlp's per-format headers and cookies are passed
  to the downloader (quoted cookie values are unquoted — TikTok rejects them
  otherwise). yt-dlp errors become short messages per platform.

### Downloading and muxing

- **Direct files** (`dvcore::net::download_file`): files of 2 MB or more on
  servers that accept ranges are split among N connections (`-c`, 8 by
  default, at most 16). A connection that finishes takes over half of the
  largest range left, and one much slower than the others is reopened, so
  every connection stays busy until the end. Each request is capped at
  yt-dlp's `http_chunk_size` (10 MB for YouTube, which throttles larger
  ranges). Connections the server refuses (HTTP 429/503/403 while others
  work) are dropped instead of failing the download. Data goes straight to
  its place in the file through fixed buffers. Signed links that expire
  (HTTP 401/403/404/410) stop the download with a hint to run the command
  again. Progress is recorded in `<file>.dvstate`, so the next run continues
  from there. All intermediate files live in a folder of DownVid's cache
  (`~/.cache/downvid/parts/<hash of the output path>`), so they never
  clutter the output folder and the same command finds them again; the
  finished file is then moved (or copied, across drives) into place.
- **Separate video + audio** ("merge"): both streams download in parallel,
  then `ffmpeg -c copy -movflags +faststart` joins them into an MP4 (the
  built-in remuxer when ffmpeg fails).
- **HLS** (`dvcore::hls`): segments are fetched in parallel and streamed to
  disk, AES-128 segments decrypted (IV from the playlist or the media
  sequence number), byte-range segments and fMP4 init sections supported;
  separate audio renditions are downloaded too. ffmpeg reads the video
  rendition through a pipe and copies it with the audio into an MP4; when
  ffmpeg is missing or fails, dvcore's remuxer does it (MPEG-TS with H.264,
  H.265, AAC or MP3; fMP4; packed AAC audio). Segments already on disk are
  reused after an interruption.

### Audio only

- Options (`audio_options` in `crates/dvcore/src/ytdlp.rs`): **M4A original** (the AAC
  stream copied as is — instant and lossless), **MP3 320** and **MP3 V0**
  encoded from the best source (usually Opus); MP3 sources are copied.
  Sites without separate audio (TikTok, Instagram) use the audio track of
  the smallest video.
- One ffmpeg pass converts/copies, embeds the cover (16:9 thumbnails are
  center-cropped to a square, up to 1000 px) and writes the tags.
- **Metadata** (`crates/dvcore/src/music/`): YouTube Music's track/artist/album when
  present; otherwise the cleaned title ("(Official Video)", "[Lyrics]"…
  removed) split as "Artist - Title". **iTunes and Deezer are queried in
  parallel** and a result is accepted only if the duration matches within
  ±3 s and title/artist are similar; iTunes usually gives the original
  album, Deezer fills the gaps (ISRC). Without a match, the "Artist - Title"
  split is kept only for music links; otherwise the full title and the
  channel are used.

### Managed tools

| Tool | Where it comes from | Kept in |
|---|---|---|
| yt-dlp | `--yt-dlp PATH` / `DOWNVID_YTDLP`, else DownVid's own copy of the [latest release](https://github.com/yt-dlp/yt-dlp/releases/latest) (standalone build), **updated every 3 days** (`yt-dlp -U`; `--no-update` skips it, `downvid update` forces it) | `~/.local/share/downvid/bin` (Windows: `%LOCALAPPDATA%\downvid\bin`) |
| JavaScript runtime | Deno, Node.js ≥ 20 or Bun on the `PATH`, else QuickJS-ng, downloaded on the first YouTube link | same |
| ffmpeg | `--ffmpeg PATH` / `DOWNVID_FFMPEG`, else the `PATH`, else [yt-dlp's FFmpeg build](https://github.com/yt-dlp/FFmpeg-Builds) downloaded on first need (only ffmpeg is kept) | same |

Plain MP4 downloads need neither ffmpeg nor a JavaScript runtime.

### Privacy

DownVid has no server, account, analytics or ads. Everything runs on your
computer; network requests go only to the sites you download from (and
YouTube Music when you search it), to the public iTunes Search and Deezer
APIs (music metadata) and to GitHub (tool downloads and yt-dlp updates).

## Building

Requirements: Rust 1.89 or newer (`rustup` recommended). No C libraries are
needed: TLS is rustls with *ring*.

```bash
cargo build --release              # target/release/downvid
cargo run -- tools                 # run from source
DV_VERSION=1.2.3 cargo build --release   # version shown by --version (CI sets it from the tag)
cargo doc -p dvcore --open         # the engine's API
```

Static Linux binaries, as released:

```bash
sudo apt install musl-tools        # Debian/Ubuntu
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
```

Windows: `cargo build --release` with the MSVC toolchain (Visual Studio
Build Tools).

dvcore for Android (the app's JNI library builds on it):

```bash
rustup target add aarch64-linux-android
NDK=~/Android/Sdk/ndk/<version>/toolchains/llvm/prebuilt/linux-x86_64/bin
CC_aarch64_linux_android=$NDK/aarch64-linux-android24-clang \
  cargo check -p dvcore --target aarch64-linux-android
```

## Testing

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace             # offline: option selection, playlists, tags, page scan,
                                   # downloads and HLS against a local server, the job
                                   # queue, the remuxer (inputs made with ffmpeg), CLI
```

The remuxer's tests make their inputs with ffmpeg and check the results with
ffprobe; without them they pass without checking anything.

Tests that reach the network are ignored by default. The first one is the
project's first test, the YouTube Music song
[`dyVCd0MkCcw`](https://music.youtube.com/watch?v=dyVCd0MkCcw), which must
come out as an M4A with the original AAC stream, tags and a square cover:

```bash
cargo test --release -- --ignored --nocapture
```

Manual checks:

```bash
cargo run --release -- -l https://www.youtube.com/watch?v=aqz-KE-bpKQ
cargo run --release -- -q 360 -o /tmp/dv https://www.youtube.com/watch?v=aqz-KE-bpKQ
cargo run --release -- -o /tmp/dv https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8
cargo run --release -- -l https://open.spotify.com/track/0DiWol3AO6WpXZgp0goxAV
```

Benchmark of the downloaders (a direct file or an HLS playlist, comparable
to the Go core's `dvcli bench`; `--no-ffmpeg` uses the built-in remuxer):

```bash
cargo run --release -p dvcore --example bench -- <url> [runs] [connections] [--no-ffmpeg]
```

## Releases and CI

`.github/workflows/ci.yml`:

- **Every push and pull request**: `cargo fmt --check` (Linux),
  `cargo clippy -D warnings` and `cargo test` for the whole workspace on
  **Linux and Windows** (Linux with ffmpeg, for the remuxer's tests), a
  check of dvcore for Android (aarch64), the
  network tests (they start from a clean machine, so DownVid downloads its
  yt-dlp as on a user's first run; YouTube may ask CI machines for a bot
  check, so they cannot fail the workflow), and release
  builds of every platform, uploaded as workflow artifacts.
- **Tags `v*`** (e.g. `v0.1.0`): builds `downvid-linux-x86_64.tar.gz`,
  `downvid-linux-aarch64.tar.gz` (static musl binaries) and
  `downvid-windows-x86_64.zip` (the same names in every release, so
  `releases/latest/download/<file>` always serves the newest one; the
  version is in each file's label and in `downvid --version`), with
  SHA-256 checksums, and publishes a GitHub Release whose notes are the
  matching section of [`CHANGELOG.md`](CHANGELOG.md) (GitHub's generated
  notes when there is none). Tags with a suffix (`v1.0.0-beta.1`) become
  pre-releases. If the release was created on GitHub's site, the files are
  attached to it and its notes are kept. Then the one-line installers
  install that release on Linux x86_64, Linux ARM64 and Windows and check
  the version.

Release steps: update `version` in `Cargo.toml` and `CHANGELOG.md`, commit,
then either `git tag vX.Y.Z && git push origin vX.Y.Z`, or create a release
on GitHub (*Releases → Draft a new release*) with a new `vX.Y.Z` tag. The
files appear on the release a few minutes later (the Actions tab shows the
progress).

## Project layout

```
src/                 the downvid CLI
  main.rs        CLI, pipeline (extract → options → download → MP4), output
  ui.rs          terminal colors, progress bars and spinners, --help styles
  meter.rs       dvcore's progress counters shown as indicatif bars
  paths.rs       output and cache folders
  tools.rs       managed yt-dlp, JavaScript runtime and ffmpeg
crates/dvcore/       the download engine (library)
  src/engine/    link → options (platforms, URL guard, extractor order)
  src/ytdlp.rs   yt-dlp runner, JSON → options, audio options, error messages
  src/scan.rs    generic page scan and candidate resolution
  src/instagram/ Instagram and Threads
  src/tweet.rs   X (Twitter)
  src/music/     tags via iTunes/Deezer, music-service links, YouTube Music matching, clips
  src/ytmusic.rs YouTube Music search (downvid music -s)
  src/net/       HTTP agent, address guard, probes, retries, parallel ranged downloads
  src/hls/       m3u8 parser, segment downloader, AES-128, MP4 assembly
  src/media/     built-in MP4 remuxer (MP4 boxes, MPEG-TS, codecs) and ffmpeg calls
  src/jobs/      download queue with persistence and change tracking
  src/config.rs  Limits; cancel.rs, progress.rs, process.rs: control
  src/model.rs   the download option shared by every extractor
  src/names.rs   file names valid on Linux and Windows
  examples/bench.rs   downloader benchmark
  testdata/      yt-dlp, Instagram, Threads and X JSON used by the unit tests
tests/
  music_download.rs   end-to-end tests (network ones ignored by default)
install.sh           one-line installer for Linux
install.ps1          one-line installer for Windows (PowerShell)
scripts/changelog_section.sh   prints a CHANGELOG section (release notes)
assets/brand/        logo (shared with the Android app)
```

## Debugging

```bash
DOWNVID_DEBUG=1 downvid <link>
```

prints every yt-dlp and ffmpeg command with yt-dlp's own output.
`downvid tools` shows which yt-dlp, ffmpeg and JavaScript runtime are used.

## Limitations

- Live streams, DRM-protected content (streaming services, SAMPLE-AES HLS)
  and DASH `.mpd` manifests from generic pages cannot be downloaded;
  WebM/OGG files from generic pages are skipped (they cannot be saved as
  MP4 without re-encoding).
- The page scan reads the page's HTML: players that build their stream URL
  only in JavaScript at play time are found only when yt-dlp supports the
  site (the Android app also watches a hidden WebView; a CLI has none).
- Instagram content that Instagram only shows to signed-in users, and
  stories, need `--cookies-from-browser`. Threads and Kwai have no yt-dlp
  extractor and go through the page scan.
- Prebuilt binaries cover Linux x86_64/aarch64 and Windows x86_64; other
  platforms can build from source and use their own yt-dlp/ffmpeg
  (`--yt-dlp`, `--ffmpeg`).

## License and third-party software

DownVid CLI is licensed under the **GNU General Public License v3.0** (see
[`LICENSE`](LICENSE)), like the DownVid app.

| Component | License |
|---|---|
| [yt-dlp](https://github.com/yt-dlp/yt-dlp) (downloaded at run time) | Unlicense |
| [FFmpeg](https://ffmpeg.org) ([yt-dlp's builds](https://github.com/yt-dlp/FFmpeg-Builds), downloaded at run time when missing) | GPL-3.0 (as built) |
| [QuickJS-ng](https://github.com/quickjs-ng/quickjs) (downloaded at run time when no other runtime exists) | MIT |
| [clap](https://github.com/clap-rs/clap), [indicatif](https://github.com/console-rs/indicatif), [serde](https://serde.rs), [regex](https://github.com/rust-lang/regex), [url](https://github.com/servo/rust-url), [dirs](https://github.com/dirs-dev/dirs-rs), [anyhow](https://github.com/dtolnay/anyhow), [unicode-normalization](https://github.com/unicode-rs/unicode-normalization), [RustCrypto aes/cbc](https://github.com/RustCrypto/block-ciphers) | MIT/Apache-2.0 |
| [ureq](https://github.com/algesten/ureq), [rustls](https://github.com/rustls/rustls) | MIT/Apache-2.0, Apache-2.0/ISC/MIT |
| [webpki-roots](https://github.com/rustls/webpki-roots) (Mozilla's root certificates) | CDLA-Permissive-2.0 |
| [*ring*](https://github.com/briansmith/ring) | Apache-2.0 AND ISC |
| [lzma-rs](https://github.com/gendx/lzma-rs), [tar](https://github.com/alexcrichton/tar-rs), [zip](https://github.com/zip-rs/zip2) | MIT, MIT/Apache-2.0, MIT |

The DownVid logo (`assets/brand/`) is part of the DownVid project and
covered by the same license.
