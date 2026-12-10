//! Bitstream helpers of the built-in remuxer: H.264/H.265 Annex B parsing
//! and decoder configuration records, AAC ADTS framing and the
//! AudioSpecificConfig, MPEG audio frame headers, ID3 tags of packed audio,
//! and the MP4 sample entries built from them.

use super::mp4::{BoxBuf, visual_sample_entry};

/// Splits an Annex B byte stream into NAL units (start codes removed).
pub(crate) fn split_annexb(b: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut start: Option<usize> = None;
    while i + 3 <= b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            if let Some(s) = start {
                let mut end = i;
                // A 4-byte start code leaves one zero behind.
                while end > s && b[end - 1] == 0 {
                    end -= 1;
                }
                if end > s {
                    out.push(&b[s..end]);
                }
            }
            i += 3;
            start = Some(i);
            continue;
        }
        i += 1;
    }
    match start {
        Some(s) if s < b.len() => out.push(&b[s..]),
        None if !b.is_empty() => out.push(b),
        _ => {}
    }
    out
}

/// Removes emulation prevention bytes (00 00 03 -> 00 00).
pub(crate) fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// An Exp-Golomb bit reader.
pub(crate) struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Bits { b, pos: 0 }
    }

    pub(crate) fn bit(&mut self) -> Option<u32> {
        let byte = *self.b.get(self.pos / 8)?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(v))
    }

    pub(crate) fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }

    pub(crate) fn skip(&mut self, n: usize) -> Option<()> {
        self.pos += n;
        (self.pos <= self.b.len() * 8).then_some(())
    }

    pub(crate) fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    pub(crate) fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        Some(if k % 2 == 1 {
            k.div_ceil(2) as i32
        } else {
            -((k / 2) as i32)
        })
    }
}

/// Video codec of an elementary stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    pub(crate) fn nal_type(self, nal: &[u8]) -> u8 {
        match self {
            VideoCodec::H264 => nal[0] & 0x1F,
            VideoCodec::H265 => (nal[0] >> 1) & 0x3F,
        }
    }

    /// Access unit delimiters are dropped (MP4 does not carry them).
    pub(crate) fn is_aud(self, t: u8) -> bool {
        match self {
            VideoCodec::H264 => t == 9,
            VideoCodec::H265 => t == 35,
        }
    }

    /// A random access point (IDR for H.264, IRAP for H.265).
    pub(crate) fn is_key(self, t: u8) -> bool {
        match self {
            VideoCodec::H264 => t == 5,
            VideoCodec::H265 => (16..=21).contains(&t),
        }
    }
}

/// Parameter sets collected from the stream (first of each kind).
#[derive(Debug, Default, Clone)]
pub(crate) struct ParamSets {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

impl ParamSets {
    pub(crate) fn note(&mut self, codec: VideoCodec, nal: &[u8]) {
        let t = codec.nal_type(nal);
        let slot = match (codec, t) {
            (VideoCodec::H264, 7) | (VideoCodec::H265, 33) => &mut self.sps,
            (VideoCodec::H264, 8) | (VideoCodec::H265, 34) => &mut self.pps,
            (VideoCodec::H265, 32) => &mut self.vps,
            _ => return,
        };
        if slot.is_none() {
            *slot = Some(nal.to_vec());
        }
    }

    pub(crate) fn complete(&self, codec: VideoCodec) -> bool {
        self.sps.is_some()
            && self.pps.is_some()
            && (codec == VideoCodec::H264 || self.vps.is_some())
    }
}

/// Width and height from an H.264 SPS (cropping applied).
pub(crate) fn h264_dims(sps: &[u8]) -> Option<(u32, u32)> {
    let r = rbsp(sps);
    let mut b = Bits::new(r.get(1..)?);
    let profile = b.bits(8)?;
    b.skip(16)?; // constraints, level
    b.ue()?; // sps id
    let mut chroma = 1;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma = b.ue()?;
        if chroma == 3 {
            b.skip(1)?;
        }
        b.ue()?; // bit depth luma
        b.ue()?; // bit depth chroma
        b.skip(1)?;
        if b.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if b.bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + b.se()? + 256) % 256;
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.skip(1)?;
            b.se()?;
            b.se()?;
            for _ in 0..b.ue()? {
                b.se()?;
            }
        }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames
    b.skip(1)?;
    let w_mbs = b.ue()? + 1;
    let h_units = b.ue()? + 1;
    let frame_mbs_only = b.bit()?;
    if frame_mbs_only == 0 {
        b.skip(1)?;
    }
    b.skip(1)?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if b.bit()? == 1 {
        cl = b.ue()?;
        cr = b.ue()?;
        ct = b.ue()?;
        cb = b.ue()?;
    }
    let (sub_w, sub_h) = match chroma {
        0 | 3 => (1, 1),
        2 => (2, 1),
        _ => (2, 2),
    };
    let crop_x = if chroma == 0 { 1 } else { sub_w };
    let crop_y = (if chroma == 0 { 1 } else { sub_h }) * (2 - frame_mbs_only);
    let w = (w_mbs * 16).checked_sub((cl + cr) * crop_x)?;
    let h = (h_units * 16 * (2 - frame_mbs_only)).checked_sub((ct + cb) * crop_y)?;
    Some((w, h))
}

