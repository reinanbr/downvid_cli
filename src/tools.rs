//! External tools, managed like the app's bundled youtubedl-android:
//!
//! - **yt-dlp**: DownVid keeps its own standalone copy (downloaded from
//!   yt-dlp's GitHub releases on first use) and updates it every 3 days,
//!   because site extractors break often.
//! - **ffmpeg**: the one on the PATH, or a static build downloaded on first
//!   need (yt-dlp's FFmpeg-Builds).
//! - **JavaScript runtime** (YouTube's challenges): Deno, Node.js or Bun from
//!   the PATH, or a QuickJS-ng binary downloaded on first need (the app uses
//!   QuickJS too).
//!
//! `--yt-dlp`/`--ffmpeg` (or `DOWNVID_YTDLP`/`DOWNVID_FFMPEG`) pin a path.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use indicatif::{ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};

use crate::ffmpeg::FFmpeg;
use crate::net::{self, Headers};
use crate::ytdlp::YtDlp;

const UPDATE_EVERY: Duration = Duration::from_secs(3 * 24 * 60 * 60);
const EXE: &str = std::env::consts::EXE_SUFFIX;

/// User choices that affect the tools.
#[derive(Debug, Clone, Default)]
pub struct ToolOptions {
    pub ytdlp: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
    pub cookies_from_browser: Option<String>,
    pub cookies: Option<PathBuf>,
    pub no_update: bool,
    pub quiet: bool,
}

/// `~/.local/share/downvid` / `%LOCALAPPDATA%\downvid`.
pub fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("downvid")
}

fn bin_dir() -> PathBuf {
    data_dir().join("bin")
}

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("downvid")
}

#[derive(Serialize, Deserialize, Default)]
struct ToolState {
    /// Unix seconds of the last yt-dlp update check.
    ytdlp_checked: u64,
}

fn state_path() -> PathBuf {
    data_dir().join("tools.json")
}

fn load_state() -> ToolState {
    fs::read(state_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_state(s: &ToolState) {
    let _ = fs::create_dir_all(data_dir());
    let _ = fs::write(state_path(), serde_json::to_vec(s).unwrap_or_default());
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Serializes tool installs and updates across DownVid processes: several
/// can start at once on a first run (`downvid a & downvid b`, a script, the
/// tests). Held until the returned file is dropped; the OS releases it if a
/// process dies, so a crash never leaves a stale lock behind.
pub fn install_lock() -> Result<File> {
    fs::create_dir_all(bin_dir())?;
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(bin_dir().join(".install.lock"))?;
    f.lock().context("locking DownVid's tools folder")?;
    Ok(f)
}

/// Finds an executable on the PATH (with PATHEXT on Windows).
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
            .split(';')
            .map(|e| e.to_lowercase())
            .chain(std::iter::once(String::new()))
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        for ext in &exts {
            let p = dir.join(format!("{name}{ext}"));
            if p.is_file() && is_executable(&p) {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_: &Path) -> bool {
    true
}

#[cfg(unix)]
fn make_executable(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> Result<()> {
    Ok(())
}

/// Resolves a user-given tool path: as is, or looked up on the PATH.
fn user_path(p: &Path) -> Result<PathBuf> {
    if p.is_file() {
        return Ok(p.to_path_buf());
    }
    if p.components().count() == 1
        && let Some(found) = which(&p.to_string_lossy())
    {
        return Ok(found);
    }
    bail!("{} not found", p.display())
}

fn spinner(msg: String, quiet: bool) -> ProgressBar {
    if quiet {
        return ProgressBar::hidden();
    }
    let pb = ProgressBar::new_spinner();
    pb.set_style(ProgressStyle::with_template("{spinner} {msg}").unwrap());
    pb.enable_steady_tick(Duration::from_millis(120));
    pb.set_message(msg);
    pb
}

/// Streams a URL into a file with a progress bar (tools are tens of MB).
/// The file appears under `dst` only when complete (and, with `executable`,
/// already runnable), so another process never runs a half-written tool.
fn fetch_to(url: &str, dst: &Path, what: &str, executable: bool, quiet: bool) -> Result<()> {
    if let Some(d) = dst.parent() {
        fs::create_dir_all(d)?;
    }
    let mut resp = net::get_ok(url, &Headers::new())?;
    let len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let pb = if quiet {
        ProgressBar::hidden()
    } else {
        let pb = ProgressBar::new(len.unwrap_or(0));
        pb.set_style(
            ProgressStyle::with_template("  {msg} {bar:30} {binary_bytes}/{binary_total_bytes}")
                .unwrap(),
        );
        pb.set_message(format!("Downloading {what}"));
        pb
    };
    let tmp = dst.with_extension(format!("{}.download", std::process::id()));
    let res = (|| -> Result<()> {
        let mut out = BufWriter::new(File::create(&tmp)?);
        let mut r = resp.body_mut().as_reader();
        let mut buf = vec![0u8; 256 << 10];
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            pb.inc(n as u64);
        }
        out.flush()?;
        drop(out);
        if executable {
            make_executable(&tmp)?;
        }
        Ok(())
    })();
    pb.finish_and_clear();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e.context(format!("downloading {what}")));
    }
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(anyhow::Error::from(e).context(format!("saving {}", dst.display())));
    }
    Ok(())
}

// ------------------------------------------------------------------ yt-dlp

fn ytdlp_asset() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "yt-dlp_linux",
        ("linux", "aarch64") => "yt-dlp_linux_aarch64",
        ("windows", "x86_64") => "yt-dlp.exe",
        ("windows", "x86") => "yt-dlp_x86.exe",
        ("windows", "aarch64") => "yt-dlp_arm64.exe",
        ("macos", _) => "yt-dlp_macos",
        (os, arch) => bail!("no yt-dlp build for {os}/{arch}; install yt-dlp and pass --yt-dlp"),
    })
}

