//! MPEG-TS demuxer (PAT, PMT, PES) and the packed-audio (ADTS) reader of
//! HLS, both yielding samples for the MP4 writer.
//!
//! Supported streams: H.264 (0x1B), H.265 (0x24), AAC in ADTS (0x0F) and
//! MPEG audio (0x03, 0x04). Timestamps are unwrapped (33 bits) and timeline
//! jumps (HLS discontinuities) are stitched so the output stays continuous.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use super::codec::{
    ParamSets, VideoCodec, avc1_entry, hev1_entry, mp4a_entry, mpeg_audio_header, split_adts,
    split_annexb, strip_id3,
};
use super::mp4::{InTrack, SampleMeta, Source};
use crate::error::Result;

const PACKET: usize = 188;
const WRAP: u64 = 1 << 33;
const CLOCK: u64 = 90_000;

/// Reads several files as one stream.
pub(crate) struct MultiFile {
    files: VecDeque<PathBuf>,
    cur: Option<File>,
}

impl MultiFile {
    pub(crate) fn new(files: impl IntoIterator<Item = PathBuf>) -> Self {
        MultiFile {
            files: files.into_iter().collect(),
            cur: None,
        }
    }
}

impl Read for MultiFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.cur.is_none() {
                match self.files.pop_front() {
                    Some(p) => self.cur = Some(File::open(p)?),
                    None => return Ok(0),
                }
            }
            let n = self.cur.as_mut().map_or(Ok(0), |f| f.read(buf))?;
            if n > 0 {
                return Ok(n);
            }
            self.cur = None;
        }
    }
}

/// Picks the 33-bit wrap of `v` closest to `last`.
pub(crate) fn unwrap_ts(last: Option<u64>, v: u64) -> u64 {
    let Some(last) = last else {
        return v;
    };
    let mut c = (last & !(WRAP - 1)) | (v & (WRAP - 1));
    if c + WRAP / 2 < last {
        c += WRAP;
    } else if c > last + WRAP / 2 && c >= WRAP {
        c -= WRAP;
    }
    c
}

/// Stitches timeline jumps: keeps one offset for the whole input.
#[derive(Default)]
struct Timeline {
    offset: i64,
}

impl Timeline {
    /// Maps a 90 kHz time; `last` is the stream's previous mapped time.
    fn map(&mut self, t: u64, last: Option<u64>, step: u64) -> u64 {
        let v = (t as i64 + self.offset).max(0) as u64;
        if let Some(l) = last
            && (v + CLOCK < l || v > l + 10 * CLOCK)
        {
            let want = l + step.max(1);
            self.offset += want as i64 - v as i64;
            return want;
        }
        v
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Video(VideoCodec),
    Aac,
    Mpa,
}

struct Stream {
    kind: Kind,
    track: Option<usize>,
    pes: Vec<u8>,
    pts: Option<u64>,
    dts: Option<u64>,
    raw_last: Option<u64>,
    ps: ParamSets,
    keyed: bool,
    last: Option<u64>,
    step: u64,
    next_audio: Option<u64>,
    rate: u32,
}

/// An MPEG-TS input, read sequentially.
pub(crate) struct TsSource<R> {
    r: R,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    pmt: Option<u16>,
    streams: HashMap<u16, Stream>,
    tracks: Vec<InTrack>,
    queue: VecDeque<(SampleMeta, Vec<u8>)>,
    timeline: Timeline,
    video: bool,
    audio: bool,
}

impl<R: Read> TsSource<R> {
    /// `video` / `audio` select the streams to read.
    pub(crate) fn new(r: R, video: bool, audio: bool) -> Self {
        TsSource {
            r,
            buf: Vec::with_capacity(PACKET * 512),
            pos: 0,
            eof: false,
            pmt: None,
            streams: HashMap::new(),
            tracks: Vec::new(),
            queue: VecDeque::new(),
            timeline: Timeline::default(),
            video,
            audio,
        }
    }