/// H.265 SPS fields the sample entry needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HevcSps {
    pub width: u32,
    pub height: u32,
    pub chroma: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub max_sub_layers: u32,
    pub temporal_id_nesting: u32,
    /// profile_space(2) tier(1) idc(5), 4 compat bytes, 6 constraint bytes,
    /// level: the 12 bytes copied into hvcC.
    pub ptl: [u8; 12],
}

pub(crate) fn hevc_sps(sps: &[u8]) -> Option<HevcSps> {
    let r = rbsp(sps);
    let mut b = Bits::new(r.get(2..)?); // after the 2-byte NAL header
    b.skip(4)?; // vps id
    let max_sub_layers_minus1 = b.bits(3)?;
    let nesting = b.bit()?;
    let mut ptl = [0u8; 12];
    for p in &mut ptl {
        *p = b.bits(8)? as u8;
    }
    let mut sub_profile = Vec::new();
    let mut sub_level = Vec::new();
    for _ in 0..max_sub_layers_minus1 {
        sub_profile.push(b.bit()?);
        sub_level.push(b.bit()?);
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            b.skip(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if sub_profile[i] == 1 {
            b.skip(88)?;
        }
        if sub_level[i] == 1 {
            b.skip(8)?;
        }
    }
    b.ue()?; // sps id
    let chroma = b.ue()?;
    if chroma == 3 {
        b.skip(1)?;
    }
    let mut width = b.ue()?;
    let mut height = b.ue()?;
    if b.bit()? == 1 {
        let (l, r_, t, bo) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
        let (sw, sh) = match chroma {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        width = width.checked_sub((l + r_) * sw)?;
        height = height.checked_sub((t + bo) * sh)?;
    }
    let bit_depth_luma = b.ue()? + 8;
    let bit_depth_chroma = b.ue()? + 8;
    Some(HevcSps {
        width,
        height,
        chroma,
        bit_depth_luma,
        bit_depth_chroma,
        max_sub_layers: max_sub_layers_minus1 + 1,
        temporal_id_nesting: nesting,
        ptl,
    })
}

/// The `avc1` sample entry (with `avcC`) for SPS/PPS.
pub(crate) fn avc1_entry(ps: &ParamSets) -> Option<(Vec<u8>, u32, u32)> {
    let sps = ps.sps.as_ref()?;
    let pps = ps.pps.as_ref()?;
    if sps.len() < 4 {
        return None;
    }
    let (w, h) = h264_dims(sps).unwrap_or((0, 0));
    let mut c = BoxBuf::new(b"avcC");
    c.u8(1);
    c.u8(sps[1]);
    c.u8(sps[2]);
    c.u8(sps[3]);
    c.u8(0xFF); // 4-byte NAL lengths
    c.u8(0xE1);
    c.u16(sps.len() as u16);
    c.bytes(sps);
    c.u8(1);
    c.u16(pps.len() as u16);
    c.bytes(pps);
    Some((visual_sample_entry(b"avc1", w, h, &[c.finish()]), w, h))
}

/// The `hev1` sample entry (with `hvcC`) for VPS/SPS/PPS. hev1 allows the
/// parameter sets to repeat in the samples, as TS streams send them.
pub(crate) fn hev1_entry(ps: &ParamSets) -> Option<(Vec<u8>, u32, u32)> {
    let (vps, sps, pps) = (ps.vps.as_ref()?, ps.sps.as_ref()?, ps.pps.as_ref()?);
    let info = hevc_sps(sps)?;
    let mut c = BoxBuf::new(b"hvcC");
    c.u8(1);
    c.bytes(&info.ptl[..12]);
    c.u16(0xF000); // min_spatial_segmentation_idc = 0
    c.u8(0xFC); // parallelismType = 0
    c.u8(0xFC | (info.chroma as u8 & 3));
    c.u8(0xF8 | ((info.bit_depth_luma - 8) as u8 & 7));
    c.u8(0xF8 | ((info.bit_depth_chroma - 8) as u8 & 7));
    c.u16(0); // avgFrameRate
    c.u8(((info.max_sub_layers as u8 & 7) << 3) | ((info.temporal_id_nesting as u8 & 1) << 2) | 3);
    c.u8(3);
    for (t, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        c.u8(0x80 | t);
        c.u16(1);
        c.u16(nal.len() as u16);
        c.bytes(nal);
    }
    Some((
        visual_sample_entry(b"hev1", info.width, info.height, &[c.finish()]),
        info.width,
        info.height,
    ))
}

/// Sample rates by ADTS index.
const ADTS_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// One ADTS frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdtsFrame<'a> {
    /// Raw AAC (header removed).
    pub payload: &'a [u8],
    pub sample_rate: u32,
    /// AudioSpecificConfig fields.
    pub object_type: u8,
    pub rate_index: u8,
    pub channels: u8,
}

impl AdtsFrame<'_> {
    /// The 2-byte AudioSpecificConfig.
    pub(crate) fn asc(&self) -> [u8; 2] {
        [
            (self.object_type << 3) | (self.rate_index >> 1),
            ((self.rate_index & 1) << 7) | (self.channels << 3),
        ]
    }
}

