//! HLS: m3u8 parsing (master and media playlists, AES-128, byte ranges,
//! fMP4 init sections) and a parallel segment downloader. ffmpeg copies the
//! joined segments into an MP4. Port of the app's Go `hls` package.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::NoPadding};
use anyhow::{Context, Result, anyhow, bail};
use indicatif::ProgressBar;
use url::Url;

use crate::net::{self, Headers};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Variant {
    pub url: String,
    pub bandwidth: u64,
    pub width: u32,
    pub height: u32,
    pub codecs: String,
    pub frame_rate: f64,
    pub audio_group: String,
    /// Separate audio rendition, if any.
    pub audio_url: Option<String>,
}

impl Variant {
    /// Variants that carry no video (e.g. "mp4a.40.2" only).
    pub fn is_audio_only(&self) -> bool {
        if self.codecs.is_empty() || self.height > 0 {
            return false;
        }
        !self.codecs.split(',').map(str::trim).any(|c| {
            ["avc", "hvc", "hev", "vp", "av01", "dvh"]
                .iter()
                .any(|p| c.starts_with(p))
        })
    }

    /// "1080p · 5.2 Mbps".
    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if self.height > 0 {
            parts.push(format!("{}p", self.height));
        } else if self.is_audio_only() {
            parts.push("audio only".into());
        }
        if self.bandwidth > 0 {
            parts.push(format!("{:.1} Mbps", self.bandwidth as f64 / 1e6));
        }
        if parts.is_empty() {
            "default".into()
        } else {
            parts.join(" · ")
        }
    }
}

