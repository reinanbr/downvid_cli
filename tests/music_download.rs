//! End-to-end download tests. They reach YouTube, so they are ignored by
//! default; run them with:
//!
//!     cargo test --release -- --ignored --nocapture
//!
//! The first one is the project's first test: a YouTube Music song saved as
//! M4A (original AAC stream) with tags and a square cover.
//!
//! YouTube refuses many datacenter IPs, CI machines included: a bot check,
//! rate limiting, or "Video unavailable" for videos that exist. On CI (the
//! `CI` variable is set) such a refusal skips the test with a warning
//! annotation instead of failing it; any other failure still fails, and
//! outside CI every failure counts.

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("downvid-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn downvid(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_downvid"))
        .args(args)
        .output()
        .expect("run downvid");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// ffprobe's view of a file as `key=value` lines (empty without ffprobe).
fn probe(path: &Path) -> String {
    Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:format_tags:stream=codec_name,codec_type,width,height:stream_disposition=attached_pic",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase())
        .unwrap_or_default()
}

/// True when the test must stop because YouTube refused this CI machine;
/// prints a GitHub Actions warning naming the test and YouTube's answer.
fn refused_on_ci(test: &str, ok: bool, stderr: &str) -> bool {
    if ok || std::env::var_os("CI").is_none() {
        return false;
    }
    let s = stderr.to_lowercase();
    let refused = [
        "bot check",
        "not a bot",
        "rate-limit",
        "try again later",
        "video unavailable",
    ]
    .iter()
    .any(|m| s.contains(m));
    if refused {
        let reason = stderr
            .lines()
            .rev()
            .find(|l| l.starts_with("error:"))
            .unwrap_or("YouTube refused the request");
        println!("::warning title=Skipped {test}::YouTube refused this CI machine ({reason})");
    }
    refused
}

fn only_file(dir: &Path) -> PathBuf {
    let files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    assert_eq!(
        files.len(),
        1,
        "expected one file in {}: {files:?}",
        dir.display()
    );
    files[0].clone()
}

