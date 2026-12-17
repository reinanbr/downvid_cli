//! DownVid CLI: downloads videos and music from public links.
//!
//! The pipeline mirrors the Android app: classify the link, extract with
//! yt-dlp (or match a Spotify/Deezer/Apple Music track on YouTube Music, or
//! scan a plain page), build the option list, then download with DownVid's
//! own parallel downloader and let ffmpeg merge/convert.

/// `println!` that ends the program quietly when the reader has gone away
/// (`downvid music -s … --list | head`), like other command-line tools,
/// instead of panicking on the broken pipe.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = writeln!(std::io::stdout(), $($arg)*)
            && e.kind() == std::io::ErrorKind::BrokenPipe
        {
            std::process::exit(0);
        }
    }};
}

mod meter;
mod paths;
mod tools;
mod ui;

use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use dvcore::link::{self, Platform, SharedLink};
use dvcore::media::{self, AudioSpec, Ffmpeg};
use dvcore::model::{
    AudioFormat, AudioQuality, ExtractResult, Kind, MediaOption as DlOption, human_bytes,
    human_duration,
};
use dvcore::music::{self, Meta};
use dvcore::net::{self, DownloadOptions};
use dvcore::ytdlp::{self, Info, YtDlp};
use dvcore::{CancelToken, ErrorCode, hls, names, scan, ytmusic};
use indicatif::ProgressBar;

use crate::meter::Unit;
use crate::tools::ToolOptions;
use crate::ui::{ERR, OUT};

/// The release version (set by CI from the tag), else Cargo's.
const VERSION: &str = match option_env!("DV_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

/// Parallel connections per download unless --connections says otherwise.
const DEFAULT_CONNECTIONS: usize = 8;

const ABOUT: &str = "Downloads videos and music from public links: YouTube, YouTube Music, TikTok, \
X/Twitter, Instagram, Facebook, SoundCloud, pages with MP4/HLS players, and Spotify/Deezer/Apple \
Music tracks (matched to the same recording on YouTube Music).";

const LONG_ABOUT: &str = "Downloads videos and music from public links: YouTube, YouTube Music, \
TikTok, X/Twitter, Instagram, Facebook, SoundCloud, pages with MP4/HLS players, and \
Spotify/Deezer/Apple Music tracks (matched to the same recording on YouTube Music).

Videos are saved as MP4 in ~/Videos/DownVid; music links (YouTube Music, SoundCloud, Spotify, \
Deezer, Apple Music) and other audio are saved in the current folder, tagged with title, artist, \
album, year and a square cover. Unfinished downloads wait in DownVid's cache folder, never next \
to your files. No link? `downvid music -s \"song or artist\"` searches YouTube Music and \
downloads the songs you pick (one, or several such as 1,3,6) into the current folder.

Playlist links (youtube.com/playlist?list=…, also on YouTube Music) download every entry; \
--items picks some of them (1,3,5-8). Entries already saved are skipped, so running the same \
playlist again resumes it. The license stated in a video's description (e.g. Creative Commons \
BY 3.0) is written into the file's copyright tag, with the source link in the comment tag.

Use DownVid only with content that is your own, public, or that you are authorized to download, \
respecting each platform's terms of service and copyright.";

const EXAMPLES: &[&str] = &[
    "downvid https://music.youtube.com/watch?v=dyVCd0MkCcw",
    "downvid -q 720 https://www.youtube.com/watch?v=aqz-KE-bpKQ",
    "downvid -a --audio-format mp3 https://youtu.be/aqz-KE-bpKQ",
    "downvid -l https://x.com/user/status/123",
    "downvid --audio-format mp3 https://www.youtube.com/playlist?list=...",
    "downvid --audio-format mp3 --items 1,3,5-8 https://www.youtube.com/playlist?list=...",
    "downvid --playlist https://www.youtube.com/watch?v=...&list=...",
    "downvid music -s \"bank account instrumental\"",
];

#[derive(Parser, Debug, Clone)]
#[command(
    name = "downvid",
    version = VERSION,
    about = ABOUT,
    long_about = LONG_ABOUT,
    after_help = ui::help_examples(EXAMPLES),
    styles = ui::help_styles()
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,

    /// Links to download (any text containing a link works).
    #[arg(value_name = "URL")]
    urls: Vec<String>,

    /// Read links from a file, one per line ("-" reads standard input).
    #[arg(short = 'i', long, value_name = "FILE")]
    input: Option<PathBuf>,

    /// Audio only (the default for music links).
    #[arg(short, long, conflicts_with = "video")]
    audio: bool,

    /// Video, also for music links.
    #[arg(long)]
    video: bool,

    /// Audio format (implies --audio).
    #[arg(long, value_enum, value_name = "FORMAT", conflicts_with = "video")]
    audio_format: Option<AudioChoice>,

    /// Video quality: best, worst, or a maximum height such as 1080 or 720.
    #[arg(short, long, default_value = "best", value_name = "QUALITY")]
    quality: String,

    /// Pick option N from the list shown by --list.
    #[arg(short, long, value_name = "N")]
    pick: Option<usize>,

    /// List the available options and exit.
    #[arg(short, long)]
    list: bool,

    /// Folder for the files (default: ~/Videos/DownVid for videos, the
    /// current folder for music).
    #[arg(short = 'o', long, value_name = "DIR")]
    output_dir: Option<PathBuf>,

    /// Exact output file (one link only).
    #[arg(short = 'O', long, value_name = "FILE")]
    output: Option<PathBuf>,

    /// Download every entry of a playlist/album/channel link (links to a
    /// playlist page, such as youtube.com/playlist?list=…, do it without
    /// this flag).
    #[arg(long)]
    playlist: bool,

    /// Only these entries of a playlist: one number, or several such as
    /// 1,3,6 (ranges too: 2-5). Implies --playlist.
    #[arg(long, value_name = "N")]
    items: Option<String>,

    /// Set while downloading the entries of a playlist: an entry whose file
    /// already exists is skipped instead of saved again as "Name (2)".
    #[arg(skip)]
    in_playlist: bool,

    /// Parallel connections per download (1–16).
    #[arg(short, long, global = true, default_value_t = DEFAULT_CONNECTIONS, value_name = "N",
          value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=16))]
    connections: usize,

    /// Use the cookies of a browser you are signed in with (passed to
    /// yt-dlp), for content that needs login: chrome, firefox, edge, brave…
    #[arg(long, global = true, value_name = "BROWSER")]
    cookies_from_browser: Option<String>,

    /// Netscape cookies file (passed to yt-dlp).
    #[arg(long, global = true, value_name = "FILE")]
    cookies: Option<PathBuf>,

    /// yt-dlp to use instead of DownVid's managed copy.
    #[arg(long = "yt-dlp", global = true, value_name = "PATH")]
    ytdlp: Option<PathBuf>,

    /// ffmpeg to use.
    #[arg(long, global = true, value_name = "PATH")]
    ffmpeg: Option<PathBuf>,

    /// Do not check for yt-dlp updates (normally every 3 days).
    #[arg(long, global = true)]
    no_update: bool,

    /// No progress output.
    #[arg(long, global = true)]
    quiet: bool,

    /// Colors: auto (only on a terminal, and not with NO_COLOR set),
    /// always or never.
    #[arg(long, global = true, value_enum, default_value_t, value_name = "WHEN")]
    color: ui::ColorWhen,
}