fn managed_ytdlp() -> PathBuf {
    bin_dir().join(format!("yt-dlp{EXE}"))
}

/// Downloads the latest yt-dlp release into DownVid's folder.
pub fn install_ytdlp(quiet: bool) -> Result<PathBuf> {
    let url = format!(
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/{}",
        ytdlp_asset()?
    );
    let dst = managed_ytdlp();
    fetch_to(&url, &dst, "yt-dlp", true, quiet)?;
    save_state(&ToolState {
        ytdlp_checked: now(),
    });
    Ok(dst)
}

/// `yt-dlp -U` on the managed copy (standalone builds update themselves).
pub fn update_ytdlp(path: &Path, quiet: bool) -> Result<String> {
    let sp = spinner("Updating yt-dlp…".into(), quiet);
    let out = Command::new(path)
        .args(["-U", "--update-to", "stable"])
        .stdin(Stdio::null())
        .output();
    sp.finish_and_clear();
    let out = out.with_context(|| format!("running {}", path.display()))?;
    let mut st = load_state();
    st.ytdlp_checked = now();
    save_state(&st);
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(text)
}

pub fn version_of(path: &Path) -> Option<String> {
    let out = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let v = String::from_utf8_lossy(&out.stdout)
        .trim()
        .lines()
        .next()?
        .to_string();
    (!v.is_empty()).then_some(v)
}

/// yt-dlp versions are dates (2025.11.12); external JS runtimes and remote
/// components need 2025.11 or newer.
fn supports_js_runtimes(version: &str) -> bool {
    let mut it = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (y, m) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    (y, m) >= (2025, 11)
}

/// Locates (or installs) yt-dlp and prepares the arguments every call uses.
/// `needs_js`: the link goes to YouTube, which needs a JavaScript runtime.
pub fn ytdlp(opts: &ToolOptions, needs_js: bool) -> Result<YtDlp> {
    let pinned = opts
        .ytdlp
        .clone()
        .or_else(|| std::env::var_os("DOWNVID_YTDLP").map(PathBuf::from));
    let (path, managed) = match pinned {
        Some(p) => (user_path(&p)?, false),
        None => {
            let m = managed_ytdlp();
            let due = || now().saturating_sub(load_state().ytdlp_checked) > UPDATE_EVERY.as_secs();
            // Another process may be installing or updating it: wait for it,
            // then look again before doing the same work.
            let _lock = if !m.is_file() || (!opts.no_update && due()) {
                Some(install_lock()?)
            } else {
                None
            };
            if m.is_file() {
                if !opts.no_update
                    && due()
                    && let Err(e) = update_ytdlp(&m, opts.quiet)
                {
                    eprintln!("warning: yt-dlp update failed (keeping the current version): {e}");
                }
                (m, true)
            } else {
                match install_ytdlp(opts.quiet) {
                    Ok(p) => (p, true),
                    Err(e) => match which("yt-dlp") {
                        Some(p) => {
                            eprintln!(
                                "warning: could not download yt-dlp ({e:#}); using {}",
                                p.display()
                            );
                            (p, false)
                        }
                        None => return Err(e.context("yt-dlp is required")),
                    },
                }
            }
        }
    };

    let mut args: Vec<String> = vec![
        "--no-playlist".into(),
        "--socket-timeout".into(),
        "20".into(),
        "--no-progress".into(),
    ];
    let cache = cache_dir().join("yt-dlp");
    args.push("--cache-dir".into());
    args.push(cache.to_string_lossy().into_owned());
    if let Some(b) = &opts.cookies_from_browser {
        args.push("--cookies-from-browser".into());
        args.push(b.clone());
    }
    if let Some(c) = &opts.cookies {
        args.push("--cookies".into());
        args.push(c.to_string_lossy().into_owned());
    }
    let modern = managed || version_of(&path).is_some_and(|v| supports_js_runtimes(&v));
    if needs_js && modern {
        match js_runtime(opts.quiet) {
            Ok(Some(rt)) => {
                args.push("--js-runtimes".into());
                args.push(rt);
            }
            Ok(None) => {} // Deno on the PATH: yt-dlp's default
            Err(e) => eprintln!(
                "warning: no JavaScript runtime for YouTube ({e:#}); some formats may be missing"
            ),
        }
        // The solver script ships inside the standalone builds; this lets
        // yt-dlp fetch a newer one when YouTube changes.
        args.push("--remote-components".into());
        args.push("ejs:github".into());
    }
    Ok(YtDlp {
        path,
        base_args: args,
    })
}