#[test]
#[ignore = "network: downloads from YouTube Music"]
fn youtube_music_song_as_tagged_m4a() {
    let dir = temp_dir("ytmusic");
    let (ok, stdout, stderr) = downvid(&[
        "--quiet",
        "-o",
        dir.to_str().unwrap(),
        "https://music.youtube.com/watch?v=dyVCd0MkCcw",
    ]);
    if refused_on_ci("youtube_music_song_as_tagged_m4a", ok, &stderr) {
        return;
    }
    assert!(ok, "downvid failed:\n{stderr}");

    // Piped stdout carries the saved path, for scripts.
    let file = only_file(&dir);
    assert_eq!(stdout.trim(), file.to_str().unwrap());
    // A music link defaults to audio only, named "Artist - Title".
    assert_eq!(file.extension().unwrap(), "m4a");
    let name = file.file_stem().unwrap().to_string_lossy().to_string();
    assert!(name.contains(" - "), "name without artist: {name}");
    assert!(std::fs::metadata(&file).unwrap().len() > 1_000_000);

    let p = probe(&file);
    if p.is_empty() {
        eprintln!("ffprobe not found: skipping the stream and tag checks");
        return;
    }
    assert!(p.contains("codec_name=aac"), "{p}"); // the original stream, copied
    assert!(p.contains("attached_pic=1"), "no cover: {p}");
    assert!(p.contains("tag:title="), "{p}");
    assert!(p.contains("tag:artist="), "{p}");
    let duration: f64 = p
        .lines()
        .find_map(|l| l.strip_prefix("duration="))
        .and_then(|d| d.parse().ok())
        .unwrap_or(0.0);
    assert!((130.0..160.0).contains(&duration), "duration {duration}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "network: downloads from YouTube Music"]
fn youtube_music_song_as_mp3() {
    let dir = temp_dir("mp3");
    let (ok, _, stderr) = downvid(&[
        "--quiet",
        "--audio-format",
        "mp3",
        "-o",
        dir.to_str().unwrap(),
        "https://music.youtube.com/watch?v=dyVCd0MkCcw",
    ]);
    if refused_on_ci("youtube_music_song_as_mp3", ok, &stderr) {
        return;
    }
    assert!(ok, "downvid failed:\n{stderr}");
    let file = only_file(&dir);
    assert_eq!(file.extension().unwrap(), "mp3");
    let p = probe(&file);
    if !p.is_empty() {
        assert!(p.contains("codec_name=mp3"), "{p}");
        assert!(p.contains("attached_pic=1"), "{p}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "network: lists options from YouTube"]
fn lists_video_options() {
    let (ok, stdout, stderr) = downvid(&[
        "--list",
        "--video",
        "https://music.youtube.com/watch?v=dyVCd0MkCcw",
    ]);
    if refused_on_ci("lists_video_options", ok, &stderr) {
        return;
    }
    assert!(ok, "{stderr}");
    assert!(stdout.lines().count() > 2, "{stdout}");
    assert!(stdout.contains("p · "), "no resolutions in:\n{stdout}");
}

#[test]
fn rejects_text_without_a_link() {
    let (ok, _, stderr) = downvid(&["--no-update", "no link here"]);
    assert!(!ok);
    assert!(stderr.contains("no link found"), "{stderr}");
}

#[test]
fn prints_help_and_version() {
    let (ok, stdout, _) = downvid(&["--version"]);
    assert!(ok);
    assert!(stdout.starts_with("downvid "));
    let (ok, stdout, _) = downvid(&["--help"]);
    assert!(ok);
    assert!(stdout.contains("--audio-format"));
    assert!(stdout.contains("music"), "the music subcommand is listed");
}

#[test]
#[ignore = "network: searches YouTube Music"]
fn music_search_lists_songs_with_details() {
    let (ok, stdout, stderr) = downvid(&[
        "music",
        "-s",
        "b lou bank account instrumental",
        "-n",
        "5",
        "--list",
    ]);
    if refused_on_ci("music_search_lists_songs_with_details", ok, &stderr) {
        return;
    }
    assert!(ok, "{stderr}");
    assert!(stdout.contains("songs found on YouTube Music"), "{stdout}");
    let line = stdout
        .lines()
        .skip_while(|l| !l.ends_with(". Bank Account (Instrumental)"))
        .nth(1)
        .unwrap_or_else(|| panic!("the song is not in the list:\n{stdout}"));
    // Artist · duration · year · album (type) · plays
    assert!(line.contains("B Lou · 2:2"), "{line}");
    assert!(line.contains(" · 2017 · "), "{line}");
    assert!(line.contains("plays"), "{line}");
}

#[test]
#[ignore = "network: searches YouTube Music and downloads the pick"]
fn music_search_downloads_the_pick() {
    let dir = temp_dir("music-search");
    let (ok, _, stderr) = downvid(&[
        "music",
        "-s",
        "B Lou Bank Account Instrumental",
        "-n",
        "1",
        "--pick",
        "1",
        "-o",
        dir.to_str().unwrap(),
    ]);
    if refused_on_ci("music_search_downloads_the_pick", ok, &stderr) {
        return;
    }
    assert!(ok, "downvid failed:\n{stderr}");
    let file = only_file(&dir);
    assert_eq!(
        file.file_name().unwrap(),
        "B Lou - Bank Account (Instrumental).m4a"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "network: searches YouTube Music and downloads two songs"]
fn music_search_downloads_several_into_the_current_folder() {
    let dir = temp_dir("music-several");
    let out = Command::new(env!("CARGO_BIN_EXE_downvid"))
        .args([
            "--quiet",
            "music",
            "-s",
            "B Lou Bank Account Instrumental",
            "-n",
            "3",
            "--pick",
            "1, 3",
        ])
        .current_dir(&dir)
        .output()
        .expect("run downvid");
    let (ok, stderr) = (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    if refused_on_ci(
        "music_search_downloads_several_into_the_current_folder",
        ok,
        &stderr,
    ) {
        return;
    }
    assert!(ok, "downvid failed:\n{stderr}");
    let files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    assert_eq!(files.len(), 2, "expected two songs: {files:?}");
    assert!(
        files
            .iter()
            .any(|f| f.file_name().unwrap() == "B Lou - Bank Account (Instrumental).m4a"),
        "{files:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn music_search_checks_its_arguments() {
    let (ok, _, stderr) = downvid(&["music"]);
    assert!(!ok);
    assert!(stderr.contains("--search"), "{stderr}");
    let (ok, _, stderr) = downvid(&["music", "-s", "x", "-n", "0"]);
    assert!(!ok);
    assert!(stderr.contains("1..=100"), "{stderr}");
    let (ok, stdout, _) = downvid(&["music", "--help"]);
    assert!(ok);
    assert!(stdout.contains("--pick"), "{stdout}");
}
