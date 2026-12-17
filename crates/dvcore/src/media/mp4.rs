//! ISO BMFF (MP4) boxes: a streaming progressive-MP4 writer and readers for
//! progressive and fragmented MP4 inputs.
//!
//! The writer streams samples into one `mdat` and keeps only the sample
//! tables (about 12 bytes per sample) in memory; `moov` is written at the
//! end. Sample entries of MP4 inputs are copied verbatim, so any codec an
//! MP4 can hold passes through (H.264, H.265, AV1, VP9, AAC, Opus, AC-3...).

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::error::{Error, Result};

// ------------------------------------------------------------------ boxes

/// Builds one box; the size is patched by [`finish`](BoxBuf::finish).
pub(crate) struct BoxBuf(Vec<u8>);

impl BoxBuf {
    pub(crate) fn new(kind: &[u8; 4]) -> Self {
        let mut v = Vec::with_capacity(64);
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(kind);
        BoxBuf(v)
    }

    pub(crate) fn full(kind: &[u8; 4], version: u8, flags: u32) -> Self {
        let mut b = Self::new(kind);
        b.u32((u32::from(version) << 24) | (flags & 0xFF_FFFF));
        b
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub(crate) fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn bytes(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        let n = self.0.len() as u32;
        self.0[..4].copy_from_slice(&n.to_be_bytes());
        self.0
    }
}

/// A VisualSampleEntry (`avc1`, `hev1`...) with child boxes.
pub(crate) fn visual_sample_entry(kind: &[u8; 4], w: u32, h: u32, children: &[Vec<u8>]) -> Vec<u8> {
    let mut e = BoxBuf::new(kind);
    e.bytes(&[0; 6]);
    e.u16(1); // data reference index
    e.bytes(&[0; 16]);
    e.u16(w as u16);
    e.u16(h as u16);
    e.u32(0x0048_0000);
    e.u32(0x0048_0000);
    e.u32(0);
    e.u16(1); // frame count
    e.bytes(&[0; 32]); // compressor name
    e.u16(0x0018);
    e.u16(0xFFFF);
    for c in children {
        e.bytes(c);
    }
    e.finish()
}

/// Width and height of a VisualSampleEntry (0 for other entries).
fn entry_dims(entry: &[u8]) -> (u32, u32) {
    if entry.len() >= 36 {
        (
            u32::from(u16::from_be_bytes([entry[32], entry[33]])),
            u32::from(u16::from_be_bytes([entry[34], entry[35]])),
        )
    } else {
        (0, 0)
    }
}

/// Iterates the child boxes of a payload: (type, body).
pub(crate) fn children(mut b: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        if b.len() < 8 {
            return None;
        }
        let size = u32::from_be_bytes(b[..4].try_into().ok()?) as usize;
        let kind: [u8; 4] = b[4..8].try_into().ok()?;
        let (hdr, size) = match size {
            1 => {
                let s = u64::from_be_bytes(b.get(8..16)?.try_into().ok()?) as usize;
                (16, s)
            }
            0 => (8, b.len()),
            s => (8, s),
        };
        if size < hdr || size > b.len() {
            return None;
        }
        let body = &b[hdr..size];
        b = &b[size..];
        Some((kind, body))
    })
}

fn child<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(b).find(|(k, _)| k == kind).map(|(_, v)| v)
}

fn path<'a>(b: &'a [u8], kinds: &[&[u8; 4]]) -> Option<&'a [u8]> {
    kinds.iter().try_fold(b, |acc, k| child(acc, k))
}

/// A cursor over a box body.
struct Rd<'a>(&'a [u8]);

impl Rd<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }
    /// version and flags of a full box.
    fn full(&mut self) -> Option<(u8, u32)> {
        let v = self.u32()?;
        Some(((v >> 24) as u8, v & 0xFF_FFFF))
    }
}

fn bad(what: &str) -> Error {
    Error::Media(format!("invalid MP4: {what}"))
}

// ------------------------------------------------------------------ writer

/// Tags of an audio file (iTunes `ilst`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tags {
    /// Title.
    pub title: String,
    /// Artist.
    pub artist: String,
    /// Album.
    pub album: String,
    /// Album artist.
    pub album_artist: String,
    /// Year or date.
    pub date: String,
    /// Track number (0 = none).
    pub track: u32,
    /// Copyright (the license the uploader states).
    pub copyright: String,
    /// Comment (the source page).
    pub comment: String,
    /// Cover image (JPEG or PNG bytes).
    pub cover: Option<Vec<u8>>,
}

struct OutTrack {
    handler: [u8; 4],
    timescale: u32,
    entry: Option<Vec<u8>>,
    width: u32,
    height: u32,
    sizes: Vec<u32>,
    stts: Vec<(u32, u32)>,
    ctts: Vec<(u32, i32)>,
    sync: Vec<u32>,
    all_sync: bool,
    chunks: Vec<(u64, u32)>,
    first_dts: Option<u64>,
    last_dts: u64,
    last_delta: u32,
    first_cts: i32,
    media_time: Option<i64>,
}