    /// The next 188-byte packet, resyncing over junk; `None` at the end.
    fn packet(&mut self) -> Result<Option<[u8; PACKET]>> {
        loop {
            if self.buf.len() - self.pos < 2 * PACKET + 1 && !self.eof {
                self.buf.drain(..self.pos);
                self.pos = 0;
                let old = self.buf.len();
                self.buf.resize(old + PACKET * 512, 0);
                let n = self.r.read(&mut self.buf[old..])?;
                self.buf.truncate(old + n);
                if n == 0 {
                    self.eof = true;
                }
                continue;
            }
            let rest = &self.buf[self.pos..];
            if rest.len() < PACKET {
                return Ok(None);
            }
            let synced = rest[0] == 0x47 && (rest.len() <= PACKET || rest[PACKET] == 0x47);
            if synced {
                let mut p = [0u8; PACKET];
                p.copy_from_slice(&rest[..PACKET]);
                self.pos += PACKET;
                return Ok(Some(p));
            }
            match rest[1..].iter().position(|&b| b == 0x47) {
                Some(i) => self.pos += 1 + i,
                None => self.pos = self.buf.len(),
            }
        }
    }

    fn fill(&mut self) -> Result<()> {
        while self.queue.is_empty() {
            let Some(p) = self.packet()? else {
                let pids: Vec<u16> = self.streams.keys().copied().collect();
                for pid in pids {
                    self.flush(pid);
                }
                return Ok(());
            };
            self.handle(&p);
        }
        Ok(())
    }

    fn handle(&mut self, p: &[u8; PACKET]) {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        let pusi = p[1] & 0x40 != 0;
        let afc = (p[3] >> 4) & 3;
        if afc & 1 == 0 {
            return;
        }
        let mut off = 4;
        if afc & 2 != 0 {
            off += 1 + usize::from(p[4]);
        }
        if off >= PACKET {
            return;
        }
        let payload = &p[off..];
        if pid == 0 {
            if pusi {
                self.pat(payload);
            }
            return;
        }
        if Some(pid) == self.pmt {
            if pusi {
                self.pmt(payload);
            }
            return;
        }
        if !self.streams.contains_key(&pid) {
            return;
        }
        if pusi {
            self.flush(pid);
            let s = self.streams.get_mut(&pid).expect("stream");
            if payload.len() < 9 || payload[..3] != [0, 0, 1] {
                return;
            }
            let flags = payload[7];
            let hlen = usize::from(payload[8]);
            let read = |b: &[u8]| -> u64 {
                (u64::from(b[0] >> 1 & 7) << 30)
                    | (u64::from(b[1]) << 22)
                    | (u64::from(b[2] >> 1) << 15)
                    | (u64::from(b[3]) << 7)
                    | u64::from(b[4] >> 1)
            };
            if flags & 0x80 != 0 && payload.len() >= 14 {
                let v = unwrap_ts(s.raw_last, read(&payload[9..14]));
                s.raw_last = Some(v);
                s.pts = Some(v);
                s.dts = Some(v);
            }
            if flags & 0x40 != 0 && payload.len() >= 19 {
                let v = unwrap_ts(s.raw_last, read(&payload[14..19]));
                s.dts = Some(v);
            }
            // Timeline jumps are found here, in file order: PES of other
            // streams may be flushed later.
            if let (Some(p), Some(d)) = (s.pts, s.dts) {
                let m = self.timeline.map(d, s.last, s.step);
                if matches!(s.kind, Kind::Video(_))
                    && let Some(l) = s.last
                    && m > l
                {
                    s.step = (m - l).min(CLOCK);
                }
                s.last = Some(m);
                s.dts = Some(m);
                s.pts = Some((p + m).saturating_sub(d));
            }
            if let Some(d) = payload.get(9 + hlen..) {
                s.pes.extend_from_slice(d);
            }
        } else if let Some(s) = self.streams.get_mut(&pid)
            && (s.pts.is_some() || !s.pes.is_empty())
        {
            s.pes.extend_from_slice(payload);
        }
    }

    fn pat(&mut self, payload: &[u8]) {
        let Some(sec) = section(payload) else { return };
        let mut i = 8;
        while i + 4 <= sec.len().saturating_sub(4) {
            let program = u16::from_be_bytes([sec[i], sec[i + 1]]);
            let pid = (u16::from(sec[i + 2] & 0x1F) << 8) | u16::from(sec[i + 3]);
            if program != 0 {
                self.pmt = Some(pid);
                return;
            }
            i += 4;
        }
    }