#[derive(Debug, Clone)]
struct Rendition {
    kind: String,
    group_id: String,
    uri: String,
    default: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    /// AES-128, SAMPLE-AES...
    pub method: String,
    pub uri: String,
    /// None: derived from the media sequence number.
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ByteRange {
    pub length: u64,
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InitMap {
    pub url: String,
    pub range: Option<ByteRange>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub url: String,
    pub duration: f64,
    pub seq: u64,
    pub key: Option<Key>,
    pub range: Option<ByteRange>,
    pub map: Option<InitMap>,
}

#[derive(Debug, Clone, Default)]
pub struct Playlist {
    pub master: bool,
    pub variants: Vec<Variant>,
    renditions: Vec<Rendition>,
    pub segments: Vec<Segment>,
    pub end_list: bool,
    pub playlist_type: String,
    pub total_duration: f64,
}

impl Playlist {
    /// The media playlist is still growing.
    pub fn is_live(&self) -> bool {
        !self.master && !self.end_list && self.playlist_type != "VOD"
    }
}

/// Parses a master or media playlist; relative URIs resolve against base.
pub fn parse(data: &str, base: &str) -> Result<Playlist> {
    let data = data.trim_start_matches('\u{feff}');
    if !data.trim_start().starts_with("#EXTM3U") {
        bail!("not an m3u8 playlist");
    }
    let base = Url::parse(base).with_context(|| format!("bad playlist URL {base}"))?;
    let resolve = |r: &str| {
        base.join(r.trim())
            .map(|u| u.to_string())
            .unwrap_or(r.to_string())
    };

    let mut p = Playlist::default();
    let mut pending_stream: Option<HashMap<String, String>> = None;
    let mut seg_dur = 0.0;
    let mut seg_range: Option<(u64, Option<u64>)> = None;
    let mut cur_key: Option<Key> = None;
    let mut cur_map: Option<InitMap> = None;
    let mut seq = 0u64;
    let mut last_end: HashMap<String, u64> = HashMap::new();

    for line in data.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !line.starts_with('#') {
            let uri = resolve(line);
            if let Some(a) = pending_stream.take() {
                p.master = true;
                p.variants.push(variant_from(&a, uri));
                continue;
            }
            let range = seg_range.take().map(|(length, off)| {
                let offset = off.unwrap_or_else(|| *last_end.get(&uri).unwrap_or(&0));
                last_end.insert(uri.clone(), offset + length);
                ByteRange { length, offset }
            });
            p.segments.push(Segment {
                url: uri,
                duration: seg_dur,
                seq,
                key: cur_key.clone(),
                range,
                map: cur_map.clone(),
            });
            p.total_duration += seg_dur;
            seq += 1;
            seg_dur = 0.0;
            continue;
        }
        let (tag, val) = line.split_once(':').unwrap_or((line, ""));
        match tag {
            "#EXT-X-STREAM-INF" => pending_stream = Some(parse_attrs(val)),
            "#EXT-X-MEDIA" => {
                let a = parse_attrs(val);
                p.renditions.push(Rendition {
                    kind: a.get("TYPE").cloned().unwrap_or_default(),
                    group_id: a.get("GROUP-ID").cloned().unwrap_or_default(),
                    uri: a.get("URI").map(|u| resolve(u)).unwrap_or_default(),
                    default: a.get("DEFAULT").is_some_and(|d| d == "YES"),
                });
                p.master = true;
            }
            "#EXTINF" => {
                seg_dur = val
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .unwrap_or(0.0);
            }
            "#EXT-X-MEDIA-SEQUENCE" => seq = val.trim().parse().unwrap_or(0),
            "#EXT-X-ENDLIST" => p.end_list = true,
            "#EXT-X-PLAYLIST-TYPE" => p.playlist_type = val.trim().to_uppercase(),
            "#EXT-X-BYTERANGE" => seg_range = parse_byte_range(val),
            "#EXT-X-KEY" => {
                let a = parse_attrs(val);
                let method = a
                    .get("METHOD")
                    .map(|m| m.to_uppercase())
                    .unwrap_or_default();
                cur_key = if method.is_empty() || method == "NONE" {
                    None
                } else {
                    Some(Key {
                        method,
                        uri: a.get("URI").map(|u| resolve(u)).unwrap_or_default(),
                        iv: a.get("IV").and_then(|iv| parse_iv(iv)),
                    })
                };
            }
            "#EXT-X-MAP" => {
                let a = parse_attrs(val);
                cur_map = Some(InitMap {
                    url: resolve(a.get("URI").map(String::as_str).unwrap_or("")),
                    range: a.get("BYTERANGE").and_then(|b| parse_byte_range(b)).map(
                        |(length, off)| ByteRange {
                            length,
                            offset: off.unwrap_or(0),
                        },
                    ),
                });
            }
            _ => {}
        }
    }
    if p.master {
        link_audio(&mut p);
    }
    Ok(p)
}

fn variant_from(a: &HashMap<String, String>, url: String) -> Variant {
    let num = |k: &str| a.get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let mut v = Variant {
        url,
        codecs: a.get("CODECS").cloned().unwrap_or_default(),
        audio_group: a.get("AUDIO").cloned().unwrap_or_default(),
        bandwidth: num("BANDWIDTH"),
        frame_rate: a
            .get("FRAME-RATE")
            .and_then(|f| f.parse().ok())
            .unwrap_or(0.0),
        ..Default::default()
    };
    if v.bandwidth == 0 {
        v.bandwidth = num("AVERAGE-BANDWIDTH");
    }
    if let Some((w, h)) = a.get("RESOLUTION").and_then(|r| r.split_once('x')) {
        v.width = w.parse().unwrap_or(0);
        v.height = h.parse().unwrap_or(0);
    }
    v
}

/// Attaches the default audio rendition of each variant's group. A
/// rendition without URI means the audio is muxed into the variant.
fn link_audio(p: &mut Playlist) {
    let rends = p.renditions.clone();
    for v in &mut p.variants {
        if v.audio_group.is_empty() {
            continue;
        }
        let mut pick: Option<&Rendition> = None;
        for r in &rends {
            if r.kind != "AUDIO" || r.group_id != v.audio_group || r.uri.is_empty() {
                continue;
            }
            if pick.is_none() || (r.default && !pick.unwrap().default) {
                pick = Some(r);
            }
        }
        v.audio_url = pick.map(|r| r.uri.clone());
    }
}

/// Parses an attribute list: KEY=VALUE,KEY="quoted, value",...
fn parse_attrs(s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut s = s;
    while let Some(eq) = s.find('=') {
        let key = s[..eq].trim().trim_start_matches(',').trim().to_uppercase();
        s = &s[eq + 1..];
        let val;
        if let Some(rest) = s.strip_prefix('"') {
            match rest.find('"') {
                Some(end) => {
                    val = &rest[..end];
                    s = rest[end + 1..].trim_start_matches(',');
                }
                None => {
                    val = rest;
                    s = "";
                }
            }
        } else {
            match s.find(',') {
                Some(c) => {
                    val = &s[..c];
                    s = &s[c + 1..];
                }
                None => {
                    val = s;
                    s = "";
                }
            }
        }
        out.insert(key, val.trim().to_string());
    }
    out
}

/// "<n>[@<o>]"; the offset is None when it continues the previous range.
fn parse_byte_range(s: &str) -> Option<(u64, Option<u64>)> {
    let (n, o) = match s.trim().split_once('@') {
        Some((n, o)) => (n, Some(o)),
        None => (s.trim(), None),
    };
    let length = n.parse().ok()?;
    Some((length, o.and_then(|o| o.parse().ok())))
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let s = s.trim_start_matches("0x").trim_start_matches("0X");
    let s = if s.len() % 2 == 1 {
        format!("0{s}")
    } else {
        s.to_string()
    };
    let mut raw = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        raw.push(u8::from_str_radix(s.get(i..i + 2)?, 16).ok()?);
    }
    if raw.len() > 16 {
        raw.drain(..raw.len() - 16);
    }
    let mut iv = [0u8; 16];
    iv[16 - raw.len()..].copy_from_slice(&raw);
    Some(iv)
}