impl OutTrack {
    fn duration(&self) -> u64 {
        self.stts
            .iter()
            .map(|&(n, d)| u64::from(n) * u64::from(d))
            .sum()
    }
}

/// Streams samples into a progressive MP4 (`moov` at the end).
pub(crate) struct Mp4Writer {
    w: BufWriter<File>,
    pos: u64,
    mdat_start: u64,
    tracks: Vec<OutTrack>,
    last: Option<usize>,
    tags: Option<Tags>,
}

const MOVIE_TS: u64 = 1000;

impl Mp4Writer {
    pub(crate) fn create(path: &Path) -> Result<Self> {
        let mut w = BufWriter::with_capacity(256 << 10, File::create(path)?);
        let mut ftyp = BoxBuf::new(b"ftyp");
        ftyp.bytes(b"isom");
        ftyp.u32(0x200);
        for b in [b"isom", b"iso2", b"avc1", b"mp41"] {
            ftyp.bytes(b);
        }
        let ftyp = ftyp.finish();
        w.write_all(&ftyp)?;
        let mdat_start = ftyp.len() as u64;
        // 64-bit size, patched at the end.
        w.write_all(&1u32.to_be_bytes())?;
        w.write_all(b"mdat")?;
        w.write_all(&0u64.to_be_bytes())?;
        Ok(Mp4Writer {
            w,
            pos: mdat_start + 16,
            mdat_start,
            tracks: Vec::new(),
            last: None,
            tags: None,
        })
    }

    /// Adds a track (`vide` or `soun`); its sample entry may come later.
    pub(crate) fn add_track(&mut self, handler: [u8; 4], timescale: u32) -> usize {
        self.tracks.push(OutTrack {
            handler,
            timescale: timescale.max(1),
            entry: None,
            width: 0,
            height: 0,
            sizes: Vec::new(),
            stts: Vec::new(),
            ctts: Vec::new(),
            sync: Vec::new(),
            all_sync: true,
            chunks: Vec::new(),
            first_dts: None,
            last_dts: 0,
            last_delta: 0,
            first_cts: 0,
            media_time: None,
        });
        self.tracks.len() - 1
    }

    pub(crate) fn set_entry(&mut self, t: usize, entry: Vec<u8>) {
        let (w, h) = entry_dims(&entry);
        let tr = &mut self.tracks[t];
        if tr.handler == *b"vide" {
            tr.width = w;
            tr.height = h;
        }
        tr.entry = Some(entry);
    }

    /// The start of the presentation inside the media (an input's edit list).
    pub(crate) fn set_media_time(&mut self, t: usize, mt: i64) {
        self.tracks[t].media_time = Some(mt);
    }

    pub(crate) fn set_tags(&mut self, tags: Tags) {
        self.tags = Some(tags);
    }

    /// Appends one sample: `dts` in the track's timescale (relative to the
    /// movie start), `cts` the composition offset, `duration` used for the
    /// last sample.
    pub(crate) fn write(
        &mut self,
        t: usize,
        dts: u64,
        cts: i32,
        sync: bool,
        duration: u32,
        data: &[u8],
    ) -> Result<()> {
        self.w.write_all(data)?;
        let tr = &mut self.tracks[t];
        match tr.first_dts {
            None => {
                tr.first_dts = Some(dts);
                tr.first_cts = cts;
            }
            Some(_) => {
                let delta = dts
                    .saturating_sub(tr.last_dts)
                    .clamp(1, u64::from(u32::MAX)) as u32;
                push_run(&mut tr.stts, delta);
                tr.last_delta = delta;
            }
        }
        tr.last_dts = dts;
        if duration > 0 {
            tr.last_delta = duration;
        }
        let n = tr.sizes.len() as u32 + 1;
        tr.sizes.push(data.len() as u32);
        match tr.ctts.last_mut() {
            Some((c, v)) if *v == cts => *c += 1,
            _ => tr.ctts.push((1, cts)),
        }
        if sync {
            tr.sync.push(n);
        } else {
            tr.all_sync = false;
        }
        if self.last == Some(t) && !tr.chunks.is_empty() {
            tr.chunks.last_mut().expect("chunk").1 += 1;
        } else {
            tr.chunks.push((self.pos, 1));
        }
        self.last = Some(t);
        self.pos += data.len() as u64;
        Ok(())
    }

    /// Writes `moov`; returns the duration in milliseconds.
    pub(crate) fn finish(mut self) -> Result<u64> {
        for tr in &mut self.tracks {
            if !tr.sizes.is_empty() {
                let d = if tr.last_delta > 0 { tr.last_delta } else { 1 };
                push_run(&mut tr.stts, d);
            }
        }
        self.tracks
            .retain(|t| !t.sizes.is_empty() && t.entry.is_some());
        // Video first, as players and tools expect.
        self.tracks.sort_by_key(|t| t.handler != *b"vide");
        if self.tracks.is_empty() {
            return Err(Error::Media("no samples to write".into()));
        }
        self.w.flush()?;
        let mut f = self.w.into_inner().map_err(|e| e.into_error())?;
        f.seek(SeekFrom::Start(self.mdat_start + 8))?;
        f.write_all(&(self.pos - self.mdat_start).to_be_bytes())?;
        f.seek(SeekFrom::Start(self.pos))?;
        let (moov, dur) = build_moov(&self.tracks, self.tags.as_ref());
        f.write_all(&moov)?;
        f.sync_all()?;
        Ok(dur)
    }
}

