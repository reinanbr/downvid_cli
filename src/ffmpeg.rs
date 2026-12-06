//! ffmpeg invocations: stream copy into MP4 (merges, HLS) and the audio
//! pass (copy/encode + tags + square cover). Port of the app's Go `media`
//! package.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

use crate::model::{AudioFormat, AudioQuality};
use crate::net::Headers;

#[derive(Debug, Clone)]
pub struct FFmpeg {
    pub path: PathBuf,
}

/// An "audio only" output.
#[derive(Debug, Clone)]
pub struct AudioSpec {
    pub format: AudioFormat,
    pub quality: AudioQuality,
    /// title, artist, album, album_artist, date, track
    pub tags: Vec<(&'static str, String)>,
    pub cover: Option<PathBuf>,
    /// Center-crop the cover to a square (video thumbnails).
    pub crop_cover: bool,
    /// Seconds, for progress.
    pub duration: f64,
    /// When the input is an http(s) URL (HLS read by ffmpeg).
    pub headers: Headers,
}

impl FFmpeg {
    /// Joins the inputs (a video-only and an audio-only stream, or one
    /// file in another container) into an MP4 without re-encoding.
    pub fn copy_to_mp4(&self, inputs: &[&Path], out: &Path) -> Result<()> {
        self.run(&copy_args(inputs, out))
    }

    fn run(&self, args: &[String]) -> Result<()> {
        debug_cmd(&self.path, args);
        let out = Command::new(&self.path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("could not run {}", self.path.display()))?;
        if !out.status.success() {
            bail!(
                "ffmpeg failed: {}",
                tail(&String::from_utf8_lossy(&out.stderr))
            );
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
        mut progress: impl FnMut(f64),
    ) -> Result<()> {
        let args = audio_args(input, spec, out);
        debug_cmd(&self.path, &args);
        let mut child = Command::new(&self.path)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("could not run {}", self.path.display()))?;
        // stderr is drained on a thread so ffmpeg never blocks on it.
        let mut stderr = child.stderr.take().unwrap();
        let err_thread = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            s
        });
        // -progress writes key=value lines; out_time_us is the position.
        let stdout = child.stdout.take().unwrap();
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(v) = line.strip_prefix("out_time_us=")
                && let Ok(us) = v.trim().parse::<i64>()
                && us > 0
                && spec.duration > 0.0
            {
                progress((us as f64 / 1e6 / spec.duration).min(1.0));
            }
        }
        let status = child.wait()?;
        let err = err_thread.join().unwrap_or_default();
        if !status.success() {
            bail!("ffmpeg failed: {}", tail(&err));
        }
        Ok(())
    }

    /// `ffmpeg -version`'s first line.
    pub fn version(&self) -> Result<String> {
        let out = Command::new(&self.path).arg("-version").output()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(|l| l.to_string())
            .ok_or_else(|| anyhow!("no version output"))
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

fn copy_args(inputs: &[&Path], out: &Path) -> Vec<String> {
    let mut a = base_args();
    for i in inputs {
        a.push(s("-i"));
        a.push(i.to_string_lossy().into_owned());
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
    if input.starts_with("http") && !spec.headers.is_empty() {
        let h: String = spec
            .headers
            .iter()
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
        let a = copy_args(
            &[Path::new("v.mp4"), Path::new("a.m4a")],
            Path::new("out.mp4"),
        );
        let j = a.join(" ");
        assert!(j.contains(
            "-i v.mp4 -i a.m4a -map 0:v:0 -map 1:a:0 -c copy -movflags +faststart -f mp4 out.mp4"
        ));
        let a = copy_args(&[Path::new("x.webm")], Path::new("o.mp4"));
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
        let mut h = Headers::new();
        h.insert("Referer".into(), "https://e.com/".into());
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
        assert_eq!(
            a[a.iter().position(|x| x == "-headers").unwrap() + 1],
            "Referer: https://e.com/\r\n"
        );
        assert!(
            a.join(" ")
                .contains("-c:a libmp3lame -q:a 0 -id3v2_version 3 -write_id3v1 1 -f mp3 o.mp3")
        );
    }
}
