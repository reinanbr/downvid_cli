//! Output folders and file names that work on Linux and Windows.

use std::path::{Path, PathBuf};

/// Videos → `~/Videos/DownVid`, music → `~/Music/DownVid` (the desktop
/// counterparts of the app's `Movies/DownVid` and `Music/DownVid`).
pub fn default_dir(audio: bool) -> PathBuf {
    let base = if audio {
        dirs::audio_dir()
    } else {
        dirs::video_dir()
    };
    // Without XDG user dirs configured, the conventional ~/Music, ~/Videos.
    base.or_else(|| dirs::home_dir().map(|h| h.join(if audio { "Music" } else { "Videos" })))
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

/// The folder holding a download's intermediate files.
pub fn parts_dir(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".parts");
    PathBuf::from(s)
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
        assert_eq!(
            parts_dir(Path::new("/a/b.mp4")),
            Path::new("/a/b.mp4.parts")
        );
    }
}