fn push_run(v: &mut Vec<(u32, u32)>, d: u32) {
    match v.last_mut() {
        Some((n, x)) if *x == d => *n += 1,
        _ => v.push((1, d)),
    }
}

fn to_movie(v: u64, ts: u32) -> u64 {
    v * MOVIE_TS / u64::from(ts.max(1))
}

fn build_moov(tracks: &[OutTrack], tags: Option<&Tags>) -> (Vec<u8>, u64) {
    let mut traks = Vec::new();
    let mut movie_dur = 0;
    for (i, tr) in tracks.iter().enumerate() {
        let (b, d) = build_trak(tr, i as u32 + 1);
        movie_dur = movie_dur.max(d);
        traks.push(b);
    }
    let mut moov = BoxBuf::new(b"moov");
    let mut mvhd = BoxBuf::full(b"mvhd", 1, 0);
    mvhd.u64(0);
    mvhd.u64(0);
    mvhd.u32(MOVIE_TS as u32);
    mvhd.u64(movie_dur);
    mvhd.u32(0x0001_0000);
    mvhd.u16(0x0100);
    mvhd.bytes(&[0; 10]);
    matrix(&mut mvhd);
    mvhd.bytes(&[0; 24]);
    mvhd.u32(tracks.len() as u32 + 1);
    moov.bytes(&mvhd.finish());
    for t in traks {
        moov.bytes(&t);
    }
    if let Some(t) = tags {
        moov.bytes(&build_udta(t));
    }
    (moov.finish(), movie_dur)
}

fn matrix(b: &mut BoxBuf) {
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.u32(v);
    }
}

fn build_trak(tr: &OutTrack, id: u32) -> (Vec<u8>, u64) {
    let media_dur = tr.duration();
    let start = to_movie(tr.first_dts.unwrap_or(0), tr.timescale);
    let media_time = tr.media_time.unwrap_or(i64::from(tr.first_cts.max(0)));
    let shown = media_dur.saturating_sub(media_time.max(0) as u64);
    let total = start + to_movie(shown, tr.timescale);

    let mut trak = BoxBuf::new(b"trak");
    let mut tkhd = BoxBuf::full(b"tkhd", 1, 3);
    tkhd.u64(0);
    tkhd.u64(0);
    tkhd.u32(id);
    tkhd.u32(0);
    tkhd.u64(total);
    tkhd.bytes(&[0; 8]);
    tkhd.u16(0);
    tkhd.u16(0);
    tkhd.u16(if tr.handler == *b"soun" { 0x0100 } else { 0 });
    tkhd.u16(0);
    matrix(&mut tkhd);
    tkhd.u32(tr.width << 16);
    tkhd.u32(tr.height << 16);
    trak.bytes(&tkhd.finish());

    if start > 0 || media_time != 0 {
        let mut elst = BoxBuf::full(b"elst", 1, 0);
        let n = if start > 0 { 2 } else { 1 };
        elst.u32(n);
        if start > 0 {
            elst.u64(start);
            elst.i64(-1);
            elst.u32(0x0001_0000);
        }
        elst.u64(to_movie(shown, tr.timescale));
        elst.i64(media_time);
        elst.u32(0x0001_0000);
        let mut edts = BoxBuf::new(b"edts");
        edts.bytes(&elst.finish());
        trak.bytes(&edts.finish());
    }

    let mut mdia = BoxBuf::new(b"mdia");
    let mut mdhd = BoxBuf::full(b"mdhd", 1, 0);
    mdhd.u64(0);
    mdhd.u64(0);
    mdhd.u32(tr.timescale);
    mdhd.u64(media_dur);
    mdhd.u16(0x55C4); // "und"
    mdhd.u16(0);
    mdia.bytes(&mdhd.finish());
    let mut hdlr = BoxBuf::full(b"hdlr", 0, 0);
    hdlr.u32(0);
    hdlr.bytes(&tr.handler);
    hdlr.bytes(&[0; 12]);
    hdlr.bytes(if tr.handler == *b"vide" {
        b"VideoHandler\0"
    } else {
        b"SoundHandler\0"
    });
    mdia.bytes(&hdlr.finish());

    let mut minf = BoxBuf::new(b"minf");
    if tr.handler == *b"vide" {
        let mut v = BoxBuf::full(b"vmhd", 0, 1);
        v.bytes(&[0; 8]);
        minf.bytes(&v.finish());
    } else {
        let mut s = BoxBuf::full(b"smhd", 0, 0);
        s.u32(0);
        minf.bytes(&s.finish());
    }
    let mut dinf = BoxBuf::new(b"dinf");
    let mut dref = BoxBuf::full(b"dref", 0, 0);
    dref.u32(1);
    dref.bytes(&BoxBuf::full(b"url ", 0, 1).finish());
    dinf.bytes(&dref.finish());
    minf.bytes(&dinf.finish());
    minf.bytes(&build_stbl(tr));
    mdia.bytes(&minf.finish());
    trak.bytes(&mdia.finish());
    (trak.finish(), total)
}