/// Calls `f` for every complete ADTS frame in `b`, resyncing over junk.
pub(crate) fn split_adts<'a>(mut b: &'a [u8], mut f: impl FnMut(AdtsFrame<'a>)) {
    while b.len() >= 7 {
        if b[0] != 0xFF || b[1] & 0xF6 != 0xF0 {
            match b[1..].iter().position(|&x| x == 0xFF) {
                Some(i) => b = &b[1 + i..],
                None => return,
            }
            continue;
        }
        let n =
            (usize::from(b[3] & 0x03) << 11) | (usize::from(b[4]) << 3) | (usize::from(b[5]) >> 5);
        let header = if b[1] & 1 == 0 { 9 } else { 7 };
        if n < header || n > b.len() {
            return;
        }
        let idx = (b[2] >> 2) & 0x0F;
        f(AdtsFrame {
            payload: &b[header..n],
            sample_rate: ADTS_RATES.get(usize::from(idx)).copied().unwrap_or(44100),
            object_type: ((b[2] >> 6) & 3) + 1,
            rate_index: idx,
            channels: ((b[2] & 1) << 2) | (b[3] >> 6),
        });
        b = &b[n..];
    }
}

/// An MPEG audio (MP3/MP2) frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MpegAudio {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples_per_frame: u32,
}

pub(crate) fn mpeg_audio_header(b: &[u8]) -> Option<MpegAudio> {
    let i = b
        .windows(2)
        .position(|w| w[0] == 0xFF && w[1] & 0xE0 == 0xE0)?;
    let h = b.get(i..i + 4)?;
    let version = (h[1] >> 3) & 3; // 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5
    let layer = (h[1] >> 1) & 3; // 1 = III, 2 = II, 3 = I
    let rate_idx = usize::from((h[2] >> 2) & 3);
    let base = [44100, 48000, 32000].get(rate_idx).copied()?;
    let sample_rate = match version {
        3 => base,
        2 => base / 2,
        0 => base / 4,
        _ => return None,
    };
    let samples_per_frame = match (layer, version) {
        (3, _) => 384,
        (2, _) => 1152,
        (1, 3) => 1152,
        (1, _) => 576,
        _ => return None,
    };
    let channels = if h[3] >> 6 == 3 { 1 } else { 2 };
    Some(MpegAudio {
        sample_rate,
        channels,
        samples_per_frame,
    })
}

/// The `mp4a` sample entry: AAC (with its AudioSpecificConfig) or MPEG
/// audio (object type 0x6B).
pub(crate) fn mp4a_entry(
    sample_rate: u32,
    channels: u16,
    asc: Option<&[u8]>,
    track_id: u16,
) -> Vec<u8> {
    fn desc(tag: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(tag);
        let n = body.len() as u32;
        out.extend_from_slice(&[
            0x80 | ((n >> 21) & 0x7F) as u8,
            0x80 | ((n >> 14) & 0x7F) as u8,
            0x80 | ((n >> 7) & 0x7F) as u8,
            (n & 0x7F) as u8,
        ]);
        out.extend_from_slice(body);
    }
    let mut dcd = vec![if asc.is_some() { 0x40 } else { 0x6B }, 0x15, 0, 0, 0];
    dcd.extend_from_slice(&0u32.to_be_bytes()); // max bitrate
    dcd.extend_from_slice(&0u32.to_be_bytes()); // avg bitrate
    if let Some(a) = asc {
        desc(5, a, &mut dcd);
    }
    let mut es = Vec::new();
    es.extend_from_slice(&track_id.to_be_bytes());
    es.push(0);
    desc(4, &dcd, &mut es);
    desc(6, &[2], &mut es);
    let mut esds = BoxBuf::full(b"esds", 0, 0);
    let mut d = Vec::new();
    desc(3, &es, &mut d);
    esds.bytes(&d);

    let mut e = BoxBuf::new(b"mp4a");
    e.bytes(&[0; 6]);
    e.u16(1); // data reference index
    e.bytes(&[0; 8]);
    e.u16(channels.max(1));
    e.u16(16);
    e.u32(0);
    e.u32(sample_rate.min(65535) << 16);
    e.bytes(&esds.finish());
    e.finish()
}