/// Picks the best variant: highest resolution, then bandwidth.
pub fn best_variant(vs: &[Variant]) -> Option<&Variant> {
    vs.iter()
        .filter(|v| !v.is_audio_only())
        .max_by_key(|v| (v.height, v.bandwidth))
        .or_else(|| vs.iter().max_by_key(|v| v.bandwidth))
}

pub fn fetch_playlist(url: &str, headers: &Headers) -> Result<Playlist> {
    let (body, final_url) = net::retry(3, "playlist", || net::get_bytes(url, headers, 16 << 20))?;
    parse(&String::from_utf8_lossy(&body), &final_url)
}

/// Loads a media playlist; a master playlist resolves to its best variant.
/// Returns the playlist and the variant's audio rendition, if separate.
pub fn load_media(url: &str, headers: &Headers) -> Result<(Playlist, Option<String>)> {
    let pl = fetch_playlist(url, headers)?;
    if !pl.master {
        return Ok((pl, None));
    }
    let v =
        best_variant(&pl.variants).ok_or_else(|| anyhow!("master playlist without variants"))?;
    let audio = v.audio_url.clone();
    Ok((fetch_playlist(&v.url, headers)?, audio))
}

/// The downloaded renditions, ready for ffmpeg.
pub struct Fetched {
    pub video: PathBuf,
    pub audio: Option<PathBuf>,
}

/// Downloads the video (and separate audio) renditions into `tmp` and joins
/// each one (init section + segments) into a single file. Segments already
/// on disk from an earlier run are reused. `pb` counts segments.
pub fn download(
    url: &str,
    audio_url: Option<&str>,
    headers: &Headers,
    tmp: &Path,
    connections: usize,
    pb: &ProgressBar,
) -> Result<Fetched> {
    fs::create_dir_all(tmp)?;
    let (video, master_audio) = load_media(url, headers)?;
    check_downloadable(&video)?;
    let audio_url = audio_url.map(String::from).or(master_audio);
    let audio = match &audio_url {
        Some(a) => {
            let (pl, _) = load_media(a, headers)?;
            check_downloadable(&pl)?;
            Some(pl)
        }
        None => None,
    };
    let mut jobs: Vec<(Segment, PathBuf)> = seg_jobs(&video, tmp, "v");
    if let Some(a) = &audio {
        jobs.extend(seg_jobs(a, tmp, "a"));
    }
    pb.set_length(jobs.len() as u64);
    fetch_all(&jobs, headers, connections, pb)?;

    let join = |pl: &Playlist, prefix: &str| -> Result<PathBuf> {
        let out = tmp.join(format!("{prefix}.join"));
        let mut w = BufWriter::new(File::create(&out)?);
        if let Some(m) = pl.segments.first().and_then(|s| s.map.as_ref()) {
            let init = net::retry(4, "init segment", || fetch_bytes(&m.url, m.range, headers))?;
            w.write_all(&init)?;
        }
        for (_, path) in seg_jobs(pl, tmp, prefix) {
            let mut f = File::open(&path)?;
            std::io::copy(&mut f, &mut w)?;
        }
        w.flush()?;
        Ok(out)
    };
    let v = join(&video, "v")?;
    let a = audio.as_ref().map(|pl| join(pl, "a")).transpose()?;
    Ok(Fetched { video: v, audio: a })
}

fn check_downloadable(pl: &Playlist) -> Result<()> {
    if pl.is_live() {
        bail!("live streams are not supported");
    }
    if pl.segments.is_empty() {
        bail!("the playlist has no segments");
    }
    if let Some(k) = pl
        .segments
        .iter()
        .filter_map(|s| s.key.as_ref())
        .find(|k| k.method != "AES-128")
    {
        bail!(
            "encrypted stream ({}) — DRM-protected content cannot be downloaded",
            k.method
        );
    }
    Ok(())
}