fn build_stbl(tr: &OutTrack) -> Vec<u8> {
    let mut stbl = BoxBuf::new(b"stbl");
    let mut stsd = BoxBuf::full(b"stsd", 0, 0);
    stsd.u32(1);
    stsd.bytes(tr.entry.as_deref().unwrap_or_default());
    stbl.bytes(&stsd.finish());

    let mut stts = BoxBuf::full(b"stts", 0, 0);
    stts.u32(tr.stts.len() as u32);
    for &(n, d) in &tr.stts {
        stts.u32(n);
        stts.u32(d);
    }
    stbl.bytes(&stts.finish());

    if tr.ctts.iter().any(|&(_, v)| v != 0) {
        let neg = tr.ctts.iter().any(|&(_, v)| v < 0);
        let mut ctts = BoxBuf::full(b"ctts", u8::from(neg), 0);
        ctts.u32(tr.ctts.len() as u32);
        for &(n, v) in &tr.ctts {
            ctts.u32(n);
            ctts.i32(v);
        }
        stbl.bytes(&ctts.finish());
    }
    if !tr.all_sync {
        let mut stss = BoxBuf::full(b"stss", 0, 0);
        stss.u32(tr.sync.len() as u32);
        for &s in &tr.sync {
            stss.u32(s);
        }
        stbl.bytes(&stss.finish());
    }

    let mut stsc_entries: Vec<(u32, u32)> = Vec::new();
    for (i, &(_, n)) in tr.chunks.iter().enumerate() {
        if stsc_entries.last().map(|e| e.1) != Some(n) {
            stsc_entries.push((i as u32 + 1, n));
        }
    }
    let mut stsc = BoxBuf::full(b"stsc", 0, 0);
    stsc.u32(stsc_entries.len() as u32);
    for (first, n) in stsc_entries {
        stsc.u32(first);
        stsc.u32(n);
        stsc.u32(1);
    }
    stbl.bytes(&stsc.finish());

    let mut stsz = BoxBuf::full(b"stsz", 0, 0);
    stsz.u32(0);
    stsz.u32(tr.sizes.len() as u32);
    for &s in &tr.sizes {
        stsz.u32(s);
    }
    stbl.bytes(&stsz.finish());

    let big = tr.chunks.last().is_some_and(|c| c.0 > u64::from(u32::MAX));
    let mut co = BoxBuf::full(if big { b"co64" } else { b"stco" }, 0, 0);
    co.u32(tr.chunks.len() as u32);
    for &(off, _) in &tr.chunks {
        if big {
            co.u64(off);
        } else {
            co.u32(off as u32);
        }
    }
    stbl.bytes(&co.finish());
    stbl.finish()
}

fn build_udta(t: &Tags) -> Vec<u8> {
    fn item(ilst: &mut BoxBuf, kind: &[u8; 4], data_type: u32, value: &[u8]) {
        let mut it = BoxBuf::new(kind);
        let mut d = BoxBuf::new(b"data");
        d.u32(data_type);
        d.u32(0);
        d.bytes(value);
        it.bytes(&d.finish());
        ilst.bytes(&it.finish());
    }
    let mut ilst = BoxBuf::new(b"ilst");
    for (k, v) in [
        (b"\xA9nam", &t.title),
        (b"\xA9ART", &t.artist),
        (b"\xA9alb", &t.album),
        (b"aART", &t.album_artist),
        (b"\xA9day", &t.date),
        (b"cprt", &t.copyright),
        (b"\xA9cmt", &t.comment),
    ] {
        if !v.is_empty() {
            item(&mut ilst, k, 1, v.as_bytes());
        }
    }
    if t.track > 0 {
        let mut v = vec![0, 0];
        v.extend_from_slice(&(t.track.min(65535) as u16).to_be_bytes());
        v.extend_from_slice(&[0, 0, 0, 0]);
        item(&mut ilst, b"trkn", 0, &v);
    }
    if let Some(c) = &t.cover {
        let png = c.starts_with(b"\x89PNG");
        item(&mut ilst, b"covr", if png { 14 } else { 13 }, c);
    }
    let mut meta = BoxBuf::full(b"meta", 0, 0);
    let mut hdlr = BoxBuf::full(b"hdlr", 0, 0);
    hdlr.u32(0);
    hdlr.bytes(b"mdir");
    hdlr.bytes(b"appl");
    hdlr.bytes(&[0; 9]);
    meta.bytes(&hdlr.finish());
    meta.bytes(&ilst.finish());
    let mut udta = BoxBuf::new(b"udta");
    udta.bytes(&meta.finish());
    udta.finish()
}

// ------------------------------------------------------------------ readers

