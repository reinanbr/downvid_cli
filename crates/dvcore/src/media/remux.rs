//! The built-in remuxer: turns HLS segments, MPEG-TS files and separate
//! video and audio MP4 files into one progressive MP4 without ffmpeg.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::mp4::{self, Fragmented, Mp4Writer, SampleMeta, Source, Tags};
use super::ts::{AdtsSource, MultiFile, TsSource};
use crate::cancel::CancelToken;
use crate::error::{Error, Result};

/// The container of a media segment or file, sniffed from its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SegmentFormat {
    /// Not recognized (WebM, Matroska, raw streams...): needs ffmpeg.
    #[default]
    Unknown,
    /// MPEG transport stream.
    Ts,
    /// Packed AAC (ADTS), optionally behind an ID3 tag.
    Adts,
    /// ISO BMFF: fragmented or progressive MP4.
    Fmp4,
}

impl SegmentFormat {
    /// Lowercase name (`ts`, `adts`, `fmp4`, `unknown`).
    pub fn name(self) -> &'static str {
        match self {
            SegmentFormat::Unknown => "unknown",
            SegmentFormat::Ts => "ts",
            SegmentFormat::Adts => "adts",
            SegmentFormat::Fmp4 => "fmp4",
        }
    }
}

/// Detects the container of `b`. Some sites prepend junk (a fake PNG
/// header) to TS segments, so the TS sync is searched past offset 0.
pub fn sniff(b: &[u8]) -> SegmentFormat {
    if b.len() >= 8 && matches!(&b[4..8], b"ftyp" | b"styp" | b"moof" | b"sidx" | b"moov") {
        return SegmentFormat::Fmp4;
    }
    let start = super::codec::id3_len(b);
    if start + 2 <= b.len() && b[start] == 0xFF && b[start + 1] & 0xF6 == 0xF0 {
        return SegmentFormat::Adts;
    }
    if start == 0 && b.first() == Some(&0x47) {
        return SegmentFormat::Ts;
    }
    let mut i = 0;
    while i + 2 * 188 < b.len() && i < 64 << 10 {
        if b[i] == 0x47 && b[i + 188] == 0x47 && b[i + 376] == 0x47 {
            return SegmentFormat::Ts;
        }
        i += 1;
    }
    SegmentFormat::Unknown
}

/// [`sniff`] on the first 70 KiB of a file.
pub fn sniff_file(path: &Path) -> Result<SegmentFormat> {
    let mut buf = Vec::with_capacity(70 << 10);
    File::open(path)?.take(70 << 10).read_to_end(&mut buf)?;
    Ok(sniff(&buf))
}

/// What went into an MP4.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemuxStats {
    /// Video samples written.
    pub video_frames: u64,
    /// Audio samples written.
    pub audio_frames: u64,
    /// Duration of the result.
    pub duration_ms: u64,
}

/// One HLS rendition already on disk.
#[derive(Debug, Clone, Default)]
pub struct Rendition {
    /// The `EXT-X-MAP` initialization section (fMP4 renditions).
    pub init: Option<PathBuf>,
    /// Segment files, in playlist order.
    pub segments: Vec<PathBuf>,
    /// Their container (see [`sniff_file`]).
    pub format: SegmentFormat,
}

/// Largest packed-audio segment read into memory.
const MAX_PACKED: u64 = 256 << 20;

fn rendition_source(r: &Rendition, video: bool, audio: bool) -> Result<Box<dyn Source>> {
    let files = r.init.iter().chain(&r.segments).cloned();
    Ok(match r.format {
        SegmentFormat::Fmp4 => Box::new(Fragmented::open(std::io::BufReader::with_capacity(
            256 << 10,
            MultiFile::new(files),
        ))?),
        SegmentFormat::Ts => Box::new(TsSource::new(
            MultiFile::new(r.segments.iter().cloned()),
            video,
            audio,
        )),
        SegmentFormat::Adts => Box::new(AdtsSource::new(r.segments.iter().cloned(), MAX_PACKED)),
        SegmentFormat::Unknown => return Err(needs_ffmpeg("HLS segments")),
    })
}