#[derive(Subcommand, Debug, Clone)]
enum Cmd {
    /// Search YouTube Music and download the songs you pick into the current folder.
    Music(MusicArgs),
    /// Show the tools DownVid uses (yt-dlp, ffmpeg, JavaScript runtime) and its folders.
    Tools,
    /// Update DownVid's yt-dlp now (installs it if missing).
    Update,
}

const MUSIC_EXAMPLES: &[&str] = &[
    "downvid music -s \"bank account instrumental\"",
    "downvid music -s b lou bank account -n 5 --list",
    "downvid music -s \"bank account instrumental\" --pick 1 --audio-format mp3",
    "downvid music -s \"b lou\" --pick 1,3,6",
];

#[derive(Args, Debug, Clone)]
#[command(after_help = ui::help_examples(MUSIC_EXAMPLES))]
struct MusicArgs {
    /// What to look for: song, artist, or both (quotes are optional).
    #[arg(short, long, required = true, num_args = 1.., value_name = "QUERY")]
    search: Vec<String>,

    /// How many songs to list (1–100).
    #[arg(short = 'n', long, default_value_t = 20, value_name = "N",
          value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=100))]
    limit: usize,

    /// Download these songs of the list without asking: one number, or
    /// several such as 1,3,6 (ranges too: 2-5).
    #[arg(short, long, num_args = 1.., value_name = "N", conflicts_with = "list")]
    pick: Vec<String>,

    /// Only list the songs.
    #[arg(short, long)]
    list: bool,

    /// Audio format.
    #[arg(long, value_enum, value_name = "FORMAT", conflicts_with = "video")]
    audio_format: Option<AudioChoice>,

    /// Save the song's video instead of the audio.
    #[arg(long)]
    video: bool,

    /// Folder for the files (default: the current folder).
    #[arg(short = 'o', long, value_name = "DIR")]
    output_dir: Option<PathBuf>,

    /// Exact output file (one song only).
    #[arg(short = 'O', long, value_name = "FILE")]
    output: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
enum AudioChoice {
    /// The original AAC stream when available (lossless, fastest).
    M4a,
    /// MP3 320 kbps.
    Mp3,
    /// MP3 V0 (~245 kbps VBR, smaller).
    Mp3V0,
}

fn main() -> ExitCode {
    // --color is read first so that clap's help and errors follow it too.
    let color = ui::color_from_args(std::env::args_os());
    ui::init(color);
    let command = || Cli::command().color(color.into());
    let cli = Cli::from_arg_matches(&command().get_matches())
        .unwrap_or_else(|e| e.format(&mut command()).exit());
    let opts = ToolOptions {
        ytdlp: cli.ytdlp.clone(),
        ffmpeg: cli.ffmpeg.clone(),
        cookies_from_browser: cli.cookies_from_browser.clone(),
        cookies: cli.cookies.clone(),
        no_update: cli.no_update,
        quiet: cli.quiet,
    };
    if !matches!(cli.command, Some(Cmd::Tools | Cmd::Update)) {
        paths::prune_parts();
    }
    let result = match &cli.command {
        Some(Cmd::Music(m)) => music_search(&cli, m, &opts),
        Some(Cmd::Tools) => show_tools(&opts).map(|_| ExitCode::SUCCESS),
        Some(Cmd::Update) => update(&opts).map(|_| ExitCode::SUCCESS),
        None => run(&cli, &opts),
    };
    result.unwrap_or_else(|e| {
        ui::error(format_args!("{e:#}"));
        ExitCode::FAILURE
    })
}

fn managed_ytdlp() -> PathBuf {
    tools::data_dir()
        .join("bin")
        .join(format!("yt-dlp{}", std::env::consts::EXE_SUFFIX))
}

/// One `downvid tools` line: the name, the value in bold (in yellow when
/// `ok` is false: missing) and its details, dimmed, in parentheses.
fn tool_line(name: &str, value: &str, details: Option<&str>, ok: bool) {
    let value = if ok {
        OUT.bold(value).to_string()
    } else {
        OUT.warn(value).to_string()
    };
    let details = details
        .map(|d| OUT.dim(format!(" ({d})")).to_string())
        .unwrap_or_default();
    out!("{} {value}{details}", OUT.label(format!("{name:<11}")));
}

fn show_tools(opts: &ToolOptions) -> Result<()> {
    tool_line("downvid", VERSION, None, true);
    let yt = opts
        .ytdlp
        .clone()
        .or_else(|| std::env::var_os("DOWNVID_YTDLP").map(PathBuf::from))
        .unwrap_or_else(managed_ytdlp);
    match tools::version_of(&yt) {
        Some(v) => tool_line("yt-dlp", &v, Some(&yt.display().to_string()), true),
        None => tool_line(
            "yt-dlp",
            "not installed yet",
            Some("downloaded on the first link"),
            false,
        ),
    }
    match tools::find_ffmpeg(opts) {
        Some(p) => {
            let v = Ffmpeg::new(p.clone()).version().unwrap_or_default();
            let v = v
                .trim_start_matches("ffmpeg version ")
                .split(' ')
                .next()
                .unwrap_or("?")
                .to_string();
            tool_line("ffmpeg", &v, Some(&p.display().to_string()), true);
        }
        None => tool_line(
            "ffmpeg",
            "not found",
            Some("downloaded on first need"),
            false,
        ),
    }
    // "deno (path)", or "none yet (why)": the runtime names have no " (".
    let js = tools::js_runtime_status();
    let (rt, details) = match js.split_once(" (") {
        Some((rt, d)) => (rt, Some(d.strip_suffix(')').unwrap_or(d))),
        None => (js.as_str(), None),
    };
    tool_line("JavaScript", rt, details, !rt.starts_with("none"));
    let folder = |name: &str, p: PathBuf| tool_line(name, &p.display().to_string(), None, true);
    folder("videos", paths::video_dir());
    tool_line("music", "the current folder", None, true);
    folder("unfinished", paths::parts_root());
    folder("data", tools::data_dir());
    Ok(())
}