// --------------------------------------------------------------- JS runtime

fn qjs_asset() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "qjs-linux-x86_64",
        ("linux", "aarch64") => "qjs-linux-aarch64",
        ("windows", "x86_64") => "qjs-windows-x86_64.exe",
        ("windows", "x86") => "qjs-windows-x86.exe",
        ("macos", _) => "qjs-darwin",
        (os, arch) => bail!("no QuickJS build for {os}/{arch}; install Deno or Node.js"),
    })
}

fn node_major(path: &Path) -> Option<u32> {
    let v = version_of(path)?;
    v.trim_start_matches('v').split('.').next()?.parse().ok()
}

/// The `--js-runtimes` value: None when Deno (yt-dlp's default) is on the
/// PATH, else Node.js ≥ 20, Bun, or DownVid's QuickJS (downloaded once).
pub fn js_runtime(quiet: bool) -> Result<Option<String>> {
    if which("deno").is_some() {
        return Ok(None);
    }
    if let Some(n) = which("node")
        && node_major(&n).is_some_and(|m| m >= 20)
    {
        return Ok(Some(format!("node:{}", n.display())));
    }
    if let Some(b) = which("bun") {
        return Ok(Some(format!("bun:{}", b.display())));
    }
    let q = bin_dir().join(format!("qjs{EXE}"));
    if !q.is_file() {
        let _lock = install_lock()?;
        if !q.is_file() {
            let url = format!(
                "https://github.com/quickjs-ng/quickjs/releases/latest/download/{}",
                qjs_asset()?
            );
            fetch_to(&url, &q, "QuickJS (for YouTube)", true, quiet)?;
        }
    }
    Ok(Some(format!("quickjs:{}", q.display())))
}

/// What `downvid tools` shows for the JS runtime.
pub fn js_runtime_status() -> String {
    if let Some(d) = which("deno") {
        return format!("deno ({})", d.display());
    }
    if let Some(n) = which("node")
        && node_major(&n).is_some_and(|m| m >= 20)
    {
        return format!("node ({})", n.display());
    }
    if let Some(b) = which("bun") {
        return format!("bun ({})", b.display());
    }
    let q = bin_dir().join(format!("qjs{EXE}"));
    if q.is_file() {
        format!("quickjs ({})", q.display())
    } else {
        "none yet (QuickJS is downloaded on the first YouTube link)".into()
    }
}

// ------------------------------------------------------------------- ffmpeg

fn managed_ffmpeg() -> PathBuf {
    bin_dir().join("ffmpeg").join(format!("ffmpeg{EXE}"))
}

/// The ffmpeg in use, without installing anything.
pub fn find_ffmpeg(opts: &ToolOptions) -> Option<PathBuf> {
    let pinned = opts
        .ffmpeg
        .clone()
        .or_else(|| std::env::var_os("DOWNVID_FFMPEG").map(PathBuf::from));
    if let Some(p) = pinned {
        return user_path(&p).ok();
    }
    which("ffmpeg").or_else(|| Some(managed_ffmpeg()).filter(|p| p.is_file()))
}

/// Locates ffmpeg, downloading a static build when there is none.
pub fn ffmpeg(opts: &ToolOptions) -> Result<FFmpeg> {
    if let Some(path) = find_ffmpeg(opts) {
        return Ok(FFmpeg { path });
    }
    if opts.ffmpeg.is_some() || std::env::var_os("DOWNVID_FFMPEG").is_some() {
        bail!("the ffmpeg given with --ffmpeg/DOWNVID_FFMPEG was not found");
    }
    let _lock = install_lock()?;
    if let Some(path) = find_ffmpeg(opts) {
        return Ok(FFmpeg { path }); // installed by another DownVid meanwhile
    }
    install_ffmpeg(opts.quiet).map(|path| FFmpeg { path })
}