fn needs_ffmpeg(what: &str) -> Error {
    Error::Media(format!(
        "{what}: container not supported by the built-in remuxer (needs ffmpeg)"
    ))
}

/// Opens one media file (MP4, M4A, TS or ADTS).
fn file_source(path: &Path) -> Result<(Box<dyn Source>, bool)> {
    Ok(match sniff_file(path)? {
        SegmentFormat::Fmp4 => (mp4::open_file(path)?, true),
        SegmentFormat::Ts => (
            Box::new(TsSource::new(File::open(path)?, true, true)),
            false,
        ),
        SegmentFormat::Adts => (
            Box::new(AdtsSource::new([path.to_path_buf()], MAX_PACKED)),
            false,
        ),
        SegmentFormat::Unknown => return Err(needs_ffmpeg(&path.display().to_string())),
    })
}

/// Joins HLS renditions into one MP4: the video rendition (with its own
/// audio when `audio` is `None`) and an optional separate audio rendition.
/// All inputs are shifted by the earliest timestamp, since HLS renditions
/// share one timeline.
pub fn remux_hls(
    video: &Rendition,
    audio: Option<&Rendition>,
    out: &Path,
    cancel: &CancelToken,
) -> Result<RemuxStats> {
    if video.segments.is_empty() {
        return Err(Error::Media("no video segments".into()));
    }
    let mut inputs = vec![Input::new(
        rendition_source(video, true, audio.is_none())?,
        true,
        audio.is_none(),
        false,
    )];
    if let Some(a) = audio.filter(|a| !a.segments.is_empty()) {
        inputs.push(Input::new(
            rendition_source(a, false, true)?,
            false,
            true,
            false,
        ));
    }
    mux(inputs, out, None, cancel)
}

/// Joins a video file and an audio file (MP4/M4A/TS/ADTS) into one MP4,
/// copying the streams. The video's own audio, if any, is dropped.
pub fn merge(video: &Path, audio: &Path, out: &Path, cancel: &CancelToken) -> Result<RemuxStats> {
    let (v, vm) = file_source(video)?;
    let (a, am) = file_source(audio)?;
    mux(
        vec![
            Input::new(v, true, false, vm),
            Input::new(a, false, true, am),
        ],
        out,
        None,
        cancel,
    )
}

/// Rewrites a single media file (a TS download, an fMP4) as a progressive
/// MP4, keeping one video and one audio stream.
pub fn remux(input: &Path, out: &Path, cancel: &CancelToken) -> Result<RemuxStats> {
    let (s, m) = file_source(input)?;
    mux(vec![Input::new(s, true, true, m)], out, None, cancel)
}

/// Copies the audio stream of `input` into an M4A with optional tags and
/// cover. The stream must already be AAC (or another MP4-compatible codec);
/// converting to MP3 needs ffmpeg.
pub fn remux_audio(
    input: &Path,
    out: &Path,
    tags: Option<Tags>,
    cancel: &CancelToken,
) -> Result<RemuxStats> {
    let (s, m) = file_source(input)?;
    mux(vec![Input::new(s, false, true, m)], out, tags, cancel)
}

enum Map {
    Unseen,
    Skip,
    Out(usize, u64),
}

struct Input {
    src: Box<dyn Source>,
    video: bool,
    audio: bool,
    mp4: bool,
    map: Vec<Map>,
    pending: Option<(SampleMeta, Vec<u8>)>,
    done: bool,
}

impl Input {
    fn new(src: Box<dyn Source>, video: bool, audio: bool, mp4: bool) -> Self {
        Input {
            src,
            video,
            audio,
            mp4,
            map: Vec::new(),
            pending: None,
            done: false,
        }
    }