fn update(opts: &ToolOptions) -> Result<()> {
    if opts.ytdlp.is_some() || std::env::var_os("DOWNVID_YTDLP").is_some() {
        bail!("a pinned yt-dlp (--yt-dlp/DOWNVID_YTDLP) is not updated by DownVid");
    }
    let managed = managed_ytdlp();
    let _lock = tools::install_lock()?; // not while another DownVid installs it
    if managed.is_file() {
        let out = tools::update_ytdlp(&managed, opts.quiet)?;
        if !out.is_empty() {
            out!("{out}");
        }
    } else {
        tools::install_ytdlp(opts.quiet)?;
    }
    out!(
        "{} yt-dlp {}",
        OUT.ok("✓"),
        OUT.bold(tools::version_of(&managed).unwrap_or_else(|| "?".into()))
    );
    Ok(())
}

/// `downvid music -s QUERY`: lists songs from YouTube Music, asks which ones
/// (or takes --pick) and downloads each like a YouTube Music link, into the
/// current folder unless -o/-O say otherwise: audio with tags and cover by
/// default.
fn music_search(cli: &Cli, m: &MusicArgs, opts: &ToolOptions) -> Result<ExitCode> {
    let query = ytmusic::check_query(&m.search.join(" "))?;
    let sp = ui::spinner(
        format!("Searching YouTube Music for \"{query}\"…"),
        cli.quiet,
    );
    let tracks = ytmusic::search(&query, m.limit);
    sp.finish_and_clear();
    let tracks = tracks.context("YouTube Music search failed")?;
    if tracks.is_empty() {
        bail!("No songs found on YouTube Music for \"{query}\".");
    }
    print_tracks(&query, &tracks);
    if m.list {
        return Ok(ExitCode::SUCCESS);
    }
    let picks = if m.pick.is_empty() {
        match ask_selection(tracks.len())? {
            Some(p) => p,
            None => {
                eprintln!("{}", ERR.dim("Nothing downloaded."));
                return Ok(ExitCode::SUCCESS);
            }
        }
    } else {
        parse_selection(&m.pick.join(" "), tracks.len())
            .map_err(|e| anyhow!("--pick: {e} (the list has {} songs)", tracks.len()))?
    };
    if picks.len() > 1 && m.output.is_some() {
        bail!("--output takes one song; use --output-dir for several");
    }
    // The rest is the normal download of a YouTube Music link, saved in the
    // folder the command runs from.
    let mut dl = cli.clone();
    dl.command = None;
    dl.urls.clear();
    dl.input = None;
    dl.audio = !m.video;
    dl.video = m.video;
    dl.audio_format = m.audio_format;
    dl.output_dir = Some(match &m.output_dir {
        Some(d) => d.clone(),
        None => std::env::current_dir().context("reading the current folder")?,
    });
    dl.output = m.output.clone();
    dl.pick = None;
    dl.list = false;
    dl.playlist = false;
    dl.items = None;

    let total = picks.len();
    let mut failed = 0;
    for (i, &n) in picks.iter().enumerate() {
        let track = &tracks[n - 1];
        if total > 1 && !cli.quiet {
            batch_item(i, total, &format!("{n}. {}", track.title));
        }
        let res = link::parse(&track.url())
            .ok_or_else(|| anyhow!("invalid track link"))
            .and_then(|l| process(&dl, opts, &l).map(|_| ()));
        if let Err(e) = res {
            failed += 1;
            ui::error(format_args!("{e:#}"));
        }
    }
    if total > 1 {
        batch_summary(total, failed, "song", cli.quiet);
    }
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `[2/5] …`: the start of one item of several, after a blank line that
/// keeps each item's lines together.
fn batch_item(i: usize, total: usize, what: &str) {
    if i > 0 {
        eprintln!();
    }
    eprintln!(
        "{} {}",
        ERR.accent(format!("[{}/{total}]", i + 1)),
        ERR.dim(what)
    );
}

/// The end of several downloads: all saved, or how many failed.
fn batch_summary(total: usize, failed: usize, what: &str, quiet: bool) {
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    if failed > 0 {
        eprintln!();
        eprintln!(
            "{}",
            ERR.error(format!("✗ {failed} of {total} {what}s failed"))
        );
    } else if !quiet {
        eprintln!();
        eprintln!(
            "{} {}",
            ERR.ok("✓"),
            ERR.bold(format!("{total} {what}{} saved", plural(total)))
        );
    }
}

/// The numbered list, on standard output:
///
/// ```text
///   12. Bank Account (Instrumental)
///       B Lou · 2:22 · 2017 · Bank Account (single) · 18M plays
/// ```
///
/// The title stands out, the artist follows, the rest is dimmed.
fn print_tracks(query: &str, tracks: &[ytmusic::Track]) {
    let n = tracks.len();
    let plural = if n == 1 { "" } else { "s" };
    out!(
        "{} found on YouTube Music for {}:\n",
        OUT.bold(format!("{n} song{plural}")),
        OUT.label(format!("\"{query}\""))
    );
    let w = n.to_string().len();
    for (i, t) in tracks.iter().enumerate() {
        out!(
            "  {} {}",
            OUT.accent(format!("{:>w$}.", i + 1)),
            OUT.bold(&t.title)
        );
        out!("  {:w$}  {}", "", track_details(t));
    }
    out!();
}

/// Artist · duration · year · album (type) · plays · explicit.
fn track_details(t: &ytmusic::Track) -> String {
    let mut info = vec![if t.artists.is_empty() {
        OUT.dim("Unknown artist").to_string()
    } else {
        t.artist()
    }];
    let mut dim = |s: String| info.push(OUT.dim(s).to_string());
    if t.duration > 0.0 {
        dim(human_duration(t.duration));
    }
    if !t.year.is_empty() {
        dim(t.year.clone());
    }
    if !t.album.is_empty() {
        dim(if t.release.is_empty() {
            t.album.clone()
        } else {
            // "Album" → album, but "EP" stays EP.
            let kind = if t.release.chars().all(|c| c.is_uppercase()) {
                t.release.clone()
            } else {
                t.release.to_lowercase()
            };
            format!("{} ({kind})", t.album)
        });
    }
    if !t.plays.is_empty() {
        dim(t.plays.clone());
    }
    if t.explicit {
        info.push(OUT.warn("explicit").to_string());
    }
    OUT.join(info)
}

/// Asks for the songs to download, one number or several (`1, 3, 6`); None
/// when the user cancels (Enter, q, end of input). Also reads a piped
/// answer: `echo 1,3 | downvid music -s …`.
fn ask_selection(max: usize) -> Result<Option<Vec<usize>>> {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    loop {
        eprint!(
            "{} {} {} ",
            ERR.accent("?"),
            ERR.bold("Download which songs?"),
            ERR.dim(format!("[1-{max}, several as 1,3,6; Enter to cancel]:"))
        );
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            if interactive {
                eprintln!();
            }
            return Ok(None);
        }
        let answer = line.trim();
        if !interactive {
            eprintln!("{answer}");
        }
        if answer.is_empty() || answer.eq_ignore_ascii_case("q") {
            return Ok(None);
        }
        match parse_selection(answer, max) {
            Ok(p) => return Ok(Some(p)),
            Err(e) if interactive => eprintln!(
                "{} {}",
                ERR.warn(format!("{e}.")),
                ERR.dim(format!(
                    "Type numbers from 1 to {max}, such as 1,3,6 or 2-5."
                ))
            ),
            Err(e) => bail!("{e}"),
        }
    }
}