/// Downloads yt-dlp's FFmpeg build for this platform and keeps only ffmpeg
/// (and, on Windows, the DLLs it needs).
pub fn install_ffmpeg(quiet: bool) -> Result<PathBuf> {
    let asset = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "ffmpeg-master-latest-linux64-gpl.tar.xz",
        ("linux", "aarch64") => "ffmpeg-master-latest-linuxarm64-gpl.tar.xz",
        ("windows", "x86_64") => "ffmpeg-master-latest-win64-gpl-shared.zip",
        (os, arch) => bail!(
            "no ffmpeg build to download for {os}/{arch}: install ffmpeg (it must be on the PATH) or pass --ffmpeg"
        ),
    };
    let url = format!("https://github.com/yt-dlp/FFmpeg-Builds/releases/latest/download/{asset}");
    let dir = managed_ffmpeg().parent().unwrap().to_path_buf();
    // Unpacked into a staging folder that becomes `dir` only when complete.
    let staging = bin_dir().join(format!("ffmpeg.{}.tmp", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let archive = staging.join(asset);
    if !quiet {
        eprintln!("ffmpeg was not found; downloading a static build (once).");
    }
    let res = (|| -> Result<()> {
        fetch_to(&url, &archive, "ffmpeg", false, quiet)?;
        let sp = spinner("Unpacking ffmpeg…".into(), quiet);
        let res = unpack_ffmpeg(&archive, &staging);
        sp.finish_and_clear();
        let _ = fs::remove_file(&archive);
        res?;
        let bin = staging.join(format!("ffmpeg{EXE}"));
        if !bin.is_file() {
            bail!("ffmpeg missing from {asset}");
        }
        make_executable(&bin)?;
        let _ = fs::remove_dir_all(&dir); // a broken earlier install
        fs::rename(&staging, &dir).with_context(|| format!("saving {}", dir.display()))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    res.map(|()| managed_ffmpeg())
}

#[cfg(unix)]
fn unpack_ffmpeg(archive: &Path, dir: &Path) -> Result<()> {
    // xz → tar through a pipe: the ~250 MB tar is never written to disk.
    let (reader, mut writer) = std::io::pipe()?;
    let src = archive.to_path_buf();
    let decoder = std::thread::spawn(move || -> Result<()> {
        let mut input = std::io::BufReader::new(File::open(src)?);
        // A broken pipe once ffmpeg was found is expected.
        let _ = lzma_rs::xz_decompress(&mut input, &mut writer);
        Ok(())
    });
    let mut found = false;
    let mut ar = tar::Archive::new(reader);
    for entry in ar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if path.file_name().is_some_and(|n| n == "ffmpeg")
            && path.parent().is_some_and(|p| p.ends_with("bin"))
        {
            let mut out = File::create(dir.join("ffmpeg"))?;
            std::io::copy(&mut entry, &mut out)?;
            found = true;
            break;
        }
    }
    drop(ar);
    let _ = decoder.join();
    if !found {
        bail!("ffmpeg not found in the archive");
    }
    Ok(())
}

#[cfg(windows)]
fn unpack_ffmpeg(archive: &Path, dir: &Path) -> Result<()> {
    let mut zip = zip::ZipArchive::new(File::open(archive)?)?;
    let mut found = false;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i)?;
        let Some(path) = f.enclosed_name() else {
            continue;
        };
        let in_bin = path.parent().is_some_and(|p| p.ends_with("bin"));
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_lowercase()) else {
            continue;
        };
        if in_bin && (name == "ffmpeg.exe" || name.ends_with(".dll")) {
            let mut out = File::create(dir.join(&name))?;
            std::io::copy(&mut f, &mut out)?;
            found |= name == "ffmpeg.exe";
        }
    }
    if !found {
        bail!("ffmpeg.exe not found in the archive");
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn unpack_ffmpeg(_: &Path, _: &Path) -> Result<()> {
    bail!("unsupported platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_runtime_version_gate() {
        assert!(supports_js_runtimes("2025.11.12"));
        assert!(supports_js_runtimes("2026.03.01"));
        assert!(!supports_js_runtimes("2025.10.22"));
        assert!(!supports_js_runtimes("2024.12.23"));
        assert!(!supports_js_runtimes("garbage"));
    }

    #[test]
    fn assets_exist_for_supported_platforms() {
        if cfg!(all(
            any(target_os = "linux", target_os = "windows"),
            target_arch = "x86_64"
        )) {
            assert!(ytdlp_asset().is_ok());
            assert!(qjs_asset().is_ok());
        }
    }
}