    fn pmt(&mut self, payload: &[u8]) {
        let Some(sec) = section(payload) else { return };
        if sec.len() < 16 || sec[0] != 2 {
            return;
        }
        let pil = (usize::from(sec[10] & 0x0F) << 8) | usize::from(sec[11]);
        let end = sec.len() - 4;
        let mut i = 12 + pil;
        let mut have_video = self
            .streams
            .values()
            .any(|s| matches!(s.kind, Kind::Video(_)));
        let mut have_audio = self
            .streams
            .values()
            .any(|s| !matches!(s.kind, Kind::Video(_)));
        while i + 5 <= end {
            let st = sec[i];
            let pid = (u16::from(sec[i + 1] & 0x1F) << 8) | u16::from(sec[i + 2]);
            let es = (usize::from(sec[i + 3] & 0x0F) << 8) | usize::from(sec[i + 4]);
            i += 5 + es;
            if self.streams.contains_key(&pid) {
                continue;
            }
            let kind = match st {
                0x1B => Kind::Video(VideoCodec::H264),
                0x24 => Kind::Video(VideoCodec::H265),
                0x0F => Kind::Aac,
                0x03 | 0x04 => Kind::Mpa,
                _ => continue,
            };
            let video = matches!(kind, Kind::Video(_));
            // One stream of each kind.
            if video && (!self.video || have_video) || !video && (!self.audio || have_audio) {
                continue;
            }
            have_video |= video;
            have_audio |= !video;
            self.streams.insert(
                pid,
                Stream {
                    kind,
                    track: None,
                    pes: Vec::new(),
                    pts: None,
                    dts: None,
                    raw_last: None,
                    ps: ParamSets::default(),
                    keyed: false,
                    last: None,
                    step: 3000,
                    next_audio: None,
                    rate: 0,
                },
            );
        }
    }