/// A track of an MP4 input.
#[derive(Debug, Clone)]
pub(crate) struct InTrack {
    pub id: u32,
    pub handler: [u8; 4],
    pub timescale: u32,
    /// The sample entry box, copied into the output as is.
    pub entry: Vec<u8>,
    /// Start of the presentation in the media (first edit's media_time).
    pub media_time: i64,
    pub(crate) trex: (u32, u32, u32),
}

/// One sample read from an input.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SampleMeta {
    pub track: usize,
    pub dts: u64,
    pub cts: i32,
    pub duration: u32,
    pub sync: bool,
}

/// Samples of an MP4 input, in decode order per track.
pub(crate) trait Source {
    fn tracks(&self) -> &[InTrack];
    /// The next sample (data into `buf`), or `None` at the end.
    fn next_sample(&mut self, buf: &mut Vec<u8>) -> Result<Option<SampleMeta>>;
}

fn parse_tracks(moov: &[u8]) -> Result<Vec<InTrack>> {
    let mut trex = Vec::new();
    if let Some(mvex) = child(moov, b"mvex") {
        for (k, b) in children(mvex) {
            if &k == b"trex" {
                let mut r = Rd(b);
                r.full();
                let id = r.u32().unwrap_or(0);
                r.u32();
                let d = (
                    r.u32().unwrap_or(0),
                    r.u32().unwrap_or(0),
                    r.u32().unwrap_or(0),
                );
                trex.push((id, d));
            }
        }
    }
    let mut out = Vec::new();
    for (k, trak) in children(moov) {
        if &k != b"trak" {
            continue;
        }
        let mut r = Rd(child(trak, b"tkhd").ok_or_else(|| bad("tkhd"))?);
        let (v, _) = r.full().ok_or_else(|| bad("tkhd"))?;
        if v == 1 {
            r.take(16);
        } else {
            r.take(8);
        }
        let id = r.u32().ok_or_else(|| bad("tkhd"))?;
        let mdia = child(trak, b"mdia").ok_or_else(|| bad("mdia"))?;
        let mut r = Rd(child(mdia, b"mdhd").ok_or_else(|| bad("mdhd"))?);
        let (v, _) = r.full().ok_or_else(|| bad("mdhd"))?;
        r.take(if v == 1 { 16 } else { 8 });
        let timescale = r.u32().ok_or_else(|| bad("mdhd"))?;
        let mut r = Rd(child(mdia, b"hdlr").ok_or_else(|| bad("hdlr"))?);
        r.full();
        r.u32();
        let handler: [u8; 4] = r
            .take(4)
            .and_then(|h| h.try_into().ok())
            .ok_or_else(|| bad("hdlr"))?;
        let stsd = path(mdia, &[b"minf", b"stbl", b"stsd"]).ok_or_else(|| bad("stsd"))?;
        let entry = children(stsd.get(8..).unwrap_or_default())
            .next()
            .map(|(k, b)| {
                let mut e = Vec::with_capacity(b.len() + 8);
                e.extend_from_slice(&(b.len() as u32 + 8).to_be_bytes());
                e.extend_from_slice(&k);
                e.extend_from_slice(b);
                e
            })
            .ok_or_else(|| bad("sample entry"))?;
        let mut media_time = 0;
        if let Some(elst) = path(trak, &[b"edts", b"elst"]) {
            let mut r = Rd(elst);
            let (v, _) = r.full().unwrap_or((0, 0));
            let n = r.u32().unwrap_or(0);
            for _ in 0..n {
                let mt = if v == 1 {
                    r.take(8);
                    r.u64().map(|x| x as i64)
                } else {
                    r.u32();
                    r.u32().map(|x| i64::from(x as i32))
                };
                r.u32();
                if let Some(mt) = mt
                    && mt >= 0
                {
                    media_time = mt;
                    break;
                }
            }
        }
        let t = trex
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, d)| *d)
            .unwrap_or_default();
        out.push(InTrack {
            id,
            handler,
            timescale: timescale.max(1),
            entry,
            media_time,
            trex: t,
        });
    }
    Ok(out)
}

/// Counts the bytes read, for absolute offsets in a sequential stream.
struct Counting<R> {
    r: R,
    pos: u64,
}

impl<R: Read> Counting<R> {
    fn read_exact(&mut self, b: &mut [u8]) -> std::io::Result<()> {
        self.r.read_exact(b)?;
        self.pos += b.len() as u64;
        Ok(())
    }