fn syncsafe(b: &[u8]) -> usize {
    (usize::from(b[0] & 0x7F) << 21)
        | (usize::from(b[1] & 0x7F) << 14)
        | (usize::from(b[2] & 0x7F) << 7)
        | usize::from(b[3] & 0x7F)
}

/// Removes leading ID3v2 tags and returns the PRIV
/// `com.apple.streaming.transportStreamTimestamp` value (90 kHz), if any.
pub(crate) fn strip_id3(mut b: &[u8]) -> (&[u8], Option<u64>) {
    const OWNER: &[u8] = b"com.apple.streaming.transportStreamTimestamp\0";
    let mut ts = None;
    while b.len() >= 10 && &b[..3] == b"ID3" {
        let end = 10 + syncsafe(&b[6..10]);
        if end > b.len() {
            break;
        }
        let tag = &b[10..end];
        if let Some(i) = tag.windows(OWNER.len()).position(|w| w == OWNER)
            && let Some(raw) = tag.get(i + OWNER.len()..i + OWNER.len() + 8)
        {
            let v = u64::from_be_bytes(raw.try_into().unwrap_or([0; 8]));
            ts = Some(v & 0x1_FFFF_FFFF);
        }
        b = &b[end..];
    }
    (b, ts)
}

/// Bytes of an ID3v2 tag at the start of `b` (0 when none).
pub(crate) fn id3_len(b: &[u8]) -> usize {
    if b.len() >= 10 && &b[..3] == b"ID3" {
        10 + syncsafe(&b[6..10])
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_split_handles_3_and_4_byte_codes() {
        let b = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9,
        ];
        let n = split_annexb(&b);
        assert_eq!(
            n,
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 9, 9][..]]
        );
    }

    #[test]
    fn rbsp_drops_emulation_prevention() {
        assert_eq!(rbsp(&[0, 0, 3, 1, 0, 0, 3]), vec![0, 0, 1, 0, 0]);
    }

    #[test]
    fn h264_sps_dimensions() {
        // 1280x720 High profile SPS (x264).
        let sps = [
            0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x10, 0x00, 0x00,
            0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x83, 0x19, 0x60,
        ];
        assert_eq!(h264_dims(&sps), Some((1280, 720)));
    }

    #[test]
    fn adts_frames_and_config() {
        // Two AAC-LC 44.1 kHz stereo frames of 10 bytes each.
        let mut b = Vec::new();
        for _ in 0..2 {
            b.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x80, 0x01, 0x5F, 0xFC, 1, 2, 3]);
        }
        let mut frames = Vec::new();
        split_adts(&b, |f| frames.push(f));
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].payload, &[1, 2, 3]);
        assert_eq!(frames[0].sample_rate, 44100);
        assert_eq!(frames[0].channels, 2);
        assert_eq!(frames[0].asc(), [0x12, 0x10]);
    }

    #[test]
    fn id3_timestamp() {
        let owner = b"com.apple.streaming.transportStreamTimestamp\0";
        let mut frame = Vec::new();
        frame.extend_from_slice(b"PRIV");
        frame.extend_from_slice(&((owner.len() + 8) as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(owner);
        frame.extend_from_slice(&900_000u64.to_be_bytes());
        let mut tag = b"ID3\x04\x00\x00".to_vec();
        let n = frame.len();
        tag.extend_from_slice(&[
            ((n >> 21) & 0x7F) as u8,
            ((n >> 14) & 0x7F) as u8,
            ((n >> 7) & 0x7F) as u8,
            (n & 0x7F) as u8,
        ]);
        tag.extend_from_slice(&frame);
        tag.extend_from_slice(&[0xFF, 0xF1]);
        let (body, ts) = strip_id3(&tag);
        assert_eq!(ts, Some(900_000));
        assert_eq!(body, &[0xFF, 0xF1]);
    }

    #[test]
    fn mpeg_audio_header_fields() {
        let h = mpeg_audio_header(&[0xFF, 0xFB, 0x90, 0x64]).unwrap();
        assert_eq!(h.sample_rate, 44100);
        assert_eq!(h.samples_per_frame, 1152);
        assert_eq!(h.channels, 2);
    }
}