/// Song numbers from a list such as `3`, `1,3,6`, `1, 3, 6`, `1 3 6` or with
/// ranges (`2-5`), each from 1 to `max`. In the order given, each song once.
fn parse_selection(text: &str, max: usize) -> Result<Vec<usize>, String> {
    // "2 - 5" is the range 2-5, not three items.
    let text = text.split('-').map(str::trim).collect::<Vec<_>>().join("-");
    let mut picks = Vec::new();
    for item in text
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter(|s| !s.is_empty())
    {
        let bad = || format!("\"{item}\" is not a number from 1 to {max}");
        let num = |s: &str| match s.trim_start_matches('#').parse::<usize>() {
            Ok(n) if (1..=max).contains(&n) => Ok(n),
            _ => Err(bad()),
        };
        let (a, b) = match item.split_once('-') {
            Some((a, b)) => (num(a)?, num(b)?),
            None => (num(item)?, num(item)?),
        };
        for n in a.min(b)..=a.max(b) {
            if !picks.contains(&n) {
                picks.push(n);
            }
        }
    }
    if picks.is_empty() {
        return Err("no song number given".into());
    }
    Ok(picks)
}

fn run(cli: &Cli, opts: &ToolOptions) -> Result<ExitCode> {
    let mut inputs = cli.urls.clone();
    if let Some(f) = &cli.input {
        let lines: Vec<String> = if f.as_os_str() == "-" {
            std::io::stdin().lock().lines().collect::<Result<_, _>>()?
        } else {
            fs::read_to_string(f)
                .with_context(|| format!("reading {}", f.display()))?
                .lines()
                .map(String::from)
                .collect()
        };
        inputs.extend(
            lines
                .into_iter()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && !l.starts_with('#')),
        );
    }
    if inputs.is_empty() {
        bail!("no link given (try: downvid --help)");
    }
    if cli.output.is_some() && (inputs.len() > 1 || cli.playlist || cli.items.is_some()) {
        bail!("--output takes one link; use --output-dir for several");
    }

    let mut failed = 0;
    for (i, text) in inputs.iter().enumerate() {
        if inputs.len() > 1 && !cli.quiet {
            batch_item(i, inputs.len(), text);
        }
        let res = link::parse(text)
            .ok_or_else(|| anyhow!("no link found in \"{text}\""))
            .and_then(|l| {
                let whole = cli.playlist || cli.items.is_some() || l.is_playlist_page();
                if whole && !l.is_music_service() {
                    run_playlist(cli, opts, &l)
                } else {
                    process(cli, opts, &l).map(|_| ())
                }
            });
        if let Err(e) = res {
            failed += 1;
            ui::error(format_args!("{e:#}"));
        }
    }
    if inputs.len() > 1 {
        batch_summary(inputs.len(), failed, "link", cli.quiet);
    }
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Lists a playlist's entries (flat, fast) and downloads each one (or the
/// ones --items picks), skipping entries whose file is already there.
fn run_playlist(cli: &Cli, opts: &ToolOptions, l: &SharedLink) -> Result<()> {
    if cli.output.is_some() {
        bail!("--output takes one file; use --output-dir for a playlist");
    }
    let yt = tools::ytdlp(opts, needs_js(l))?;
    let sp = ui::spinner(
        format!("Reading the playlist ({})…", l.source_label()),
        cli.quiet,
    );
    let json = yt.json(
        &l.url,
        &["--flat-playlist", "--yes-playlist"],
        &l.source_label(),
        &CancelToken::none(),
    );
    sp.finish_and_clear();
    let json = json.map_err(|e| friendly(e, l))?;
    let v: serde_json::Value = serde_json::from_slice(&json)?;
    let entries: Vec<String> = v["entries"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    e["url"].as_str().map(String::from).or_else(|| {
                        e["id"]
                            .as_str()
                            .map(|id| format!("https://www.youtube.com/watch?v={id}"))
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if entries.is_empty() {
        if cli.items.is_some() || l.is_playlist_page() {
            bail!("No entries found in this playlist.");
        }
        return process(cli, opts, l).map(|_| ());
    }
    let picks: Vec<usize> = match &cli.items {
        Some(t) => parse_selection(t, entries.len()).map_err(|e| anyhow!("--items: {e}"))?,
        None => (1..=entries.len()).collect(),
    };
    let title = v["title"].as_str().unwrap_or("Playlist");
    if !cli.quiet {
        let count = if picks.len() == entries.len() {
            format!("· {} entries", entries.len())
        } else {
            format!("· {} of {} entries", picks.len(), entries.len())
        };
        eprintln!(
            "{} {} {}\n",
            ERR.accent("≡"),
            ERR.bold(title),
            ERR.dim(count)
        );
    }
    let mut each = cli.clone();
    each.in_playlist = true;
    let (mut failed, mut skipped) = (0, 0);
    for (i, &n) in picks.iter().enumerate() {
        let u = &entries[n - 1];
        if !cli.quiet {
            batch_item(i, picks.len(), &format!("{n}. {u}"));
        }
        let Some(el) = link::parse(u) else { continue };
        match process(&each, opts, &el) {
            Ok(true) => {}
            Ok(false) => skipped += 1,
            Err(e) => {
                failed += 1;
                ui::error(format_args!("{e:#}"));
            }
        }
    }
    let total = picks.len();
    let skipped_note = if skipped > 0 {
        format!(" ({skipped} already there)")
    } else {
        String::new()
    };
    if failed > 0 {
        eprintln!();
        bail!("{failed} of {total} playlist entries failed{skipped_note}");
    }
    if !cli.quiet {
        eprintln!(
            "\n{} {}",
            ERR.ok("✓"),
            ERR.bold(format!(
                "{} playlist {} saved{skipped_note}",
                total - skipped,
                if total - skipped == 1 {
                    "entry"
                } else {
                    "entries"
                }
            ))
        );
    }
    Ok(())
}

fn needs_js(l: &SharedLink) -> bool {
    l.platform == Platform::YouTube || l.is_music_service()
}

/// An extraction error as the CLI shows it: yt-dlp's friendly message,
/// plus the flag that helps when the site wants a login.
fn friendly(e: dvcore::Error, _l: &SharedLink) -> anyhow::Error {
    let msg = e.to_string();
    if e.code() == ErrorCode::LoginRequired && !msg.contains("--cookies") {
        let msg = msg.trim_end_matches('.');
        return anyhow!("{msg} (--cookies-from-browser).");
    }
    e.into()
}

/// yt-dlp's JSON for a link, with the CLI's error messages.
fn ytdlp_json(yt: &YtDlp, url: &str, extra: &[&str], l: &SharedLink) -> dvcore::Result<Vec<u8>> {
    yt.json(url, extra, &l.source_label(), &CancelToken::none())
}

fn is_unsupported(e: &dvcore::Error) -> bool {
    matches!(
        e.root(),
        dvcore::Error::Extract {
            unsupported: true,
            ..
        }
    )
}

/// Where the options came from.
enum Source {
    Ytdlp {
        info: Box<Info>,
        link_meta: Option<Meta>,
    },
    Scan(ExtractResult),
}

fn extract(cli: &Cli, opts: &ToolOptions, l: &SharedLink) -> Result<Source> {
    let yt = tools::ytdlp(opts, needs_js(l))?;
    if l.is_music_service() {
        return music_link(cli, &yt, l);
    }
    let sp = ui::spinner(
        format!("Reading the link ({})…", l.source_label()),
        cli.quiet,
    );
    let first = ["--playlist-items", "1"];
    // Plain pages: yt-dlp (thousands of extractors and embedded players)
    // and DownVid's own scan run in parallel.
    let (yt_res, scan_res) = if l.platform == Platform::Generic {
        std::thread::scope(|s| {
            let scan = s.spawn(|| scan::probe(&l.url, &CancelToken::none()));
            let y = ytdlp_json(&yt, &l.url, &first, l);
            (
                y,
                Some(
                    scan.join()
                        .unwrap_or_else(|_| Err(dvcore::Error::Other("page scan failed".into()))),
                ),
            )
        })
    } else {
        (ytdlp_json(&yt, &l.url, &first, l), None)
    };
    let yt_res = yt_res.and_then(|j| ytdlp::parse(&j));
    let result = match (yt_res, scan_res) {
        (Ok(info), _) if !info.formats.is_empty() || !info.direct_url.is_empty() => {
            Ok(Source::Ytdlp {
                info: Box::new(info),
                link_meta: None,
            })
        }
        (_, Some(Ok(sc))) if !sc.options.is_empty() => Ok(Source::Scan(sc)),
        (Err(e), None) if is_unsupported(&e) => {
            // The site has an extractor but it found nothing: try the page.
            match scan::probe(&l.url, &CancelToken::none()) {
                Ok(sc) if !sc.options.is_empty() => Ok(Source::Scan(sc)),
                _ => Err(friendly(e, l)),
            }
        }
        (Err(e), _) => Err(friendly(e, l)),
        (Ok(_), _) => Err(anyhow!("No video found at this link.")),
    };
    sp.finish_and_clear();
    result
}

/// Spotify/Deezer/Apple Music: read the track, search YouTube Music and take
/// the first candidate whose duration matches (±5 s).
fn music_link(cli: &Cli, yt: &YtDlp, l: &SharedLink) -> Result<Source> {
    let sp = ui::spinner(
        format!("Reading the track on {}…", l.platform.label()),
        cli.quiet,
    );
    let meta = music::from_link(&l.url);
    sp.finish_and_clear();
    let meta = meta?;
    if !cli.quiet {
        eprintln!(
            "{} {} {}",
            ERR.accent("♪"),
            ERR.bold(meta.file_name()),
            ERR.dim(format!(
                "({}, {})",
                l.platform.label(),
                human_duration(meta.duration)
            ))
        );
    }
    let sp = ui::spinner(
        "Looking for the same track on YouTube Music…".into(),
        cli.quiet,
    );
    let res = (|| -> Result<Source> {
        let search = ytdlp_json(
            yt,
            &music::search_url(&meta),
            &[
                "--flat-playlist",
                "--yes-playlist",
                "--playlist-items",
                "1-10",
            ],
            l,
        )
        .map_err(|e| friendly(e, l).context("YouTube Music search failed"))?;
        let cands = music::candidates(&search, &meta, 4)?;
        sp.set_message(format!("Checking {} versions found…", cands.len()));
        // Extracted in parallel: each candidate costs one yt-dlp run.
        let infos: Vec<Info> = std::thread::scope(|s| {
            let hs: Vec<_> = cands
                .iter()
                .map(|c| {
                    s.spawn(move || {
                        ytdlp_json(yt, c, &[], l)
                            .and_then(|j| ytdlp::parse(&j))
                            .ok()
                    })
                })
                .collect();
            hs.into_iter()
                .filter_map(|h| h.join().ok().flatten())
                .collect()
        });
        let found: Vec<(String, f64)> = infos
            .iter()
            .map(|i| {
                let b = ytdlp::music_basic(i, true);
                let artist = if b.artist.is_empty() {
                    b.uploader.trim_end_matches(" - Topic").to_string()
                } else {
                    b.artist
                };
                (artist, i.duration)
            })
            .collect();
        match music::pick_recording(&meta, &found) {
            Some(i) => Ok(Source::Ytdlp {
                info: Box::new(infos[i].clone()),
                link_meta: Some(meta.clone()),
            }),
            None => bail!("Could not find this track (same duration) on YouTube Music."),
        }
    })();
    sp.finish_and_clear();
    res
}

/// Downloads one link. Ok(false): a playlist entry whose file was already
/// there (nothing downloaded).
fn process(cli: &Cli, opts: &ToolOptions, l: &SharedLink) -> Result<bool> {
    let audio = cli.audio || cli.audio_format.is_some() || (l.prefers_audio() && !cli.video);
    let source = extract(cli, opts, l)?;

    let (title, options) = match &source {
        Source::Ytdlp { info, .. } => {
            let o = if audio {
                ytdlp::audio_options(info)
            } else {
                ytdlp::video_options(info)?
            };
            (info.title.clone(), o)
        }
        Source::Scan(sc) => {
            let o = if audio {
                // ffmpeg takes the audio track of the smallest video.
                let src = sc
                    .options
                    .iter()
                    .min_by_key(|o| (o.height, o.size))
                    .unwrap();
                ytdlp::audio_from_source(
                    &src.url,
                    src.kind == Kind::Hls,
                    src.headers.clone(),
                    src.duration,
                )
            } else {
                // The CLI shows "720p · 1.5 Mbps", without the web's "HLS ".
                let mut o = sc.options.clone();
                for x in &mut o {
                    if let Some(l) = x.label.strip_prefix("HLS ") {
                        x.label = l.to_string();
                    }
                }
                o
            };
            (
                if sc.title.is_empty() {
                    l.host.clone()
                } else {
                    sc.title.clone()
                },
                o,
            )
        }
    };
    if options.is_empty() {
        bail!(
            "No {} found at this link.",
            if audio { "audio" } else { "video" }
        );
    }

    if cli.list {
        out!("{}", OUT.bold(&title));
        for (i, o) in options.iter().enumerate() {
            // Padded before painting: the colors take no room on screen.
            out!(
                "  {} {:<34} {} {}",
                OUT.accent(format!("[{:>2}]", i + 1)),
                o.label,
                OUT.dim(format!("{:<6}", o.kind.name())),
                size_cell(o, 10)
            );
        }
        return Ok(true);
    }

    let opt = choose(&options, cli, audio)?;

    // Tags for audio: the catalogs (iTunes/Deezer) are asked before the
    // download starts.
    let meta = if opt.kind == Kind::Audio {
        let sp = ui::spinner("Finding the song's metadata…".into(), cli.quiet);
        let m = match &source {
            Source::Ytdlp { info, link_meta } => music::resolve(
                &ytdlp::music_basic(info, l.prefers_audio()),
                link_meta.as_ref(),
            ),
            Source::Scan(sc) => music::resolve(
                &music::Basic {
                    title: title.clone(),
                    uploader: l.host.clone(),
                    thumbnail: sc.thumbnail.clone(),
                    ..Default::default()
                },
                None,
            ),
        };
        sp.finish_and_clear();
        Some(m)
    } else {
        None
    };

    // ffmpeg is located (or downloaded) before the long download starts.
    let ff = match opt.kind {
        Kind::Mp4 => None,
        _ => Some(tools::ffmpeg(opts)?),
    };

    let out = match &cli.output {
        Some(p) => p.clone(),
        None => {
            let dir = match &cli.output_dir {
                Some(d) => d.clone(),
                // Music goes where the command runs, videos to ~/Videos/DownVid.
                None if audio => std::env::current_dir().context("reading the current folder")?,
                None => paths::video_dir(),
            };
            fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            let name = match &meta {
                Some(m) => names::sanitize(&m.file_name()),
                None => names::sanitize(&title),
            };
            // A playlist run again resumes: the entries saved before stay.
            let same = dir.join(format!("{name}.{}", opt.ext()));
            if cli.in_playlist && same.exists() {
                if !cli.quiet {
                    eprintln!(
                        "{} {}",
                        ERR.dim("• Already saved:"),
                        ERR.bold(same.display())
                    );
                }
                return Ok(false);
            }
            names::unique_path(&dir, &name, opt.ext())
        }
    };
    if let Some(d) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(d)?;
    }

    if !cli.quiet {
        print_header(l, &opt, &title, meta.as_ref());
    }

    // Intermediate files live in the cache, not next to the output.
    let parts = paths::parts_dir(&out);
    match (opt.kind, &ff) {
        (Kind::Mp4, _) => {
            let pb = ui::bytes_bar(cli.quiet);
            let file = parts.join("file");
            meter::track(&pb, Unit::Bytes, &|_| {}, |p| {
                fetch(&opt, &opt.url, &file, cli.connections, false, p)
            })?;
            pb.finish_and_clear();
            finish_into(&file, &out)?;
        }
        (Kind::Merge, Some(ff)) => run_merge(cli, &opt, ff, &parts, &out)?,
        (Kind::Hls, Some(ff)) => run_hls(cli, &opt, ff, &parts, &out)?,
        (Kind::Audio, Some(ff)) => run_audio(cli, &opt, ff, meta.as_ref().unwrap(), &parts, &out)?,
        _ => unreachable!("ffmpeg is resolved for every kind but mp4"),
    }
    let _ = fs::remove_dir_all(&parts);

    let size = fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    if !std::io::stdout().is_terminal() {
        // Piped: the path alone, for scripts.
        out!("{}", out.display());
    }
    if !cli.quiet {
        eprintln!(
            "{} {} {}",
            ERR.ok("✓ Saved"),
            ERR.bold(out.display()),
            ERR.dim(format!("({})", human_bytes(size)))
        );
    }
    Ok(true)
}

/// An option's size, right-aligned in `w` columns: exact sizes plain,
/// estimates (`~`) and unknown sizes (`?`) dimmed.
fn size_cell(o: &DlOption, w: usize) -> String {
    let s = format!("{:>w$}", o.size_label());
    if o.size_exact {
        s
    } else {
        OUT.dim(s).to_string()
    }
}

/// What is about to be downloaded, on standard error:
///
/// ```text
/// ▶ B Lou - Bank Account (Instrumental)
///   YouTube Music · 2:21 · M4A · AAC 130 kbps · original · 2.3 MB
///   Bank Account (Instrumental) - Single · 2017 · track 1 (tags: itunes)
/// ```
///
/// The name stands out; the source leads the details; the tags, written
/// into the file, are dimmed.
fn print_header(l: &SharedLink, opt: &DlOption, title: &str, meta: Option<&Meta>) {
    let shown = meta
        .map(|m| m.file_name())
        .unwrap_or_else(|| title.to_string());
    eprintln!("{} {}", ERR.accent("▶"), ERR.bold(shown));
    let mut line = vec![ERR.label(l.source_label()).to_string()];
    if opt.duration > 0.0 {
        line.push(human_duration(opt.duration));
    }
    line.push(opt.label.clone());
    line.push(if opt.size_exact {
        opt.size_label()
    } else {
        ERR.dim(opt.size_label()).to_string()
    });
    eprintln!("  {}", ERR.join(line));
    if let Some(m) = meta {
        let mut tags = Vec::new();
        if !m.album.is_empty() {
            tags.push(m.album.clone());
        }
        if !m.year.is_empty() {
            tags.push(m.year.clone());
        }
        if m.track > 0 {
            tags.push(format!("track {}", m.track));
        }
        if !tags.is_empty() {
            eprintln!(
                "  {}",
                ERR.dim(format!("{} (tags: {})", tags.join(" · "), m.source))
            );
        }
        if !m.license.is_empty() {
            eprintln!("  {}", ERR.dim(format!("License: {}", m.license)));
        }
    }
}

/// The option the flags ask for: --pick N, the audio format, or the video
/// quality (best, worst, or the best at or below a height).
fn choose(options: &[DlOption], cli: &Cli, audio: bool) -> Result<DlOption> {
    if let Some(n) = cli.pick {
        return options.get(n.wrapping_sub(1)).cloned().ok_or_else(|| {
            anyhow!(
                "--pick {n}: there are {} options (see --list)",
                options.len()
            )
        });
    }
    if audio {
        let want = cli.audio_format.unwrap_or(AudioChoice::M4a);
        let mp3_copy = |o: &DlOption| {
            o.audio_format == Some(AudioFormat::Mp3) && o.audio_quality == Some(AudioQuality::Copy)
        };
        let found = options.iter().find(|o| match want {
            AudioChoice::M4a => o.audio_format == Some(AudioFormat::M4a),
            AudioChoice::Mp3 => o.audio_quality == Some(AudioQuality::Mp3_320) || mp3_copy(o),
            AudioChoice::Mp3V0 => o.audio_quality == Some(AudioQuality::Mp3V0) || mp3_copy(o),
        });
        return Ok(found.unwrap_or(&options[0]).clone());
    }
    pick_quality(options, &cli.quality)
}

fn pick_quality(options: &[DlOption], quality: &str) -> Result<DlOption> {
    let q = quality.trim().to_lowercase();
    let q = q.trim_end_matches('p');
    Ok(match q {
        "best" | "" => options[0].clone(),
        "worst" => options[options.len() - 1].clone(),
        h => {
            let max: u32 = h
                .parse()
                .map_err(|_| anyhow!("--quality: use best, worst or a height such as 720"))?;
            options
                .iter()
                .find(|o| o.height > 0 && o.height <= max)
                .or_else(|| options.last())
                .unwrap()
                .clone()
        }
    })
}

/// Moves a finished file from the parts folder (in the cache) into place.
fn finish_into(tmp_out: &Path, out: &Path) -> Result<()> {
    if fs::rename(tmp_out, out).is_ok() {
        return Ok(());
    }
    // Another drive or file system: copied under a temporary name, then
    // renamed, so an interrupted copy never looks like a finished file.
    let mut part = out.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let r = fs::copy(tmp_out, &part)
        .and_then(|_| fs::rename(&part, out))
        .with_context(|| format!("saving {}", out.display()));
    if r.is_err() {
        let _ = fs::remove_file(&part);
    }
    r
}

/// Downloads one stream of an option into `dst` (resumable), counting
/// into `p`.
fn fetch(
    o: &DlOption,
    url: &str,
    dst: &Path,
    connections: usize,
    keep_done: bool,
    p: &dvcore::Progress,
) -> Result<u64> {
    let opts = DownloadOptions {
        connections,
        chunk_size: o.chunk_size,
        keep_done,
        ..DownloadOptions::default()
    };
    Ok(net::download_file(
        url,
        &o.request_headers(),
        dst,
        p,
        &opts,
        &CancelToken::none(),
    )?)
}

fn run_merge(cli: &Cli, o: &DlOption, ff: &Ffmpeg, parts: &Path, out: &Path) -> Result<()> {
    fs::create_dir_all(parts)?;
    let video = parts.join("video");
    let audio = parts.join("audio");
    let pb = ui::bytes_bar(cli.quiet);
    // Both inputs download at the same time, sharing the connections.
    let conns = if o.audio_url.is_some() {
        cli.connections.div_ceil(2)
    } else {
        cli.connections
    };
    meter::track(&pb, Unit::Bytes, &|_| {}, |p| {
        std::thread::scope(|s| -> Result<()> {
            let a = o.audio_url.as_ref().map(|au| {
                let audio = &audio;
                s.spawn(move || fetch(o, au, audio, conns, true, p))
            });
            fetch(o, &o.url, &video, conns, true, p)?;
            if let Some(a) = a {
                a.join().map_err(|_| anyhow!("audio download failed"))??;
            }
            Ok(())
        })
    })?;
    pb.finish_and_clear();
    let sp = ui::step_spinner("Merging video and audio…".into(), cli.quiet);
    let tmp_out = parts.join("out.mp4");
    let inputs: Vec<&Path> = if o.audio_url.is_some() {
        vec![&video, &audio]
    } else {
        vec![&video]
    };
    let mut r = ff.copy_to_mp4(&inputs, &tmp_out, &CancelToken::none());
    if r.is_err() && inputs.len() == 2 {
        // The built-in remuxer handles MP4/M4A inputs without ffmpeg.
        if media::merge(&video, &audio, &tmp_out, &CancelToken::none()).is_ok() {
            r = Ok(());
        }
    }
    sp.finish_and_clear();
    r?;
    finish_into(&tmp_out, out)
}

fn run_hls(cli: &Cli, o: &DlOption, ff: &Ffmpeg, parts: &Path, out: &Path) -> Result<()> {
    let pb = ui::bar(
        cli.quiet,
        &format!(
            "  {{bar}} {{pos:.bold}}/{{len}} segments {{per_sec:>12.green}} {} {{eta}}",
            ERR.dim("ETA")
        ),
    );
    let tmp_out = parts.join("out.mp4");
    let mut req = hls::HlsRequest::new(
        &o.url,
        &tmp_out,
        parts.join("segments"),
        &dvcore::Limits::default(),
    );
    req.audio_url = o.audio_url.clone();
    req.headers = o.request_headers();
    req.ffmpeg = Some(ff.clone());
    req.connections = cli.connections;
    // When the segments are in, the bar gives way to a spinner.
    let sp: std::sync::Mutex<Option<ProgressBar>> = std::sync::Mutex::new(None);
    let on_phase = |ph: dvcore::Phase| {
        if ph == dvcore::Phase::Muxing {
            pb.finish_and_clear();
            *sp.lock().unwrap() = Some(ui::step_spinner("Copying into MP4…".into(), cli.quiet));
        }
    };
    let r = meter::track(&pb, Unit::Segments, &on_phase, |p| {
        hls::download(&req, p, &CancelToken::none())
    });
    pb.finish_and_clear();
    if let Some(sp) = sp.lock().unwrap().take() {
        sp.finish_and_clear();
    }
    if let Some(w) = &r.as_ref().ok().and_then(|r| r.warning.clone()) {
        ui::warning(w);
    }
    r?;
    finish_into(&tmp_out, out)
}

/// Downloads the audio source and the cover in parallel, then makes the
/// M4A/MP3 (copy or encode + tags + square cover) in one ffmpeg pass. HLS
/// sources are read by ffmpeg directly.
fn run_audio(
    cli: &Cli,
    o: &DlOption,
    ff: &Ffmpeg,
    meta: &Meta,
    parts: &Path,
    out: &Path,
) -> Result<()> {
    fs::create_dir_all(parts)?;
    let cover_path = parts.join("cover");
    let src = parts.join("src");
    let pb = ui::bytes_bar(cli.quiet || o.source_hls);
    let cover = std::thread::scope(|s| -> Result<Result<Option<PathBuf>>> {
        let cover = s.spawn(|| -> Result<Option<PathBuf>> {
            if meta.cover_url.is_empty() {
                return Ok(None);
            }
            let (b, _) = net::retry(3, "cover", || {
                net::get_bytes(&meta.cover_url, &net::Headers::new(), 10 << 20)
            })?;
            if b.len() <= 100 {
                bail!("empty image");
            }
            fs::write(&cover_path, b)?;
            Ok(Some(cover_path.clone()))
        });
        if !o.source_hls {
            meter::track(&pb, Unit::Bytes, &|_| {}, |p| {
                fetch(o, &o.url, &src, cli.connections, true, p)
            })?;
        }
        Ok(cover
            .join()
            .unwrap_or_else(|_| Err(anyhow!("cover thread failed"))))
    })?;
    pb.finish_and_clear();
    // A missing cover does not stop the download, but is reported.
    let cover = cover.unwrap_or_else(|e| {
        ui::warning(format_args!(
            "could not download the cover ({e:#}); saving without it"
        ));
        None
    });

    let input = if o.source_hls {
        o.url.clone()
    } else {
        src.to_string_lossy().into_owned()
    };
    let tags = meta.tags();
    let spec = AudioSpec {
        format: o.audio_format.unwrap_or(AudioFormat::M4a),
        quality: o.audio_quality.unwrap_or(AudioQuality::Copy),
        tags,
        cover,
        crop_cover: !meta.cover_square,
        duration: if meta.duration > 0.0 {
            meta.duration
        } else {
            o.duration
        },
        headers: o.request_headers(),
    };
    let label = if spec.quality == AudioQuality::Copy {
        "Tagging   "
    } else {
        "Converting"
    };
    let cb = ui::bar(
        cli.quiet,
        &format!("  {} {{bar}} {{percent:>3.bold}}%", ERR.label(label)),
    );
    cb.set_length(1000);
    let tmp_out = parts.join(format!("out.{}", spec.format.ext()));
    ff.encode_audio(&input, &spec, &tmp_out, &CancelToken::none(), &mut |p| {
        cb.set_position((p * 1000.0) as u64)
    })
    .context("audio conversion")?;
    cb.finish_and_clear();
    finish_into(&tmp_out, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(h: u32) -> DlOption {
        let mut o = DlOption::new(Kind::Merge, format!("u{h}"));
        o.height = h;
        o
    }

    #[test]
    fn quality_selection() {
        let opts = vec![opt(2160), opt(1080), opt(720), opt(360)];
        assert_eq!(pick_quality(&opts, "best").unwrap().height, 2160);
        assert_eq!(pick_quality(&opts, "worst").unwrap().height, 360);
        assert_eq!(pick_quality(&opts, "1080").unwrap().height, 1080);
        assert_eq!(pick_quality(&opts, "900p").unwrap().height, 720);
        assert_eq!(pick_quality(&opts, "240").unwrap().height, 360);
        assert!(pick_quality(&opts, "high").is_err());
    }

    #[test]
    fn cli_parses() {
        let c = Cli::try_parse_from([
            "downvid",
            "-a",
            "--audio-format",
            "mp3-v0",
            "-c",
            "4",
            "https://x",
        ])
        .unwrap();
        assert!(c.audio);
        assert_eq!(c.audio_format, Some(AudioChoice::Mp3V0));
        assert_eq!(c.connections, 4);
        assert!(Cli::try_parse_from(["downvid", "-c", "40", "u"]).is_err());
        assert!(Cli::try_parse_from(["downvid", "--audio", "--video", "u"]).is_err());
        let t = Cli::try_parse_from(["downvid", "tools"]).unwrap();
        assert!(matches!(t.command, Some(Cmd::Tools)));
    }

    #[test]
    fn audio_choice() {
        let info = ytdlp::parse(include_bytes!("../crates/dvcore/testdata/youtube.json")).unwrap();
        let opts = ytdlp::audio_options(&info);
        let cli = Cli::try_parse_from(["downvid", "--audio-format", "mp3", "u"]).unwrap();
        assert_eq!(
            choose(&opts, &cli, true).unwrap().audio_quality,
            Some(AudioQuality::Mp3_320)
        );
        let cli = Cli::try_parse_from(["downvid", "u"]).unwrap();
        assert_eq!(
            choose(&opts, &cli, true).unwrap().audio_quality,
            Some(AudioQuality::Copy)
        );
        let cli = Cli::try_parse_from(["downvid", "-p", "3", "u"]).unwrap();
        assert_eq!(
            choose(&opts, &cli, true).unwrap().audio_quality,
            Some(AudioQuality::Mp3V0)
        );
        let cli = Cli::try_parse_from(["downvid", "-p", "9", "u"]).unwrap();
        assert!(choose(&opts, &cli, true).is_err());
    }

    #[test]
    fn song_selection() {
        assert_eq!(parse_selection("3", 20), Ok(vec![3]));
        assert_eq!(parse_selection("#3", 20), Ok(vec![3]));
        assert_eq!(parse_selection("1, 3, 6", 20), Ok(vec![1, 3, 6]));
        assert_eq!(parse_selection("1,3,6", 20), Ok(vec![1, 3, 6]));
        assert_eq!(parse_selection("6 1  3", 20), Ok(vec![6, 1, 3]));
        assert_eq!(parse_selection("2-4, 9", 20), Ok(vec![2, 3, 4, 9]));
        assert_eq!(parse_selection("2 - 4", 20), Ok(vec![2, 3, 4]));
        assert_eq!(parse_selection("4-2", 20), Ok(vec![2, 3, 4]));
        assert_eq!(parse_selection("3, 1, 3, 1-2", 20), Ok(vec![3, 1, 2]));
        assert!(parse_selection("0", 20).is_err());
        assert!(parse_selection("21", 20).is_err());
        assert!(parse_selection("1, 21", 20).is_err());
        assert!(parse_selection("a", 20).is_err());
        assert!(parse_selection("-5", 20).is_err());
        assert!(parse_selection("3-", 20).is_err());
        assert!(parse_selection(" , ", 20).is_err());
    }

    #[test]
    fn music_pick_takes_several() {
        let picks = |args: &[&str]| {
            let c = Cli::try_parse_from(args).unwrap();
            match c.command {
                Some(Cmd::Music(m)) => parse_selection(&m.pick.join(" "), 20),
                _ => panic!("not the music command"),
            }
        };
        let base = ["downvid", "music", "-s", "x", "--pick"];
        assert_eq!(picks(&[&base[..], &["1,3,6"]].concat()), Ok(vec![1, 3, 6]));
        assert_eq!(
            picks(&[&base[..], &["1, 3, 6"]].concat()),
            Ok(vec![1, 3, 6])
        );
        assert_eq!(
            picks(&[&base[..], &["1", "3", "6"]].concat()),
            Ok(vec![1, 3, 6])
        );
        assert!(Cli::try_parse_from(["downvid", "music", "-s", "x", "-p", "1", "-l"]).is_err());
    }

    #[test]
    fn verify_cli() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