    fn skip(&mut self, n: u64) -> std::io::Result<()> {
        let got = std::io::copy(&mut (&mut self.r).take(n), &mut std::io::sink())?;
        self.pos += got;
        if got < n {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }

    /// Next box header: (type, body size, header size); `None` at the end.
    fn header(&mut self) -> Result<Option<([u8; 4], u64)>> {
        let mut h = [0u8; 8];
        let mut n = 0;
        while n < 8 {
            let k = self.r.read(&mut h[n..])?;
            if k == 0 {
                if n == 0 {
                    return Ok(None);
                }
                return Err(bad("truncated box header"));
            }
            n += k;
        }
        self.pos += 8;
        let size = u64::from(u32::from_be_bytes(h[..4].try_into().unwrap_or_default()));
        let kind: [u8; 4] = h[4..8].try_into().unwrap_or_default();
        let body = match size {
            1 => {
                let mut l = [0u8; 8];
                self.read_exact(&mut l)?;
                u64::from_be_bytes(l)
                    .checked_sub(16)
                    .ok_or_else(|| bad("box size"))?
            }
            0 => u64::MAX,
            s => s.checked_sub(8).ok_or_else(|| bad("box size"))?,
        };
        Ok(Some((kind, body)))
    }
}

/// Largest box read into memory (`moov`, `moof`).
const MAX_META_BOX: u64 = 64 << 20;

/// A fragmented MP4 read sequentially (an fMP4 file, or an HLS rendition:
/// init section followed by its segments).
pub(crate) struct Fragmented<R> {
    r: Counting<R>,
    tracks: Vec<InTrack>,
    next_dts: Vec<u64>,
    queue: VecDeque<(SampleMeta, Vec<u8>)>,
    done: bool,
}

impl<R: Read> Fragmented<R> {
    /// Reads up to `moov` (boxes before it are skipped).
    pub(crate) fn open(r: R) -> Result<Self> {
        let mut r = Counting { r, pos: 0 };
        loop {
            let (kind, size) = r.header()?.ok_or_else(|| bad("no moov"))?;
            if &kind == b"moov" {
                if size > MAX_META_BOX {
                    return Err(bad("moov too large"));
                }
                let mut b = vec![0; size as usize];
                r.read_exact(&mut b)?;
                let tracks = parse_tracks(&b)?;
                let n = tracks.len();
                return Ok(Fragmented {
                    r,
                    tracks,
                    next_dts: vec![0; n],
                    queue: VecDeque::new(),
                    done: false,
                });
            }
            r.skip(size)?;
        }
    }

    fn fill(&mut self) -> Result<()> {
        while self.queue.is_empty() && !self.done {
            let Some((kind, size)) = self.r.header()? else {
                self.done = true;
                return Ok(());
            };
            if &kind != b"moof" {
                if size == u64::MAX {
                    self.done = true;
                    return Ok(());
                }
                self.r.skip(size)?;
                continue;
            }
            let moof_start = self.r.pos - 8;
            if size > MAX_META_BOX {
                return Err(bad("moof too large"));
            }
            let mut moof = vec![0; size as usize];
            self.r.read_exact(&mut moof)?;
            let mut samples = self.parse_moof(&moof, moof_start)?;
            samples.sort_by_key(|s| s.0);
            // The media data follows (an mdat, maybe after other boxes).
            let mut mdat_end = self.r.pos;
            for (off, size, meta) in samples {
                while self.r.pos >= mdat_end {
                    let (k, s) = self.r.header()?.ok_or_else(|| bad("missing mdat"))?;
                    if &k == b"mdat" {
                        mdat_end = self.r.pos.saturating_add(s);
                    } else {
                        self.r.skip(s)?;
                    }
                }
                if off < self.r.pos {
                    return Err(bad("sample before its mdat position"));
                }
                self.r.skip(off - self.r.pos)?;
                let mut data = vec![0; size as usize];
                self.r.read_exact(&mut data)?;
                self.queue.push_back((meta, data));
            }
            if mdat_end != u64::MAX && self.r.pos < mdat_end {
                self.r.skip(mdat_end - self.r.pos)?;
            }
        }
        Ok(())
    }