    fn wants(&self, handler: &[u8; 4]) -> bool {
        match handler {
            b"vide" => self.video,
            b"soun" => self.audio,
            _ => false,
        }
    }

    fn time(&self, m: &SampleMeta) -> f64 {
        m.dts as f64 / f64::from(self.src.tracks()[m.track].timescale)
    }

    /// Loads the next wanted sample into `pending`.
    fn advance(&mut self) -> Result<()> {
        while self.pending.is_none() && !self.done {
            let mut buf = Vec::new();
            match self.src.next_sample(&mut buf)? {
                None => self.done = true,
                Some(m) => {
                    let h = self.src.tracks()[m.track].handler;
                    if self.wants(&h) {
                        self.pending = Some((m, buf));
                    }
                }
            }
        }
        Ok(())
    }
}

fn mux(
    mut inputs: Vec<Input>,
    out: &Path,
    tags: Option<Tags>,
    cancel: &CancelToken,
) -> Result<RemuxStats> {
    for i in &mut inputs {
        i.advance()?;
    }
    // One base for all inputs (HLS renditions share a timeline), unless
    // their starts are too far apart to be on the same one: then each input
    // starts at zero.
    let starts: Vec<f64> = inputs
        .iter()
        .map(|i| i.pending.as_ref().map_or(f64::INFINITY, |(m, _)| i.time(m)))
        .collect();
    let finite = || starts.iter().copied().filter(|s| s.is_finite());
    let lo = finite().fold(f64::INFINITY, f64::min);
    let hi = finite().fold(f64::NEG_INFINITY, f64::max);
    let bases: Vec<f64> = if !lo.is_finite() {
        vec![0.0; inputs.len()]
    } else if hi - lo > 1.0 {
        starts
            .iter()
            .map(|s| if s.is_finite() { *s } else { 0.0 })
            .collect()
    } else {
        vec![lo; inputs.len()]
    };
    let mut w = Mp4Writer::create(out)?;
    if let Some(t) = tags {
        w.set_tags(t);
    }
    let mut taken: Vec<[u8; 4]> = Vec::new();
    let mut st = RemuxStats::default();
    let mut n = 0u64;
    loop {
        let next = inputs
            .iter()
            .enumerate()
            .filter_map(|(k, i)| i.pending.as_ref().map(|(m, _)| (k, i.time(m))))
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let Some((k, _)) = next else { break };
        n += 1;
        if n.is_multiple_of(256) {
            cancel.check()?;
        }
        let input = &mut inputs[k];
        let (m, data) = input.pending.take().expect("pending");
        if input.map.len() <= m.track {
            input.map.resize_with(m.track + 1, || Map::Unseen);
        }
        if matches!(input.map[m.track], Map::Unseen) {
            let t = &input.src.tracks()[m.track];
            input.map[m.track] = if taken.contains(&t.handler) {
                Map::Skip
            } else {
                taken.push(t.handler);
                let o = w.add_track(t.handler, t.timescale);
                w.set_entry(o, t.entry.clone());
                if input.mp4 {
                    w.set_media_time(o, t.media_time);
                }
                Map::Out(o, (bases[k] * f64::from(t.timescale)).round() as u64)
            };
        }
        if let Map::Out(o, b) = input.map[m.track] {
            let video = input.src.tracks()[m.track].handler == *b"vide";
            w.write(o, m.dts.saturating_sub(b), m.cts, m.sync, m.duration, &data)?;
            if video {
                st.video_frames += 1;
            } else {
                st.audio_frames += 1;
            }
        }
        input.advance()?;
    }
    if st.video_frames + st.audio_frames == 0 {
        drop(w);
        let _ = std::fs::remove_file(out);
        return Err(Error::Media(
            "no H.264/H.265/AAC/MP3 frames found in the input".into(),
        ));
    }
    st.duration_ms = w.finish()?;
    Ok(st)
}

#[cfg(test)]
#[path = "remux_tests.rs"]
mod tests;
