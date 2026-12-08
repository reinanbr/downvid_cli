//! Output folders and file names that work on Linux and Windows.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Videos → `~/Videos/DownVid` (the desktop counterpart of the app's
/// `Movies/DownVid`). Music has no such folder: it is saved in the folder
/// the command runs from.
pub fn video_dir() -> PathBuf {
    // Without XDG user dirs configured, the conventional ~/Videos.
    dirs::video_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Videos")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("DownVid")
}

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A file name from a title: characters Windows forbids replaced, cut to 80
/// characters and 180 UTF-8 bytes (never inside a character), no trailing
/// dots/spaces, no reserved device names.
pub fn sanitize(title: &str) -> String {
    let mut s: String = title
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    // 120 characters, at most 180 bytes: with the folder, the extension and
    // the `.part.dvstate` suffix it stays within Linux's 255-byte names and
    // Windows' 260-character paths.
    let mut out = String::new();
    let mut cut = false;
    for (i, c) in s.chars().enumerate() {
        if i >= 120 || out.len() + c.len_utf8() > 180 {
            cut = true;
            break;
        }
        out.push(c);
    }
    // A long title is cut between words when that loses little.
    if cut
        && let Some(sp) = out.rfind(' ')
        && out[..sp].chars().count() >= 80
    {
        out.truncate(sp);
    }
    let mut out = out
        .trim_end_matches(['.', ' ', '-', ',', '(', '['])
        .trim_start()
        .to_string();
    if out.is_empty() {
        out = "download".into();
    }
    let stem = out.split('.').next().unwrap_or("").to_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        out.insert(0, '_');
    }
    out
}

/// `dir/name.ext`, or `dir/name (2).ext` when taken. A name whose partial
/// download exists is reused, so running the same command resumes it.
pub fn unique_path(dir: &Path, name: &str, ext: &str) -> PathBuf {
    for i in 1.. {
        let file = if i == 1 {
            format!("{name}.{ext}")
        } else {
            format!("{name} ({i}).{ext}")
        };
        let p = dir.join(file);
        if !p.exists() {
            return p;
        }
    }
    unreachable!()
}

/// Where unfinished downloads keep their intermediate files: DownVid's
/// cache (`~/.cache/downvid/parts`, `%LOCALAPPDATA%\downvid\parts`), never
/// the output folder. Not the temp folder: on many Linux systems it lives in
/// memory and is emptied on reboot, which would lose big partial downloads.
pub fn parts_root() -> PathBuf {
    crate::tools::cache_dir().join("parts")
}

/// The folder holding a download's intermediate files, named after the
/// output's full path: running the same command again (from the same
/// folder) finds it and resumes.
pub fn parts_dir(out: &Path) -> PathBuf {
    let full = std::path::absolute(out).unwrap_or_else(|_| out.to_path_buf());
    parts_root().join(format!(
        "{:016x}",
        fnv1a(full.as_os_str().as_encoded_bytes())
    ))
}

/// FNV-1a: a hash that stays the same across Rust versions, so an upgrade
/// still finds the partial downloads of the previous one.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Partial downloads not touched for this long are deleted.
const STALE_PARTS: Duration = Duration::from_secs(7 * 24 * 3600);

/// Deletes the intermediate files of downloads abandoned for over a week,
/// so the cache does not grow out of sight.
pub fn prune_parts() {
    let Ok(entries) = fs::read_dir(parts_root()) else {
        return;
    };
    let now = SystemTime::now();
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > STALE_PARTS);
        if old && e.path().is_dir() {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_titles() {
        assert_eq!(sanitize("AC/DC: Back in Black?"), "AC_DC_ Back in Black_");
        assert_eq!(sanitize("  spaced\tout\n title.. "), "spaced out title");
        assert_eq!(sanitize("CON"), "_CON");
        assert_eq!(sanitize("con.txt"), "_con.txt");
        assert_eq!(sanitize("..."), "download");
    }

    #[test]
    fn cuts_long_titles_on_char_boundaries() {
        let s = sanitize(&"é".repeat(200)); // 2 bytes each: the byte cap wins
        assert_eq!(s.chars().count(), 90);
        assert_eq!(sanitize(&"e".repeat(200)).len(), 120);
        let e = sanitize(&"😀".repeat(100));
        assert!(e.len() <= 180);
        assert!(e.chars().all(|c| c == '😀'));
    }

    #[test]
    fn cuts_long_titles_between_words() {
        let title = "Karaoke Pro - Bank Account (Originally Performed by 21 Savage) \
                     [Instrumental Version] - From the Album Karaoke Picks, Vol. 43 (Remastered)";
        let s = sanitize(title);
        assert_eq!(
            s,
            "Karaoke Pro - Bank Account (Originally Performed by 21 Savage) \
             [Instrumental Version] - From the Album Karaoke Picks"
        );
        assert!(s.chars().count() <= 120);
        // Short titles are untouched.
        assert_eq!(
            sanitize("B Lou - Bank Account (Instrumental)"),
            "B Lou - Bank Account (Instrumental)"
        );
    }

    #[test]
    fn unique_names() {
        let dir = std::env::temp_dir().join(format!("downvid-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = unique_path(&dir, "x", "mp4");
        assert_eq!(a.file_name().unwrap(), "x.mp4");
        std::fs::write(&a, b"1").unwrap();
        assert_eq!(
            unique_path(&dir, "x", "mp4").file_name().unwrap(),
            "x (2).mp4"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parts_live_in_the_cache_named_after_the_output() {
        let a = parts_dir(Path::new("/a/b.mp4"));
        assert_eq!(a.parent().unwrap(), parts_root());
        assert!(!a.starts_with("/a"), "next to the output: {}", a.display());
        // The same output resumes in the same folder; another gets its own.
        assert_eq!(a, parts_dir(Path::new("/a/b.mp4")));
        assert_ne!(a, parts_dir(Path::new("/a/c.mp4")));
        // A relative output is the same file as its full path.
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(parts_dir(Path::new("x.m4a")), parts_dir(&cwd.join("x.m4a")));
        // Known FNV-1a values: the names must not change between versions.
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }
}