    fn parse_moof(&mut self, moof: &[u8], moof_start: u64) -> Result<Vec<(u64, u32, SampleMeta)>> {
        let mut out = Vec::new();
        let mut prev_end = moof_start;
        for (k, traf) in children(moof) {
            if &k != b"traf" {
                continue;
            }
            let mut r = Rd(child(traf, b"tfhd").ok_or_else(|| bad("tfhd"))?);
            let (_, flags) = r.full().ok_or_else(|| bad("tfhd"))?;
            let id = r.u32().ok_or_else(|| bad("tfhd"))?;
            let Some(ti) = self.tracks.iter().position(|t| t.id == id) else {
                continue;
            };
            let trex = self.tracks[ti].trex;
            let mut base = if flags & 0x2_0000 != 0 {
                moof_start
            } else {
                prev_end
            };
            if flags & 0x1 != 0 {
                base = r.u64().ok_or_else(|| bad("tfhd"))?;
            }
            if flags & 0x2 != 0 {
                r.u32();
            }
            let def_dur = if flags & 0x8 != 0 {
                r.u32().unwrap_or(0)
            } else {
                trex.0
            };
            let def_size = if flags & 0x10 != 0 {
                r.u32().unwrap_or(0)
            } else {
                trex.1
            };
            let def_flags = if flags & 0x20 != 0 {
                r.u32().unwrap_or(0)
            } else {
                trex.2
            };
            if let Some(tfdt) = child(traf, b"tfdt") {
                let mut r = Rd(tfdt);
                let (v, _) = r.full().unwrap_or((0, 0));
                if let Some(t) = if v == 1 {
                    r.u64()
                } else {
                    r.u32().map(u64::from)
                } {
                    self.next_dts[ti] = t;
                }
            }
            let mut cursor = base;
            let audio = self.tracks[ti].handler == *b"soun";
            for (k, trun) in children(traf) {
                if &k != b"trun" {
                    continue;
                }
                let mut r = Rd(trun);
                let (v, tf) = r.full().ok_or_else(|| bad("trun"))?;
                let n = r.u32().ok_or_else(|| bad("trun"))?;
                if tf & 0x1 != 0 {
                    let off = r.u32().ok_or_else(|| bad("trun"))? as i32;
                    cursor = base
                        .checked_add_signed(i64::from(off))
                        .ok_or_else(|| bad("data offset"))?;
                }
                let first_flags = if tf & 0x4 != 0 { r.u32() } else { None };
                for i in 0..n {
                    let dur = if tf & 0x100 != 0 {
                        r.u32().ok_or_else(|| bad("trun"))?
                    } else {
                        def_dur
                    };
                    let size = if tf & 0x200 != 0 {
                        r.u32().ok_or_else(|| bad("trun"))?
                    } else {
                        def_size
                    };
                    let sflags = if tf & 0x400 != 0 {
                        r.u32().ok_or_else(|| bad("trun"))?
                    } else if i == 0 {
                        first_flags.unwrap_or(def_flags)
                    } else {
                        def_flags
                    };
                    let cts = if tf & 0x800 != 0 {
                        let c = r.u32().ok_or_else(|| bad("trun"))?;
                        if v == 0 {
                            c.min(i32::MAX as u32) as i32
                        } else {
                            c as i32
                        }
                    } else {
                        0
                    };
                    let meta = SampleMeta {
                        track: ti,
                        dts: self.next_dts[ti],
                        cts,
                        duration: dur,
                        sync: audio || sflags & 0x1_0000 == 0,
                    };
                    self.next_dts[ti] += u64::from(dur);
                    out.push((cursor, size, meta));
                    cursor += u64::from(size);
                }
            }
            prev_end = cursor;
        }
        Ok(out)
    }
}

impl<R: Read> Source for Fragmented<R> {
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

struct Table {
    sizes: Vec<u32>,
    offsets: Vec<u64>,
    dts: Vec<u64>,
    durations: Vec<u32>,
    cts: Vec<i32>,
    sync: Option<Vec<bool>>,
    next: usize,
}

/// A progressive MP4 file (sample tables in `moov`), read with seeks.
pub(crate) struct Progressive {
    f: File,
    tracks: Vec<InTrack>,
    tables: Vec<Table>,
}

fn table(trak: &[u8]) -> Result<Table> {
    let stbl = path(trak, &[b"mdia", b"minf", b"stbl"]).ok_or_else(|| bad("stbl"))?;
    let mut sizes = Vec::new();
    if let Some(b) = child(stbl, b"stsz") {
        let mut r = Rd(b);
        r.full();
        let fixed = r.u32().unwrap_or(0);
        let n = r.u32().unwrap_or(0) as usize;
        sizes = if fixed > 0 {
            vec![fixed; n]
        } else {
            (0..n).map(|_| r.u32().unwrap_or(0)).collect()
        };
    }
    let mut chunk_offsets = Vec::new();
    if let Some(b) = child(stbl, b"stco") {
        let mut r = Rd(b);
        r.full();
        let n = r.u32().unwrap_or(0);
        chunk_offsets = (0..n).map(|_| u64::from(r.u32().unwrap_or(0))).collect();
    } else if let Some(b) = child(stbl, b"co64") {
        let mut r = Rd(b);
        r.full();
        let n = r.u32().unwrap_or(0);
        chunk_offsets = (0..n).map(|_| r.u64().unwrap_or(0)).collect();
    }
    let mut stsc = Vec::new();
    if let Some(b) = child(stbl, b"stsc") {
        let mut r = Rd(b);
        r.full();
        for _ in 0..r.u32().unwrap_or(0) {
            let (a, n) = (r.u32().unwrap_or(1), r.u32().unwrap_or(0));
            r.u32();
            stsc.push((a, n));
        }
    }
    let mut offsets = Vec::with_capacity(sizes.len());
    let mut s = 0usize;
    for (ci, &co) in chunk_offsets.iter().enumerate() {
        let chunk = ci as u32 + 1;
        let per = stsc
            .iter()
            .rev()
            .find(|(first, _)| *first <= chunk)
            .map_or(0, |e| e.1);
        let mut off = co;
        for _ in 0..per {
            if s >= sizes.len() {
                break;
            }
            offsets.push(off);
            off += u64::from(sizes[s]);
            s += 1;
        }
    }
    if offsets.len() < sizes.len() {
        sizes.truncate(offsets.len());
    }
    let n = sizes.len();
    let mut dts = Vec::with_capacity(n);
    let mut durations = Vec::with_capacity(n);
    if let Some(b) = child(stbl, b"stts") {
        let mut r = Rd(b);
        r.full();
        let mut t = 0u64;
        'outer: for _ in 0..r.u32().unwrap_or(0) {
            let (c, d) = (r.u32().unwrap_or(0), r.u32().unwrap_or(0));
            for _ in 0..c {
                if dts.len() >= n {
                    break 'outer;
                }
                dts.push(t);
                durations.push(d);
                t += u64::from(d);
            }
        }
    }
    while dts.len() < n {
        dts.push(dts.last().map_or(0, |x| x + 1));
        durations.push(1);
    }
    let mut cts = Vec::new();
    if let Some(b) = child(stbl, b"ctts") {
        let mut r = Rd(b);
        let (v, _) = r.full().unwrap_or((0, 0));
        'c: for _ in 0..r.u32().unwrap_or(0) {
            let (c, o) = (r.u32().unwrap_or(0), r.u32().unwrap_or(0));
            let o = if v == 0 {
                o.min(i32::MAX as u32) as i32
            } else {
                o as i32
            };
            for _ in 0..c {
                if cts.len() >= n {
                    break 'c;
                }
                cts.push(o);
            }
        }
    }
    let sync = child(stbl, b"stss").map(|b| {
        let mut r = Rd(b);
        r.full();
        let mut v = vec![false; n];
        for _ in 0..r.u32().unwrap_or(0) {
            if let Some(i) = r.u32().and_then(|x| (x as usize).checked_sub(1))
                && i < n
            {
                v[i] = true;
            }
        }
        v
    });
    Ok(Table {
        sizes,
        offsets,
        dts,
        durations,
        cts,
        sync,
        next: 0,
    })
}

