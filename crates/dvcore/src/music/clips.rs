//! Song previews ("clips"): the excerpt of a song that its label publishes
//! for listening before buying, about 30 seconds, picked by the label and
//! served by Deezer or the iTunes Store. The whole song is never fetched:
//! this module only knows the preview files, so there is nothing longer to
//! hand out.
//!
//! Port of the web backend's Go `music/clips.go`.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Error, Result};
use crate::net::{self, Headers};

/// How long a preview lasts on both catalogs, in seconds.
pub const CLIP_SECONDS: u32 = 30;

/// Far above a 30 second preview (about 0.5 MB as MP3, 1 MB as AAC): a
/// larger file is not an excerpt and is refused.
pub const MAX_CLIP_BYTES: u64 = 4 << 20;

/// The most results one search returns.
pub const MAX_CLIPS: usize = 50;

/// Results asked for when the caller passes no limit.
const DEFAULT_CLIPS: usize = 25;

/// The CDNs that serve nothing but previews and artwork (the leading dot
/// keeps `evildzcdn.net` out).
const CLIP_HOSTS: [&str; 3] = [".dzcdn.net", ".itunes.apple.com", ".mzstatic.com"];

/// Answers of the catalogs are small.
const MAX_ANSWER: u64 = 4 << 20;

/// The excerpt of a song, as listed to clients.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Clip {
    /// `deezer:123` or `itunes:123`.
    pub id: String,
    /// Song title.
    pub title: String,
    /// Artist name.
    pub artist: String,
    /// Album title.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub album: String,
    /// Cover image URL.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cover: String,
    /// Seconds of the excerpt, not of the song.
    #[serde(serialize_with = "ser_seconds")]
    pub duration: f64,
    /// The lyrics are flagged explicit.
    #[serde(skip_serializing_if = "is_false")]
    pub explicit: bool,
    /// `deezer` or `itunes`.
    pub source: String,
    /// The excerpt's file. It stays on the server: clients get a signed
    /// ticket for it instead, so it is never serialized.
    #[serde(skip)]
    pub preview_url: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Whole seconds print as `30`, not `30.0`, like the Go service.
fn ser_seconds<S: Serializer>(v: &f64, s: S) -> std::result::Result<S::Ok, S::Error> {
    if v.fract() == 0.0 && v.abs() < 9e15 {
        s.serialize_i64(*v as i64)
    } else {
        s.serialize_f64(*v)
    }
}

/// Deserializes `null` (as Go does for any field) to the default value.
fn nz<'de, D, T>(d: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// The error of a link that is not a preview file of a catalog.
fn not_clip() -> Error {
    Error::Invalid("not a song preview".into())
}

/// Whether `u` is an HTTPS URL on one of the preview CDNs.
pub fn is_clip_url(u: &str) -> bool {
    let Ok(p) = url::Url::parse(u) else {
        return false;
    };
    if p.scheme() != "https" || !p.username().is_empty() || p.password().is_some() {
        return false;
    }
    let host = p.host_str().unwrap_or("").to_lowercase();
    CLIP_HOSTS.iter().any(|suffix| host.ends_with(suffix))
}

fn clamp_limit(n: usize) -> usize {
    if n == 0 {
        DEFAULT_CLIPS
    } else {
        n.min(MAX_CLIPS)
    }
}

fn query_escape(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Finds song previews for a query (`limit` 0 means 25, at most 50). Deezer
/// answers first; the iTunes Store is asked when Deezer fails or knows
/// nothing.
pub fn search_clips(query: &str, limit: usize) -> Result<Vec<Clip>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let limit = clamp_limit(limit);
    let deezer = deezer_clips(&format!(
        "https://api.deezer.com/search?limit={limit}&q={}",
        query_escape(query)
    ));
    if let Ok(clips) = &deezer
        && !clips.is_empty()
    {
        return deezer;
    }
    match itunes_clips(query, limit) {
        Ok(clips) => Ok(clips),
        Err(e) if deezer.is_err() => Err(e),
        Err(_) => Ok(Vec::new()),
    }
}

/// The previews of the songs on Deezer's chart (`limit` 0 means 25, at most
/// 50).
pub fn chart_clips(limit: usize) -> Result<Vec<Clip>> {
    deezer_clips(&format!(
        "https://api.deezer.com/chart/0/tracks?limit={}",
        clamp_limit(limit)
    ))
}

