//! ffmpeg invocations (optional: the consumer gives the binary): stream
//! copy into MP4 (merges, HLS) and the audio pass (copy/encode + tags +
//! square cover). Port of the Go cores' `media/ffmpeg.go`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::cancel::CancelToken;
use crate::error::{Error, Result};
use crate::model::{AudioFormat, AudioQuality};
use crate::net::Headers;
use crate::process::{self, Feed};

/// Where ffmpeg is. On Android it is youtubedl-android's `libffmpeg.so` (an
/// executable in `nativeLibraryDir`) whose shared libraries live in
/// `library_path` (set as `LD_LIBRARY_PATH`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Ffmpeg {
    /// The executable.
    pub path: PathBuf,
    /// Folder of its shared libraries, if not on the default path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_path: Option<PathBuf>,
}

/// An "audio only" output.
#[derive(Debug, Clone)]
pub struct AudioSpec {
    /// M4A or MP3.
    pub format: AudioFormat,
    /// Copy or encode.
    pub quality: AudioQuality,
    /// title, artist, album, album_artist, date, track
    pub tags: Vec<(&'static str, String)>,
    /// Optional image (jpg/png/webp).
    pub cover: Option<PathBuf>,
    /// Center-crop the cover to a square (video thumbnails).
    pub crop_cover: bool,
    /// Seconds, for progress.
    pub duration: f64,
    /// When the input is an http(s) URL (HLS read by ffmpeg).
    pub headers: Headers,
}

impl Ffmpeg {
    /// An ffmpeg at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Ffmpeg {
            path: path.into(),
            library_path: None,
        }
    }

    /// The executable exists.
    pub fn available(&self) -> bool {
        !self.path.as_os_str().is_empty() && self.path.exists()
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.path);
        if let Some(l) = &self.library_path {
            c.env("LD_LIBRARY_PATH", l);
        }
        c
    }

    /// Joins the inputs (a video-only and an audio-only stream, or one
    /// file in another container) into an MP4 without re-encoding.
    pub fn copy_to_mp4(&self, inputs: &[&Path], out: &Path, cancel: &CancelToken) -> Result<()> {
        let args = copy_args(
            &inputs
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            out,
        );
        self.run(&args, cancel, None)
    }

    /// [`copy_to_mp4`](Self::copy_to_mp4) whose first input is written by
    /// `feed` into ffmpeg's standard input (`pipe:0`): an HLS rendition goes
    /// straight from its segment files to ffmpeg, without being joined into
    /// one more file first. `others` are files.
    pub fn copy_feed_to_mp4(
        &self,
        feed: Feed,
        others: &[&Path],
        out: &Path,
        cancel: &CancelToken,
    ) -> Result<()> {
        let mut inputs = vec!["pipe:0".to_string()];
        inputs.extend(others.iter().map(|p| p.to_string_lossy().into_owned()));
        self.run(&copy_args(&inputs, out), cancel, Some(feed))
    }

    fn run(&self, args: &[String], cancel: &CancelToken, feed: Option<Feed>) -> Result<()> {
        debug_cmd(&self.path, args);
        let mut cmd = self.command();
        cmd.args(args);
        let out = match feed {
            Some(f) => process::run_feed(&mut cmd, cancel, f)?,
            None => process::run(&mut cmd, cancel, 1 << 20)?,
        };
        if !out.success() {
            return Err(Error::Media(format!(
                "ffmpeg failed: {}",
                tail(&out.stderr)
            )));
        }
        Ok(())
    }

    /// Converts/copies the audio track of `input` into an M4A or MP3 with
    /// tags and embedded cover, in one pass. `progress` receives 0..1.
    pub fn encode_audio(
        &self,
        input: &str,
        spec: &AudioSpec,
        out: &Path,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(f64),
    ) -> Result<()> {
        let args = audio_args(input, spec, out);
        debug_cmd(&self.path, &args);
        let mut cmd = self.command();
        cmd.args(&args);
        // -progress writes key=value lines; out_time_us is the position.
        let o = process::run_lines(&mut cmd, cancel, &mut |line| {
            if let Some(v) = line.strip_prefix("out_time_us=")
                && let Ok(us) = v.trim().parse::<i64>()
                && us > 0
                && spec.duration > 0.0
            {
                progress((us as f64 / 1e6 / spec.duration).min(1.0));
            }
        })?;
        if !o.success() {
            return Err(Error::Media(format!("ffmpeg failed: {}", tail(&o.stderr))));
        }
        Ok(())
    }

    /// `ffmpeg -version`'s first line.
    pub fn version(&self) -> Result<String> {
        let o = process::run(self.command().arg("-version"), &CancelToken::new(), 1 << 20)?;
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .next()
            .map(|l| l.to_string())
            .ok_or_else(|| Error::msg("no version output"))
    }
}

fn s(x: &str) -> String {
    x.to_string()
}