impl Progressive {
    fn open_with_moov(f: File, moov: &[u8]) -> Result<Self> {
        let tracks = parse_tracks(moov)?;
        let tables = children(moov)
            .filter(|(k, _)| k == b"trak")
            .map(|(_, t)| table(t))
            .collect::<Result<Vec<_>>>()?;
        Ok(Progressive { f, tracks, tables })
    }
}

impl Source for Progressive {
    fn tracks(&self) -> &[InTrack] {
        &self.tracks
    }

    fn next_sample(&mut self, buf: &mut Vec<u8>) -> Result<Option<SampleMeta>> {
        // The track whose next sample comes first in time.
        let mut best: Option<(usize, f64)> = None;
        for (i, t) in self.tables.iter().enumerate() {
            if t.next < t.sizes.len() {
                let at = t.dts[t.next] as f64 / f64::from(self.tracks[i].timescale);
                if best.is_none_or(|(_, b)| at < b) {
                    best = Some((i, at));
                }
            }
        }
        let Some((ti, _)) = best else {
            return Ok(None);
        };
        let t = &mut self.tables[ti];
        let i = t.next;
        t.next += 1;
        buf.resize(t.sizes[i] as usize, 0);
        self.f.seek(SeekFrom::Start(t.offsets[i]))?;
        self.f.read_exact(buf)?;
        Ok(Some(SampleMeta {
            track: ti,
            dts: t.dts[i],
            cts: t.cts.get(i).copied().unwrap_or(0),
            duration: t.durations[i],
            sync: t.sync.as_ref().is_none_or(|s| s[i]),
        }))
    }
}

/// Opens an MP4 file, progressive or fragmented.
pub(crate) fn open_file(p: &Path) -> Result<Box<dyn Source>> {
    let mut f = File::open(p)?;
    let len = f.metadata()?.len();
    let mut pos = 0u64;
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8])?;
        let mut size = u64::from(u32::from_be_bytes(h[..4].try_into().unwrap_or_default()));
        let kind: [u8; 4] = h[4..8].try_into().unwrap_or_default();
        let mut hdr = 8;
        if size == 1 {
            f.read_exact(&mut h[8..16])?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap_or_default());
            hdr = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < hdr {
            break;
        }
        if &kind == b"moov" {
            if size > MAX_META_BOX {
                return Err(bad("moov too large"));
            }
            let mut moov = vec![0; (size - hdr) as usize];
            f.read_exact(&mut moov)?;
            if child(&moov, b"mvex").is_some() {
                f.seek(SeekFrom::Start(0))?;
                return Ok(Box::new(Fragmented::open(
                    std::io::BufReader::with_capacity(256 << 10, f),
                )?));
            }
            return Ok(Box::new(Progressive::open_with_moov(f, &moov)?));
        }
        if pos == 0 && &kind != b"ftyp" && &kind != b"styp" && &kind != b"free" && &kind != b"sidx"
        {
            break;
        }
        pos += size;
    }
    Err(Error::Media(format!(
        "{} is not an MP4 file (another container needs ffmpeg)",
        p.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_buf_sizes() {
        let mut b = BoxBuf::full(b"test", 1, 2);
        b.u16(7);
        let v = b.finish();
        assert_eq!(&v[..4], &14u32.to_be_bytes());
        assert_eq!(&v[4..8], b"test");
        let c: Vec<_> = children(&v).collect();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].1, &[1, 0, 0, 2, 0, 7]);
    }
}