fn seg_jobs(pl: &Playlist, tmp: &Path, prefix: &str) -> Vec<(Segment, PathBuf)> {
    pl.segments
        .iter()
        .enumerate()
        .map(|(i, s)| (s.clone(), tmp.join(format!("{prefix}_{i:05}.seg"))))
        .collect()
}

fn fetch_all(
    jobs: &[(Segment, PathBuf)],
    headers: &Headers,
    conns: usize,
    pb: &ProgressBar,
) -> Result<()> {
    let next = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    let err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let keys: Mutex<HashMap<String, [u8; 16]>> = Mutex::new(HashMap::new());
    std::thread::scope(|s| {
        for _ in 0..conns.clamp(1, 16).min(jobs.len()) {
            s.spawn(|| {
                loop {
                    if abort.load(Ordering::Relaxed) {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((seg, path)) = jobs.get(i) else {
                        return;
                    };
                    match fetch_segment(seg, path, headers, &keys) {
                        Ok(()) => pb.inc(1),
                        Err(e) => {
                            abort.store(true, Ordering::Relaxed);
                            err.lock()
                                .unwrap()
                                .get_or_insert(e.context(format!("segment {}", seg.seq)));
                            return;
                        }
                    }
                }
            });
        }
    });
    match err.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn fetch_bytes(url: &str, range: Option<ByteRange>, headers: &Headers) -> Result<Vec<u8>> {
    let mut h = headers.clone();
    h.insert("Accept-Encoding".into(), "identity".into());
    if let Some(r) = range {
        h.insert(
            "Range".into(),
            format!("bytes={}-{}", r.offset, r.offset + r.length - 1),
        );
    }
    let (b, _) = net::get_bytes(url, &h, 512 << 20)?;
    Ok(b)
}

fn fetch_segment(
    seg: &Segment,
    path: &Path,
    headers: &Headers,
    keys: &Mutex<HashMap<String, [u8; 16]>>,
) -> Result<()> {
    // Written via rename, so an existing file is complete.
    if fs::metadata(path).is_ok_and(|m| m.len() > 0) {
        return Ok(());
    }
    let mut data = net::retry(5, "segment", || fetch_bytes(&seg.url, seg.range, headers))?;
    net::ensure_not_html(&data, &seg.url)?;
    if let Some(k) = &seg.key {
        let key = {
            let cached = keys.lock().unwrap().get(&k.uri).copied();
            match cached {
                Some(key) => key,
                None => {
                    let b = net::retry(4, "AES key", || fetch_bytes(&k.uri, None, headers))?;
                    let key: [u8; 16] = b
                        .as_slice()
                        .try_into()
                        .map_err(|_| anyhow!("AES key has {} bytes (expected 16)", b.len()))?;
                    keys.lock().unwrap().insert(k.uri.clone(), key);
                    key
                }
            }
        };
        let iv = k.iv.unwrap_or_else(|| {
            let mut iv = [0u8; 16];
            iv[8..].copy_from_slice(&seg.seq.to_be_bytes());
            iv
        });
        data = decrypt_aes128(data, &key, &iv)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, &data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// AES-128-CBC with PKCS#7 padding removed.
pub fn decrypt_aes128(mut data: Vec<u8>, key: &[u8; 16], iv: &[u8; 16]) -> Result<Vec<u8>> {
    if !data.len().is_multiple_of(16) {
        bail!("encrypted segment with invalid size ({})", data.len());
    }
    let dec = cbc::Decryptor::<aes::Aes128>::new(key.into(), iv.into());
    dec.decrypt_padded_mut::<NoPadding>(&mut data)
        .map_err(|e| anyhow!("AES decryption failed: {e:?}"))?;
    if let Some(&p) = data.last() {
        let p = p as usize;
        if p > 0 && p <= 16 && p <= data.len() {
            data.truncate(data.len() - p);
        }
    }
    Ok(data)
}

/// bandwidth × duration, for size estimates.
pub fn estimate_size(bandwidth: u64, seconds: f64) -> Option<u64> {
    (bandwidth > 0 && seconds > 0.0).then(|| (bandwidth as f64 / 8.0 * seconds) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &str = "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=NO,URI=\"audio/en.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Main\",DEFAULT=YES,URI=\"audio/main.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=5200000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\",FRAME-RATE=30,AUDIO=\"aud\"
1080/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=640x360
https://cdn.example.com/360.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"
audio-only.m3u8
";

    #[test]
    fn parses_master() {
        let p = parse(MASTER, "https://e.com/v/master.m3u8").unwrap();
        assert!(p.master);
        assert_eq!(p.variants.len(), 3);
        let v = &p.variants[0];
        assert_eq!(v.url, "https://e.com/v/1080/index.m3u8");
        assert_eq!((v.width, v.height, v.bandwidth), (1920, 1080, 5_200_000));
        assert_eq!(v.frame_rate, 30.0);
        assert_eq!(
            v.audio_url.as_deref(),
            Some("https://e.com/v/audio/main.m3u8")
        );
        assert_eq!(p.variants[1].url, "https://cdn.example.com/360.m3u8");
        assert!(p.variants[2].is_audio_only());
        assert_eq!(v.label(), "1080p · 5.2 Mbps");
        assert_eq!(best_variant(&p.variants).unwrap().height, 1080);
    }

    #[test]
    fn parses_media_with_keys_ranges_and_map() {
        let m = "#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"
#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x000102030405060708090a0b0c0d0e0f
#EXTINF:6.0,
#EXT-X-BYTERANGE:1000@720
media.mp4
#EXTINF:4.5,
#EXT-X-BYTERANGE:500
media.mp4
#EXT-X-KEY:METHOD=NONE
#EXTINF:2,
seg3.m4s
#EXT-X-ENDLIST
";
        let p = parse(m, "https://e.com/a/b.m3u8").unwrap();
        assert!(!p.master);
        assert!(!p.is_live());
        assert_eq!(p.segments.len(), 3);
        assert_eq!(p.total_duration, 12.5);
        let s0 = &p.segments[0];
        assert_eq!(s0.seq, 7);
        assert_eq!(
            s0.range,
            Some(ByteRange {
                length: 1000,
                offset: 720
            })
        );
        assert_eq!(
            p.segments[1].range,
            Some(ByteRange {
                length: 500,
                offset: 1720
            })
        );
        let k = s0.key.as_ref().unwrap();
        assert_eq!(k.uri, "https://e.com/a/key.bin");
        assert_eq!(k.iv.unwrap()[15], 0x0f);
        assert!(p.segments[2].key.is_none());
        assert_eq!(
            s0.map.as_ref().unwrap().range,
            Some(ByteRange {
                length: 720,
                offset: 0
            })
        );
    }

    #[test]
    fn live_playlists() {
        let p = parse("#EXTM3U\n#EXTINF:2,\na.ts\n", "https://e.com/x.m3u8").unwrap();
        assert!(p.is_live());
        assert!(check_downloadable(&p).is_err());
    }

    #[test]
    fn rejects_non_playlists_and_sample_aes() {
        assert!(parse("<html>", "https://e.com/").is_err());
        let p = parse(
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n",
            "https://e.com/x.m3u8",
        )
        .unwrap();
        assert!(
            check_downloadable(&p)
                .unwrap_err()
                .to_string()
                .contains("DRM")
        );
    }

    #[test]
    fn attrs_with_quoted_commas() {
        let a = parse_attrs(r#"BANDWIDTH=1,CODECS="avc1.4d401f,mp4a.40.2",NAME="a, b""#);
        assert_eq!(a["CODECS"], "avc1.4d401f,mp4a.40.2");
        assert_eq!(a["NAME"], "a, b");
        assert_eq!(a["BANDWIDTH"], "1");
    }

    #[test]
    fn aes_roundtrip() {
        use aes::cipher::{BlockEncryptMut, block_padding::Pkcs7};
        let key = [7u8; 16];
        let iv = [9u8; 16];
        let plain = b"segment payload that is not a multiple of sixteen".to_vec();
        let mut buf = plain.clone();
        buf.resize(plain.len() + 16, 0);
        let ct = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
            .unwrap()
            .to_vec();
        assert_eq!(decrypt_aes128(ct, &key, &iv).unwrap(), plain);
        assert!(decrypt_aes128(vec![0; 15], &key, &iv).is_err());
    }

    #[test]
    fn iv_parsing() {
        assert_eq!(parse_iv("0x1").unwrap()[15], 1);
        assert_eq!(parse_iv("0XFF00").unwrap()[14..], [0xff, 0]);
        assert!(parse_iv("0xzz").is_none());
    }
}