fn base_args() -> Vec<String> {
    ["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]
        .map(s)
        .to_vec()
}

fn copy_args(inputs: &[String], out: &Path) -> Vec<String> {
    let mut a = base_args();
    for i in inputs {
        a.push(s("-i"));
        a.push(i.clone());
    }
    if inputs.len() == 2 {
        a.extend(["-map", "0:v:0", "-map", "1:a:0"].map(s));
    } else {
        a.extend(["-map", "0:v:0?", "-map", "0:a:0?"].map(s));
    }
    a.extend(["-c", "copy", "-movflags", "+faststart", "-f", "mp4"].map(s));
    a.push(out.to_string_lossy().into_owned());
    a
}

fn audio_args(input: &str, spec: &AudioSpec, out: &Path) -> Vec<String> {
    let mut a = base_args();
    a.extend(["-progress", "pipe:1", "-nostats"].map(s));
    if input.starts_with("http") && spec.headers != Headers::default() {
        let h: String = spec
            .headers
            .resolve(input)
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("Accept"))
            .map(|(k, v)| format!("{k}: {v}\r\n"))
            .collect();
        a.push(s("-headers"));
        a.push(h);
    }
    a.push(s("-i"));
    a.push(s(input));
    if let Some(c) = &spec.cover {
        a.push(s("-i"));
        a.push(c.to_string_lossy().into_owned());
    }
    a.extend(["-map", "0:a:0"].map(s));
    if spec.cover.is_some() {
        a.extend(["-map", "1:v:0"].map(s));
    }
    match spec.quality {
        AudioQuality::Copy => a.extend(["-c:a", "copy"].map(s)),
        AudioQuality::Mp3V0 => a.extend(["-c:a", "libmp3lame", "-q:a", "0"].map(s)),
        AudioQuality::Mp3_320 => a.extend(["-c:a", "libmp3lame", "-b:a", "320k"].map(s)),
        AudioQuality::Aac256 => a.extend(["-c:a", "aac", "-b:a", "256k"].map(s)),
    }
    if spec.cover.is_some() {
        let mut vf = s("scale='min(1000,iw)':-2");
        if spec.crop_cover {
            vf = format!("crop='min(iw,ih)':'min(iw,ih)',{vf}");
        }
        a.extend(
            [
                "-c:v",
                "mjpeg",
                "-q:v",
                "2",
                "-pix_fmt",
                "yuvj420p",
                "-filter:v",
            ]
            .map(s),
        );
        a.push(vf);
        a.extend(["-disposition:v:0", "attached_pic"].map(s));
        if spec.format == AudioFormat::Mp3 {
            a.extend(
                [
                    "-metadata:s:v",
                    "title=Album cover",
                    "-metadata:s:v",
                    "comment=Cover (front)",
                ]
                .map(s),
            );
        }
    }
    for (k, v) in &spec.tags {
        if !v.is_empty() {
            a.push(s("-metadata"));
            a.push(format!("{k}={v}"));
        }
    }
    match spec.format {
        AudioFormat::Mp3 => {
            a.extend(["-id3v2_version", "3", "-write_id3v1", "1", "-f", "mp3"].map(s))
        }
        AudioFormat::M4a => a.extend(["-movflags", "+faststart", "-f", "mp4"].map(s)),
    }
    a.push(out.to_string_lossy().into_owned());
    a
}

fn tail(s: &str) -> String {
    let s = s.trim();
    let start = s.char_indices().rev().nth(499).map_or(0, |(i, _)| i);
    s[start..].to_string()
}

fn debug_cmd(path: &Path, args: &[String]) {
    if std::env::var_os("DOWNVID_DEBUG").is_some() {
        eprintln!("debug: {} {}", path.display(), args.join(" "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_maps_two_inputs() {
        let a = copy_args(&["v.mp4".into(), "a.m4a".into()], Path::new("out.mp4"));
        let j = a.join(" ");
        assert!(j.contains(
            "-i v.mp4 -i a.m4a -map 0:v:0 -map 1:a:0 -c copy -movflags +faststart -f mp4 out.mp4"
        ));
        let a = copy_args(&["x.webm".into()], Path::new("o.mp4"));
        assert!(a.join(" ").contains("-map 0:v:0? -map 0:a:0?"));
    }

    #[test]
    fn audio_copy_with_cover_and_tags() {
        let spec = AudioSpec {
            format: AudioFormat::M4a,
            quality: AudioQuality::Copy,
            tags: vec![
                ("title", "Song".into()),
                ("artist", "Band".into()),
                ("album", String::new()),
            ],
            cover: Some(PathBuf::from("cover")),
            crop_cover: true,
            duration: 10.0,
            headers: Headers::new(),
        };
        let j = audio_args("src", &spec, Path::new("o.m4a")).join(" ");
        assert!(j.contains("-i src -i cover -map 0:a:0 -map 1:v:0 -c:a copy"));
        assert!(j.contains("crop='min(iw,ih)':'min(iw,ih)',scale='min(1000,iw)':-2"));
        assert!(j.contains("-disposition:v:0 attached_pic"));
        assert!(j.contains("-metadata title=Song -metadata artist=Band -movflags"));
        assert!(!j.contains("album="));
        assert!(j.ends_with("-f mp4 o.m4a"));
    }

    #[test]
    fn mp3_v0_with_headers() {
        let h = Headers::new().with_referer("https://e.com/");
        let spec = AudioSpec {
            format: AudioFormat::Mp3,
            quality: AudioQuality::Mp3V0,
            tags: vec![],
            cover: None,
            crop_cover: false,
            duration: 0.0,
            headers: h,
        };
        let a = audio_args("https://e.com/a.m3u8", &spec, Path::new("o.mp3"));
        let hv = &a[a.iter().position(|x| x == "-headers").unwrap() + 1];
        assert!(hv.contains("Referer: https://e.com/\r\n"), "{hv}");
        assert!(hv.contains("User-Agent: "), "{hv}");
        assert!(
            a.join(" ")
                .contains("-c:a libmp3lame -q:a 0 -id3v2_version 3 -write_id3v1 1 -f mp3 o.mp3")
        );
    }
}