    fn flush(&mut self, pid: u16) {
        let Some(s) = self.streams.get_mut(&pid) else {
            return;
        };
        let data = std::mem::take(&mut s.pes);
        let (Some(pts), Some(dts)) = (s.pts.take(), s.dts.take()) else {
            return;
        };
        if data.is_empty() {
            return;
        }
        match s.kind {
            Kind::Video(codec) => {
                let mut sample = Vec::with_capacity(data.len() + 16);
                let mut key = false;
                for nal in split_annexb(&data) {
                    let t = codec.nal_type(nal);
                    if codec.is_aud(t) {
                        continue;
                    }
                    s.ps.note(codec, nal);
                    let is_ps = match codec {
                        VideoCodec::H264 => t == 7 || t == 8,
                        VideoCodec::H265 => (32..=34).contains(&t),
                    };
                    if is_ps {
                        continue;
                    }
                    key |= codec.is_key(t);
                    sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    sample.extend_from_slice(nal);
                }
                if sample.is_empty() {
                    return;
                }
                if s.track.is_none() {
                    if !key || !s.ps.complete(codec) {
                        return;
                    }
                    let entry = match codec {
                        VideoCodec::H264 => avc1_entry(&s.ps),
                        VideoCodec::H265 => hev1_entry(&s.ps),
                    };
                    let Some((entry, _, _)) = entry else { return };
                    self.tracks.push(new_track(*b"vide", CLOCK as u32, entry));
                    s.track = Some(self.tracks.len() - 1);
                    s.keyed = true;
                }
                let cts = pts.saturating_sub(dts).min(i32::MAX as u64) as i32;
                let d = dts;
                self.queue.push_back((
                    SampleMeta {
                        track: s.track.expect("track"),
                        dts: d,
                        cts,
                        duration: 0,
                        sync: key,
                    },
                    sample,
                ));
            }
            Kind::Aac => {
                let t = pts;
                let mut frames = Vec::new();
                split_adts(&data, |f| {
                    frames.push((f.payload.to_vec(), f.sample_rate, f.channels, f.asc()))
                });
                let Some(&(_, rate, ch, asc)) = frames.first() else {
                    return;
                };
                if s.track.is_none() {
                    self.tracks.push(new_track(
                        *b"soun",
                        rate,
                        mp4a_entry(rate, u16::from(ch), Some(&asc), 0),
                    ));
                    s.track = Some(self.tracks.len() - 1);
                    s.rate = rate;
                }
                s.step = 1024 * CLOCK / u64::from(s.rate.max(1)) * frames.len() as u64;
                push_audio(&mut self.queue, s, t, 1024, frames.into_iter().map(|f| f.0));
            }
            Kind::Mpa => {
                let Some(h) = mpeg_audio_header(&data) else {
                    return;
                };
                let t = pts;
                if s.track.is_none() {
                    self.tracks.push(new_track(
                        *b"soun",
                        h.sample_rate,
                        mp4a_entry(h.sample_rate, h.channels, None, 0),
                    ));
                    s.track = Some(self.tracks.len() - 1);
                    s.rate = h.sample_rate;
                }
                let frames = split_mpa(&data);
                s.step = u64::from(h.samples_per_frame) * CLOCK / u64::from(s.rate.max(1))
                    * frames.len() as u64;
                push_audio(
                    &mut self.queue,
                    s,
                    t,
                    h.samples_per_frame,
                    frames.into_iter(),
                );
            }
        }
    }
}

fn new_track(handler: [u8; 4], timescale: u32, entry: Vec<u8>) -> InTrack {
    InTrack {
        id: 0,
        handler,
        timescale,
        entry,
        media_time: 0,
        trex: (0, 0, 0),
    }
}

/// Queues audio frames from one PES: timestamps continue the previous PES
/// unless they drift by more than two frames.
fn push_audio(
    queue: &mut VecDeque<(SampleMeta, Vec<u8>)>,
    s: &mut Stream,
    t90k: u64,
    frame: u32,
    frames: impl Iterator<Item = Vec<u8>>,
) {
    let rate = u64::from(s.rate.max(1));
    let at = t90k * rate / CLOCK;
    let mut dts = match s.next_audio {
        Some(n) if n.abs_diff(at) <= 2 * u64::from(frame) => n,
        _ => at,
    };
    for f in frames {
        queue.push_back((
            SampleMeta {
                track: s.track.expect("track"),
                dts,
                cts: 0,
                duration: frame,
                sync: true,
            },
            f,
        ));
        dts += u64::from(frame);
    }
    s.next_audio = Some(dts);
}

/// The PSI section of a payload (after the pointer field), CRC included.
fn section(payload: &[u8]) -> Option<&[u8]> {
    let start = 1 + usize::from(*payload.first()?);
    let sec = payload.get(start..)?;
    let len = (usize::from(*sec.get(1)? & 0x0F) << 8) | usize::from(*sec.get(2)?);
    sec.get(..3 + len)
}

/// Bytes of the MPEG audio frame at the start of `b`.
fn mpa_frame_len(b: &[u8]) -> Option<usize> {
    const BR_V1_L3: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const BR_V1_L2: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ];
    const BR_V1_L1: [u32; 15] = [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ];
    const BR_V2_L1: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ];
    const BR_V2_L23: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    if b.len() < 4 || b[0] != 0xFF || b[1] & 0xE0 != 0xE0 {
        return None;
    }
    let h = mpeg_audio_header(&b[..4])?;
    let version = (b[1] >> 3) & 3;
    let layer = (b[1] >> 1) & 3;
    let bi = usize::from(b[2] >> 4);
    let pad = u32::from((b[2] >> 1) & 1);
    let br = *match (version == 3, layer) {
        (true, 3) => &BR_V1_L1,
        (true, 2) => &BR_V1_L2,
        (true, _) => &BR_V1_L3,
        (false, 3) => &BR_V2_L1,
        (false, _) => &BR_V2_L23,
    }
    .get(bi)?;
    if br == 0 {
        return None;
    }
    let n = if layer == 3 {
        (12 * br * 1000 / h.sample_rate + pad) * 4
    } else {
        let slot = if layer == 1 && version != 3 { 72 } else { 144 };
        slot * br * 1000 / h.sample_rate + pad
    };
    Some(n as usize)
}

fn split_mpa(mut b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while b.len() >= 4 {
        match mpa_frame_len(b) {
            Some(n) if n >= 4 && n <= b.len() => {
                out.push(b[..n].to_vec());
                b = &b[n..];
            }
            _ => match b[1..].iter().position(|&x| x == 0xFF) {
                Some(i) => b = &b[1 + i..],
                None => break,
            },
        }
    }
    out
}

impl<R: Read> Source for TsSource<R> {
    fn tracks(&self) -> &[InTrack] {
        &self.tracks
    }

    fn next_sample(&mut self, buf: &mut Vec<u8>) -> Result<Option<SampleMeta>> {
        self.fill()?;
        Ok(self.queue.pop_front().map(|(m, d)| {
            *buf = d;
            m
        }))
    }
}

/// Packed audio of HLS: ADTS files, each behind an ID3 tag that carries its
/// 90 kHz start time.
pub(crate) struct AdtsSource {
    files: VecDeque<PathBuf>,
    tracks: Vec<InTrack>,
    stream: Stream,
    timeline: Timeline,
    queue: VecDeque<(SampleMeta, Vec<u8>)>,
    max_file: u64,
}

