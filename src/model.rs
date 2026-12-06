//! The download option shared by every extractor (yt-dlp, page scan).

use crate::net::Headers;

/// How an option is downloaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A single MP4 file, saved as is.
    Mp4,
    /// Separate video + audio streams (or a non-MP4 container) joined by
    /// `ffmpeg -c copy` into an MP4.
    Merge,
    /// An HLS playlist: segments fetched in parallel, then copied into an MP4.
    Hls,
    /// Audio only: copied or encoded to M4A/MP3 with tags and cover.
    Audio,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Mp4 => "mp4",
            Kind::Merge => "merge",
            Kind::Hls => "hls",
            Kind::Audio => "audio",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    M4a,
    Mp3,
}

impl AudioFormat {
    pub fn ext(self) -> &'static str {
        match self {
            AudioFormat::M4a => "m4a",
            AudioFormat::Mp3 => "mp3",
        }
    }
}

/// What ffmpeg does with the audio stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioQuality {
    /// The source stream copied as is (lossless, instant).
    Copy,
    Aac256,
    Mp3_320,
    Mp3V0,
}

#[derive(Debug, Clone)]
pub struct DlOption {
    pub kind: Kind,
    pub label: String,
    pub url: String,
    /// Separate audio stream (Merge) or rendition (Hls).
    pub audio_url: Option<String>,
    pub headers: Headers,
    /// Cap for each Range request (yt-dlp's `http_chunk_size`: YouTube
    /// throttles larger ranges).
    pub chunk_size: Option<u64>,
    pub height: u32,
    pub fps: f64,
    pub vcodec: String,
    pub size: Option<u64>,
    pub size_exact: bool,
    pub duration: f64,
    pub audio_format: Option<AudioFormat>,
    pub audio_quality: Option<AudioQuality>,
    /// Audio option whose source is an HLS playlist (read by ffmpeg).
    pub source_hls: bool,
}

impl DlOption {
    pub fn new(kind: Kind, url: impl Into<String>) -> Self {
        DlOption {
            kind,
            label: String::new(),
            url: url.into(),
            audio_url: None,
            headers: Headers::new(),
            chunk_size: None,
            height: 0,
            fps: 0.0,
            vcodec: String::new(),
            size: None,
            size_exact: false,
            duration: 0.0,
            audio_format: None,
            audio_quality: None,
            source_hls: false,
        }
    }

    pub fn ext(&self) -> &'static str {
        match self.audio_format {
            Some(f) if self.kind == Kind::Audio => f.ext(),
            _ => "mp4",
        }
    }

    /// "12.3 MB" or "~12 MB" (estimated) or "?".
    pub fn size_label(&self) -> String {
        match self.size {
            Some(n) if self.size_exact => human_bytes(n),
            Some(n) => format!("~{}", human_bytes(n)),
            None => "?".into(),
        }
    }
}

pub fn human_bytes(n: u64) -> String {
    let f = n as f64;
    if f >= 1e9 {
        format!("{:.2} GB", f / 1e9)
    } else if f >= 1e6 {
        format!("{:.1} MB", f / 1e6)
    } else if f >= 1e3 {
        format!("{:.0} KB", f / 1e3)
    } else {
        format!("{n} B")
    }
}

pub fn human_duration(sec: f64) -> String {
    let s = sec.round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_durations() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(3_600_000), "3.6 MB");
        assert_eq!(human_bytes(2_500_000_000), "2.50 GB");
        assert_eq!(human_duration(225.4), "3:45");
        assert_eq!(human_duration(3725.0), "1:02:05");
    }

    #[test]
    fn size_label_marks_estimates() {
        let mut o = DlOption::new(Kind::Mp4, "u");
        assert_eq!(o.size_label(), "?");
        o.size = Some(1_000_000);
        assert_eq!(o.size_label(), "~1.0 MB");
        o.size_exact = true;
        assert_eq!(o.size_label(), "1.0 MB");
    }
}