/// Downloads a preview file and returns it with its media type. Refuses
/// anything that is not on a preview CDN, empty, or larger than
/// [`MAX_CLIP_BYTES`].
pub fn fetch_clip(u: &str) -> Result<(Vec<u8>, String)> {
    if !is_clip_url(u) {
        return Err(not_clip());
    }
    let (b, _) = net::get_bytes(u, &Headers::new(), MAX_CLIP_BYTES + 1)?;
    if b.is_empty() || b.len() as u64 > MAX_CLIP_BYTES {
        return Err(not_clip());
    }
    Ok((b, clip_type(u).to_string()))
}

fn clip_type(u: &str) -> &'static str {
    match url::Url::parse(u) {
        Ok(p) if p.path().to_lowercase().ends_with(".m4a") => "audio/mp4",
        _ => "audio/mpeg",
    }
}

fn deezer_clips(u: &str) -> Result<Vec<Clip>> {
    let (b, _) = net::get_bytes(u, &Headers::new(), MAX_ANSWER)?;
    parse_deezer_clips(&b)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DeezerArtist {
    #[serde(deserialize_with = "nz")]
    name: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DeezerAlbum {
    #[serde(deserialize_with = "nz")]
    title: String,
    #[serde(rename = "cover_medium", deserialize_with = "nz")]
    cover: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DeezerTrack {
    #[serde(deserialize_with = "nz")]
    id: i64,
    #[serde(deserialize_with = "nz")]
    title: String,
    #[serde(deserialize_with = "nz")]
    preview: String,
    #[serde(rename = "explicit_lyrics", deserialize_with = "nz")]
    explicit: bool,
    #[serde(deserialize_with = "nz")]
    artist: DeezerArtist,
    #[serde(deserialize_with = "nz")]
    album: DeezerAlbum,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DeezerError {
    #[serde(deserialize_with = "nz")]
    message: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DeezerAnswer {
    #[serde(deserialize_with = "nz")]
    data: Vec<DeezerTrack>,
    /// Deezer reports its errors (quota, bad parameter) in a 200 answer.
    error: Option<DeezerError>,
}

fn parse_deezer_clips(b: &[u8]) -> Result<Vec<Clip>> {
    let res: DeezerAnswer = serde_json::from_slice(b)
        .map_err(|e| Error::Other(format!("invalid JSON from Deezer: {e}")))?;
    if let Some(e) = res.error {
        return Err(Error::Other(format!("deezer: {}", e.message)));
    }
    Ok(res
        .data
        .into_iter()
        // Songs without a preview (not licensed for it) are left out.
        .filter(|t| is_clip_url(&t.preview))
        .map(|t| Clip {
            id: format!("deezer:{}", t.id),
            title: t.title,
            artist: t.artist.name,
            album: t.album.title,
            cover: t.album.cover,
            duration: f64::from(CLIP_SECONDS),
            explicit: t.explicit,
            source: "deezer".into(),
            preview_url: t.preview,
        })
        .collect())
}

fn itunes_clips(query: &str, limit: usize) -> Result<Vec<Clip>> {
    let u = format!(
        "https://itunes.apple.com/search?entity=song&limit={limit}&term={}",
        query_escape(query)
    );
    let (b, _) = net::get_bytes(&u, &Headers::new(), MAX_ANSWER)?;
    parse_itunes_clips(&b)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ItunesTrack {
    #[serde(rename = "trackId", deserialize_with = "nz")]
    id: i64,
    #[serde(rename = "trackName", deserialize_with = "nz")]
    title: String,
    #[serde(rename = "artistName", deserialize_with = "nz")]
    artist: String,
    #[serde(rename = "collectionName", deserialize_with = "nz")]
    album: String,
    #[serde(rename = "artworkUrl100", deserialize_with = "nz")]
    artwork: String,
    #[serde(rename = "previewUrl", deserialize_with = "nz")]
    preview: String,
    #[serde(rename = "trackExplicitness", deserialize_with = "nz")]
    explicit: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ItunesAnswer {
    #[serde(deserialize_with = "nz")]
    results: Vec<ItunesTrack>,
}

fn parse_itunes_clips(b: &[u8]) -> Result<Vec<Clip>> {
    let res: ItunesAnswer = serde_json::from_slice(b)
        .map_err(|e| Error::Other(format!("invalid JSON from iTunes: {e}")))?;
    Ok(res
        .results
        .into_iter()
        .filter(|t| is_clip_url(&t.preview))
        .map(|t| Clip {
            id: format!("itunes:{}", t.id),
            title: t.title,
            artist: t.artist,
            album: t.album,
            cover: t.artwork.replacen("100x100bb", "250x250bb", 1),
            duration: f64::from(CLIP_SECONDS),
            explicit: t.explicit == "explicit",
            source: "itunes".into(),
            preview_url: t.preview,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_url_hosts() {
        let cases = [
            (
                "https://cdnt-preview.dzcdn.net/api/1/1/d/6/x.mp3?hdnea=exp=1",
                true,
            ),
            (
                "https://audio-ssl.itunes.apple.com/itunes-assets/a/mzaf_1.plus.aac.p.m4a",
                true,
            ),
            ("http://cdnt-preview.dzcdn.net/x.mp3", false), // not HTTPS
            ("https://dzcdn.net.evil.example/x.mp3", false),
            ("https://evildzcdn.net/x.mp3", false),
            ("https://user@cdnt-preview.dzcdn.net/x.mp3", false),
            ("https://example.com/song.mp3", false),
            ("", false),
        ];
        for (u, want) in cases {
            assert_eq!(is_clip_url(u), want, "{u:?}");
        }
    }

    #[test]
    fn parses_deezer() {
        let clips = parse_deezer_clips(
            br#"{"data":[
            {"id":1,"title":"One","preview":"https://cdnt-preview.dzcdn.net/1.mp3","explicit_lyrics":true,
             "artist":{"name":"A"},"album":{"title":"Al","cover_medium":"https://cdn-images.dzcdn.net/c.jpg"}},
            {"id":2,"title":"No preview","preview":"","artist":{"name":"B"}},
            {"id":3,"title":"Elsewhere","preview":"https://example.com/full.mp3","artist":{"name":"C"}}
        ]}"#,
        )
        .expect("parse");
        assert_eq!(clips.len(), 1);
        let c = &clips[0];
        assert_eq!(
            (c.id.as_str(), c.title.as_str(), c.artist.as_str()),
            ("deezer:1", "One", "A")
        );
        assert!(c.album == "Al" && c.explicit && c.source == "deezer");
        assert_eq!(c.duration, f64::from(CLIP_SECONDS));
        assert!(parse_deezer_clips(br#"{"error":{"message":"Quota limit exceeded"}}"#).is_err());
    }

    #[test]
    fn parses_itunes() {
        let clips = parse_itunes_clips(
            br#"{"results":[
            {"trackId":7,"trackName":"T","artistName":"A","collectionName":"C","trackExplicitness":"explicit",
             "artworkUrl100":"https://is1-ssl.mzstatic.com/x/100x100bb.jpg",
             "previewUrl":"https://audio-ssl.itunes.apple.com/p.m4a"},
            {"trackId":8,"trackName":"No preview"}
        ]}"#,
        )
        .expect("parse");
        assert_eq!(clips.len(), 1);
        let c = &clips[0];
        assert!(c.id == "itunes:7" && c.explicit && c.source == "itunes");
        assert_eq!(c.cover, "https://is1-ssl.mzstatic.com/x/250x250bb.jpg");
        assert_eq!(clip_type(&c.preview_url), "audio/mp4");
        assert_eq!(
            clip_type("https://cdnt-preview.dzcdn.net/1.mp3?x=1"),
            "audio/mpeg"
        );
    }

    #[test]
    fn fetch_refuses_other_hosts() {
        let e = fetch_clip("https://example.com/full-song.mp3").unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{e:?}");
    }

    #[test]
    fn json_hides_the_preview_url() {
        let c = Clip {
            id: "deezer:1".into(),
            title: "T".into(),
            duration: 30.0,
            source: "deezer".into(),
            preview_url: "https://cdnt-preview.dzcdn.net/1.mp3".into(),
            ..Clip::default()
        };
        let s = serde_json::to_string(&c).expect("json");
        assert!(!s.contains("dzcdn") && !s.contains("preview"), "{s}");
        assert!(s.contains(r#""duration":30,"#), "{s}");
    }

    #[test]
    fn limits_and_empty_query() {
        assert_eq!(clamp_limit(0), 25);
        assert_eq!(clamp_limit(7), 7);
        assert_eq!(clamp_limit(500), MAX_CLIPS);
        assert!(search_clips("   ", 5).expect("empty").is_empty());
    }
}