impl AdtsSource {
    pub(crate) fn new(files: impl IntoIterator<Item = PathBuf>, max_file: u64) -> Self {
        AdtsSource {
            files: files.into_iter().collect(),
            tracks: Vec::new(),
            stream: Stream {
                kind: Kind::Aac,
                track: None,
                pes: Vec::new(),
                pts: None,
                dts: None,
                raw_last: None,
                ps: ParamSets::default(),
                keyed: false,
                last: None,
                step: 0,
                next_audio: None,
                rate: 0,
            },
            timeline: Timeline::default(),
            queue: VecDeque::new(),
            max_file,
        }
    }

    fn fill(&mut self) -> Result<()> {
        while self.queue.is_empty() {
            let Some(p) = self.files.pop_front() else {
                return Ok(());
            };
            let mut data = Vec::new();
            File::open(&p)?.take(self.max_file).read_to_end(&mut data)?;
            let (body, ts) = strip_id3(&data);
            let s = &mut self.stream;
            let mut frames = Vec::new();
            split_adts(body, |f| {
                frames.push((f.payload.to_vec(), f.sample_rate, f.channels, f.asc()))
            });
            let Some(&(_, rate, ch, asc)) = frames.first() else {
                continue;
            };
            if s.track.is_none() {
                self.tracks.push(new_track(
                    *b"soun",
                    rate,
                    mp4a_entry(rate, u16::from(ch), Some(&asc), 0),
                ));
                s.track = Some(0);
                s.rate = rate;
            }
            let expected = s.next_audio.map(|n| n * CLOCK / u64::from(s.rate.max(1)));
            let raw = ts.map(|t| unwrap_ts(s.raw_last, t));
            s.raw_last = raw.or(s.raw_last);
            let t = match raw {
                Some(t) => self.timeline.map(t, s.last, s.step),
                None => expected.unwrap_or(0),
            };
            s.last = Some(t);
            s.step = 1024 * CLOCK / u64::from(s.rate.max(1)) * frames.len() as u64;
            push_audio(&mut self.queue, s, t, 1024, frames.into_iter().map(|f| f.0));
        }
        Ok(())
    }
}

impl Source for AdtsSource {
    fn tracks(&self) -> &[InTrack] {
        &self.tracks
    }

    fn next_sample(&mut self, buf: &mut Vec<u8>) -> Result<Option<SampleMeta>> {
        self.fill()?;
        Ok(self.queue.pop_front().map(|(m, d)| {
            *buf = d;
            m
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwrap_handles_the_33_bit_wrap() {
        assert_eq!(unwrap_ts(None, 5), 5);
        assert_eq!(unwrap_ts(Some(WRAP - 10), 20), WRAP + 20);
        assert_eq!(unwrap_ts(Some(WRAP + 20), WRAP - 10), WRAP - 10);
        assert_eq!(unwrap_ts(Some(1000), 2000), 2000);
    }

    #[test]
    fn timeline_stitches_jumps() {
        const S: u64 = 20 * CLOCK;
        let mut t = Timeline::default();
        assert_eq!(t.map(S, None, 3000), S);
        assert_eq!(t.map(S + 3000, Some(S), 3000), S + 3000);
        // Small reorderings are kept.
        assert_eq!(t.map(S + 2000, Some(S + 3000), 3000), S + 2000);
        // Discontinuity: time goes back 5 s.
        assert_eq!(t.map(S - 5 * CLOCK, Some(S + 3000), 3000), S + 6000);
        assert_eq!(t.map(S - 5 * CLOCK + 3000, Some(S + 6000), 3000), S + 9000);
        // A jump forward past 10 s is stitched too.
        assert_eq!(t.map(S + 30 * CLOCK, Some(S + 9000), 3000), S + 12000);
    }

    #[test]
    fn mpeg_audio_frames_are_split() {
        // MPEG-1 Layer III, 128 kbps, 44.1 kHz: 417 bytes (no padding).
        let mut f = vec![0xFF, 0xFB, 0x90, 0x64];
        f.resize(417, 0);
        let mut b = f.clone();
        b.extend_from_slice(&f);
        assert_eq!(mpa_frame_len(&f), Some(417));
        assert_eq!(split_mpa(&b).len(), 2);
    }
}
